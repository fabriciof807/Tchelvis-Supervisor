use crate::loops::smoke::{self, GateConfig};
use crate::loops::workflow::{RoleDefaults, Workflow, MAX_TIMEOUT_SECS};
use crate::tickets::TicketStatus;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_MAX_CONCURRENT: u32 = 2;
pub const DEFAULT_MAX_HEAVY: u32 = 1;
pub const DEFAULT_KEEP_ESCALATED_SECS: u64 = 48 * 3600;
/// How long before the effective stage limit the interactive mode warns the agent.
pub const DEFAULT_WARN_BEFORE_TIMEOUT_SECS: u64 = 5 * 60;
/// How long a stage may stay silent before a non-destructive warning is emitted.
pub const DEFAULT_WARN_STALL_SECS: u64 = 300;
pub const UNSANDBOXED_GATE_ERROR: &str = "sandbox 'none' exige allow_unsandboxed = true em ~/.config/tchelvis/loops.toml: o agente roda sem isolamento, com seu HOME, sua rede e seus terminais";

/// Where tchelvis keeps its own configuration and state: never visible to a stage.
const TCHELVIS_HOME_DIRS: &[&str] = &[
    ".config/tchelvis",
    ".local/share/tchelvis",
    ".local/state/tchelvis",
];

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxConfig {
    Inherited,
    Bwrap {
        home_ro: Vec<String>,
        #[serde(default)]
        home_overlay: Vec<String>,
        #[serde(default)]
        home_promote: Vec<String>,
        #[serde(default = "default_true")]
        command_network: bool,
    },
    Unsandboxed,
}

impl SandboxConfig {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Inherited => "inherited",
            Self::Bwrap { .. } => "bwrap",
            Self::Unsandboxed => "none",
        }
    }
}

pub const DEFAULT_PREFLIGHT_VALID_HOURS: u32 = 12;
pub const MAX_PREFLIGHT_VALID_HOURS: u32 = 168;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightMode {
    #[default]
    Auto,
    Always,
    Free,
}

impl PreflightMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Free => "free",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightConfig {
    pub mode: PreflightMode,
    pub valid_hours: u32,
}

impl Default for PreflightConfig {
    fn default() -> Self {
        Self {
            mode: PreflightMode::Auto,
            valid_hours: DEFAULT_PREFLIGHT_VALID_HOURS,
        }
    }
}

pub fn allow_unsandboxed_warning(cfg: &LoopsConfig) -> Option<String> {
    if !cfg.allow_unsandboxed || cfg.sandbox == SandboxConfig::Unsandboxed {
        return None;
    }
    Some(format!(
        "aviso: allow_unsandboxed = true não tem efeito com sandbox '{}'",
        cfg.sandbox.kind_str()
    ))
}

pub const DEFAULT_DIRTY_TREE_IGNORE: &[&str] = &[".loops", ".work", ".tickets", "AGENTS.md"];
pub const DEFAULT_BUILD_CACHE_ENV: &str = "CARGO_TARGET_DIR";
pub const DEFAULT_BUILD_CACHE_MAX_SIZE_GB: u64 = 30;
pub const MAX_BUILD_CACHE_MAX_SIZE_GB: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildCachePromote {
    #[default]
    OnPass,
    Manual,
}

impl BuildCachePromote {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnPass => "on_pass",
            Self::Manual => "manual",
        }
    }
}

fn default_build_cache_env() -> String {
    DEFAULT_BUILD_CACHE_ENV.to_string()
}

fn default_build_cache_max_size_gb() -> u64 {
    DEFAULT_BUILD_CACHE_MAX_SIZE_GB
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCacheConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_build_cache_env")]
    pub env: String,
    #[serde(default)]
    pub promote: BuildCachePromote,
    #[serde(default = "default_build_cache_max_size_gb")]
    pub max_size_gb: u64,
}

impl Default for BuildCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            env: default_build_cache_env(),
            promote: BuildCachePromote::OnPass,
            max_size_gb: DEFAULT_BUILD_CACHE_MAX_SIZE_GB,
        }
    }
}

impl BuildCacheConfig {
    pub fn max_size_bytes(&self) -> u64 {
        self.max_size_gb.saturating_mul(1024 * 1024 * 1024)
    }
}

pub fn build_cache_warning(cfg: &LoopsConfig) -> Option<String> {
    if !cfg.build_cache.enabled || matches!(cfg.sandbox, SandboxConfig::Bwrap { .. }) {
        return None;
    }
    Some(format!(
        "aviso: sandbox.build_cache.enabled = true não tem efeito com sandbox '{}' (requer sandbox 'bwrap')",
        cfg.sandbox.kind_str()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectBuildCacheConfig {
    #[serde(default)]
    pub warm_cmds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCriticConfig {
    #[serde(default)]
    pub sensitive_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCachesConfig {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub warm_cmds: Vec<String>,
    #[serde(default)]
    pub promote: BuildCachePromote,
    #[serde(default)]
    pub cache_key_cmd: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionOnFinish {
    #[default]
    None,
    Caches,
    All,
}

impl RetentionOnFinish {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Caches => "caches",
            Self::All => "all",
        }
    }
}

fn default_keep_escalated_secs() -> u64 {
    DEFAULT_KEEP_ESCALATED_SECS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionConfig {
    #[serde(default)]
    pub on_finish: RetentionOnFinish,
    #[serde(default = "default_keep_escalated_secs")]
    pub keep_escalated_for_secs: u64,
    /// Maximum number of most recent finished runs to retain in `<state_dir>/loops/`.
    #[serde(default)]
    pub keep_last: Option<usize>,
    /// Maximum age (seconds) for finished runs in `<state_dir>/loops/`.
    #[serde(default)]
    pub max_age_secs: Option<u64>,
    #[serde(default)]
    pub max_total_size_bytes: Option<u64>,
    #[serde(default)]
    pub max_project_size_bytes: Option<u64>,
    /// Emit a non-blocking warning when `<state_dir>/loops/` exceeds this size.
    #[serde(default)]
    pub warn_total_size_bytes: Option<u64>,
    #[serde(default)]
    pub min_free_disk_bytes: Option<u64>,
    /// Remove the run's workspace/overlays when a linked ticket is marked `merged`.
    #[serde(default)]
    pub clean_on_merge: bool,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            on_finish: RetentionOnFinish::None,
            keep_escalated_for_secs: DEFAULT_KEEP_ESCALATED_SECS,
            keep_last: None,
            max_age_secs: None,
            max_total_size_bytes: None,
            max_project_size_bytes: None,
            warn_total_size_bytes: None,
            min_free_disk_bytes: None,
            clean_on_merge: false,
        }
    }
}

/// Project-level overrides for `[retention]` in `<repo>/.loops/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectRetentionConfig {
    pub max_project_size_bytes: Option<u64>,
    pub clean_on_merge: Option<bool>,
}

/// Effective per-project disk quota: the project override wins over the global value.
pub fn effective_max_project_size_bytes(
    global: &RetentionConfig,
    project: Option<&ProjectLoopsConfig>,
) -> Option<u64> {
    project
        .and_then(|p| p.retention.as_ref())
        .and_then(|r| r.max_project_size_bytes)
        .or(global.max_project_size_bytes)
}

/// Whether a ticket marked `merged` should clean its run workspace/overlays.
pub fn effective_clean_on_merge(
    global: &RetentionConfig,
    project: Option<&ProjectLoopsConfig>,
) -> bool {
    project
        .and_then(|p| p.retention.as_ref())
        .and_then(|r| r.clean_on_merge)
        .unwrap_or(global.clean_on_merge)
}

/// Parses human-readable byte sizes such as `"60G"`, `"20GiB"`, `"512M"`, `"100MB"`, `"1024"`.
pub fn parse_size_bytes(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("tamanho vazio");
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num_str, unit_raw) = s.split_at(split);
    if num_str.is_empty() {
        bail!("tamanho inválido '{raw}'");
    }
    let num: u64 = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("tamanho inválido '{raw}'"))?;
    let unit = unit_raw.trim().to_ascii_lowercase();
    let mult: u64 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => bail!("unidade de tamanho desconhecida em '{raw}' (use B, K, M, G ou T)"),
    };
    let bytes = num
        .checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("tamanho excede o limite em '{raw}'"))?;
    if bytes == 0 {
        bail!("tamanho deve ser maior que zero: '{raw}'");
    }
    Ok(bytes)
}

/// Parses human-readable durations such as `"48h"`, `"2d"`, `"30m"`, `"3600s"`, `"0s"`, `"0"`.
pub fn parse_duration_secs(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("duração vazia");
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num_str, unit_raw) = s.split_at(split);
    if num_str.is_empty() {
        bail!("duração inválida '{raw}'");
    }
    let num: u64 = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("duração inválida '{raw}'"))?;
    let unit = unit_raw.trim().to_ascii_lowercase();
    let mult: u64 = match unit.as_str() {
        "" | "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "wk" | "wks" => 7 * 86_400,
        _ => bail!("unidade de duração desconhecida em '{raw}' (use s, m, h, d ou w)"),
    };
    num.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("duração excede o limite em '{raw}'"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirtyTreePolicy {
    Strict,
    #[default]
    IgnorePaths,
    FromHead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyTreeCheck {
    Strict,
    IgnorePaths(Vec<String>),
    FromHead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectStageTimeoutConfig {
    #[serde(default)]
    pub model_timeout_secs: Option<u64>,
    #[serde(default)]
    pub tool_timeout_cap_secs: Option<u64>,
    #[serde(default)]
    pub tool_extension_slice_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectTimeoutsConfig {
    pub defaults: ProjectStageTimeoutConfig,
    pub stages: BTreeMap<String, ProjectStageTimeoutConfig>,
}

/// Prefix reserved for branch/worktree pairs a campaign is allowed to merge into.
pub const DEFAULT_INTEGRATION_PREFIX: &str = "integration/";
/// Maximum tickets the campaign dispatcher runs at the same time when unset in config.
pub const DEFAULT_CAMPAIGN_MAX_PARALLEL: u32 = 2;
/// How many times a `tool_timeout` is retried before the ticket needs a decision.
pub const DEFAULT_AUTO_RESUME_TOOL_TIMEOUTS: u32 = 1;

pub const AUTO_MERGE_GATE_GREEN: &str = "gate_green";
pub const AUTO_MERGE_REVIEW_APPROVED: &str = "review_approved";
pub const AUTO_MERGE_SCOPE_OK: &str = "scope_ok";
pub const AUTO_MERGE_NO_CONFLICTS: &str = "no_conflicts";

pub const AUTO_MERGE_REQUIREMENTS: &[&str] = &[
    AUTO_MERGE_GATE_GREEN,
    AUTO_MERGE_REVIEW_APPROVED,
    AUTO_MERGE_SCOPE_OK,
    AUTO_MERGE_NO_CONFLICTS,
];

fn default_auto_merge_require() -> Vec<String> {
    AUTO_MERGE_REQUIREMENTS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_mark_ticket() -> TicketStatus {
    TicketStatus::Merged
}

/// Opt-in policy that turns a `PASS` loop into a safe `--no-ff` merge on the campaign's
/// integration branch. It never pushes and refuses `main`/`master` or branches outside
/// [`DEFAULT_INTEGRATION_PREFIX`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignAutoMergeConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Target branch; `None` means `integration/<campaign>`.
    #[serde(default)]
    pub into: Option<String>,
    #[serde(default = "default_auto_merge_require")]
    pub require: Vec<String>,
    #[serde(default = "default_mark_ticket")]
    pub mark_ticket: TicketStatus,
    #[serde(default)]
    pub post_merge_gate: Vec<String>,
    #[serde(default = "default_true")]
    pub clean_workspace_on_merge: bool,
    #[serde(default)]
    pub allow_unsandboxed_auto_merge: bool,
}

impl Default for CampaignAutoMergeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            into: None,
            require: default_auto_merge_require(),
            mark_ticket: TicketStatus::Merged,
            post_merge_gate: Vec::new(),
            clean_workspace_on_merge: true,
            allow_unsandboxed_auto_merge: false,
        }
    }
}

impl CampaignAutoMergeConfig {
    /// Refuses branches a campaign must never write to and fills in the campaign branch when
    /// `into` is omitted. The returned branch is already normalized (no `refs/heads/`).
    pub fn effective_into(&self, campaign_id: &str, integration_prefix: &str) -> Result<String> {
        let prefix = normalize_integration_prefix(integration_prefix)?;
        let raw = self
            .into
            .clone()
            .unwrap_or_else(|| format!("{prefix}{campaign_id}"));
        validate_integration_branch(&raw, &prefix)
    }

    /// Validates the whole policy. It is called by project config parsing and again when a
    /// campaign starts, so a value cannot be smuggled in through `campaigns.config_json`.
    pub fn validate(&self, integration_prefix: &str) -> Result<()> {
        let prefix = normalize_integration_prefix(integration_prefix)?;
        if let Some(into) = &self.into {
            validate_integration_branch(into, &prefix)?;
        }
        let mut seen = std::collections::BTreeSet::new();
        for requirement in &self.require {
            let requirement = requirement.trim();
            if !AUTO_MERGE_REQUIREMENTS.contains(&requirement) {
                bail!(
                    "pré-condição desconhecida em [campaign.auto_merge].require: '{requirement}' (esperado: {})",
                    AUTO_MERGE_REQUIREMENTS.join(", ")
                );
            }
            if !seen.insert(requirement.to_string()) {
                bail!("pré-condição repetida em [campaign.auto_merge].require: '{requirement}'");
            }
        }
        if !matches!(self.mark_ticket, TicketStatus::Merged | TicketStatus::Done) {
            bail!("[campaign.auto_merge].mark_ticket deve ser 'merged' ou 'done'");
        }
        for cmd in &self.post_merge_gate {
            if cmd.trim().is_empty() || cmd.contains('\0') {
                bail!("comando vazio ou inválido em [campaign.auto_merge].post_merge_gate");
            }
        }
        Ok(())
    }

    pub fn requires(&self, requirement: &str) -> bool {
        self.require.iter().any(|r| r.trim() == requirement)
    }
}

/// Project-level campaign defaults, loaded from `[campaign]` in `.loops/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectCampaignConfig {
    pub max_parallel: Option<u32>,
    pub auto_resume_tool_timeouts: Option<u32>,
    pub integration_prefix: Option<String>,
    pub auto_merge: Option<CampaignAutoMergeConfig>,
}

impl ProjectCampaignConfig {
    pub fn integration_prefix(&self) -> Result<String> {
        normalize_integration_prefix(
            self.integration_prefix
                .as_deref()
                .unwrap_or(DEFAULT_INTEGRATION_PREFIX),
        )
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectCampaignConfig {
    #[serde(default)]
    max_parallel: Option<u32>,
    #[serde(default)]
    auto_resume_tool_timeouts: Option<u32>,
    #[serde(default)]
    integration_prefix: Option<String>,
    #[serde(default)]
    auto_merge: Option<CampaignAutoMergeConfig>,
}

/// Normalizes the configured integration prefix and refuses dangerous ones. A trailing slash is
/// added so `integration` and `integration/` mean the same thing.
pub fn normalize_integration_prefix(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("prefixo de integração inválido: '{raw}'");
    }
    if trimmed == "main"
        || trimmed == "master"
        || trimmed == "refs/heads/main"
        || trimmed == "refs/heads/master"
    {
        bail!("prefixo de integração não pode apontar para main/master: '{raw}'");
    }
    let candidate = trimmed
        .trim_start_matches("refs/heads/")
        .trim_end_matches('/');
    if candidate.is_empty() || candidate == "main" || candidate == "master" {
        bail!("prefixo de integração inválido: '{raw}'");
    }
    validate_git_branch_component(candidate)?;
    Ok(format!("{candidate}/"))
}

/// Validates a campaign target branch against the configured prefix. `main`/`master` are always
/// refused, even when a broken prefix would otherwise admit them.
pub fn validate_integration_branch(raw: &str, integration_prefix: &str) -> Result<String> {
    let prefix = normalize_integration_prefix(integration_prefix)?;
    let branch = raw.trim().trim_start_matches("refs/heads/");
    if branch.is_empty() {
        bail!("branch de integração vazia");
    }
    if branch == "main" || branch == "master" {
        bail!("campanha não pode fazer merge em '{branch}'; use uma branch sob '{prefix}'");
    }
    validate_git_branch_component(branch)?;
    if !branch.starts_with(&prefix) || branch.len() == prefix.len() {
        bail!("branch de integração '{branch}' está fora do prefixo configurado '{prefix}'");
    }
    Ok(branch.to_string())
}

fn validate_git_branch_component(branch: &str) -> Result<()> {
    if branch.starts_with('-') || branch.ends_with('/') || branch.contains("//") {
        bail!("branch git inválida: '{branch}'");
    }
    if branch.contains(|c: char| {
        c.is_whitespace() || c.is_control() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) || branch.contains("..")
        || branch.contains("@{")
        || branch == "."
        || branch == ".."
        || branch.ends_with(".lock")
    {
        bail!("branch git inválida: '{branch}'");
    }
    for component in branch.split('/') {
        if component.is_empty() || component.starts_with('.') || component.ends_with('.') {
            bail!("branch git inválida: '{branch}'");
        }
    }
    Ok(())
}

/// Evidence-based model routing. `auto_demote` is opt-in and only ever moves to the first
/// model explicitly approved in a stage's `fallback` list; it never invents a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
    #[serde(default)]
    pub auto_demote: bool,
    #[serde(default = "default_consecutive_failures")]
    pub consecutive_failures: u32,
    #[serde(default = "default_window_hours")]
    pub window_hours: u32,
}

fn default_consecutive_failures() -> u32 {
    3
}

fn default_window_hours() -> u32 {
    24
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            auto_demote: false,
            consecutive_failures: default_consecutive_failures(),
            window_hours: default_window_hours(),
        }
    }
}

impl RoutingConfig {
    pub fn validate(&self) -> Result<()> {
        if self.consecutive_failures == 0 {
            bail!("'consecutive_failures' em [routing] deve ser maior que zero");
        }
        if self.window_hours == 0 {
            bail!("'window_hours' em [routing] deve ser maior que zero");
        }
        if self.window_hours > 24 * 365 {
            bail!("'window_hours' em [routing] deve ser no máximo 8760 (1 ano)");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectLoopsConfig {
    pub dirty_tree_policy: Option<DirtyTreePolicy>,
    pub dirty_tree_ignore: Option<Vec<String>>,
    pub scope_ignore: Option<Vec<String>>,
    pub build_cache: Option<ProjectBuildCacheConfig>,
    pub caches: Option<ProjectCachesConfig>,
    pub retention: Option<ProjectRetentionConfig>,
    pub timeouts: ProjectTimeoutsConfig,
    pub campaign: Option<ProjectCampaignConfig>,
    pub routing: Option<RoutingConfig>,
    pub critic: Option<ProjectCriticConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum TomlDuration {
    Int(i64),
    Str(String),
}

impl TomlDuration {
    pub(crate) fn from_toml(key: &str, value: &toml::Value) -> Result<Self> {
        match value {
            toml::Value::Integer(v) => Ok(Self::Int(*v)),
            toml::Value::String(s) => Ok(Self::Str(s.clone())),
            _ => bail!("campo '{key}' deve ser uma duração (ex.: '30m') ou segundos inteiros"),
        }
    }

    fn to_secs(&self, key: &str) -> Result<u64> {
        let secs = match self {
            Self::Int(v) => u64::try_from(*v)
                .map_err(|_| anyhow::anyhow!("duração inválida em '{key}': {v}"))?,
            Self::Str(s) => parse_duration_secs(s)?,
        };
        if secs == 0 || secs > MAX_TIMEOUT_SECS {
            bail!("duração em '{key}' deve estar entre 1 e {MAX_TIMEOUT_SECS} (recebido {secs})");
        }
        Ok(secs)
    }

    /// Like [`TomlDuration::to_secs`], but `0` is accepted so a setting can be disabled.
    pub(crate) fn to_secs_allow_zero(&self, key: &str) -> Result<u64> {
        let secs = match self {
            Self::Int(v) => u64::try_from(*v)
                .map_err(|_| anyhow::anyhow!("duração inválida em '{key}': {v}"))?,
            Self::Str(s) => parse_duration_secs(s)?,
        };
        if secs > MAX_TIMEOUT_SECS {
            bail!("duração em '{key}' deve estar entre 0 e {MAX_TIMEOUT_SECS} (recebido {secs})");
        }
        Ok(secs)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectLoopsConfig {
    #[serde(default)]
    dirty_tree_policy: Option<DirtyTreePolicy>,
    #[serde(default)]
    dirty_tree_ignore: Option<Vec<String>>,
    #[serde(default)]
    scope_ignore: Option<Vec<String>>,
    #[serde(default)]
    build_cache: Option<ProjectBuildCacheConfig>,
    #[serde(default)]
    caches: Option<ProjectCachesConfig>,
    #[serde(default)]
    retention: Option<RawProjectRetentionConfig>,
    #[serde(default)]
    model_timeout: Option<TomlDuration>,
    #[serde(default)]
    stage_timeout_secs: Option<TomlDuration>,
    #[serde(default)]
    tool_timeout_cap: Option<TomlDuration>,
    #[serde(default)]
    tool_extension_slice: Option<TomlDuration>,
    #[serde(default)]
    stages: Option<toml::Value>,
    #[serde(default)]
    campaign: Option<RawProjectCampaignConfig>,
    #[serde(default)]
    routing: Option<RoutingConfig>,
    #[serde(default)]
    critic: Option<ProjectCriticConfig>,
}

fn parse_stage_timeout_config(
    label: &str,
    table: &toml::map::Map<String, toml::Value>,
) -> Result<ProjectStageTimeoutConfig> {
    let mut model_timeout = None;
    let mut explicit_model_timeout = false;
    let mut timeout_alias = false;
    let mut tool_timeout_cap = None;
    let mut tool_extension_slice = None;
    for (key, value) in table {
        let dur = TomlDuration::from_toml(key, value)?;
        match key.as_str() {
            "model_timeout" => {
                explicit_model_timeout = true;
                model_timeout = Some(dur.to_secs(key)?);
            }
            "stage_timeout_secs" | "timeout_secs" => {
                timeout_alias = true;
                if model_timeout.is_none() {
                    model_timeout = Some(dur.to_secs(key)?);
                }
            }
            "tool_timeout_cap" => tool_timeout_cap = Some(dur.to_secs(key)?),
            "tool_extension_slice" => tool_extension_slice = Some(dur.to_secs(key)?),
            other => bail!("chave desconhecida em '{label}': '{other}'"),
        }
    }
    if explicit_model_timeout && timeout_alias {
        bail!("'model_timeout' e 'stage_timeout_secs'/'timeout_secs' são mutuamente exclusivos em '{label}'");
    }
    if let (Some(cap), Some(model)) = (tool_timeout_cap, model_timeout) {
        if cap < model {
            bail!("'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({model}) em '{label}'");
        }
    }
    Ok(ProjectStageTimeoutConfig {
        model_timeout_secs: model_timeout,
        tool_timeout_cap_secs: tool_timeout_cap,
        tool_extension_slice_secs: tool_extension_slice,
    })
}

pub fn parse_project_loops_config(raw: &str) -> Result<ProjectLoopsConfig> {
    let parsed: RawProjectLoopsConfig = toml::from_str(raw)?;
    if parsed.model_timeout.is_some() && parsed.stage_timeout_secs.is_some() {
        bail!("'model_timeout' e 'stage_timeout_secs' são mutuamente exclusivos");
    }
    let mut defaults = ProjectStageTimeoutConfig {
        model_timeout_secs: parsed
            .model_timeout
            .as_ref()
            .map(|d| d.to_secs("model_timeout"))
            .transpose()?
            .or(parsed
                .stage_timeout_secs
                .as_ref()
                .map(|d| d.to_secs("stage_timeout_secs"))
                .transpose()?),
        tool_timeout_cap_secs: parsed
            .tool_timeout_cap
            .as_ref()
            .map(|d| d.to_secs("tool_timeout_cap"))
            .transpose()?,
        tool_extension_slice_secs: parsed
            .tool_extension_slice
            .as_ref()
            .map(|d| d.to_secs("tool_extension_slice"))
            .transpose()?,
    };

    let mut stages = BTreeMap::new();
    let mut stages_has_model_timeout = false;
    if let Some(value) = parsed.stages {
        let table = value
            .as_table()
            .ok_or_else(|| anyhow::anyhow!("[stages] deve ser uma tabela"))?;
        for (key, value) in table {
            if value.is_table() {
                let cfg = parse_stage_timeout_config(
                    &format!("stages.{key}"),
                    value.as_table().expect("checked"),
                )?;
                stages.insert(key.clone(), cfg);
                continue;
            }
            let dur = TomlDuration::from_toml(key, value)?;
            match key.as_str() {
                "model_timeout" | "stage_timeout_secs" => {
                    if stages_has_model_timeout {
                        bail!("'model_timeout' e 'stage_timeout_secs' são mutuamente exclusivos em [stages]");
                    }
                    stages_has_model_timeout = true;
                    defaults.model_timeout_secs = Some(dur.to_secs(key)?);
                }
                "tool_timeout_cap" => defaults.tool_timeout_cap_secs = Some(dur.to_secs(key)?),
                "tool_extension_slice" => {
                    defaults.tool_extension_slice_secs = Some(dur.to_secs(key)?);
                }
                other => bail!("chave desconhecida em [stages]: '{other}'"),
            }
        }
    }
    if let (Some(cap), Some(model)) = (defaults.tool_timeout_cap_secs, defaults.model_timeout_secs)
    {
        if cap < model {
            bail!("'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({model})");
        }
    }

    let retention = parsed
        .retention
        .map(|raw| -> Result<ProjectRetentionConfig> {
            let max_project_size_bytes = match raw.max_project_size.as_deref() {
                None => None,
                Some(s) => Some(parse_size_bytes(s).with_context(|| {
                    format!("valor inválido em [retention].max_project_size: '{s}'")
                })?),
            };
            Ok(ProjectRetentionConfig {
                max_project_size_bytes,
                clean_on_merge: raw.clean_on_merge,
            })
        })
        .transpose()?;

    let campaign = parsed.campaign.map(|raw| ProjectCampaignConfig {
        max_parallel: raw.max_parallel,
        auto_resume_tool_timeouts: raw.auto_resume_tool_timeouts,
        integration_prefix: raw.integration_prefix,
        auto_merge: raw.auto_merge,
    });
    if let Some(campaign) = &campaign {
        validate_project_campaign_config(campaign)
            .context("configuração inválida em [campaign]")?;
    }
    if let Some(routing) = &parsed.routing {
        routing
            .validate()
            .context("configuração inválida em [routing]")?;
    }

    Ok(ProjectLoopsConfig {
        dirty_tree_policy: parsed.dirty_tree_policy,
        dirty_tree_ignore: parsed.dirty_tree_ignore,
        scope_ignore: parsed.scope_ignore,
        build_cache: parsed.build_cache,
        caches: parsed.caches,
        retention,
        timeouts: ProjectTimeoutsConfig { defaults, stages },
        campaign,
        routing: parsed.routing,
        critic: parsed.critic,
    })
}

pub fn validate_project_campaign_config(campaign: &ProjectCampaignConfig) -> Result<()> {
    if campaign.max_parallel == Some(0) {
        bail!("'max_parallel' deve ser maior que zero");
    }
    let prefix = campaign.integration_prefix()?;
    if let Some(auto_merge) = &campaign.auto_merge {
        auto_merge.validate(&prefix)?;
    }
    Ok(())
}

/// Applies `.loops/config.toml` timeout defaults and per-stage overrides to a parsed workflow.
/// `[stages.<id>]` wins over `[stages]`, which wins over the config top level and the workflow.
pub fn apply_project_timeouts(wf: &mut Workflow, project: &ProjectLoopsConfig) -> Result<()> {
    let defaults = &project.timeouts.defaults;
    if let Some(secs) = defaults.model_timeout_secs {
        wf.stage_timeout_secs = secs;
    }
    if let Some(secs) = defaults.tool_timeout_cap_secs {
        wf.tool_timeout_cap_secs = Some(secs);
    }
    if let Some(secs) = defaults.tool_extension_slice_secs {
        wf.tool_extension_slice_secs = Some(secs);
    }
    if let Some(cap) = wf.tool_timeout_cap_secs {
        if cap < wf.stage_timeout_secs {
            bail!(
                "'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({})",
                wf.stage_timeout_secs
            );
        }
    }

    for (stage_id, cfg) in &project.timeouts.stages {
        let entry = wf.stage_timeouts.entry(stage_id.clone()).or_default();
        if let Some(secs) = cfg.model_timeout_secs {
            entry.model_timeout_secs = Some(secs);
        }
        if let Some(secs) = cfg.tool_timeout_cap_secs {
            entry.tool_timeout_cap_secs = Some(secs);
        }
        if let Some(secs) = cfg.tool_extension_slice_secs {
            entry.tool_extension_slice_secs = Some(secs);
        }
        let model_timeout = entry
            .model_timeout_secs
            .or_else(|| {
                wf.stages
                    .iter()
                    .find(|s| &s.id == stage_id)
                    .and_then(|s| s.timeout_secs)
            })
            .unwrap_or(wf.stage_timeout_secs);
        if let Some(cap) = entry.tool_timeout_cap_secs {
            if cap < model_timeout {
                bail!(
                    "etapa '{stage_id}': 'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({model_timeout})"
                );
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopsConfig {
    pub max_concurrent: u32,
    #[serde(default = "default_max_heavy")]
    pub max_heavy: u32,
    pub auto_approve_in_sandbox: bool,
    pub allow_unsandboxed: bool,
    pub env_pass: Vec<String>,
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub build_cache: BuildCacheConfig,
    #[serde(default)]
    pub retention: RetentionConfig,
    pub defaults: RoleDefaults,
    pub preflight: PreflightConfig,
    /// Ask before a run drives `agy` (see `loops::agy_notice`); `false` skips the question.
    #[serde(default = "default_agy_warning")]
    pub agy_warning: bool,
    #[serde(default = "default_warn_before_timeout_secs")]
    pub warn_before_timeout_secs: u64,
    #[serde(default = "default_warn_stall_secs")]
    pub warn_stall_secs: u64,
    #[serde(default)]
    pub dirty_tree_policy: DirtyTreePolicy,
    #[serde(default = "default_dirty_tree_ignore")]
    pub dirty_tree_ignore: Vec<String>,
    #[serde(default)]
    pub scope_ignore: Vec<String>,
    #[serde(default)]
    pub routing: RoutingConfig,
    /// `[[gate.smoke]]` defaults merged into every loop run.
    #[serde(default)]
    pub gate: GateConfig,
}

fn default_agy_warning() -> bool {
    true
}

fn default_warn_before_timeout_secs() -> u64 {
    DEFAULT_WARN_BEFORE_TIMEOUT_SECS
}

fn default_warn_stall_secs() -> u64 {
    DEFAULT_WARN_STALL_SECS
}

fn default_dirty_tree_ignore() -> Vec<String> {
    DEFAULT_DIRTY_TREE_IGNORE
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLoopsConfig {
    #[serde(default = "default_max_concurrent")]
    max_concurrent: u32,
    #[serde(default = "default_max_heavy")]
    max_heavy: u32,
    #[serde(default)]
    auto_approve_in_sandbox: bool,
    #[serde(default)]
    allow_unsandboxed: bool,
    #[serde(default)]
    env_pass: Vec<String>,
    #[serde(default)]
    sandbox: RawSandbox,
    #[serde(default)]
    retention: Option<RawRetentionConfig>,
    #[serde(default)]
    defaults: RoleDefaults,
    #[serde(default)]
    preflight: RawPreflightConfig,
    #[serde(default = "default_agy_warning")]
    agy_warning: bool,
    #[serde(default)]
    warn_before_timeout: Option<TomlDuration>,
    #[serde(default, alias = "warn_stall")]
    warn_stall_secs: Option<TomlDuration>,
    #[serde(default)]
    dirty_tree_policy: DirtyTreePolicy,
    #[serde(default = "default_dirty_tree_ignore")]
    dirty_tree_ignore: Vec<String>,
    #[serde(default)]
    scope_ignore: Vec<String>,
    #[serde(default)]
    routing: RoutingConfig,
    #[serde(default)]
    gate: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRetentionConfig {
    #[serde(default)]
    on_finish: Option<String>,
    #[serde(default)]
    keep_escalated_for: Option<String>,
    #[serde(default)]
    keep_last: Option<usize>,
    #[serde(default)]
    max_age: Option<String>,
    #[serde(default)]
    max_total_size: Option<String>,
    #[serde(default, alias = "max_project_size_bytes")]
    max_project_size: Option<String>,
    #[serde(default)]
    warn_total_size: Option<String>,
    #[serde(default)]
    min_free_disk: Option<String>,
    #[serde(default)]
    clean_on_merge: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectRetentionConfig {
    #[serde(default, alias = "max_project_size_bytes")]
    max_project_size: Option<String>,
    #[serde(default)]
    clean_on_merge: Option<bool>,
}

fn default_preflight_valid_hours() -> u32 {
    DEFAULT_PREFLIGHT_VALID_HOURS
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreflightConfig {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default = "default_preflight_valid_hours")]
    valid_hours: u32,
}

impl Default for RawPreflightConfig {
    fn default() -> Self {
        Self {
            mode: None,
            valid_hours: DEFAULT_PREFLIGHT_VALID_HOURS,
        }
    }
}

fn default_max_concurrent() -> u32 {
    DEFAULT_MAX_CONCURRENT
}

fn default_max_heavy() -> u32 {
    DEFAULT_MAX_HEAVY
}

/// The strongest sandbox available today. It is only what an absent `kind` means: a sandbox whose
/// check fails is never replaced by another one.
fn default_sandbox_kind() -> String {
    "bwrap".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawSandbox {
    kind: String,
    bwrap: Option<RawBwrap>,
    build_cache: Option<RawBuildCache>,
    incus: Option<RawIncus>,
}

impl Default for RawSandbox {
    fn default() -> Self {
        Self {
            kind: default_sandbox_kind(),
            bwrap: None,
            build_cache: None,
            incus: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBuildCache {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    promote: Option<String>,
    #[serde(default)]
    max_size_gb: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBwrap {
    #[serde(default)]
    home_ro: Vec<String>,
    #[serde(default)]
    home_overlay: Vec<String>,
    #[serde(default)]
    home_promote: Vec<String>,
    #[serde(default)]
    command_network: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIncus {
    #[allow(dead_code)]
    #[serde(default)]
    instance: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    user: Option<String>,
}

fn clean_home_rel_path(entry: &str) -> PathBuf {
    Path::new(entry)
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect()
}

fn validate_home_relative_path(entry: &str, field: &str) -> Result<()> {
    if entry.is_empty() || entry.contains('\0') {
        bail!("entrada vazia ou inválida em '{field}'");
    }
    if entry == "~" || entry.starts_with("~/") {
        bail!("entrada '{entry}' em '{field}' deve ser relativa ao HOME, sem '~'");
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        bail!("entrada '{entry}' em '{field}' deve ser um caminho relativo, não absoluto");
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("entrada '{entry}' em '{field}' não pode escapar do HOME ('..')");
            }
        }
    }
    if !has_normal {
        bail!("entrada '{entry}' em '{field}' deve apontar para um subcaminho válido");
    }
    // `components()` already drops `.` and trailing slashes, so this compares real paths.
    let clean = clean_home_rel_path(entry);
    for own in TCHELVIS_HOME_DIRS {
        let own = Path::new(own);
        if own.starts_with(&clean) || clean.starts_with(own) {
            bail!("entrada '{entry}' em '{field}' exporia os arquivos do tchelvis às etapas");
        }
    }
    Ok(())
}

pub fn parse_loops_config(raw: &str) -> Result<LoopsConfig> {
    let mut parsed: RawLoopsConfig = toml::from_str(raw).map_err(|e| {
        anyhow::anyhow!(
            "configuração loops.toml inválida ({})",
            crate::loops::workflow::toml_error_reason(raw, &e)
        )
    })?;

    if parsed.max_concurrent == 0 {
        bail!("'max_concurrent' deve ser maior que zero");
    }
    if parsed.max_heavy == 0 {
        bail!("'max_heavy' deve ser maior que zero");
    }

    for var in &parsed.env_pass {
        if var.is_empty() || var.contains('=') || var.contains('\0') {
            bail!("nome de variável inválido em 'env_pass': '{var}'");
        }
    }

    for (role, def) in &mut parsed.defaults {
        if role.is_empty()
            || role.starts_with('.')
            || role.contains('/')
            || role.contains('\\')
            || role.contains("..")
        {
            bail!("nome de role inválido em [defaults.{role}]");
        }
        if let Some(model) = &def.model {
            crate::loops::workflow::validate_model_name(model)
                .map_err(|e| anyhow::anyhow!("[defaults.{role}]: {e}"))?;
        }
        crate::loops::workflow::validate_ladder(
            &format!("[defaults.{role}]"),
            &def.ladder,
            &def.escalate,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        crate::loops::workflow::validate_fallback_and_escalate(
            &format!("[defaults.{role}]"),
            &def.fallback,
            &mut def.escalate,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    }

    if let Some(bwrap) = &parsed.sandbox.bwrap {
        let mut ro_cleans: Vec<(&str, PathBuf)> = Vec::with_capacity(bwrap.home_ro.len());
        for p in &bwrap.home_ro {
            validate_home_relative_path(p, "sandbox.bwrap.home_ro")?;
            ro_cleans.push((p.as_str(), clean_home_rel_path(p)));
        }
        let mut overlay_cleans: Vec<(&str, PathBuf)> = Vec::with_capacity(bwrap.home_overlay.len());
        for p in &bwrap.home_overlay {
            validate_home_relative_path(p, "sandbox.bwrap.home_overlay")?;
            let clean = clean_home_rel_path(p);
            for (ro_raw, ro_clean) in &ro_cleans {
                if clean == *ro_clean {
                    bail!(
                        "entrada '{p}' aparece em home_ro e home_overlay; remova-a de home_ro para usar o overlay gravável"
                    );
                }
                if clean.starts_with(ro_clean) || ro_clean.starts_with(&clean) {
                    bail!(
                        "entrada '{p}' em home_overlay sobrepõe '{ro_raw}' em home_ro; remova-a de home_ro para usar o overlay gravável"
                    );
                }
            }
            for (prev_raw, prev_clean) in &overlay_cleans {
                if clean.starts_with(prev_clean) || prev_clean.starts_with(&clean) {
                    bail!("entradas '{prev_raw}' e '{p}' em home_overlay se sobrepõem");
                }
            }
            overlay_cleans.push((p.as_str(), clean));
        }
        let mut promote_cleans: Vec<(&str, PathBuf)> = Vec::with_capacity(bwrap.home_promote.len());
        for p in &bwrap.home_promote {
            validate_home_relative_path(p, "sandbox.bwrap.home_promote")?;
            let clean = clean_home_rel_path(p);
            validate_home_promote_safety(p, &clean)?;
            if !overlay_cleans.iter().any(|(_, ov)| clean.starts_with(ov)) {
                bail!(
                    "entrada '{p}' em home_promote deve estar contida em um diretório listado em home_overlay"
                );
            }
            for (prev_raw, prev_clean) in &promote_cleans {
                if clean.starts_with(prev_clean) || prev_clean.starts_with(&clean) {
                    bail!("entradas '{prev_raw}' e '{p}' em home_promote se sobrepõem");
                }
            }
            promote_cleans.push((p.as_str(), clean));
        }
    }

    let sandbox = match parsed.sandbox.kind.as_str() {
        "inherited" => SandboxConfig::Inherited,
        "bwrap" => {
            let b = parsed.sandbox.bwrap.unwrap_or_default();
            SandboxConfig::Bwrap {
                home_ro: b.home_ro,
                home_overlay: b.home_overlay,
                home_promote: b.home_promote,
                command_network: b.command_network.unwrap_or(true),
            }
        }
        "none" => {
            if !parsed.allow_unsandboxed {
                bail!("{UNSANDBOXED_GATE_ERROR}");
            }
            SandboxConfig::Unsandboxed
        }
        "incus" => {
            let _ = parsed.sandbox.incus;
            bail!("sandbox 'incus' ainda não suportado nesta versão");
        }
        other => bail!("tipo de sandbox desconhecido em [sandbox]: '{other}'"),
    };

    let build_cache = if let Some(raw_bc) = parsed.sandbox.build_cache {
        let env = raw_bc.env.unwrap_or_else(default_build_cache_env);
        validate_build_cache_env(&env)?;
        let promote = match raw_bc.promote.as_deref() {
            None | Some("on_pass") => BuildCachePromote::OnPass,
            Some("manual") => BuildCachePromote::Manual,
            Some(other) => {
                bail!("valor desconhecido em [sandbox.build_cache].promote: '{other}' (use 'on_pass' ou 'manual')")
            }
        };
        let max_size_gb = raw_bc
            .max_size_gb
            .unwrap_or(DEFAULT_BUILD_CACHE_MAX_SIZE_GB);
        if !(1..=MAX_BUILD_CACHE_MAX_SIZE_GB).contains(&max_size_gb) {
            bail!(
                "'max_size_gb' em [sandbox.build_cache] deve ficar entre 1 e {MAX_BUILD_CACHE_MAX_SIZE_GB}"
            );
        }
        BuildCacheConfig {
            enabled: raw_bc.enabled,
            env,
            promote,
            max_size_gb,
        }
    } else {
        BuildCacheConfig::default()
    };

    let preflight_mode = match parsed.preflight.mode.as_deref() {
        None | Some("auto") => PreflightMode::Auto,
        Some("always") => PreflightMode::Always,
        Some("free") => PreflightMode::Free,
        Some(other) => {
            bail!("modo desconhecido em [preflight]: '{other}' (use auto, always ou free)")
        }
    };
    if !(1..=MAX_PREFLIGHT_VALID_HOURS).contains(&parsed.preflight.valid_hours) {
        bail!("'valid_hours' em [preflight] deve ficar entre 1 e {MAX_PREFLIGHT_VALID_HOURS}");
    }

    let retention = if let Some(raw_ret) = parsed.retention {
        let on_finish = match raw_ret.on_finish.as_deref() {
            None | Some("none") => RetentionOnFinish::None,
            Some("caches") => RetentionOnFinish::Caches,
            Some("all") => RetentionOnFinish::All,
            Some(other) => bail!(
                "valor desconhecido em [retention].on_finish: '{other}' (use 'none', 'caches' ou 'all')"
            ),
        };
        let keep_escalated_for_secs = match raw_ret.keep_escalated_for.as_deref() {
            None => DEFAULT_KEEP_ESCALATED_SECS,
            Some(s) => parse_duration_secs(s).with_context(|| {
                format!("valor inválido em [retention].keep_escalated_for: '{s}'")
            })?,
        };
        let keep_last = raw_ret.keep_last;
        let max_age_secs = match raw_ret.max_age.as_deref() {
            None => None,
            Some(s) => Some(
                parse_duration_secs(s)
                    .with_context(|| format!("valor inválido em [retention].max_age: '{s}'"))?,
            ),
        };
        let max_total_size_bytes =
            match raw_ret.max_total_size.as_deref() {
                None => None,
                Some(s) => Some(parse_size_bytes(s).with_context(|| {
                    format!("valor inválido em [retention].max_total_size: '{s}'")
                })?),
            };
        let max_project_size_bytes = match raw_ret.max_project_size.as_deref() {
            None => None,
            Some(s) => Some(parse_size_bytes(s).with_context(|| {
                format!("valor inválido em [retention].max_project_size: '{s}'")
            })?),
        };
        let warn_total_size_bytes = match raw_ret.warn_total_size.as_deref() {
            None => None,
            Some(s) => Some(parse_size_bytes(s).with_context(|| {
                format!("valor inválido em [retention].warn_total_size: '{s}'")
            })?),
        };
        let min_free_disk_bytes =
            match raw_ret.min_free_disk.as_deref() {
                None => None,
                Some(s) => Some(parse_size_bytes(s).with_context(|| {
                    format!("valor inválido em [retention].min_free_disk: '{s}'")
                })?),
            };
        RetentionConfig {
            on_finish,
            keep_escalated_for_secs,
            keep_last,
            max_age_secs,
            max_total_size_bytes,
            max_project_size_bytes,
            warn_total_size_bytes,
            min_free_disk_bytes,
            clean_on_merge: raw_ret.clean_on_merge,
        }
    } else {
        RetentionConfig::default()
    };

    let dirty_tree_ignore = parsed
        .dirty_tree_ignore
        .iter()
        .map(|path| validate_dirty_tree_ignore_path(path))
        .collect::<Result<Vec<_>>>()?;

    let scope_ignore = parsed
        .scope_ignore
        .iter()
        .map(|pat| validate_scope_ignore_pattern(pat))
        .collect::<Result<Vec<_>>>()?;

    let gate = GateConfig {
        smoke: smoke::parse_gate(parsed.gate.as_ref()).map_err(|errs| {
            anyhow::anyhow!("configuração loops.toml inválida ({})", errs.join("; "))
        })?,
    };

    Ok(LoopsConfig {
        max_concurrent: parsed.max_concurrent,
        max_heavy: parsed.max_heavy,
        auto_approve_in_sandbox: parsed.auto_approve_in_sandbox,
        allow_unsandboxed: parsed.allow_unsandboxed,
        env_pass: parsed.env_pass,
        sandbox,
        build_cache,
        retention,
        defaults: parsed.defaults,
        preflight: PreflightConfig {
            mode: preflight_mode,
            valid_hours: parsed.preflight.valid_hours,
        },
        agy_warning: parsed.agy_warning,
        warn_before_timeout_secs: parsed
            .warn_before_timeout
            .as_ref()
            .map(|d| d.to_secs_allow_zero("warn_before_timeout"))
            .transpose()?
            .unwrap_or(DEFAULT_WARN_BEFORE_TIMEOUT_SECS),
        warn_stall_secs: parsed
            .warn_stall_secs
            .as_ref()
            .map(|d| d.to_secs_allow_zero("warn_stall_secs"))
            .transpose()?
            .unwrap_or(DEFAULT_WARN_STALL_SECS),
        dirty_tree_policy: parsed.dirty_tree_policy,
        dirty_tree_ignore,
        scope_ignore,
        routing: {
            parsed.routing.validate()?;
            parsed.routing
        },
        gate,
    })
}

fn validate_home_promote_safety(raw: &str, clean: &Path) -> Result<()> {
    const FORBIDDEN_EXACT_OR_PREFIX: &[&str] = &[
        ".cargo/bin",
        ".cargo/config",
        ".cargo/config.toml",
        ".cargo/credentials",
        ".cargo/credentials.toml",
        ".cargo/registry/src",
        ".npmrc",
        ".pypirc",
        ".gitconfig",
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
    ];
    for forbidden in FORBIDDEN_EXACT_OR_PREFIX {
        let fpath = Path::new(forbidden);
        if clean.starts_with(fpath) || fpath.starts_with(clean) {
            bail!(
                "entrada '{raw}' em sandbox.bwrap.home_promote não é permitida (nunca promover config, credenciais, binários ou diretórios extraídos como '{forbidden}')"
            );
        }
    }
    // Reject bare top-level tool roots like ".cargo" or ".npm" — must point to a specific cache subdir.
    if clean.components().count() < 2 {
        bail!(
            "entrada '{raw}' em sandbox.bwrap.home_promote deve apontar para um subdiretório de cache específico (ex.: '.cargo/registry/cache', '.npm/_cacache')"
        );
    }
    Ok(())
}

pub fn validate_cache_rel_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        bail!("[caches].paths não aceita caminho vazio ou '.'");
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') || trimmed.starts_with(':') {
        bail!("[caches].paths deve usar caminho relativo à raiz do repo: '{raw}'");
    }
    if trimmed.contains('\0') {
        bail!("[caches].paths contém byte nulo: '{raw}'");
    }
    let mut normalized = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("[caches].paths deve usar caminho normalizado sem '..': '{raw}'");
            }
        }
    }
    let norm_str = normalized
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("[caches].paths inválido: '{raw}'"))?
        .to_string();
    if norm_str.is_empty() {
        bail!("[caches].paths não aceita caminho vazio ou '.'");
    }
    for reserved in [".git", ".loops", ".tchelvis-loop"] {
        let r = Path::new(reserved);
        if normalized.starts_with(r) || r.starts_with(&normalized) {
            bail!("[caches].paths não pode incluir diretório reservado '{reserved}': '{raw}'");
        }
    }
    Ok(norm_str)
}

fn validate_build_cache_env(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        bail!("'env' em [sandbox.build_cache] não pode ser vazio");
    };
    let valid_first = first.is_ascii_alphabetic() || first == b'_';
    let valid_rest = bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !valid_first || !valid_rest {
        bail!("nome de variável inválido em [sandbox.build_cache].env: '{name}'");
    }
    if matches!(name, "PATH" | "HOME" | "LANG" | "TERM") {
        bail!("variável '{name}' não pode ser usada em [sandbox.build_cache].env");
    }
    Ok(())
}

pub fn validate_dirty_tree_ignore_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        bail!("dirty_tree_ignore não aceita caminho vazio ou '.'");
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') || trimmed.starts_with(':') {
        bail!("dirty_tree_ignore deve usar caminho relativo à raiz do repo: '{raw}'");
    }
    if trimmed.contains('\0') {
        bail!("dirty_tree_ignore contém byte nulo: '{raw}'");
    }
    let path = Path::new(trimmed);
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                bail!("dirty_tree_ignore deve usar caminho normalizado sem '..': '{raw}'");
            }
        }
    }
    Ok(trimmed.to_string())
}

pub fn load_project_loops_config(repo_root: &Path) -> Result<Option<ProjectLoopsConfig>> {
    use crate::loops::layout::{open_dir_nofollow_from_root, read_regular_file_at, LoopsRoots};
    use std::os::fd::AsFd;

    const MAX_PROJECT_CONFIG_BYTES: usize = 256 * 1024;
    let roots = LoopsRoots::for_repo(repo_root);
    let mut found: Option<(PathBuf, String)> = None;
    for root in roots.lookup_roots() {
        let Some(dir) = open_dir_nofollow_from_root(root, &[".loops"])? else {
            continue;
        };
        if let Some(content) =
            read_regular_file_at(dir.as_fd(), "config.toml", MAX_PROJECT_CONFIG_BYTES)?
        {
            found = Some((root.join(".loops").join("config.toml"), content));
            break;
        }
    }
    let Some((cfg_path, raw)) = found else {
        return Ok(None);
    };
    let mut parsed = parse_project_loops_config(&raw)
        .with_context(|| format!("configuração inválida em {}", cfg_path.display()))?;
    if let Some(paths) = &parsed.dirty_tree_ignore {
        let normalized = paths
            .iter()
            .map(|p| validate_dirty_tree_ignore_path(p))
            .collect::<Result<Vec<_>>>()?;
        parsed.dirty_tree_ignore = Some(normalized);
    }
    if let Some(patterns) = &parsed.scope_ignore {
        let normalized = patterns
            .iter()
            .map(|p| validate_scope_ignore_pattern(p))
            .collect::<Result<Vec<_>>>()?;
        parsed.scope_ignore = Some(normalized);
    }
    if let Some(bc) = &mut parsed.build_cache {
        for cmd in &mut bc.warm_cmds {
            if cmd.contains('\0') || cmd.trim().is_empty() {
                bail!("comando inválido ou vazio em [build_cache].warm_cmds");
            }
            *cmd = cmd.trim().to_string();
        }
    }
    if let Some(caches) = &mut parsed.caches {
        let mut normalized_paths: Vec<String> = Vec::with_capacity(caches.paths.len());
        let mut clean_paths: Vec<PathBuf> = Vec::with_capacity(caches.paths.len());
        for p in &caches.paths {
            let norm = validate_cache_rel_path(p)?;
            let pb = PathBuf::from(&norm);
            for prev in &clean_paths {
                if pb.starts_with(prev) || prev.starts_with(&pb) {
                    bail!(
                        "caminhos '{}' e '{}' em [caches].paths se sobrepõem",
                        prev.display(),
                        pb.display()
                    );
                }
            }
            clean_paths.push(pb);
            normalized_paths.push(norm);
        }
        caches.paths = normalized_paths;
        for cmd in &mut caches.warm_cmds {
            if cmd.contains('\0') || cmd.trim().is_empty() {
                bail!("comando inválido ou vazio em [caches].warm_cmds");
            }
            *cmd = cmd.trim().to_string();
        }
        if let Some(ref mut key_cmd) = caches.cache_key_cmd {
            if key_cmd.contains('\0') || key_cmd.trim().is_empty() {
                bail!("comando inválido ou vazio em [caches].cache_key_cmd");
            }
            *key_cmd = key_cmd.trim().to_string();
        }
    }
    Ok(Some(parsed))
}

pub fn resolve_dirty_tree_check(
    global_cfg: &LoopsConfig,
    project_cfg: Option<&ProjectLoopsConfig>,
    cli_from_head: bool,
    cli_strict: bool,
) -> DirtyTreeCheck {
    if cli_from_head {
        return DirtyTreeCheck::FromHead;
    }
    if cli_strict {
        return DirtyTreeCheck::Strict;
    }
    let policy = project_cfg
        .and_then(|p| p.dirty_tree_policy)
        .unwrap_or(global_cfg.dirty_tree_policy);
    match policy {
        DirtyTreePolicy::Strict => DirtyTreeCheck::Strict,
        DirtyTreePolicy::FromHead => DirtyTreeCheck::FromHead,
        DirtyTreePolicy::IgnorePaths => {
            let paths = project_cfg
                .and_then(|p| p.dirty_tree_ignore.clone())
                .unwrap_or_else(|| global_cfg.dirty_tree_ignore.clone());
            DirtyTreeCheck::IgnorePaths(paths)
        }
    }
}

pub fn validate_scope_ignore_pattern(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        bail!("scope_ignore não aceita padrão vazio ou '.'");
    }
    if trimmed.contains('\0') {
        bail!("scope_ignore contém byte nulo: '{raw}'");
    }
    let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if normalized.starts_with('/') {
        bail!("scope_ignore deve usar caminho/glob relativo à raiz do repo: '{raw}'");
    }
    if normalized.split('/').any(|seg| seg == "..") {
        bail!("scope_ignore deve usar caminho/glob normalizado sem '..': '{raw}'");
    }
    Ok(normalized.to_string())
}

pub fn resolve_scope_ignore(
    global_cfg: &LoopsConfig,
    project_cfg: Option<&ProjectLoopsConfig>,
) -> Vec<String> {
    project_cfg
        .and_then(|p| p.scope_ignore.clone())
        .unwrap_or_else(|| global_cfg.scope_ignore.clone())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

pub fn check_home_ro_does_not_reach(
    home: &Path,
    home_ro: &[String],
    protected_paths: &[&Path],
) -> Result<()> {
    let home_norm = std::fs::canonicalize(home).unwrap_or_else(|_| normalize_lexical(home));
    for rel in home_ro {
        let candidate = home.join(rel);
        let cand_norm =
            std::fs::canonicalize(&candidate).unwrap_or_else(|_| normalize_lexical(&candidate));
        if cand_norm == home_norm || !cand_norm.starts_with(&home_norm) {
            bail!("entrada '{rel}' em home_ro/home_overlay não pode apontar para fora ou raiz do HOME");
        }
        for &prot in protected_paths {
            let prot_norm = std::fs::canonicalize(prot).unwrap_or_else(|_| normalize_lexical(prot));
            if prot_norm.starts_with(&cand_norm) || cand_norm.starts_with(&prot_norm) {
                bail!(
                    "entrada '{rel}' em home_ro/home_overlay alcançaria arquivo protegido do tchelvis ({})",
                    prot.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::workflow::Provider;

    #[test]
    fn config_rejects_incus_unknown_keys_and_escaping_home_paths() {
        let valid_inherited = r#"
auto_approve_in_sandbox = true
env_pass = ["ANTHROPIC_API_KEY"]

[sandbox]
kind = "inherited"

[defaults.worker]
provider = "opencode"
model = "zai/glm-5.3-flash"
"#;
        let cfg = parse_loops_config(valid_inherited).expect("valid inherited config");
        assert_eq!(cfg.max_concurrent, 2);
        assert!(cfg.auto_approve_in_sandbox);
        assert_eq!(cfg.env_pass, vec!["ANTHROPIC_API_KEY"]);
        assert_eq!(cfg.sandbox, SandboxConfig::Inherited);
        assert_eq!(cfg.defaults["worker"].provider, Provider::Opencode);

        let valid_bwrap = r#"
max_concurrent = 4
auto_approve_in_sandbox = false

[sandbox]
kind = "bwrap"

[sandbox.bwrap]
home_ro = [".cargo", ".rustup"]
"#;
        let cfg = parse_loops_config(valid_bwrap).expect("valid bwrap config");
        assert_eq!(cfg.max_concurrent, 4);
        assert!(!cfg.auto_approve_in_sandbox);
        assert_eq!(
            cfg.sandbox,
            SandboxConfig::Bwrap {
                home_ro: vec![".cargo".into(), ".rustup".into()],
                home_overlay: vec![],
                home_promote: vec![],
                command_network: true,
            }
        );

        let incus = r#"
[sandbox]
kind = "incus"

[sandbox.incus]
instance = "dev"
user = "ubuntu"
"#;
        let err = parse_loops_config(incus).unwrap_err();
        assert!(
            err.to_string().contains("ainda não suportado nesta versão"),
            "unexpected incus error: {err}"
        );

        let unknown_top = r#"
bogus_key = 1
[sandbox]
kind = "inherited"
"#;
        assert!(parse_loops_config(unknown_top).is_err());

        let unknown_sandbox = r#"
[sandbox]
kind = "inherited"
extra = true
"#;
        assert!(parse_loops_config(unknown_sandbox).is_err());

        let unknown_bwrap = r#"
[sandbox]
kind = "bwrap"
[sandbox.bwrap]
extra = []
"#;
        assert!(parse_loops_config(unknown_bwrap).is_err());
        for bad_path in ["/etc/passwd", "../secret", "a/../../b", "~/ssh", "", "."] {
            let cfg_rw = format!(
                r#"
[sandbox]
kind = "bwrap"
[sandbox.bwrap]
home_ro = ["{bad_path}"]
"#
            );
            assert!(
                parse_loops_config(&cfg_rw).is_err(),
                "expected home_ro='{bad_path}' to be rejected"
            );

            let cfg_ro = format!(
                r#"
[sandbox]
kind = "bwrap"
[sandbox.bwrap]
home_ro = ["{bad_path}"]
"#
            );
            assert!(
                parse_loops_config(&cfg_ro).is_err(),
                "expected home_ro='{bad_path}' to be rejected"
            );
        }
    }

    #[test]
    fn home_paths_never_expose_tchelvis_itself() {
        for bad in [
            ".config",
            ".config/tchelvis",
            ".config/tchelvis/loops.toml",
            "./.config/",
            ".local",
            ".local/state",
            ".local/share/tchelvis",
        ] {
            let raw =
                format!("[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_ro = [{bad:?}]\n");
            assert!(parse_loops_config(&raw).is_err(), "{bad}");
        }
        let ok = "[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_ro = [\".cargo\", \".rustup\", \".gitconfig\"]\n";
        assert!(parse_loops_config(ok).is_ok());
    }

    #[test]
    fn no_home_path_can_be_writable() {
        // Anything writable there (hooks, plugins, shell files) would later run outside.
        let raw = "[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_rw = [\".claude\"]\n";
        let err = format!("{:#}", parse_loops_config(raw).unwrap_err());
        assert!(err.contains("home_rw"), "{err}");
    }

    #[test]
    fn bwrap_is_the_default_sandbox() {
        for raw in [
            "",
            "max_concurrent = 1",
            "[sandbox]",
            "[sandbox]\nkind = \"bwrap\"",
        ] {
            let config = parse_loops_config(raw).unwrap();
            assert_eq!(
                config.sandbox,
                SandboxConfig::Bwrap {
                    home_ro: vec![],
                    home_overlay: vec![],
                    home_promote: vec![],
                    command_network: true,
                },
                "{raw:?}"
            );
            // The default never turns automatic approval on.
            assert!(!config.auto_approve_in_sandbox, "{raw:?}");
        }
        let config = parse_loops_config("[sandbox.bwrap]\nhome_ro = [\".cargo\"]").unwrap();
        assert_eq!(
            config.sandbox,
            SandboxConfig::Bwrap {
                home_ro: vec![".cargo".into()],
                home_overlay: vec![],
                home_promote: vec![],
                command_network: true,
            }
        );
        // A wrong value is an error, never the default.
        for raw in [
            "[sandbox]\nkind = \"\"",
            "[sandbox]\nkind = \"Bwrap\"",
            "[sandbox]\nknd = \"inherited\"",
        ] {
            assert!(parse_loops_config(raw).is_err(), "{raw:?}");
        }
        let inherited = parse_loops_config("[sandbox]\nkind = \"inherited\"").unwrap();
        assert_eq!(inherited.sandbox, SandboxConfig::Inherited);
    }

    #[test]
    fn defaults_model_without_provider_is_rejected() {
        let raw = r#"
[defaults.worker]
model = "claude-sonnet-4"
"#;
        let err = parse_loops_config(raw).unwrap_err();
        assert!(err.to_string().contains("provider"), "got: {err}");
    }

    #[test]
    fn preflight_config_parses_modes_and_valid_hours_bounds() {
        let def = parse_loops_config("").unwrap();
        assert_eq!(def.preflight.mode, PreflightMode::Auto);
        assert_eq!(def.preflight.valid_hours, 12);

        for (raw_mode, expected) in [
            ("auto", PreflightMode::Auto),
            ("always", PreflightMode::Always),
            ("free", PreflightMode::Free),
        ] {
            let cfg = parse_loops_config(&format!(
                "[preflight]\nmode = \"{raw_mode}\"\nvalid_hours = 24\n"
            ))
            .unwrap();
            assert_eq!(cfg.preflight.mode, expected);
            assert_eq!(cfg.preflight.valid_hours, 24);
        }

        assert_eq!(
            parse_loops_config("[preflight]\nvalid_hours = 1\n")
                .unwrap()
                .preflight
                .valid_hours,
            1
        );
        assert_eq!(
            parse_loops_config("[preflight]\nvalid_hours = 168\n")
                .unwrap()
                .preflight
                .valid_hours,
            168
        );

        assert!(parse_loops_config("[preflight]\nvalid_hours = 0\n").is_err());
        assert!(parse_loops_config("[preflight]\nvalid_hours = 169\n").is_err());
        assert!(parse_loops_config("[preflight]\nmode = \"bogus\"\n").is_err());
        assert!(parse_loops_config("[preflight]\nextra = true\n").is_err());
    }

    #[test]
    fn gate_smoke_is_parsed_and_validated_from_config() {
        let cfg = parse_loops_config(
            r#"
[[gate.smoke]]
name = "binary"
cmd = "./app --help"
timeout = "2m"
fail_on_stderr = ["panicked"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.gate.smoke.len(), 1);
        assert_eq!(cfg.gate.smoke[0].name, "binary");
        assert_eq!(cfg.gate.smoke[0].timeout_ms, 120_000);

        for invalid in [
            r#"
[[gate.smoke]]
name = "mixed"
cmd = "true"
start_cmd = "sleep 1"
health_cmd = "true"
"#,
            r#"
[[gate.smoke]]
name = "half"
start_cmd = "sleep 1"
"#,
        ] {
            assert!(
                parse_loops_config(invalid).is_err(),
                "expected config failure for: {invalid}"
            );
        }
    }

    #[test]
    fn sandbox_kind_none_requires_the_gate() {
        let err = format!(
            "{:#}",
            parse_loops_config("[sandbox]\nkind = \"none\"\n").unwrap_err()
        );
        assert!(err.contains(UNSANDBOXED_GATE_ERROR), "{err}");

        let cfg =
            parse_loops_config("allow_unsandboxed = true\n[sandbox]\nkind = \"none\"\n").unwrap();
        assert_eq!(cfg.sandbox, SandboxConfig::Unsandboxed);
        assert!(cfg.allow_unsandboxed);
    }

    #[test]
    fn allow_unsandboxed_must_be_a_bool() {
        for bad in ["\"yes\"", "1"] {
            let raw = format!("allow_unsandboxed = {bad}\n[sandbox]\nkind = \"none\"\n");
            assert!(parse_loops_config(&raw).is_err(), "{bad}");
        }
    }

    #[test]
    fn allow_unsandboxed_has_no_effect_elsewhere() {
        let cfg =
            parse_loops_config("allow_unsandboxed = true\n[sandbox]\nkind = \"bwrap\"\n").unwrap();
        assert!(cfg.allow_unsandboxed);
        assert_eq!(
            cfg.sandbox,
            SandboxConfig::Bwrap {
                home_ro: vec![],
                home_overlay: vec![],
                home_promote: vec![],
                command_network: true,
            }
        );
        assert_eq!(
            allow_unsandboxed_warning(&cfg).as_deref(),
            Some("aviso: allow_unsandboxed = true não tem efeito com sandbox 'bwrap'")
        );

        let none =
            parse_loops_config("allow_unsandboxed = true\n[sandbox]\nkind = \"none\"\n").unwrap();
        assert_eq!(allow_unsandboxed_warning(&none), None);

        let inherited = parse_loops_config("[sandbox]\nkind = \"inherited\"\n").unwrap();
        assert_eq!(allow_unsandboxed_warning(&inherited), None);
    }

    #[test]
    fn agy_warning_defaults_on_and_can_be_turned_off() {
        assert!(parse_loops_config("").unwrap().agy_warning);
        assert!(
            parse_loops_config("agy_warning = true\n")
                .unwrap()
                .agy_warning
        );
        assert!(
            !parse_loops_config("agy_warning = false\n")
                .unwrap()
                .agy_warning
        );
        assert!(parse_loops_config("agy_warning = \"no\"\n").is_err());
    }

    #[test]
    fn frozen_config_roundtrips_unsandboxed_and_old_variants() {
        // `FrozenRunConfig` stores `SandboxConfig` through serde; frozen runs from older
        // versions must keep loading after the new variant exists.
        assert_eq!(
            serde_json::to_string(&SandboxConfig::Unsandboxed).unwrap(),
            "\"Unsandboxed\""
        );
        assert_eq!(
            serde_json::from_str::<SandboxConfig>("\"Unsandboxed\"").unwrap(),
            SandboxConfig::Unsandboxed
        );
        assert_eq!(
            serde_json::from_str::<SandboxConfig>("\"Inherited\"").unwrap(),
            SandboxConfig::Inherited
        );
        assert_eq!(
            serde_json::from_str::<SandboxConfig>("{\"Bwrap\":{\"home_ro\":[\".cargo\"]}}")
                .unwrap(),
            SandboxConfig::Bwrap {
                home_ro: vec![".cargo".into()],
                home_overlay: vec![],
                home_promote: vec![],
                command_network: true,
            }
        );
    }

    #[test]
    fn defaults_fallback_and_escalate_valid_and_sorted() {
        let raw = r#"
[defaults.worker]
provider = "opencode"
model = "zai/glm-5.3-flash"
fallback = ["agy:gemini-4-hydrogen", "claude"]
escalate = [
  { from_cycle = 3, use = "claude:claude-sonnet-5-5" },
  { from_cycle = 2, use = "pi:opencode-go/glm-5.3:high" },
]
"#;
        let cfg = parse_loops_config(raw).expect("valid fallback and escalate");
        let w = &cfg.defaults["worker"];
        assert_eq!(w.fallback.len(), 2);
        assert_eq!(w.escalate.len(), 2);
        assert_eq!(w.escalate[0].from_cycle, 2);
        assert_eq!(w.escalate[1].from_cycle, 3);

        let json = serde_json::to_string(&cfg).unwrap();
        let back: LoopsConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn defaults_rejects_invalid_fallback_and_escalate() {
        let cases = [
            r#"
[defaults.worker]
provider = "claude"
fallback = ["claude", "agy", "opencode", "claude:a", "agy:b", "opencode:c"]
"#,
            r#"
[defaults.worker]
provider = "claude"
fallback = ["pi:bare-model"]
"#,
            r#"
[defaults.worker]
provider = "claude"
escalate = [{ from_cycle = 1, use = "claude" }]
"#,
            r#"
[defaults.worker]
provider = "claude"
escalate = [{ from_cycle = 21, use = "claude" }]
"#,
            r#"
[defaults.worker]
provider = "claude"
escalate = [
  { from_cycle = 2, use = "claude" },
  { from_cycle = 2, use = "agy" },
]
"#,
            r#"
[defaults.worker]
provider = "claude"
escalate = [{ from_cycle = 2, use = "pi:bare" }]
"#,
        ];
        for raw in cases {
            assert!(parse_loops_config(raw).is_err(), "expected err for:\n{raw}");
        }
    }

    #[test]
    fn scope_ignore_parses_and_validates_global_and_project_configs() {
        let global =
            parse_loops_config("scope_ignore = [\"**/*.gd.uid\", \"./**/*.tscn.uid\"]\n").unwrap();
        assert_eq!(global.scope_ignore, vec!["**/*.gd.uid", "**/*.tscn.uid"]);

        let proj = parse_project_loops_config("scope_ignore = [\"game/**/*.uid\"]\n").unwrap();
        assert_eq!(
            resolve_scope_ignore(&global, Some(&proj)),
            vec!["game/**/*.uid"]
        );
        assert_eq!(
            resolve_scope_ignore(&global, None),
            vec!["**/*.gd.uid", "**/*.tscn.uid"]
        );

        assert!(parse_loops_config("scope_ignore = [\"../escape\"]\n").is_err());
        assert!(parse_loops_config("scope_ignore = [\"/etc/passwd\"]\n").is_err());
        assert!(parse_loops_config("scope_ignore = [\"\"]\n").is_err());
    }

    #[test]
    fn dirty_tree_policy_defaults_and_project_override() {
        let cfg = parse_loops_config("").unwrap();
        assert_eq!(cfg.dirty_tree_policy, DirtyTreePolicy::IgnorePaths);
        assert_eq!(
            cfg.dirty_tree_ignore,
            vec![".loops", ".work", ".tickets", "AGENTS.md"]
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loops")).unwrap();
        std::fs::write(
            dir.path().join(".loops/config.toml"),
            "dirty_tree_policy = \"from_head\"\ndirty_tree_ignore = [\".loops\", \"docs/notes.md\"]\n",
        )
        .unwrap();

        let proj = load_project_loops_config(dir.path()).unwrap().unwrap();
        assert_eq!(proj.dirty_tree_policy, Some(DirtyTreePolicy::FromHead));
        assert_eq!(
            resolve_dirty_tree_check(&cfg, Some(&proj), false, false),
            DirtyTreeCheck::FromHead
        );
        assert_eq!(
            resolve_dirty_tree_check(&cfg, Some(&proj), false, true),
            DirtyTreeCheck::Strict
        );
        assert_eq!(
            resolve_dirty_tree_check(&cfg, Some(&proj), true, false),
            DirtyTreeCheck::FromHead
        );

        assert!(parse_loops_config("dirty_tree_ignore = [\"../escape\"]").is_err());
        assert!(parse_loops_config("dirty_tree_ignore = [\"/etc/passwd\"]").is_err());
    }

    #[test]
    fn bwrap_home_overlay_and_command_network_parse_and_validate() {
        let cfg = parse_loops_config(
            r#"
[sandbox]
kind = "bwrap"

[sandbox.bwrap]
home_ro = [".rustup"]
home_overlay = [".cargo"]
command_network = false
"#,
        )
        .expect("valid bwrap overlay config");
        assert_eq!(
            cfg.sandbox,
            SandboxConfig::Bwrap {
                home_ro: vec![".rustup".into()],
                home_overlay: vec![".cargo".into()],
                home_promote: vec![],
                command_network: false,
            }
        );

        let json = serde_json::to_string(&cfg.sandbox).unwrap();
        let back: SandboxConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg.sandbox);

        // Overlap between home_ro and home_overlay (exact and nested).
        for (ro, ov) in [
            (".cargo", ".cargo"),
            ("./.cargo/", ".cargo"),
            (".cargo", ".cargo/registry"),
            (".cargo/registry", ".cargo"),
        ] {
            let raw = format!(
                "[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_ro = [{ro:?}]\nhome_overlay = [{ov:?}]\n"
            );
            let err = parse_loops_config(&raw).unwrap_err().to_string();
            assert!(
                err.contains("home_ro") && err.contains("home_overlay"),
                "expected overlap error for ro={ro:?}, ov={ov:?}, got: {err}"
            );
        }

        // Overlap between two home_overlay entries.
        for (a, b) in [(".cargo", ".cargo"), (".cargo", ".cargo/registry")] {
            let raw = format!(
                "[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_overlay = [{a:?}, {b:?}]\n"
            );
            assert!(
                parse_loops_config(&raw).is_err(),
                "expected duplicate/nested overlay error for ({a:?}, {b:?})"
            );
        }

        // Reject tchelvis dirs, absolute paths, ~, and '..' in home_overlay.
        for bad in [
            ".local/state/tchelvis",
            ".config/tchelvis",
            "/etc/passwd",
            "../secret",
            "~/.cargo",
            "",
            ".",
        ] {
            let raw =
                format!("[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_overlay = [{bad:?}]\n");
            assert!(
                parse_loops_config(&raw).is_err(),
                "expected home_overlay={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn build_cache_config_parses_defaults_and_validates() {
        let def = parse_loops_config("").unwrap();
        assert_eq!(def.build_cache, BuildCacheConfig::default());
        assert!(!def.build_cache.enabled);
        assert_eq!(def.build_cache.env, "CARGO_TARGET_DIR");
        assert_eq!(def.build_cache.promote, BuildCachePromote::OnPass);
        assert_eq!(def.build_cache.max_size_gb, 30);
        assert_eq!(build_cache_warning(&def), None);

        let raw = r#"
[sandbox]
kind = "bwrap"

[sandbox.bwrap]
home_ro = [".rustup"]
home_overlay = [".cargo"]
command_network = false

[sandbox.build_cache]
enabled = true
env = "CARGO_TARGET_DIR"
promote = "manual"
max_size_gb = 15
"#;
        let cfg = parse_loops_config(raw).unwrap();
        assert!(cfg.build_cache.enabled);
        assert_eq!(cfg.build_cache.env, "CARGO_TARGET_DIR");
        assert_eq!(cfg.build_cache.promote, BuildCachePromote::Manual);
        assert_eq!(cfg.build_cache.max_size_gb, 15);
        assert_eq!(cfg.build_cache.max_size_bytes(), 15 * 1024 * 1024 * 1024);
        assert_eq!(build_cache_warning(&cfg), None);

        let inherited_warn = parse_loops_config(
            "[sandbox]\nkind = \"inherited\"\n[sandbox.build_cache]\nenabled = true\n",
        )
        .unwrap();
        assert!(build_cache_warning(&inherited_warn)
            .unwrap()
            .contains("inherited"));

        for bad in [
            "[sandbox.build_cache]\npromote = \"always\"\n",
            "[sandbox.build_cache]\nmax_size_gb = 0\n",
            "[sandbox.build_cache]\nenv = \"\"\n",
            "[sandbox.build_cache]\nenv = \"1BAD\"\n",
            "[sandbox.build_cache]\nenv = \"FOO=BAR\"\n",
            "[sandbox.build_cache]\nenv = \"PATH\"\n",
            "[sandbox.build_cache]\nenv = \"HOME\"\n",
            "[sandbox.build_cache]\nunknown = true\n",
        ] {
            assert!(
                parse_loops_config(bad).is_err(),
                "expected error for:\n{bad}"
            );
        }

        // Project .loops/config.toml [build_cache].warm_cmds
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".loops")).unwrap();
        std::fs::write(
            dir.path().join(".loops/config.toml"),
            r#"
[build_cache]
warm_cmds = [
  "cargo build --workspace --all-targets",
  "cargo check --workspace --target wasm32-unknown-unknown",
]
"#,
        )
        .unwrap();
        let proj = load_project_loops_config(dir.path()).unwrap().unwrap();
        assert_eq!(
            proj.build_cache.unwrap().warm_cmds,
            vec![
                "cargo build --workspace --all-targets",
                "cargo check --workspace --target wasm32-unknown-unknown",
            ]
        );

        std::fs::write(
            dir.path().join(".loops/config.toml"),
            "[build_cache]\nwarm_cmds = [\"   \"]\n",
        )
        .unwrap();
        assert!(load_project_loops_config(dir.path()).is_err());
    }

    #[test]
    fn parses_campaign_auto_merge_defaults_and_accepts_integration_branch() {
        let raw = r#"
[campaign]
max_parallel = 3
auto_resume_tool_timeouts = 2

[campaign.auto_merge]
enabled = true
into = "integration/camp-1"
post_merge_gate = ["cargo test --lib"]
"#;
        let proj = parse_project_loops_config(raw).unwrap();
        let campaign = proj.campaign.expect("campaign block");
        assert_eq!(campaign.max_parallel, Some(3));
        assert_eq!(campaign.auto_resume_tool_timeouts, Some(2));
        let policy = campaign.auto_merge.unwrap();
        assert!(policy.enabled);
        assert_eq!(
            policy.effective_into("camp-1", "integration/").unwrap(),
            "integration/camp-1"
        );
        assert!(policy.requires(AUTO_MERGE_GATE_GREEN));
        assert!(policy.requires(AUTO_MERGE_REVIEW_APPROVED));
        assert!(policy.requires(AUTO_MERGE_SCOPE_OK));
        assert!(policy.requires(AUTO_MERGE_NO_CONFLICTS));
        assert_eq!(policy.mark_ticket, TicketStatus::Merged);
        assert!(policy.clean_workspace_on_merge);
        assert!(!policy.allow_unsandboxed_auto_merge);
    }

    #[test]
    fn campaign_auto_merge_refuses_main_master_and_branches_outside_the_prefix() {
        for into in [
            "main",
            "master",
            "refs/heads/main",
            "release/1.0",
            "integration",
        ] {
            let raw = format!("[campaign.auto_merge]\nenabled = true\ninto = \"{into}\"\n");
            assert!(
                parse_project_loops_config(&raw).is_err(),
                "into={into:?} must be refused"
            );
        }
        let ok = parse_project_loops_config(
            "[campaign]\nintegration_prefix = \"integration\"\n\n[campaign.auto_merge]\nenabled = true\ninto = \"integration/camp\"\n",
        )
        .unwrap();
        assert_eq!(
            ok.campaign.unwrap().auto_merge.unwrap().into.as_deref(),
            Some("integration/camp")
        );

        for bad in [
            "[campaign]\nmax_parallel = 0\n",
            "[campaign.auto_merge]\nrequire = [\"unknown\"]\n",
            "[campaign.auto_merge]\nmark_ticket = \"cancelled\"\n",
            "[campaign.auto_merge]\npost_merge_gate = [\"  \"]\n",
        ] {
            assert!(parse_project_loops_config(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_project_timeouts_with_stage_precedence() {
        let raw = r#"
model_timeout = "30m"
tool_timeout_cap = "60m"
tool_extension_slice = "5m"

[stages]
model_timeout = "20m"
tool_timeout_cap = "40m"
tool_extension_slice = "4m"

[stages.implement]
model_timeout = "10m"
tool_timeout_cap = "25m"
tool_extension_slice = "1m"
"#;
        let proj = parse_project_loops_config(raw).unwrap();
        assert_eq!(proj.timeouts.defaults.model_timeout_secs, Some(1200));
        assert_eq!(proj.timeouts.defaults.tool_timeout_cap_secs, Some(2400));
        assert_eq!(proj.timeouts.defaults.tool_extension_slice_secs, Some(240));
        let implement = &proj.timeouts.stages["implement"];
        assert_eq!(implement.model_timeout_secs, Some(600));
        assert_eq!(implement.tool_timeout_cap_secs, Some(1500));
        assert_eq!(implement.tool_extension_slice_secs, Some(60));

        let mut wf = crate::loops::workflow::parse_workflow(
            r#"
name = "w"
stage_timeout_secs = 1800
max_duration_secs = 7200

[[stages]]
id = "implement"
command = "true"
on_pass = "done"
on_fail = "implement"
"#,
            &crate::loops::workflow::RoleDefaults::new(),
        )
        .unwrap();
        apply_project_timeouts(&mut wf, &proj).unwrap();
        assert_eq!(wf.stage_timeout_secs, 1200);
        assert_eq!(wf.tool_timeout_cap_secs, Some(2400));
        assert_eq!(wf.tool_extension_slice_secs, Some(240));
        assert_eq!(wf.stage_timeouts["implement"].model_timeout_secs, Some(600));
        assert_eq!(
            wf.stage_timeouts["implement"].tool_timeout_cap_secs,
            Some(1500)
        );
    }

    #[test]
    fn rejects_invalid_project_timeouts() {
        for raw in [
            "model_timeout = \"0s\"\n",
            "model_timeout = \"30m\"\nstage_timeout_secs = 60\n",
            "tool_timeout_cap = \"30m\"\nmodel_timeout = \"60m\"\n",
            "[stages]\nbogus = 1\n",
        ] {
            assert!(parse_project_loops_config(raw).is_err(), "{raw:?}");
        }

        let mut wf = crate::loops::workflow::parse_workflow(
            r#"
name = "w"
stage_timeout_secs = 60
max_duration_secs = 300

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#,
            &crate::loops::workflow::RoleDefaults::new(),
        )
        .unwrap();
        let raw = "tool_timeout_cap = \"30s\"\n";
        let proj = parse_project_loops_config(raw).unwrap();
        assert!(apply_project_timeouts(&mut wf, &proj).is_err());
    }
    #[test]
    fn routing_defaults_are_opt_in_and_validated() {
        let default: RoutingConfig = toml::from_str("").unwrap();
        assert!(!default.auto_demote);
        assert_eq!(default.consecutive_failures, 3);
        assert_eq!(default.window_hours, 24);
        assert!(default.validate().is_ok());

        let project = parse_project_loops_config(
            r#"
[routing]
auto_demote = true
consecutive_failures = 4
window_hours = 12
"#,
        )
        .unwrap();
        let routing = project.routing.unwrap();
        assert!(routing.auto_demote);
        assert_eq!(routing.consecutive_failures, 4);
        assert_eq!(routing.window_hours, 12);

        for raw in [
            "[routing]\nconsecutive_failures = 0\n",
            "[routing]\nwindow_hours = 0\n",
            "[routing]\nwindow_hours = 8761\n",
        ] {
            assert!(parse_project_loops_config(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn retention_parses_project_quota_and_clean_on_merge_with_project_override() {
        let global = parse_loops_config(
            r#"
[retention]
max_project_size = "5G"
clean_on_merge = true
"#,
        )
        .unwrap();
        assert_eq!(
            global.retention.max_project_size_bytes,
            Some(5 * 1024 * 1024 * 1024)
        );
        assert!(global.retention.clean_on_merge);
        assert!(!RetentionConfig::default().clean_on_merge);

        let aliased = parse_loops_config(
            r#"
[retention]
max_project_size_bytes = "2G"
"#,
        )
        .unwrap();
        assert_eq!(
            aliased.retention.max_project_size_bytes,
            Some(2 * 1024 * 1024 * 1024)
        );

        let project = parse_project_loops_config(
            r#"
[retention]
max_project_size = "1G"
clean_on_merge = false
"#,
        )
        .unwrap();
        let project_ret = project.retention.as_ref().unwrap();
        assert_eq!(project_ret.max_project_size_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(project_ret.clean_on_merge, Some(false));

        assert_eq!(
            effective_max_project_size_bytes(&global.retention, Some(&project)),
            Some(1024 * 1024 * 1024)
        );
        assert!(!effective_clean_on_merge(&global.retention, Some(&project)));
        assert!(effective_clean_on_merge(&global.retention, None));
        assert_eq!(
            effective_max_project_size_bytes(&global.retention, None),
            Some(5 * 1024 * 1024 * 1024)
        );

        assert!(parse_loops_config("[retention]\nmax_project_size = \"0\"\n").is_err());
        assert!(parse_project_loops_config("[retention]\nmax_project_size = \"bad\"\n").is_err());
    }

    #[test]
    fn project_loops_config_parses_critic_sensitive_paths() {
        let cfg = parse_project_loops_config(
            "[critic]\nsensitive_paths = [\"**/auth/**\", \"Cargo.toml\"]\n",
        )
        .expect("critic config parses");
        let critic = cfg.critic.expect("critic section");
        assert_eq!(
            critic.sensitive_paths,
            vec!["**/auth/**".to_string(), "Cargo.toml".to_string()]
        );
        assert!(parse_project_loops_config("[critic]\nunknown_key = true\n").is_err());
    }
    #[test]
    fn warn_stall_secs_defaults_to_300_and_accepts_zero_and_durations() {
        assert_eq!(parse_loops_config("").unwrap().warn_stall_secs, 300);
        assert_eq!(
            parse_loops_config("warn_stall_secs = 0\n")
                .unwrap()
                .warn_stall_secs,
            0
        );
        assert_eq!(
            parse_loops_config("warn_stall_secs = \"2m\"\n")
                .unwrap()
                .warn_stall_secs,
            120
        );
        assert!(parse_loops_config("warn_stall_secs = -1\n").is_err());
    }

    #[test]
    fn retention_parses_keep_last_max_age_and_warn_total_size() {
        let cfg = parse_loops_config(
            r#"
[retention]
keep_last = 5
max_age = "7d"
warn_total_size = "30G"
"#,
        )
        .expect("retention config parses");
        assert_eq!(cfg.retention.keep_last, Some(5));
        assert_eq!(cfg.retention.max_age_secs, Some(7 * 86_400));
        assert_eq!(
            cfg.retention.warn_total_size_bytes,
            Some(30 * 1024 * 1024 * 1024)
        );
        assert!(parse_loops_config("[retention]\nmax_age = \"invalid\"\n").is_err());
        assert!(parse_loops_config("[retention]\nwarn_total_size = \"nope\"\n").is_err());
    }
}
