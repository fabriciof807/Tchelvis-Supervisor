use crate::loops::smoke::{self, SmokeGate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::str::FromStr;

pub const DEFAULT_MAX_CYCLES: u32 = 3;
pub const DEFAULT_STAGE_TIMEOUT_SECS: u64 = 1800;
pub const DEFAULT_STALL_SECS: u64 = 600;
pub const DEFAULT_TOOL_STALL_SECS: u64 = 1200;
pub const DEFAULT_MAX_DURATION_SECS: u64 = 7200;
pub const DEFAULT_TOOL_EXTENSION_SLICE_SECS: u64 = 300;
pub const MAX_FALLBACKS: usize = 5;
pub const MAX_COMMAND_BYTES: usize = 4096;
pub const DEFAULT_COMMAND_ARTIFACT_BYTES: usize = 16 * 1024;
pub const MIN_COMMAND_OUTPUT_BYTES: usize = 1024;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_GATE_RETRIES: u32 = 10;
const LIMIT_MAX_CYCLES: u64 = 20;
const LIMIT_SECS: u64 = 7 * 24 * 3600;
pub const MAX_TIMEOUT_SECS: u64 = LIMIT_SECS;

pub const PRESET_WORKFLOWS: &[(&str, &str)] = &[
    (
        "planner-worker-reviewer",
        include_str!("../../assets/loops/workflows/planner-worker-reviewer.toml"),
    ),
    (
        "worker-reviewer",
        include_str!("../../assets/loops/workflows/worker-reviewer.toml"),
    ),
    (
        "worker-reviewer-critic",
        include_str!("../../assets/loops/workflows/worker-reviewer-critic.toml"),
    ),
    (
        "worker",
        include_str!("../../assets/loops/workflows/worker.toml"),
    ),
];

pub const DEFAULT_ROLES: &[(&str, &str)] = &[
    (
        "planner",
        include_str!("../../assets/loops/roles/planner.md"),
    ),
    ("worker", include_str!("../../assets/loops/roles/worker.md")),
    (
        "reviewer",
        include_str!("../../assets/loops/roles/reviewer.md"),
    ),
    ("critic", include_str!("../../assets/loops/roles/critic.md")),
];

const WORKFLOW_KEYS: &[&str] = &[
    "name",
    "description",
    "max_cycles",
    "max_turns",
    "max_tokens",
    "max_cost_usd",
    "model_timeout",
    "stage_timeout_secs",
    "tool_timeout_cap",
    "tool_extension_slice",
    "stall_secs",
    "tool_stall_secs",
    "warn_stall_secs",
    "max_duration_secs",
    "commit_on_pass",
    "gate",
    "stages",
];

const STAGE_KEYS: &[&str] = &[
    "id",
    "role",
    "provider",
    "model",
    "ladder",
    "command",
    "checks",
    "gate_mode",
    "expect_fail",
    "model_timeout",
    "timeout_secs",
    "tool_timeout_cap",
    "tool_extension_slice",
    "max_output_bytes",
    "max_turns",
    "max_tokens",
    "max_cost_usd",
    "gate_retries",
    "reads",
    "writes",
    "edits",
    "next",
    "verdict_gate",
    "on_pass",
    "on_retry",
    "on_escalate",
    "on_fail",
    "when",
    "fallback",
    "escalate",
    "heavy",
    "diff_only",
    "autofix",
];

const RESERVED_READ_AND_WRITE: &[&str] = &["state.json", "report.md", "report.html", "logs"];
const BUILTIN_READS: &[&str] = &["input.md", "current.diff", "cycle.diff"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Agy,
    Opencode,
    Pi,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude" => Ok(Self::Claude),
            "agy" => Ok(Self::Agy),
            "opencode" => Ok(Self::Opencode),
            "pi" => Ok(Self::Pi),
            other => Err(format!("provider desconhecido '{other}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChoice {
    pub provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl ModelChoice {
    pub fn display(&self) -> String {
        match &self.model {
            Some(m) => format!("{}:{m}", self.provider),
            None => self.provider.to_string(),
        }
    }
}

pub fn parse_model_choice(raw: &str) -> Result<ModelChoice, String> {
    let (provider_str, model) = match raw.split_once(':') {
        Some((p, m)) => {
            validate_model_name(m)?;
            (p, Some(m.to_string()))
        }
        None => (raw, None),
    };
    if provider_str.is_empty() {
        return Err("provider ausente".to_string());
    }
    let provider = Provider::from_str(provider_str)?;
    if provider == Provider::Pi {
        validate_pi_model(model.as_deref())?;
    }
    Ok(ModelChoice { provider, model })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleEscalation {
    pub from_cycle: u32,
    pub choice: ModelChoice,
}

/// Longest accepted `ladder`: one primary model plus one escalation per later cycle.
pub const MAX_LADDER: usize = LIMIT_MAX_CYCLES as usize;

/// Compiles a ladder into automatic cycle escalations. `ladder[0]` is the primary model and
/// every following entry becomes an escalation starting at cycle 2, 3, and so on.
pub fn ladder_escalations(ladder: &[ModelChoice]) -> Vec<CycleEscalation> {
    ladder
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(idx, choice)| {
            u32::try_from(idx + 1)
                .ok()
                .map(|from_cycle| CycleEscalation {
                    from_cycle,
                    choice: choice.clone(),
                })
        })
        .collect()
}

/// The primary model of a ladder, or `None` for an empty ladder.
pub fn ladder_primary(ladder: &[ModelChoice]) -> Option<ModelChoice> {
    ladder.first().cloned()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCycleEscalation {
    from_cycle: u32,
    #[serde(rename = "use")]
    use_choice: String,
}

impl Serialize for CycleEscalation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawCycleEscalation {
            from_cycle: self.from_cycle,
            use_choice: self.choice.display(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CycleEscalation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawCycleEscalation::deserialize(deserializer)?;
        let choice = parse_model_choice(&raw.use_choice).map_err(serde::de::Error::custom)?;
        Ok(CycleEscalation {
            from_cycle: raw.from_cycle,
            choice,
        })
    }
}

pub(crate) mod serde_model_choice_vec {
    use super::{parse_model_choice, ModelChoice};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        choices: &[ModelChoice],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let strings: Vec<String> = choices.iter().map(ModelChoice::display).collect();
        strings.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ModelChoice>, D::Error> {
        let strings = Vec::<String>::deserialize(deserializer)?;
        strings
            .into_iter()
            .map(|s| parse_model_choice(&s).map_err(serde::de::Error::custom))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoleDefault {
    pub provider: Provider,
    #[serde(default)]
    pub model: Option<String>,
    /// Ordered model ladder; the first entry is the primary model and the rest compile to
    /// cycle escalations (`from_cycle = 2`, `3`, ...). Mutually exclusive with `escalate`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "serde_model_choice_vec"
    )]
    pub ladder: Vec<ModelChoice>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "serde_model_choice_vec"
    )]
    pub fallback: Vec<ModelChoice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub escalate: Vec<CycleEscalation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoleDefault {
    #[serde(default)]
    provider: Option<Provider>,
    #[serde(default)]
    model: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "serde_model_choice_vec"
    )]
    ladder: Vec<ModelChoice>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        with = "serde_model_choice_vec"
    )]
    fallback: Vec<ModelChoice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    escalate: Vec<CycleEscalation>,
}

impl<'de> Deserialize<'de> for RoleDefault {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawRoleDefault::deserialize(deserializer)?;
        let provider = raw
            .provider
            .or_else(|| raw.ladder.first().map(|choice| choice.provider))
            .ok_or_else(|| {
                serde::de::Error::custom(
                    "provider ausente em [defaults] (informe 'provider' ou um 'ladder' não vazio)",
                )
            })?;
        Ok(RoleDefault {
            provider,
            model: raw.model,
            ladder: raw.ladder,
            fallback: raw.fallback,
            escalate: raw.escalate,
        })
    }
}

pub type RoleDefaults = BTreeMap<String, RoleDefault>;

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateMode {
    #[default]
    FailFast,
    CollectAll,
}

impl GateMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FailFast => "fail_fast",
            Self::CollectAll => "collect_all",
        }
    }
}

impl fmt::Display for GateMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GateMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fail_fast" => Ok(Self::FailFast),
            "collect_all" => Ok(Self::CollectAll),
            other => Err(format!(
                "gate_mode inválido '{other}' (esperado 'fail_fast' ou 'collect_all')"
            )),
        }
    }
}

fn is_default_gate_mode(m: &GateMode) -> bool {
    *m == GateMode::FailFast
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AutofixMode {
    #[default]
    Off,
    Auto,
    Command(String),
}

impl Serialize for AutofixMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Off => serializer.serialize_bool(false),
            Self::Auto => serializer.serialize_bool(true),
            Self::Command(cmd) => serializer.serialize_str(cmd),
        }
    }
}

impl<'de> Deserialize<'de> for AutofixMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AutofixVisitor;

        impl serde::de::Visitor<'_> for AutofixVisitor {
            type Value = AutofixMode;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("booleano ou string de comando para 'autofix'")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    AutofixMode::Auto
                } else {
                    AutofixMode::Off
                })
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value.trim().is_empty() {
                    return Err(E::custom("'autofix' não pode ser vazio"));
                }
                if value.contains('\0') {
                    return Err(E::custom("'autofix' não pode conter byte nulo"));
                }
                if value.len() > MAX_COMMAND_BYTES {
                    return Err(E::custom(format!(
                        "'autofix' excede {MAX_COMMAND_BYTES} bytes"
                    )));
                }
                Ok(AutofixMode::Command(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_any(AutofixVisitor)
    }
}

fn is_default_autofix(m: &AutofixMode) -> bool {
    *m == AutofixMode::Off
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StageCondition {
    pub on_low_confidence: bool,
    pub on_truncated_diff: bool,
    pub paths: Vec<String>,
    pub min_diff_lines: Option<usize>,
    pub min_diff_files: Option<usize>,
}

impl StageCondition {
    pub fn has_trigger(&self) -> bool {
        self.on_low_confidence
            || self.on_truncated_diff
            || !self.paths.is_empty()
            || self.min_diff_lines.is_some()
            || self.min_diff_files.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage {
    pub id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    #[serde(default, skip_serializing_if = "is_default_gate_mode")]
    pub gate_mode: GateMode,
    #[serde(default, skip_serializing_if = "is_false")]
    pub expect_fail: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub gate_retries: u32,
    pub reads: Vec<String>,
    pub writes: Option<String>,
    pub edits: bool,
    pub next: Option<String>,
    pub verdict_gate: bool,
    pub on_pass: Option<String>,
    pub on_retry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_escalate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<StageCondition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<ModelChoice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub escalate: Vec<CycleEscalation>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub heavy: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub diff_only: bool,
    #[serde(default, skip_serializing_if = "is_default_autofix")]
    pub autofix: AutofixMode,
}

impl Stage {
    pub fn is_command(&self) -> bool {
        self.command.is_some() || !self.checks.is_empty()
    }

    pub fn effective_checks(&self) -> Vec<&str> {
        if let Some(cmd) = self.command.as_deref() {
            vec![cmd]
        } else {
            self.checks.iter().map(String::as_str).collect()
        }
    }

    pub fn primary_and_escalate_choices(&self) -> Vec<ModelChoice> {
        if self.is_command() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(provider) = self.provider {
            out.push(ModelChoice {
                provider,
                model: self.model.clone(),
            });
        }
        for esc in &self.escalate {
            out.push(esc.choice.clone());
        }
        out
    }

    pub fn fallback_choices(&self) -> &[ModelChoice] {
        if self.is_command() {
            &[]
        } else {
            &self.fallback
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StageTimeoutOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_cap_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_extension_slice_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveStageTimeouts {
    pub model_timeout_secs: u64,
    pub tool_timeout_cap_secs: u64,
    pub tool_extension_slice_secs: u64,
    pub max_duration_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    pub name: String,
    pub description: String,
    pub max_cycles: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    pub stage_timeout_secs: u64,
    pub stall_secs: u64,
    pub tool_stall_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_stall_secs: Option<u64>,
    pub max_duration_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_cap_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_extension_slice_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stage_timeouts: BTreeMap<String, StageTimeoutOverride>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub commit_on_pass: bool,
    /// `[[gate.smoke]]` entries: real execution of the built artifact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub smoke_gates: Vec<SmokeGate>,
    /// Set by `tchelvis loop run --smoke` (and for integration tickets); runs
    /// `scope = "integration_only"` gates in this execution.
    #[serde(default, skip_serializing_if = "is_false")]
    pub run_smoke: bool,
    pub stages: Vec<Stage>,
}

/// Formats a duration in seconds using the shortest human-readable unit.
pub fn format_duration_secs(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs > 0 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

impl Workflow {
    /// Resolves the effective time budget for one stage, optionally widened by the ticket's
    /// `expected_build`. `max_duration_secs` grows proportionally so the wider tool ceiling is
    /// reachable, capped at [`MAX_TIMEOUT_SECS`].
    pub fn effective_stage_timeouts(
        &self,
        stage_id: &str,
        expected_build_secs: Option<u64>,
    ) -> EffectiveStageTimeouts {
        let stage = self.stages.iter().find(|s| s.id == stage_id);
        let stage_override = self.stage_timeouts.get(stage_id);
        let model_timeout_secs = stage_override
            .and_then(|o| o.model_timeout_secs)
            .or_else(|| stage.and_then(|s| s.timeout_secs))
            .unwrap_or(self.stage_timeout_secs);
        let base_cap_secs = stage_override
            .and_then(|o| o.tool_timeout_cap_secs)
            .or(self.tool_timeout_cap_secs)
            .unwrap_or(model_timeout_secs)
            .max(model_timeout_secs);
        let tool_extension_slice_secs = stage_override
            .and_then(|o| o.tool_extension_slice_secs)
            .or(self.tool_extension_slice_secs)
            .unwrap_or(DEFAULT_TOOL_EXTENSION_SLICE_SECS);

        if let Some(expected) = expected_build_secs.filter(|&v| v > base_cap_secs) {
            let effective_cap_secs = expected.min(MAX_TIMEOUT_SECS);
            let scaled = (u128::from(self.max_duration_secs) * u128::from(effective_cap_secs))
                / u128::from(base_cap_secs.max(1));
            let max_duration_secs = u64::try_from(scaled)
                .unwrap_or(MAX_TIMEOUT_SECS)
                .max(self.max_duration_secs)
                .max(effective_cap_secs)
                .min(MAX_TIMEOUT_SECS);
            EffectiveStageTimeouts {
                model_timeout_secs,
                tool_timeout_cap_secs: effective_cap_secs,
                tool_extension_slice_secs,
                max_duration_secs,
            }
        } else {
            EffectiveStageTimeouts {
                model_timeout_secs,
                tool_timeout_cap_secs: base_cap_secs,
                tool_extension_slice_secs,
                max_duration_secs: self.max_duration_secs,
            }
        }
    }

    /// Injects extra gate commands into the first command-gate stage in this workflow.
    /// Returns `true` if a command-gate stage was found and updated (or commands were empty),
    /// or `false` if non-empty commands were provided but the workflow has no command-gate stage.
    pub fn inject_gate_cmds(&mut self, extra_cmds: &[String]) -> bool {
        let filtered: Vec<String> = extra_cmds
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(ToString::to_string)
            .collect();
        if filtered.is_empty() {
            return false;
        }
        let Some(gate_stage) = self.stages.iter_mut().find(|s| s.is_command()) else {
            return false;
        };
        if let Some(cmd) = gate_stage.command.take() {
            if !gate_stage.checks.contains(&cmd) {
                gate_stage.checks.insert(0, cmd);
            }
        }
        for cmd in filtered {
            if !gate_stage.checks.contains(&cmd) {
                gate_stage.checks.push(cmd);
            }
        }
        true
    }
}

/// Resolves the effective silence-warning threshold for a workflow. An inherited default is
/// silently disabled when it is not smaller than the workflow's own `stall_secs`, so legacy
/// workflows with short stall limits never warn immediately.
pub fn effective_warn_stall_secs(wf: &Workflow, config_default: u64) -> u64 {
    match wf.warn_stall_secs {
        Some(explicit) => explicit,
        None if config_default >= wf.stall_secs => 0,
        None => config_default,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnresolvedStage {
    pub id: String,
    pub role: String,
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub command: Option<String>,
    pub checks: Vec<String>,
    pub gate_mode: GateMode,
    pub expect_fail: bool,
    pub timeout_secs: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub max_turns: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
    pub gate_retries: u32,
    pub reads: Vec<String>,
    pub writes: Option<String>,
    pub edits: bool,
    pub next: Option<String>,
    pub verdict_gate: bool,
    pub on_pass: Option<String>,
    pub on_retry: Option<String>,
    pub on_escalate: Option<String>,
    pub on_fail: Option<String>,
    pub when: Option<StageCondition>,
    pub fallback: Vec<ModelChoice>,
    pub escalate: Vec<CycleEscalation>,
    pub heavy: bool,
    pub diff_only: bool,
    pub autofix: AutofixMode,
}

impl UnresolvedStage {
    pub fn is_command(&self) -> bool {
        self.command.is_some() || !self.checks.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnresolvedWorkflow {
    pub name: String,
    pub description: String,
    pub max_cycles: u32,
    pub max_turns: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
    pub stage_timeout_secs: u64,
    pub stall_secs: u64,
    pub tool_stall_secs: u64,
    pub warn_stall_secs: Option<u64>,
    pub max_duration_secs: u64,
    pub tool_timeout_cap_secs: Option<u64>,
    pub tool_extension_slice_secs: Option<u64>,
    pub stage_timeouts: BTreeMap<String, StageTimeoutOverride>,
    pub commit_on_pass: bool,
    pub smoke_gates: Vec<SmokeGate>,
    pub run_smoke: bool,
    pub stages: Vec<UnresolvedStage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateTemplate {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "is_default_gate_mode")]
    pub gate_mode: GateMode,
    #[serde(default, skip_serializing_if = "is_false")]
    pub expect_fail: bool,
    pub checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub code: String,
    pub stage_id: Option<String>,
    pub field: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopValidationReport {
    pub errors: Vec<ValidationIssue>,
    pub warnings: Vec<ValidationIssue>,
}

impl LoopValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

pub(crate) fn line_at(raw: &str, offset: usize) -> usize {
    let end = offset.min(raw.len());
    raw.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Formats a TOML parse error using only line number and reason, never raw source text.
pub(crate) fn toml_error_reason(raw: &str, err: &toml::de::Error) -> String {
    let line = err
        .span()
        .map(|span| format!("linha {}: ", line_at(raw, span.start)))
        .unwrap_or_default();
    format!("{line}{}", err.message())
}

/// A model name is an argument of a CLI: it must not look like an option nor hide characters.
/// Inner spaces are valid (`GPT-OSS 120B (Medium)`).
pub(crate) fn validate_model_name(model: &str) -> Result<(), String> {
    if model.trim().is_empty() {
        return Err("'model' não pode ser vazio".to_string());
    }
    if model.len() > 200
        || model.starts_with('-')
        || model.trim() != model
        || model.chars().any(char::is_control)
    {
        return Err(format!("'model' inválido: {model:?}"));
    }
    Ok(())
}

pub(crate) const PI_THINKING_LEVELS: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Strips a trailing thinking level only when it is one of `PI_THINKING_LEVELS`, so a tag such as
/// `ollama/llama3:8b` keeps its tag as part of the id.
pub(crate) fn pi_model_base(model: &str) -> &str {
    match model.rsplit_once(':') {
        Some((base, level)) if PI_THINKING_LEVELS.contains(&level) => base,
        _ => model,
    }
}

/// `pi` wants `provedor/id[:nível]`: a bare model cannot be routed, and the thinking level is the
/// only place a colon is not part of the id.
pub(crate) fn validate_pi_model(model: Option<&str>) -> Result<(), String> {
    const RULE: &str = "'pi' exige modelo no formato provedor/id";
    let Some(model) = model else {
        return Err(RULE.to_string());
    };
    validate_model_name(model).map_err(|_| RULE.to_string())?;
    if model.chars().any(char::is_whitespace) {
        return Err(RULE.to_string());
    }
    let base = pi_model_base(model);
    match base.split_once('/') {
        Some((provider, id)) if !provider.is_empty() && !id.is_empty() => Ok(()),
        _ => Err(RULE.to_string()),
    }
}

pub(crate) fn is_valid_stage_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id != "done"
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `[a-z0-9-]`, not starting with `-`: safe as a path, a branch component and an argument.
pub(crate) fn is_valid_slug(name: &str, max_len: usize) -> bool {
    !name.is_empty()
        && name.len() <= max_len
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn is_valid_role_name(role: &str) -> bool {
    is_valid_slug(role, 32)
}

/// `c<cycle>-…` is how the engine archives each cycle's artifacts.
fn is_cycle_archive_name(name: &str) -> bool {
    name.strip_prefix('c').is_some_and(|rest| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && rest[digits..].starts_with('-')
    })
}

fn check_artifact_name(
    name: &str,
    is_write: bool,
    stage_label: &str,
    errors: &mut Vec<String>,
) -> bool {
    let plain = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if !plain || is_cycle_archive_name(name) {
        errors.push(format!(
            "etapa '{stage_label}': nome de artefato inválido {name:?} (use letras, números, '.', '-' e '_', sem '..', '.' ou '-' no início, nem o prefixo 'c<n>-')"
        ));
        return false;
    }
    if RESERVED_READ_AND_WRITE.contains(&name) || (is_write && BUILTIN_READS.contains(&name)) {
        errors.push(format!(
            "etapa '{stage_label}': nome de artefato reservado '{name}'"
        ));
        return false;
    }
    true
}

fn read_opt_positive_u64(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    label: Option<&str>,
    errors: &mut Vec<String>,
) -> Option<u64> {
    let prefix = label.map(|l| format!("etapa '{l}': ")).unwrap_or_default();
    match table.get(key) {
        None => None,
        Some(toml::Value::Integer(v)) if *v > 0 => Some(*v as u64),
        Some(toml::Value::Integer(v)) => {
            errors.push(format!(
                "{prefix}limite '{key}' deve ser maior que zero (recebido {v})"
            ));
            None
        }
        Some(_) => {
            errors.push(format!(
                "{prefix}campo '{key}' deve ser um número inteiro positivo"
            ));
            None
        }
    }
}

fn read_opt_positive_f64(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    label: Option<&str>,
    errors: &mut Vec<String>,
) -> Option<f64> {
    let prefix = label.map(|l| format!("etapa '{l}': ")).unwrap_or_default();
    match table.get(key) {
        None => None,
        Some(toml::Value::Float(v)) if v.is_finite() && *v > 0.0 => Some(*v),
        Some(toml::Value::Integer(v)) if *v > 0 => Some(*v as f64),
        Some(toml::Value::Float(v)) => {
            errors.push(format!(
                "{prefix}limite '{key}' deve ser finito e maior que zero (recebido {v})"
            ));
            None
        }
        Some(toml::Value::Integer(v)) => {
            errors.push(format!(
                "{prefix}limite '{key}' deve ser maior que zero (recebido {v})"
            ));
            None
        }
        Some(_) => {
            errors.push(format!("{prefix}campo '{key}' deve ser um número positivo"));
            None
        }
    }
}

fn read_positive_u64(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    default: u64,
    max: u64,
    errors: &mut Vec<String>,
) -> u64 {
    match table.get(key) {
        None => default,
        Some(toml::Value::Integer(v)) => {
            if *v <= 0 {
                errors.push(format!(
                    "limite '{key}' deve ser maior que zero (recebido {v})"
                ));
                0
            } else if *v as u64 > max {
                errors.push(format!(
                    "limite '{key}' deve ser no máximo {max} (recebido {v})"
                ));
                0
            } else {
                *v as u64
            }
        }
        Some(_) => {
            errors.push(format!("campo '{key}' deve ser um número inteiro positivo"));
            0
        }
    }
}

fn read_opt_duration_secs(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    max: u64,
    label: Option<&str>,
    errors: &mut Vec<String>,
) -> Option<u64> {
    let value = table.get(key)?;
    let parsed = match value {
        toml::Value::Integer(v) => {
            if *v <= 0 {
                None
            } else {
                u64::try_from(*v).ok()
            }
        }
        toml::Value::String(s) => crate::loops::config::parse_duration_secs(s).ok(),
        _ => None,
    };
    let prefix = label.map_or_else(String::new, |l| format!("etapa '{l}': "));
    match parsed {
        Some(secs) if secs > 0 && secs <= max => Some(secs),
        Some(secs) => {
            errors.push(format!(
                "{prefix}'{key}' deve estar entre 1 e {max} (recebido {secs})"
            ));
            None
        }
        None => {
            errors.push(format!(
                "{prefix}campo '{key}' deve ser uma duração (ex.: '30m') ou segundos inteiros"
            ));
            None
        }
    }
}

/// Validates a model ladder and its mutual exclusion with an explicit `escalate` list.
pub fn validate_ladder(
    label: &str,
    ladder: &[ModelChoice],
    escalate: &[CycleEscalation],
) -> Result<(), String> {
    if ladder.is_empty() {
        return Ok(());
    }
    if !escalate.is_empty() {
        return Err(format!(
            "{label}: 'ladder' e 'escalate' são mutuamente exclusivos; use apenas um dos dois"
        ));
    }
    if ladder.len() < 2 {
        return Err(format!(
            "{label}: 'ladder' exige ao menos 2 modelos (recebido {})",
            ladder.len()
        ));
    }
    if ladder.len() > MAX_LADDER {
        return Err(format!(
            "{label}: 'ladder' aceita no máximo {MAX_LADDER} modelos (recebido {})",
            ladder.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for (idx, mc) in ladder.iter().enumerate() {
        if let Some(m) = &mc.model {
            validate_model_name(m).map_err(|e| format!("{label}: ladder[{idx}]: {e}"))?;
        }
        if mc.provider == Provider::Pi {
            validate_pi_model(mc.model.as_deref())
                .map_err(|e| format!("{label}: ladder[{idx}]: {e}"))?;
        }
        if !seen.insert(mc.display()) {
            return Err(format!(
                "{label}: 'ladder' tem modelo repetido '{}'",
                mc.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_fallback_and_escalate(
    label: &str,
    fallback: &[ModelChoice],
    escalate: &mut [CycleEscalation],
) -> Result<(), String> {
    if fallback.len() > MAX_FALLBACKS {
        return Err(format!(
            "{label}: 'fallback' aceita no máximo {MAX_FALLBACKS} entradas"
        ));
    }
    for mc in fallback {
        if let Some(m) = &mc.model {
            validate_model_name(m).map_err(|e| format!("{label}: {e}"))?;
        }
        if mc.provider == Provider::Pi {
            validate_pi_model(mc.model.as_deref()).map_err(|e| format!("{label}: {e}"))?;
        }
    }
    let mut seen_cycles = BTreeSet::new();
    for esc in escalate.iter() {
        if !(2..=LIMIT_MAX_CYCLES as u32).contains(&esc.from_cycle) {
            return Err(format!(
                "{label}: 'escalate' from_cycle deve estar entre 2 e {LIMIT_MAX_CYCLES} (recebido {})",
                esc.from_cycle
            ));
        }
        if !seen_cycles.insert(esc.from_cycle) {
            return Err(format!(
                "{label}: 'escalate' tem from_cycle={} duplicado",
                esc.from_cycle
            ));
        }
        if let Some(m) = &esc.choice.model {
            validate_model_name(m).map_err(|e| format!("{label}: {e}"))?;
        }
        if esc.choice.provider == Provider::Pi {
            validate_pi_model(esc.choice.model.as_deref()).map_err(|e| format!("{label}: {e}"))?;
        }
    }
    escalate.sort_by_key(|e| e.from_cycle);
    Ok(())
}

pub fn parse_workflow_unresolved(raw: &str) -> Result<UnresolvedWorkflow, Vec<String>> {
    parse_workflow_inner(raw, None)
}

pub fn parse_workflow(raw: &str, defaults: &RoleDefaults) -> Result<Workflow, Vec<String>> {
    let unresolved = parse_workflow_inner(raw, Some(defaults))?;
    Ok(Workflow {
        name: unresolved.name,
        description: unresolved.description,
        max_cycles: unresolved.max_cycles,
        max_turns: unresolved.max_turns,
        max_tokens: unresolved.max_tokens,
        max_cost_usd: unresolved.max_cost_usd,
        stage_timeout_secs: unresolved.stage_timeout_secs,
        stall_secs: unresolved.stall_secs,
        tool_stall_secs: unresolved.tool_stall_secs,
        warn_stall_secs: unresolved.warn_stall_secs,
        max_duration_secs: unresolved.max_duration_secs,
        tool_timeout_cap_secs: unresolved.tool_timeout_cap_secs,
        tool_extension_slice_secs: unresolved.tool_extension_slice_secs,
        stage_timeouts: unresolved.stage_timeouts,
        commit_on_pass: unresolved.commit_on_pass,
        smoke_gates: unresolved.smoke_gates,
        run_smoke: unresolved.run_smoke,
        stages: unresolved
            .stages
            .into_iter()
            .map(|s| Stage {
                id: s.id,
                role: s.role,
                provider: s.provider,
                model: s.model,
                command: s.command,
                checks: s.checks,
                gate_mode: s.gate_mode,
                expect_fail: s.expect_fail,
                timeout_secs: s.timeout_secs,
                max_output_bytes: s.max_output_bytes,
                max_turns: s.max_turns,
                max_tokens: s.max_tokens,
                max_cost_usd: s.max_cost_usd,
                gate_retries: s.gate_retries,
                reads: s.reads,
                writes: s.writes,
                edits: s.edits,
                next: s.next,
                verdict_gate: s.verdict_gate,
                on_pass: s.on_pass,
                on_retry: s.on_retry,
                on_escalate: s.on_escalate,
                on_fail: s.on_fail,
                when: s.when,
                fallback: s.fallback,
                escalate: s.escalate,
                heavy: s.heavy,
                diff_only: s.diff_only,
                autofix: s.autofix,
            })
            .collect(),
    })
}

fn parse_stage_condition(
    value: &toml::Value,
    label: &str,
    errors: &mut Vec<String>,
) -> Option<StageCondition> {
    let Some(table) = value.as_table() else {
        errors.push(format!("etapa '{label}': campo 'when' deve ser uma tabela"));
        return None;
    };
    for key in table.keys() {
        if ![
            "on_low_confidence",
            "on_truncated_diff",
            "paths",
            "min_diff_lines",
            "min_diff_files",
        ]
        .contains(&key.as_str())
        {
            errors.push(format!(
                "etapa '{label}': chave desconhecida em 'when': '{key}'"
            ));
        }
    }
    let mut cond = StageCondition::default();
    match table.get("on_low_confidence") {
        None => {}
        Some(toml::Value::Boolean(b)) => cond.on_low_confidence = *b,
        Some(_) => errors.push(format!(
            "etapa '{label}': 'when.on_low_confidence' deve ser booleano"
        )),
    }
    match table.get("on_truncated_diff") {
        None => {}
        Some(toml::Value::Boolean(b)) => cond.on_truncated_diff = *b,
        Some(_) => errors.push(format!(
            "etapa '{label}': 'when.on_truncated_diff' deve ser booleano"
        )),
    }
    match table.get("paths") {
        None => {}
        Some(toml::Value::Array(items)) => {
            for (idx, item) in items.iter().enumerate() {
                match item {
                    toml::Value::String(s) => cond.paths.push(s.clone()),
                    _ => errors.push(format!(
                        "etapa '{label}': itens de 'when.paths' devem ser strings (índice {idx})"
                    )),
                }
            }
        }
        Some(_) => errors.push(format!(
            "etapa '{label}': campo 'when.paths' deve ser um array de strings"
        )),
    }
    for (field, slot) in [
        ("min_diff_lines", &mut cond.min_diff_lines),
        ("min_diff_files", &mut cond.min_diff_files),
    ] {
        match table.get(field) {
            None => {}
            Some(toml::Value::Integer(v)) => match usize::try_from(*v) {
                Ok(n) => *slot = Some(n),
                Err(_) => errors.push(format!(
                    "etapa '{label}': 'when.{field}' deve ser um inteiro não negativo"
                )),
            },
            Some(_) => errors.push(format!(
                "etapa '{label}': 'when.{field}' deve ser um número inteiro"
            )),
        }
    }
    if !cond.has_trigger() {
        errors.push(format!(
            "etapa '{label}': 'when' exige ao menos um gatilho configurado"
        ));
    }
    Some(cond)
}

fn parse_workflow_inner(
    raw: &str,
    defaults: Option<&RoleDefaults>,
) -> Result<UnresolvedWorkflow, Vec<String>> {
    let root: toml::Value = match toml::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Err(vec![format!(
                "TOML inválido no workflow ({})",
                toml_error_reason(raw, &e)
            )])
        }
    };

    let Some(table) = root.as_table() else {
        return Err(vec!["workflow TOML deve ser uma tabela".to_string()]);
    };

    let mut errors = Vec::new();

    for key in table.keys() {
        if !WORKFLOW_KEYS.contains(&key.as_str()) {
            errors.push(format!("chave desconhecida no workflow: '{key}'"));
        }
    }

    let name = match table.get("name") {
        Some(toml::Value::String(s)) if is_valid_slug(s, 48) => s.clone(),
        Some(toml::Value::String(s)) => {
            errors.push(format!(
                "campo 'name' do workflow inválido: {s:?} (use [a-z0-9-], até 48 caracteres)"
            ));
            String::new()
        }
        Some(_) => {
            errors.push("campo 'name' do workflow deve ser uma string".to_string());
            String::new()
        }
        None => {
            errors.push("campo obrigatório 'name' ausente no workflow".to_string());
            String::new()
        }
    };

    let description = match table.get("description") {
        None => String::new(),
        Some(toml::Value::String(s)) => s.clone(),
        Some(_) => {
            errors.push("campo 'description' do workflow deve ser uma string".to_string());
            String::new()
        }
    };

    let max_cycles_u64 = read_positive_u64(
        table,
        "max_cycles",
        u64::from(DEFAULT_MAX_CYCLES),
        LIMIT_MAX_CYCLES,
        &mut errors,
    );
    let max_cycles = u32::try_from(max_cycles_u64).expect("bounded by LIMIT_MAX_CYCLES");
    let max_turns = read_opt_positive_u64(table, "max_turns", None, &mut errors);
    let max_tokens = read_opt_positive_u64(table, "max_tokens", None, &mut errors);
    let max_cost_usd = read_opt_positive_f64(table, "max_cost_usd", None, &mut errors);
    let stage_timeout_secs = {
        let model_timeout =
            read_opt_duration_secs(table, "model_timeout", LIMIT_SECS, None, &mut errors);
        if model_timeout.is_some() && table.contains_key("stage_timeout_secs") {
            errors.push(
                "campos 'model_timeout' e 'stage_timeout_secs' são mutuamente exclusivos"
                    .to_string(),
            );
        }
        model_timeout.unwrap_or_else(|| {
            read_positive_u64(
                table,
                "stage_timeout_secs",
                DEFAULT_STAGE_TIMEOUT_SECS,
                LIMIT_SECS,
                &mut errors,
            )
        })
    };
    let tool_timeout_cap_secs =
        read_opt_duration_secs(table, "tool_timeout_cap", LIMIT_SECS, None, &mut errors);
    if let Some(cap) = tool_timeout_cap_secs {
        if cap < stage_timeout_secs {
            errors.push(format!(
                "'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({stage_timeout_secs})"
            ));
        }
    }
    let tool_extension_slice_secs =
        read_opt_duration_secs(table, "tool_extension_slice", LIMIT_SECS, None, &mut errors);
    let stall_secs = read_positive_u64(
        table,
        "stall_secs",
        DEFAULT_STALL_SECS,
        LIMIT_SECS,
        &mut errors,
    );
    let tool_stall_secs = read_positive_u64(
        table,
        "tool_stall_secs",
        DEFAULT_TOOL_STALL_SECS.max(stall_secs),
        LIMIT_SECS,
        &mut errors,
    );
    if stall_secs > 0 && tool_stall_secs > 0 && tool_stall_secs < stall_secs {
        errors.push(format!(
            "limite 'tool_stall_secs' ({tool_stall_secs}) não pode ser menor que 'stall_secs' ({stall_secs})"
        ));
    }
    let warn_stall_secs = match table.get("warn_stall_secs") {
        None => None,
        Some(value) => {
            match crate::loops::config::TomlDuration::from_toml("warn_stall_secs", value)
                .and_then(|d| d.to_secs_allow_zero("warn_stall_secs"))
            {
                Ok(secs) => Some(secs),
                Err(e) => {
                    errors.push(format!("{e:#}"));
                    None
                }
            }
        }
    };
    if let Some(warn) = warn_stall_secs {
        if warn > 0 && stall_secs > 0 && warn >= stall_secs {
            errors.push(format!(
                "limite 'warn_stall_secs' ({warn}) deve ser menor que 'stall_secs' ({stall_secs})"
            ));
        }
    }
    let max_duration_secs = read_positive_u64(
        table,
        "max_duration_secs",
        DEFAULT_MAX_DURATION_SECS,
        LIMIT_SECS,
        &mut errors,
    );
    let commit_on_pass = match table.get("commit_on_pass") {
        None => false,
        Some(toml::Value::Boolean(b)) => *b,
        Some(_) => {
            errors.push("campo 'commit_on_pass' do workflow deve ser booleano".to_string());
            false
        }
    };

    let smoke_gates = match smoke::parse_gate(table.get("gate")) {
        Ok(gates) => gates,
        Err(mut errs) => {
            errors.append(&mut errs);
            Vec::new()
        }
    };

    let stage_tables: Vec<&toml::map::Map<String, toml::Value>> = match table.get("stages") {
        None => {
            errors.push("workflow deve definir ao menos uma etapa em [[stages]]".to_string());
            Vec::new()
        }
        Some(toml::Value::Array(arr)) => {
            if arr.is_empty() {
                errors.push("workflow deve definir ao menos uma etapa em [[stages]]".to_string());
            }
            let mut out = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                if let Some(st) = item.as_table() {
                    out.push(st);
                } else {
                    errors.push(format!("stages[{idx}] deve ser uma tabela"));
                }
            }
            out
        }
        Some(_) => {
            errors.push("campo 'stages' deve ser um array de tabelas".to_string());
            Vec::new()
        }
    };

    struct ParsedStageMeta {
        stage: UnresolvedStage,
        valid_id: bool,
        valid_reads: Vec<String>,
    }

    let mut seen_ids = BTreeSet::new();
    let mut parsed_stages: Vec<ParsedStageMeta> = Vec::with_capacity(stage_tables.len());
    let mut stage_timeouts: BTreeMap<String, StageTimeoutOverride> = BTreeMap::new();

    for (idx, st) in stage_tables.iter().enumerate() {
        let mut id_valid = true;
        let raw_id = match st.get("id") {
            Some(toml::Value::String(s)) => s.clone(),
            Some(_) => {
                id_valid = false;
                errors.push(format!("stages[{idx}]: campo 'id' deve ser uma string"));
                format!("stages[{idx}]")
            }
            None => {
                id_valid = false;
                errors.push(format!("stages[{idx}]: campo obrigatório 'id' ausente"));
                format!("stages[{idx}]")
            }
        };

        let label = raw_id.clone();

        for key in st.keys() {
            if !STAGE_KEYS.contains(&key.as_str()) {
                errors.push(format!("etapa '{label}': chave desconhecida '{key}'"));
            }
        }

        if id_valid && !is_valid_stage_id(&raw_id) {
            id_valid = false;
            errors.push(format!(
                "etapa '{raw_id}': id inválido (esperado [a-z0-9-]{{1,32}} e diferente de 'done')"
            ));
        }

        if id_valid && !seen_ids.insert(raw_id.clone()) {
            id_valid = false;
            errors.push(format!("etapa '{raw_id}': id duplicado"));
        }

        let read_opt_str = |field: &str, errs: &mut Vec<String>| -> Option<String> {
            match st.get(field) {
                None => None,
                Some(toml::Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    errs.push(format!(
                        "etapa '{label}': campo '{field}' deve ser uma string"
                    ));
                    None
                }
            }
        };

        let on_escalate = read_opt_str("on_escalate", &mut errors);
        let when = match st.get("when") {
            Some(value) => parse_stage_condition(value, &label, &mut errors),
            None => None,
        };
        if idx == 0 && st.contains_key("when") {
            errors.push(format!(
                "etapa '{label}': 'when' não é permitido no primeiro estágio do workflow"
            ));
        }

        let stage_model_timeout =
            read_opt_duration_secs(st, "model_timeout", LIMIT_SECS, Some(&label), &mut errors);
        if stage_model_timeout.is_some() && st.contains_key("timeout_secs") {
            errors.push(format!(
                "etapa '{label}': 'model_timeout' e 'timeout_secs' são mutuamente exclusivos"
            ));
        }
        let timeout_secs = match st.get("timeout_secs") {
            None => None,
            Some(toml::Value::Integer(v)) => {
                if *v <= 0 || (*v as u64) > LIMIT_SECS {
                    errors.push(format!(
                        "etapa '{label}': 'timeout_secs' deve estar entre 1 e {LIMIT_SECS} (recebido {v})"
                    ));
                    None
                } else {
                    let secs = *v as u64;
                    if max_duration_secs > 0 && secs > max_duration_secs {
                        errors.push(format!(
                            "etapa '{label}': 'timeout_secs' ({secs}) não pode ser maior que 'max_duration_secs' ({max_duration_secs})"
                        ));
                    }
                    Some(secs)
                }
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'timeout_secs' deve ser um número inteiro positivo"
                ));
                None
            }
        };
        let timeout_secs = stage_model_timeout.or(timeout_secs);
        let stage_tool_timeout_cap = read_opt_duration_secs(
            st,
            "tool_timeout_cap",
            LIMIT_SECS,
            Some(&label),
            &mut errors,
        );
        if let Some(cap) = stage_tool_timeout_cap {
            let model_timeout = timeout_secs.unwrap_or(stage_timeout_secs);
            if cap < model_timeout {
                errors.push(format!(
                    "etapa '{label}': 'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({model_timeout})"
                ));
            }
            if max_duration_secs > 0 && cap > max_duration_secs {
                errors.push(format!(
                    "etapa '{label}': 'tool_timeout_cap' ({cap}) não pode ser maior que 'max_duration_secs' ({max_duration_secs})"
                ));
            }
        }
        let stage_tool_extension_slice = read_opt_duration_secs(
            st,
            "tool_extension_slice",
            LIMIT_SECS,
            Some(&label),
            &mut errors,
        );
        if stage_model_timeout.is_some()
            || stage_tool_timeout_cap.is_some()
            || stage_tool_extension_slice.is_some()
        {
            stage_timeouts.insert(
                raw_id.clone(),
                StageTimeoutOverride {
                    model_timeout_secs: stage_model_timeout,
                    tool_timeout_cap_secs: stage_tool_timeout_cap,
                    tool_extension_slice_secs: stage_tool_extension_slice,
                },
            );
        }

        let has_command = st.contains_key("command");
        let has_checks = st.contains_key("checks");
        if has_command && has_checks {
            errors.push(format!(
                "etapa '{label}': 'command' e 'checks' são mutuamente exclusivos"
            ));
        }
        let is_gate = has_command || has_checks;

        let max_output_bytes = match st.get("max_output_bytes") {
            None => None,
            Some(_) if !is_gate => {
                errors.push(format!(
                    "etapa '{label}': 'max_output_bytes' só é permitido em etapas com 'command' ou 'checks'"
                ));
                None
            }
            Some(toml::Value::Integer(v)) => {
                if *v < (MIN_COMMAND_OUTPUT_BYTES as i64) || *v > (MAX_COMMAND_OUTPUT_BYTES as i64)
                {
                    errors.push(format!(
                        "etapa '{label}': 'max_output_bytes' deve estar entre {MIN_COMMAND_OUTPUT_BYTES} e {MAX_COMMAND_OUTPUT_BYTES} (recebido {v})"
                    ));
                    None
                } else {
                    Some(*v as usize)
                }
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'max_output_bytes' deve ser um número inteiro"
                ));
                None
            }
        };

        let gate_retries = match st.get("gate_retries") {
            None => 0,
            Some(_) if !is_gate => {
                errors.push(format!(
                    "etapa '{label}': 'gate_retries' só é permitido em etapas com 'command' ou 'checks'"
                ));
                0
            }
            Some(toml::Value::Integer(v)) => {
                if *v < 0 || *v > (MAX_GATE_RETRIES as i64) {
                    errors.push(format!(
                        "etapa '{label}': 'gate_retries' deve estar entre 0 e {MAX_GATE_RETRIES} (recebido {v})"
                    ));
                    0
                } else {
                    *v as u32
                }
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'gate_retries' deve ser um número inteiro"
                ));
                0
            }
        };

        let command = match st.get("command") {
            None => None,
            Some(toml::Value::String(s)) => {
                if s.trim().is_empty() {
                    errors.push(format!("etapa '{label}': 'command' não pode ser vazio"));
                } else if s.contains('\0') {
                    errors.push(format!(
                        "etapa '{label}': 'command' não pode conter byte nulo"
                    ));
                } else if s.len() > MAX_COMMAND_BYTES {
                    errors.push(format!(
                        "etapa '{label}': 'command' excede {MAX_COMMAND_BYTES} bytes"
                    ));
                }
                Some(s.clone())
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'command' deve ser uma string"
                ));
                Some(String::new())
            }
        };

        let checks = match st.get("checks") {
            None => Vec::new(),
            Some(toml::Value::Array(arr)) => {
                if arr.is_empty() {
                    errors.push(format!("etapa '{label}': 'checks' não pode ser vazio"));
                }
                let mut out = Vec::with_capacity(arr.len());
                for (chk_idx, item) in arr.iter().enumerate() {
                    match item {
                        toml::Value::String(s) => {
                            if s.trim().is_empty() {
                                errors.push(format!(
                                    "etapa '{label}': checks[{chk_idx}] não pode ser vazio"
                                ));
                            } else if s.contains('\0') {
                                errors.push(format!(
                                    "etapa '{label}': checks[{chk_idx}] não pode conter byte nulo"
                                ));
                            } else if s.len() > MAX_COMMAND_BYTES {
                                errors.push(format!(
                                    "etapa '{label}': checks[{chk_idx}] excede {MAX_COMMAND_BYTES} bytes"
                                ));
                            }
                            out.push(s.clone());
                        }
                        _ => errors.push(format!(
                            "etapa '{label}': itens de 'checks' devem ser strings"
                        )),
                    }
                }
                out
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'checks' deve ser um array de strings"
                ));
                Vec::new()
            }
        };

        let gate_mode = match st.get("gate_mode") {
            None => GateMode::FailFast,
            Some(_) if !is_gate => {
                errors.push(format!(
                    "etapa '{label}': 'gate_mode' só é permitido em etapas com 'command' ou 'checks'"
                ));
                GateMode::FailFast
            }
            Some(toml::Value::String(s)) => match GateMode::from_str(s) {
                Ok(m) => m,
                Err(msg) => {
                    errors.push(format!("etapa '{label}': {msg}"));
                    GateMode::FailFast
                }
            },
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'gate_mode' deve ser uma string ('fail_fast' ou 'collect_all')"
                ));
                GateMode::FailFast
            }
        };

        let expect_fail = match st.get("expect_fail") {
            None => false,
            Some(_) if !is_gate => {
                errors.push(format!(
                    "etapa '{label}': 'expect_fail' só é permitido em etapas com 'command' ou 'checks'"
                ));
                false
            }
            Some(toml::Value::Boolean(b)) => *b,
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'expect_fail' deve ser booleano"
                ));
                false
            }
        };

        let heavy = match st.get("heavy") {
            None => false,
            Some(toml::Value::Boolean(b)) => *b,
            Some(_) => {
                errors.push(format!("etapa '{label}': campo 'heavy' deve ser booleano"));
                false
            }
        };

        let writes = match st.get("writes") {
            None => None,
            Some(toml::Value::String(s)) => {
                check_artifact_name(s, true, &label, &mut errors);
                Some(s.clone())
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'writes' deve ser uma string"
                ));
                None
            }
        };

        let edits = match st.get("edits") {
            None => false,
            Some(toml::Value::Boolean(b)) => *b,
            Some(_) => {
                errors.push(format!("etapa '{label}': campo 'edits' deve ser booleano"));
                false
            }
        };

        let autofix = match st.get("autofix") {
            None => AutofixMode::Off,
            Some(_) if !is_gate => {
                errors.push(format!(
                    "etapa '{label}': 'autofix' só é permitido em etapas com 'command' ou 'checks'"
                ));
                AutofixMode::Off
            }
            Some(toml::Value::Boolean(false)) => AutofixMode::Off,
            Some(toml::Value::Boolean(true)) => AutofixMode::Auto,
            Some(toml::Value::String(s)) => {
                if s.trim().is_empty() {
                    errors.push(format!("etapa '{label}': 'autofix' não pode ser vazio"));
                    AutofixMode::Off
                } else if s.contains('\0') {
                    errors.push(format!(
                        "etapa '{label}': 'autofix' não pode conter byte nulo"
                    ));
                    AutofixMode::Off
                } else if s.len() > MAX_COMMAND_BYTES {
                    errors.push(format!(
                        "etapa '{label}': 'autofix' excede {MAX_COMMAND_BYTES} bytes"
                    ));
                    AutofixMode::Off
                } else {
                    AutofixMode::Command(s.clone())
                }
            }
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'autofix' deve ser booleano ou string"
                ));
                AutofixMode::Off
            }
        };

        let diff_only = match st.get("diff_only") {
            None => false,
            Some(toml::Value::Boolean(b)) => *b,
            Some(_) => {
                errors.push(format!(
                    "etapa '{label}': campo 'diff_only' deve ser booleano"
                ));
                false
            }
        };
        if diff_only {
            if is_gate {
                errors.push(format!(
                    "etapa '{label}': 'diff_only' não é permitido em etapas com 'command' ou 'checks'"
                ));
            }
            if edits {
                errors.push(format!(
                    "etapa '{label}': 'diff_only' não pode ser combinado com 'edits = true'"
                ));
            }
            if writes.is_none() {
                errors.push(format!("etapa '{label}': 'diff_only' exige 'writes'"));
            }
        }

        let (
            role,
            provider,
            model,
            reads,
            valid_reads,
            next,
            verdict_gate,
            on_pass,
            on_retry,
            on_fail,
            fallback,
            escalate,
        ) = if is_gate {
            for forbidden in [
                "role",
                "provider",
                "model",
                "reads",
                "verdict_gate",
                "next",
                "on_retry",
                "fallback",
                "escalate",
                "ladder",
                "max_turns",
                "max_tokens",
                "max_cost_usd",
            ] {
                if st.contains_key(forbidden) {
                    errors.push(format!(
                        "etapa '{label}': etapa de gate não pode definir '{forbidden}'"
                    ));
                }
            }
            let on_pass = read_opt_str("on_pass", &mut errors);
            if on_pass.is_none() && !st.contains_key("on_pass") {
                errors.push(format!("etapa '{label}': etapa de gate exige 'on_pass'"));
            }
            let on_fail = read_opt_str("on_fail", &mut errors);
            if on_fail.is_none() && !st.contains_key("on_fail") {
                errors.push(format!("etapa '{label}': etapa de gate exige 'on_fail'"));
            }
            (
                String::new(),
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
                false,
                on_pass,
                None,
                on_fail,
                Vec::new(),
                Vec::new(),
            )
        } else {
            if st.contains_key("on_fail") {
                errors.push(format!(
                    "etapa '{label}': 'on_fail' só é permitido em etapas com 'command'"
                ));
            }

            let role = match st.get("role") {
                Some(toml::Value::String(s)) => {
                    if !is_valid_role_name(s) {
                        errors.push(format!("etapa '{label}': role inválido '{s}'"));
                    }
                    s.clone()
                }
                Some(_) => {
                    errors.push(format!("etapa '{label}': campo 'role' deve ser uma string"));
                    String::new()
                }
                None => {
                    errors.push(format!("etapa '{label}': campo obrigatório 'role' ausente"));
                    String::new()
                }
            };

            let mut model_invalid_or_missing_provider = false;
            let stage_model = match st.get("model") {
                None => None,
                Some(toml::Value::String(s)) => {
                    if let Err(e) = validate_model_name(s) {
                        errors.push(format!("etapa '{label}': {e}"));
                        None
                    } else {
                        Some(s.clone())
                    }
                }
                Some(_) => {
                    errors.push(format!(
                        "etapa '{label}': campo 'model' deve ser uma string"
                    ));
                    model_invalid_or_missing_provider = true;
                    None
                }
            };

            let has_explicit_provider = st.contains_key("provider");
            let (mut provider, mut model) = match st.get("provider") {
                Some(toml::Value::String(s)) => match Provider::from_str(s) {
                    Ok(p) => (Some(p), stage_model),
                    Err(msg) => {
                        errors.push(format!("etapa '{label}': {msg}"));
                        (Some(Provider::Claude), stage_model)
                    }
                },
                Some(_) => {
                    errors.push(format!(
                        "etapa '{label}': campo 'provider' deve ser uma string"
                    ));
                    (Some(Provider::Claude), stage_model)
                }
                None => {
                    if stage_model.is_some() && !model_invalid_or_missing_provider {
                        errors.push(format!("etapa '{label}': 'model' informado sem 'provider'"));
                        (Some(Provider::Claude), stage_model)
                    } else if st.contains_key("ladder") {
                        // `ladder[0]` supplies provider/model; validated below.
                        (None, stage_model)
                    } else if let Some(defs) = defaults {
                        if let Some(def) = defs.get(&role) {
                            (Some(def.provider), def.model.clone())
                        } else {
                            errors.push(format!(
                                "etapa '{label}': provider ausente e sem padrão em [defaults.{role}] para o role '{role}'"
                            ));
                            (Some(Provider::Claude), None)
                        }
                    } else {
                        (None, None)
                    }
                }
            };

            let mut ladder = Vec::new();
            if let Some(ladder_val) = st.get("ladder") {
                match ladder_val {
                    toml::Value::Array(arr) => {
                        for (idx, item) in arr.iter().enumerate() {
                            match item {
                                toml::Value::String(raw) => match parse_model_choice(raw) {
                                    Ok(mc) => ladder.push(mc),
                                    Err(e) => errors.push(format!(
                                        "etapa '{label}': ladder[{idx}] inválido '{raw}': {e}"
                                    )),
                                },
                                _ => errors.push(format!(
                                    "etapa '{label}': itens de 'ladder' devem ser strings"
                                )),
                            }
                        }
                    }
                    _ => errors.push(format!(
                        "etapa '{label}': campo 'ladder' deve ser um array de strings"
                    )),
                }
            }
            if st.contains_key("ladder") && ladder.is_empty() {
                errors.push(format!(
                    "etapa '{label}': 'ladder' exige ao menos 2 modelos"
                ));
            }
            if !ladder.is_empty() {
                if st.contains_key("escalate") {
                    errors.push(format!(
                        "etapa '{label}': 'ladder' e 'escalate' são mutuamente exclusivos; use apenas um dos dois"
                    ));
                } else {
                    if let Err(e) = validate_ladder(&format!("etapa '{label}'"), &ladder, &[]) {
                        errors.push(e);
                    }
                    if let Some(primary) = ladder_primary(&ladder) {
                        provider = Some(primary.provider);
                        model = primary.model;
                    }
                }
            }

            let mut fallback = Vec::new();
            if let Some(fb_val) = st.get("fallback") {
                if !has_explicit_provider && ladder.is_empty() {
                    errors.push(format!(
                        "etapa '{label}': 'fallback' exige 'provider' definido na etapa"
                    ));
                }
                match fb_val {
                    toml::Value::Array(arr) => {
                        if arr.len() > MAX_FALLBACKS {
                            errors.push(format!(
                                "etapa '{label}': 'fallback' aceita no máximo {MAX_FALLBACKS} entradas"
                            ));
                        }
                        for item in arr {
                            match item {
                                toml::Value::String(s) => match parse_model_choice(s) {
                                    Ok(mc) => fallback.push(mc),
                                    Err(e) => errors.push(format!(
                                        "etapa '{label}': fallback inválido '{s}': {e}"
                                    )),
                                },
                                _ => errors.push(format!(
                                    "etapa '{label}': itens de 'fallback' devem ser strings"
                                )),
                            }
                        }
                    }
                    _ => errors.push(format!(
                        "etapa '{label}': campo 'fallback' deve ser um array"
                    )),
                }
            }

            let mut escalate = Vec::new();
            if let Some(esc_val) = st.get("escalate") {
                match esc_val {
                    toml::Value::Array(arr) => {
                        let mut seen_cycles = BTreeSet::new();
                        for (esc_idx, item) in arr.iter().enumerate() {
                            match item.clone().try_into::<CycleEscalation>() {
                                Ok(esc) => {
                                    if !(2..=LIMIT_MAX_CYCLES as u32).contains(&esc.from_cycle) {
                                        errors.push(format!(
                                            "etapa '{label}': escalate[{esc_idx}].from_cycle deve estar entre 2 e {LIMIT_MAX_CYCLES} (recebido {})",
                                            esc.from_cycle
                                        ));
                                    } else if !seen_cycles.insert(esc.from_cycle) {
                                        errors.push(format!(
                                            "etapa '{label}': escalate tem from_cycle={} duplicado",
                                            esc.from_cycle
                                        ));
                                    } else {
                                        escalate.push(esc);
                                    }
                                }
                                Err(e) => errors.push(format!(
                                    "etapa '{label}': escalate[{esc_idx}] inválido: {}",
                                    e.message()
                                )),
                            }
                        }
                        escalate.sort_by_key(|e| e.from_cycle);
                    }
                    _ => errors.push(format!(
                        "etapa '{label}': campo 'escalate' deve ser um array"
                    )),
                }
            }
            if !ladder.is_empty() && !st.contains_key("escalate") {
                escalate = ladder_escalations(&ladder);
            }

            let mut reads = Vec::new();
            let mut valid_reads = Vec::new();
            match st.get("reads") {
                None => {}
                Some(toml::Value::Array(arr)) => {
                    for item in arr {
                        match item {
                            toml::Value::String(s) => {
                                if check_artifact_name(s, false, &label, &mut errors) {
                                    valid_reads.push(s.clone());
                                }
                                reads.push(s.clone());
                            }
                            _ => errors.push(format!(
                                "etapa '{label}': itens de 'reads' devem ser strings"
                            )),
                        }
                    }
                }
                Some(_) => errors.push(format!("etapa '{label}': campo 'reads' deve ser um array")),
            }

            let verdict_gate = match st.get("verdict_gate") {
                None => false,
                Some(toml::Value::Boolean(b)) => *b,
                Some(_) => {
                    errors.push(format!(
                        "etapa '{label}': campo 'verdict_gate' deve ser booleano"
                    ));
                    false
                }
            };

            let next = read_opt_str("next", &mut errors);
            let on_pass = read_opt_str("on_pass", &mut errors);
            let on_retry = read_opt_str("on_retry", &mut errors);

            if verdict_gate {
                if writes.is_none() {
                    errors.push(format!(
                        "etapa '{label}': etapa com verdict_gate exige 'writes'"
                    ));
                }
                if next.is_some() {
                    errors.push(format!(
                        "etapa '{label}': etapa com verdict_gate não pode definir 'next'"
                    ));
                }
                if on_pass.is_none() {
                    errors.push(format!(
                        "etapa '{label}': etapa com verdict_gate exige 'on_pass'"
                    ));
                }
                if on_retry.is_none() {
                    errors.push(format!(
                        "etapa '{label}': etapa com verdict_gate exige 'on_retry'"
                    ));
                }
            } else {
                if on_pass.is_some() {
                    errors.push(format!(
                        "etapa '{label}': etapa sem verdict_gate não pode definir 'on_pass'"
                    ));
                }
                if on_retry.is_some() {
                    errors.push(format!(
                        "etapa '{label}': etapa sem verdict_gate não pode definir 'on_retry'"
                    ));
                }
                if next.is_none() {
                    errors.push(format!(
                        "etapa '{label}': etapa sem verdict_gate exige 'next'"
                    ));
                }
            }

            (
                role,
                provider,
                model,
                reads,
                valid_reads,
                next,
                verdict_gate,
                on_pass,
                on_retry,
                None,
                fallback,
                escalate,
            )
        };

        if on_escalate.is_some() && !verdict_gate {
            errors.push(format!(
                "etapa '{label}': 'on_escalate' só é permitido em etapa com 'verdict_gate = true'"
            ));
        }
        if let Some(target) = on_escalate.as_deref() {
            if target == raw_id {
                errors.push(format!(
                    "etapa '{label}': 'on_escalate' não pode apontar para a própria etapa"
                ));
            }
        }

        let (stage_max_turns, stage_max_tokens, stage_max_cost_usd) = if is_gate {
            (None, None, None)
        } else {
            (
                read_opt_positive_u64(st, "max_turns", Some(&label), &mut errors),
                read_opt_positive_u64(st, "max_tokens", Some(&label), &mut errors),
                read_opt_positive_f64(st, "max_cost_usd", Some(&label), &mut errors),
            )
        };

        if diff_only && reads.iter().any(|r| r == "cycle.diff") {
            errors.push(format!(
                "etapa '{label}': 'diff_only' não pode ler 'cycle.diff' (use 'current.diff')"
            ));
        }

        parsed_stages.push(ParsedStageMeta {
            stage: UnresolvedStage {
                id: raw_id,
                role,
                provider,
                model,
                command,
                checks,
                gate_mode,
                expect_fail,
                timeout_secs,
                max_output_bytes,
                max_turns: stage_max_turns,
                max_tokens: stage_max_tokens,
                max_cost_usd: stage_max_cost_usd,
                gate_retries,
                reads,
                writes,
                edits,
                next,
                verdict_gate,
                on_pass,
                on_retry,
                on_escalate,
                on_fail,
                when,
                fallback,
                escalate,
                heavy,
                diff_only,
                autofix,
            },
            valid_id: id_valid,
            valid_reads,
        });
    }

    let produced_writes: BTreeSet<&str> = parsed_stages
        .iter()
        .filter_map(|m| m.stage.writes.as_deref())
        .collect();

    for meta in &parsed_stages {
        for r in &meta.valid_reads {
            if !BUILTIN_READS.contains(&r.as_str()) && !produced_writes.contains(r.as_str()) {
                errors.push(format!(
                    "etapa '{}': 'reads' referencia '{r}', que nenhuma etapa produz em 'writes'",
                    meta.stage.id
                ));
            }
        }
    }

    let valid_stage_ids: BTreeSet<&str> = parsed_stages
        .iter()
        .filter(|m| m.valid_id)
        .map(|m| m.stage.id.as_str())
        .collect();

    let mut stage_has_unknown_target: BTreeSet<&str> = BTreeSet::new();
    for meta in &parsed_stages {
        let st = &meta.stage;
        for (field, target) in [
            ("next", st.next.as_deref()),
            ("on_pass", st.on_pass.as_deref()),
            ("on_retry", st.on_retry.as_deref()),
            ("on_escalate", st.on_escalate.as_deref()),
            ("on_fail", st.on_fail.as_deref()),
        ] {
            if let Some(t) = target {
                if t == "done" && field != "on_pass" {
                    errors.push(format!(
                        "etapa '{}': '{field}' não pode ir para 'done'; só 'on_pass' de uma etapa com verdict_gate ou command encerra o loop",
                        st.id
                    ));
                } else if t != "done" && !valid_stage_ids.contains(t) {
                    stage_has_unknown_target.insert(st.id.as_str());
                    errors.push(format!(
                        "etapa '{}': destino desconhecido '{t}' em '{field}'",
                        st.id
                    ));
                }
            }
        }
    }

    if !parsed_stages.is_empty() && !valid_stage_ids.is_empty() {
        let mut stage_by_id: BTreeMap<&str, &UnresolvedStage> = BTreeMap::new();
        for meta in &parsed_stages {
            if meta.valid_id {
                stage_by_id.insert(meta.stage.id.as_str(), &meta.stage);
            }
        }

        // Reachability from entry stage
        let mut reachable: BTreeSet<&str> = BTreeSet::new();
        if let Some(first) = parsed_stages.first().filter(|m| m.valid_id) {
            let mut queue = VecDeque::new();
            reachable.insert(first.stage.id.as_str());
            queue.push_back(first.stage.id.as_str());
            while let Some(cur) = queue.pop_front() {
                if let Some(st) = stage_by_id.get(cur) {
                    for target in [
                        st.next.as_deref(),
                        st.on_pass.as_deref(),
                        st.on_retry.as_deref(),
                        st.on_escalate.as_deref(),
                        st.on_fail.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        if target != "done"
                            && stage_by_id.contains_key(target)
                            && reachable.insert(target)
                        {
                            queue.push_back(target);
                        }
                    }
                }
            }
        }

        for meta in &parsed_stages {
            if meta.valid_id && !reachable.contains(meta.stage.id.as_str()) {
                errors.push(format!(
                    "etapa '{}' é inalcançável a partir da etapa inicial",
                    meta.stage.id
                ));
            }
        }

        // Backwards reachability from "done"
        let mut rev_edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (&id, &st) in &stage_by_id {
            for target in [
                st.next.as_deref(),
                st.on_pass.as_deref(),
                st.on_retry.as_deref(),
                st.on_escalate.as_deref(),
                st.on_fail.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                rev_edges.entry(target).or_default().push(id);
            }
        }

        let mut can_reach_done: BTreeSet<&str> = BTreeSet::new();
        let mut q_done = VecDeque::new();
        if let Some(preds) = rev_edges.get("done") {
            for &p in preds {
                if can_reach_done.insert(p) {
                    q_done.push_back(p);
                }
            }
        }
        while let Some(cur) = q_done.pop_front() {
            if let Some(preds) = rev_edges.get(cur) {
                for &p in preds {
                    if can_reach_done.insert(p) {
                        q_done.push_back(p);
                    }
                }
            }
        }

        for meta in &parsed_stages {
            if meta.valid_id
                && reachable.contains(meta.stage.id.as_str())
                && !stage_has_unknown_target.contains(meta.stage.id.as_str())
                && !can_reach_done.contains(meta.stage.id.as_str())
            {
                errors.push(format!(
                    "etapa '{}': nenhum caminho até 'done'",
                    meta.stage.id
                ));
            }
        }

        // Only RETRY/FAIL counts as a cycle, so the graph over `{next, on_pass, on_escalate}`
        // (edges that do not increment the cycle count) must be acyclic.
        fn visit_cycle<'a>(
            id: &'a str,
            stage_by_id: &BTreeMap<&'a str, &'a UnresolvedStage>,
            color: &mut BTreeMap<&'a str, u8>,
            stack: &mut Vec<&'a str>,
            errors: &mut Vec<String>,
        ) {
            color.insert(id, 1);
            stack.push(id);
            if let Some(st) = stage_by_id.get(id) {
                for target in [
                    st.next.as_deref(),
                    st.on_pass.as_deref(),
                    st.on_escalate.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !stage_by_id.contains_key(target) {
                        continue;
                    }
                    match color.get(target).copied().unwrap_or(0) {
                        1 => {
                            if let Some(pos) = stack.iter().position(|&node| node == target) {
                                let mut cycle: Vec<&str> = stack[pos..].to_vec();
                                cycle.push(target);
                                errors.push(format!(
                                    "ciclo sem incremento de ciclo (sem on_retry/on_fail), envolvendo: {}",
                                    cycle.join(" -> ")
                                ));
                            }
                        }
                        0 => visit_cycle(target, stage_by_id, color, stack, errors),
                        _ => {}
                    }
                }
            }
            stack.pop();
            color.insert(id, 2);
        }

        let mut color: BTreeMap<&str, u8> = BTreeMap::new();
        let mut stack: Vec<&str> = Vec::new();
        for meta in &parsed_stages {
            if !meta.valid_id {
                continue;
            }
            let id = meta.stage.id.as_str();
            if color.get(id).copied().unwrap_or(0) == 0 {
                visit_cycle(id, &stage_by_id, &mut color, &mut stack, &mut errors);
            }
        }
    }

    if errors.is_empty() {
        Ok(UnresolvedWorkflow {
            name,
            description,
            max_cycles,
            max_turns,
            max_tokens,
            max_cost_usd,
            stage_timeout_secs,
            stall_secs,
            tool_stall_secs,
            warn_stall_secs,
            max_duration_secs,
            tool_timeout_cap_secs,
            tool_extension_slice_secs,
            stage_timeouts,
            commit_on_pass,
            smoke_gates,
            run_smoke: false,
            stages: parsed_stages.into_iter().map(|m| m.stage).collect(),
        })
    } else {
        Err(errors)
    }
}

pub fn parse_gate_template(raw: &str) -> Result<GateTemplate, Vec<String>> {
    let tpl: GateTemplate = match toml::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Err(vec![format!(
                "TOML inválido no template de gate ({})",
                toml_error_reason(raw, &e)
            )])
        }
    };

    let mut errors = Vec::new();
    if !is_valid_slug(&tpl.name, 48) {
        errors.push(format!(
            "campo 'name' do template inválido: {:?} (use [a-z0-9-], até 48 caracteres)",
            tpl.name
        ));
    }
    if tpl.checks.is_empty() {
        errors.push("template de gate deve definir ao menos um comando em 'checks'".to_string());
    }
    for (idx, chk) in tpl.checks.iter().enumerate() {
        if chk.trim().is_empty() {
            errors.push(format!("checks[{idx}] não pode ser vazio"));
        } else if chk.contains('\0') {
            errors.push(format!("checks[{idx}] não pode conter byte nulo"));
        } else if chk.len() > MAX_COMMAND_BYTES {
            errors.push(format!("checks[{idx}] excede {MAX_COMMAND_BYTES} bytes"));
        }
    }
    if let Some(secs) = tpl.timeout_secs {
        if secs == 0 || secs > LIMIT_SECS {
            errors.push(format!(
                "'timeout_secs' deve estar entre 1 e {LIMIT_SECS} (recebido {secs})"
            ));
        }
    }
    if let Some(w) = &tpl.writes {
        check_artifact_name(w, true, &tpl.name, &mut errors);
    }

    if errors.is_empty() {
        Ok(tpl)
    } else {
        Err(errors)
    }
}

pub fn serialize_gate_template(tpl: &GateTemplate) -> Result<String, String> {
    let raw = toml::to_string_pretty(tpl)
        .map_err(|e| format!("falha ao serializar template de gate '{}': {e}", tpl.name))?;
    if let Err(errs) = parse_gate_template(&raw) {
        return Err(errs.join("; "));
    }
    Ok(raw)
}

fn can_reach_stage(wf: &UnresolvedWorkflow, from_id: &str, target_id: &str) -> bool {
    if from_id == target_id {
        return true;
    }
    let mut visited = BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    visited.insert(from_id);
    queue.push_back(from_id);

    while let Some(cur) = queue.pop_front() {
        let Some(stage) = wf.stages.iter().find(|s| s.id == cur) else {
            continue;
        };
        let edges = [
            stage.next.as_deref(),
            stage.on_pass.as_deref(),
            stage.on_retry.as_deref(),
            stage.on_escalate.as_deref(),
            stage.on_fail.as_deref(),
        ];
        for edge in edges.into_iter().flatten() {
            if edge == "done" {
                continue;
            }
            if edge == target_id {
                return true;
            }
            if visited.insert(edge) {
                queue.push_back(edge);
            }
        }
    }
    false
}

pub fn validate_loop_for_tui(
    raw: &str,
    roles: &BTreeMap<String, String>,
    needs_confirmation: bool,
) -> LoopValidationReport {
    let mut report = LoopValidationReport::default();

    let wf = match parse_workflow_unresolved(raw) {
        Ok(wf) => wf,
        Err(errs) => {
            for msg in errs {
                report.errors.push(ValidationIssue {
                    code: "workflow_invalid".to_string(),
                    stage_id: None,
                    field: None,
                    message: msg,
                });
            }
            return report;
        }
    };

    if wf.stall_secs > wf.stage_timeout_secs {
        report.errors.push(ValidationIssue {
            code: "incoherent_timeouts".to_string(),
            stage_id: None,
            field: Some("stall_secs".to_string()),
            message: format!(
                "limite 'stall_secs' ({}) não pode ser maior que 'stage_timeout_secs' ({})",
                wf.stall_secs, wf.stage_timeout_secs
            ),
        });
    }
    if wf.stage_timeout_secs > wf.max_duration_secs {
        report.errors.push(ValidationIssue {
            code: "incoherent_timeouts".to_string(),
            stage_id: None,
            field: Some("stage_timeout_secs".to_string()),
            message: format!(
                "limite 'stage_timeout_secs' ({}) não pode ser maior que 'max_duration_secs' ({})",
                wf.stage_timeout_secs, wf.max_duration_secs
            ),
        });
    }
    if let Some(cap) = wf.tool_timeout_cap_secs {
        if cap < wf.stage_timeout_secs {
            report.errors.push(ValidationIssue {
                code: "incoherent_timeouts".to_string(),
                stage_id: None,
                field: Some("tool_timeout_cap".to_string()),
                message: format!(
                    "limite 'tool_timeout_cap' ({cap}) não pode ser menor que 'model_timeout' ({})",
                    wf.stage_timeout_secs
                ),
            });
        }
        if wf.max_duration_secs > 0 && cap > wf.max_duration_secs {
            report.errors.push(ValidationIssue {
                code: "incoherent_timeouts".to_string(),
                stage_id: None,
                field: Some("tool_timeout_cap".to_string()),
                message: format!(
                    "limite 'tool_timeout_cap' ({cap}) não pode ser maior que 'max_duration_secs' ({})",
                    wf.max_duration_secs
                ),
            });
        }
    }
    for (stage_id, override_cfg) in &wf.stage_timeouts {
        if let Some(cap) = override_cfg.tool_timeout_cap_secs {
            if wf.max_duration_secs > 0 && cap > wf.max_duration_secs {
                report.errors.push(ValidationIssue {
                    code: "incoherent_timeouts".to_string(),
                    stage_id: Some(stage_id.clone()),
                    field: Some("tool_timeout_cap".to_string()),
                    message: format!(
                        "etapa '{stage_id}': 'tool_timeout_cap' ({cap}) não pode ser maior que 'max_duration_secs' ({})",
                        wf.max_duration_secs
                    ),
                });
            }
        }
    }

    for (idx, st) in wf.stages.iter().enumerate() {
        if !st.is_command() {
            match roles.get(&st.role) {
                None => {
                    report.errors.push(ValidationIssue {
                        code: "unknown_role".to_string(),
                        stage_id: Some(st.id.clone()),
                        field: Some("role".to_string()),
                        message: format!("etapa '{}': role '{}' não encontrado", st.id, st.role),
                    });
                }
                Some(role_md) => {
                    if st.verdict_gate && !role_md.contains("VERDICT:") {
                        report.warnings.push(ValidationIssue {
                            code: "missing_verdict_marker".to_string(),
                            stage_id: Some(st.id.clone()),
                            field: Some("role".to_string()),
                            message: format!(
                                "etapa '{}': role '{}' com verdict_gate=true não documenta 'VERDICT:' no arquivo .md",
                                st.id, st.role
                            ),
                        });
                    }
                }
            }
        }

        for r in &st.reads {
            if BUILTIN_READS.contains(&r.as_str()) {
                continue;
            }
            let produced_before = wf.stages[..idx]
                .iter()
                .any(|prev| prev.writes.as_deref() == Some(r.as_str()));
            let later_producers: Vec<&UnresolvedStage> = wf.stages[idx + 1..]
                .iter()
                .filter(|next| next.writes.as_deref() == Some(r.as_str()))
                .collect();
            let reachable_via_cycle = wf.max_cycles > 1
                && later_producers
                    .iter()
                    .any(|p| can_reach_stage(&wf, &p.id, &st.id));
            if !produced_before && !later_producers.is_empty() && !reachable_via_cycle {
                report.warnings.push(ValidationIssue {
                    code: "reads_future_artifact".to_string(),
                    stage_id: Some(st.id.clone()),
                    field: Some("reads".to_string()),
                    message: format!(
                        "etapa '{}': 'reads' referencia '{r}', que só é produzido em etapa posterior",
                        st.id
                    ),
                });
            }

            if st.verdict_gate {
                for producer in &wf.stages {
                    if producer.writes.as_deref() == Some(r.as_str())
                        && !producer.is_command()
                        && (producer.edits || producer.role == "worker")
                    {
                        report.warnings.push(ValidationIssue {
                            code: "reviewer_context_isolation".to_string(),
                            stage_id: Some(st.id.clone()),
                            field: Some("reads".to_string()),
                            message: format!(
                                "etapa '{}': verdict_gate lê artefato '{r}' produzido por etapa de escrita '{}'; prefira isolar o revisor com input.md, current.diff e evidências de gate",
                                st.id, producer.id
                            ),
                        });
                    }
                }
            }
        }
    }

    if needs_confirmation {
        report.warnings.push(ValidationIssue {
            code: "pending_repo_confirmation".to_string(),
            stage_id: None,
            field: None,
            message: "workflow do repositório possui comandos ou modelos pendentes de confirmação"
                .to_string(),
        });
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_pi_model_rules() {
        for ok in [
            "opencode-go/glm-5.3",
            "opencode-go/glm-5.3:high",
            "ollama/llama3:8b",
            "openrouter/anthropic/claude-x",
        ] {
            assert_eq!(validate_pi_model(Some(ok)), Ok(()), "should accept {ok:?}");
        }
        for bad in [
            None,
            Some("glm-5.3"),
            Some("/x"),
            Some("x/"),
            Some("opencode-go/a b"),
            Some("opencode-go/:high"),
        ] {
            assert!(validate_pi_model(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn pi_model_base_strips_only_known_levels() {
        assert_eq!(pi_model_base("a/b:high"), "a/b");
        assert_eq!(pi_model_base("a/b:8b"), "a/b:8b");
        assert_eq!(pi_model_base("a/b"), "a/b");
    }

    #[test]
    fn provider_names_round_trip_including_pi() {
        for (name, provider) in [
            ("claude", Provider::Claude),
            ("agy", Provider::Agy),
            ("opencode", Provider::Opencode),
            ("pi", Provider::Pi),
        ] {
            assert_eq!(name.parse::<Provider>(), Ok(provider));
            assert_eq!(provider.as_str(), name);
            assert_eq!(provider.to_string(), name);
            assert_eq!(
                serde_json::to_string(&provider).unwrap(),
                format!("\"{name}\"")
            );
        }
        assert!("codex".parse::<Provider>().is_err());
    }

    fn full_defaults() -> RoleDefaults {
        let mut map = RoleDefaults::new();
        for role in [
            "designer", "planner", "worker", "tester", "reviewer", "critic",
        ] {
            map.insert(
                role.to_string(),
                RoleDefault {
                    provider: Provider::Claude,
                    model: Some("test-model".to_string()),
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    ladder: Vec::new(),
                },
            );
        }
        map
    }

    #[test]
    fn valid_example_parses() {
        let raw = r#"
name = "worker-reviewer-critic"
description = "Implementa, revisa e audita antes de aprovar"
max_cycles = 3
stage_timeout_secs = 1800
stall_secs = 600
max_duration_secs = 7200

[[stages]]
id = "implement"
role = "worker"
provider = "opencode"
model = "zai/glm-5.3-flash"
reads = ["input.md", "review.md", "critic.md"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
provider = "agy"
model = "gemini-4-hydrogen"
reads = ["input.md", "current.diff"]
writes = "review.md"
next = "audit"

[[stages]]
id = "audit"
role = "critic"
provider = "claude"
reads = ["input.md", "current.diff", "review.md"]
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let wf = parse_workflow(raw, &RoleDefaults::new()).expect("spec example must parse");
        assert_eq!(wf.name, "worker-reviewer-critic");
        assert_eq!(
            wf.description,
            "Implementa, revisa e audita antes de aprovar"
        );
        assert_eq!(wf.max_cycles, 3);
        assert_eq!(wf.stage_timeout_secs, 1800);
        assert_eq!(wf.stall_secs, 600);
        assert_eq!(wf.max_duration_secs, 7200);
        assert_eq!(wf.stages.len(), 3);

        assert_eq!(wf.stages[0].id, "implement");
        assert_eq!(wf.stages[0].provider, Some(Provider::Opencode));
        assert_eq!(wf.stages[0].model.as_deref(), Some("zai/glm-5.3-flash"));
        assert!(wf.stages[0].edits);
        assert_eq!(wf.stages[0].next.as_deref(), Some("review"));

        assert_eq!(wf.stages[1].id, "review");
        assert_eq!(wf.stages[1].provider, Some(Provider::Agy));
        assert_eq!(wf.stages[1].writes.as_deref(), Some("review.md"));
        assert!(!wf.stages[1].edits);

        assert_eq!(wf.stages[2].id, "audit");
        assert_eq!(wf.stages[2].provider, Some(Provider::Claude));
        assert_eq!(wf.stages[2].model, None);
        assert!(wf.stages[2].verdict_gate);
        assert_eq!(wf.stages[2].on_pass.as_deref(), Some("done"));
        assert_eq!(wf.stages[2].on_retry.as_deref(), Some("implement"));
    }

    #[test]
    fn each_rule_is_reported() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "duplicate id",
                "dup-stage",
                r#"
name = "w"
[[stages]]
id = "dup-stage"
role = "worker"
provider = "claude"
next = "gate"
[[stages]]
id = "dup-stage"
role = "worker"
provider = "claude"
next = "gate"
[[stages]]
id = "gate"
role = "critic"
provider = "claude"
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "dup-stage"
"#,
            ),
            (
                "invalid id characters",
                "Bad_Id",
                r#"
name = "w"
[[stages]]
id = "Bad_Id"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
            (
                "id over 32 chars",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                r#"
name = "w"
[[stages]]
id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
            (
                "unknown next",
                "s1",
                r#"
name = "w"
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
next = "ghost"
"#,
            ),
            (
                "unknown on_pass",
                "g1",
                r#"
name = "w"
[[stages]]
id = "g1"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "missing-pass"
on_retry = "g1"
"#,
            ),
            (
                "unknown on_retry",
                "g2",
                r#"
name = "w"
[[stages]]
id = "g2"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "done"
on_retry = "missing-retry"
"#,
            ),
            (
                "unreachable stage",
                "orphan",
                r#"
name = "w"
[[stages]]
id = "start"
role = "worker"
provider = "claude"
next = "done"
[[stages]]
id = "orphan"
role = "reviewer"
provider = "claude"
next = "done"
"#,
            ),
            (
                "no path to done",
                "trapped",
                r#"
name = "w"
[[stages]]
id = "trapped"
role = "worker"
provider = "claude"
next = "gate"
[[stages]]
id = "gate"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "trapped"
on_retry = "trapped"
"#,
            ),
            (
                "cycle without a gate",
                "loop-a",
                r#"
name = "w"
[[stages]]
id = "loop-a"
role = "worker"
provider = "claude"
next = "loop-b"
[[stages]]
id = "loop-b"
role = "reviewer"
provider = "claude"
next = "loop-a"
"#,
            ),
            (
                "gate without writes",
                "gateless-write",
                r#"
name = "w"
[[stages]]
id = "gateless-write"
role = "critic"
provider = "claude"
verdict_gate = true
on_pass = "done"
on_retry = "gateless-write"
"#,
            ),
            (
                "gate with next",
                "gate-with-next",
                r#"
name = "w"
[[stages]]
id = "gate-with-next"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
next = "done"
on_pass = "done"
on_retry = "gate-with-next"
"#,
            ),
            (
                "non-gate with on_pass",
                "nongate-pass",
                r#"
name = "w"
[[stages]]
id = "nongate-pass"
role = "worker"
provider = "claude"
next = "done"
on_pass = "done"
"#,
            ),
            (
                "non-gate with on_retry",
                "nongate-retry",
                r#"
name = "w"
[[stages]]
id = "nongate-retry"
role = "worker"
provider = "claude"
next = "done"
on_retry = "nongate-retry"
"#,
            ),
            (
                "non-gate without next",
                "nongate-nonext",
                r#"
name = "w"
[[stages]]
id = "nongate-nonext"
role = "worker"
provider = "claude"
"#,
            ),
            (
                "artifact with slash",
                "art-slash",
                r#"
name = "w"
[[stages]]
id = "art-slash"
role = "reviewer"
provider = "claude"
writes = "sub/review.md"
next = "done"
"#,
            ),
            (
                "artifact with dotdot",
                "art-dotdot",
                r#"
name = "w"
[[stages]]
id = "art-dotdot"
role = "reviewer"
provider = "claude"
writes = "..review.md"
next = "done"
"#,
            ),
            (
                "artifact with leading dot",
                "art-dot",
                r#"
name = "w"
[[stages]]
id = "art-dot"
role = "reviewer"
provider = "claude"
writes = ".hidden.md"
next = "done"
"#,
            ),
            (
                "reserved artifact input.md in writes",
                "res-input",
                r#"
name = "w"
[[stages]]
id = "res-input"
role = "worker"
provider = "claude"
writes = "input.md"
next = "done"
"#,
            ),
            (
                "reserved artifact current.diff in writes",
                "res-diff",
                r#"
name = "w"
[[stages]]
id = "res-diff"
role = "worker"
provider = "claude"
writes = "current.diff"
next = "done"
"#,
            ),
            (
                "reserved artifact state.json",
                "res-state",
                r#"
name = "w"
[[stages]]
id = "res-state"
role = "worker"
provider = "claude"
reads = ["state.json"]
next = "done"
"#,
            ),
            (
                "reserved artifact report.md",
                "res-report",
                r#"
name = "w"
[[stages]]
id = "res-report"
role = "worker"
provider = "claude"
writes = "report.md"
next = "done"
"#,
            ),
            (
                "reads nobody produces",
                "unproduced-read",
                r#"
name = "w"
[[stages]]
id = "unproduced-read"
role = "worker"
provider = "claude"
reads = ["ghost.md"]
next = "done"
"#,
            ),
            (
                "unknown provider",
                "bad-prov",
                r#"
name = "w"
[[stages]]
id = "bad-prov"
role = "worker"
provider = "gpt4"
next = "done"
"#,
            ),
            (
                "provider missing with no default",
                "no-def",
                r#"
name = "w"
[[stages]]
id = "no-def"
role = "wizard"
next = "done"
"#,
            ),
            (
                "unknown top-level key",
                "mystery_top",
                r#"
name = "w"
mystery_top = true
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
            (
                "unknown stage key",
                "mystery_stage",
                r#"
name = "w"
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
mystery_stage = 42
next = "done"
"#,
            ),
            (
                "zero max_cycles",
                "max_cycles",
                r#"
name = "w"
max_cycles = 0
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
            (
                "zero stage_timeout_secs",
                "stage_timeout_secs",
                r#"
name = "w"
stage_timeout_secs = 0
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
            (
                "zero stall_secs",
                "stall_secs",
                r#"
name = "w"
stall_secs = 0
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
            (
                "zero max_duration_secs",
                "max_duration_secs",
                r#"
name = "w"
max_duration_secs = 0
[[stages]]
id = "s1"
role = "worker"
provider = "claude"
next = "done"
"#,
            ),
        ];

        let defaults = RoleDefaults::new();
        for (rule, must_mention, toml_src) in cases {
            let errs =
                parse_workflow(toml_src, &defaults).expect_err(&format!("rule '{rule}' must fail"));
            let joined = errs.join("\n");
            assert!(
                joined.contains(must_mention),
                "rule '{rule}': expected error mentioning '{must_mention}', got:\n{joined}"
            );
        }
    }

    #[test]
    fn two_problems_are_both_reported() {
        let raw = r#"
name = "broken"
max_cycles = 0

[[stages]]
id = "first"
role = "worker"
provider = "unknown-cli"
reads = ["missing.md"]
next = "done"
"#;
        let errs = parse_workflow(raw, &RoleDefaults::new()).expect_err("must fail");
        let joined = errs.join("\n");
        assert!(errs.len() >= 2, "expected >=2 errors, got {errs:?}");
        assert!(
            joined.contains("max_cycles"),
            "missing max_cycles: {joined}"
        );
        assert!(
            joined.contains("unknown-cli"),
            "missing unknown-cli: {joined}"
        );
        assert!(
            joined.contains("missing.md"),
            "missing missing.md: {joined}"
        );
    }

    #[test]
    fn presets_validate_with_defaults() {
        let defaults = full_defaults();
        assert_eq!(PRESET_WORKFLOWS.len(), 4);
        assert_eq!(DEFAULT_ROLES.len(), 4);
        for (name, raw) in PRESET_WORKFLOWS {
            let wf = parse_workflow(raw, &defaults)
                .unwrap_or_else(|e| panic!("preset '{name}' failed validation: {e:?}"));
            assert_eq!(wf.name, *name);
            assert_eq!(wf.tool_stall_secs, 1200);
            assert!(raw.contains("tool_stall_secs = 1200"));
            for st in &wf.stages {
                if st.is_command() {
                    continue;
                }
                assert!(
                    DEFAULT_ROLES.iter().any(|(r, _)| *r == st.role),
                    "preset '{name}' references unknown default role '{}'",
                    st.role
                );
            }
            let worker_idx = wf
                .stages
                .iter()
                .position(|s| s.role == "worker")
                .unwrap_or_else(|| panic!("preset '{name}' missing worker stage"));
            let gate = wf
                .stages
                .get(worker_idx + 1)
                .unwrap_or_else(|| panic!("preset '{name}' missing gate stage after worker"));
            assert!(
                gate.is_command(),
                "preset '{name}' stage after worker must be a command gate"
            );
            assert_eq!(gate.id, "gate");
            assert_eq!(gate.writes.as_deref(), Some("gate.log"));
            assert_eq!(gate.on_fail.as_deref(), Some(&*wf.stages[worker_idx].id));
        }
        for (role, md) in DEFAULT_ROLES {
            assert!(!md.trim().is_empty(), "role '{role}' markdown is empty");
        }
    }

    #[test]
    fn preset_workflows_enable_autofix_gate_retries_1_and_lint_before_test_in_js() {
        let defaults = full_defaults();
        for wanted in [
            "worker-reviewer",
            "planner-worker-reviewer",
            "worker-reviewer-critic",
        ] {
            let raw = PRESET_WORKFLOWS
                .iter()
                .find(|(name, _)| *name == wanted)
                .map(|(_, raw)| *raw)
                .unwrap_or_else(|| panic!("missing preset '{wanted}'"));
            let wf = parse_workflow(raw, &defaults)
                .unwrap_or_else(|e| panic!("preset '{wanted}' failed validation: {e:?}"));
            let gate = wf
                .stages
                .iter()
                .find(|st| st.id == "gate")
                .unwrap_or_else(|| panic!("preset '{wanted}' missing gate stage"));
            assert_eq!(
                gate.autofix,
                AutofixMode::Auto,
                "preset '{wanted}' gate autofix"
            );
            assert_eq!(gate.gate_retries, 1, "preset '{wanted}' gate gate_retries");
            let command = gate.command.as_deref().expect("gate command");
            let js_start = command
                .find("elif [ -f package.json ]")
                .unwrap_or_else(|| panic!("preset '{wanted}' missing JS branch"));
            let js_end = command[js_start..]
                .find("elif [ -f go.mod ]")
                .map(|offset| js_start + offset)
                .unwrap_or(command.len());
            let js_branch = &command[js_start..js_end];
            let lint_idx = js_branch
                .find("$pm run lint")
                .unwrap_or_else(|| panic!("preset '{wanted}' missing JS lint step"));
            let build_idx = js_branch
                .find("$pm run build")
                .unwrap_or_else(|| panic!("preset '{wanted}' missing JS build step"));
            let test_idx = js_branch
                .find("$pm test")
                .unwrap_or_else(|| panic!("preset '{wanted}' missing JS test step"));
            assert!(
                lint_idx < test_idx,
                "preset '{wanted}' must run lint before test in JS branch"
            );
            assert!(
                build_idx < test_idx,
                "preset '{wanted}' must run build before test in JS branch"
            );
        }
    }

    #[test]
    fn presets_without_defaults_name_the_missing_role() {
        let empty = RoleDefaults::new();
        for (name, raw) in PRESET_WORKFLOWS {
            let errs = parse_workflow(raw, &empty)
                .expect_err(&format!("preset '{name}' without defaults must fail"));
            let joined = errs.join("\n");
            assert!(
                joined.contains("worker"),
                "preset '{name}' error should name missing role 'worker', got:\n{joined}"
            );
        }

        let mut partial = full_defaults();
        partial.remove("planner");
        let planner_raw = PRESET_WORKFLOWS
            .iter()
            .find(|(n, _)| *n == "planner-worker-reviewer")
            .unwrap()
            .1;
        let errs = parse_workflow(planner_raw, &partial).expect_err("missing planner must fail");
        assert!(
            errs.join("\n").contains("planner"),
            "expected 'planner' in error: {errs:?}"
        );
    }

    fn two_stage(name: &str, gate: &str) -> String {
        format!(
            r#"name = "{name}"
[[stages]]
id = "a"
role = "worker"
provider = "claude"
edits = true
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "critic.md"
verdict_gate = true
{gate}
"#
        )
    }

    const GATE_OK: &str = "on_pass = \"done\"\non_retry = \"a\"";

    fn errors(raw: &str) -> String {
        parse_workflow(raw, &RoleDefaults::new())
            .expect_err("must be rejected")
            .join("\n")
    }

    fn with_limits(limits: &str) -> String {
        two_stage("w", GATE_OK).replacen("name", &format!("{limits}\nname"), 1)
    }

    #[test]
    fn tool_stall_default_follows_stall_secs() {
        for (limits, expected) in [
            ("", 1200),
            ("stall_secs = 300", 1200),
            ("stall_secs = 1200", 1200),
            ("stall_secs = 3000", 3000),
            ("stall_secs = 600\ntool_stall_secs = 900", 900),
            ("stall_secs = 600\ntool_stall_secs = 600", 600),
            ("tool_stall_secs = 604800", 604800),
            ("stage_timeout_secs = 60\ntool_stall_secs = 1200", 1200),
        ] {
            let wf = parse_workflow(&with_limits(limits), &RoleDefaults::new())
                .unwrap_or_else(|e| panic!("{limits}: {e:?}"));
            assert_eq!(wf.tool_stall_secs, expected, "{limits}");
        }
    }

    #[test]
    fn tool_stall_invalid_values_are_rejected() {
        for limits in [
            "tool_stall_secs = 0",
            "tool_stall_secs = -1",
            "tool_stall_secs = \"1200\"",
            "tool_stall_secs = 604801",
        ] {
            let text = errors(&with_limits(limits));
            assert!(text.contains("tool_stall_secs"), "{limits}: {text}");
            assert!(!text.contains("menor que 'stall_secs'"), "{limits}: {text}");
        }
        let text = errors(&with_limits("stall_secs = 600\ntool_stall_secs = 599"));
        assert!(
            text.contains(
                "limite 'tool_stall_secs' (599) não pode ser menor que 'stall_secs' (600)"
            ),
            "{text}"
        );
        let text = errors(&with_limits("stall_secs = 0\ntool_stall_secs = 900"));
        assert!(!text.contains("tool_stall_secs"), "{text}");
    }

    #[test]
    fn gate_smoke_parses_and_rejects_invalid_mode_combinations() {
        let base = r#"
name = "smoke-wf"
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#;
        let parse = |smoke: &str| {
            let raw = format!("{base}\n{smoke}");
            parse_workflow(&raw, &RoleDefaults::new())
        };

        let wf = parse(
            r#"
[[gate.smoke]]
name = "binary"
cmd = "./app --help"
timeout = "2m"
fail_on_stderr = ["panicked"]
"#,
        )
        .expect("valid cmd smoke must parse");
        assert_eq!(wf.smoke_gates.len(), 1);
        assert_eq!(wf.smoke_gates[0].name, "binary");
        assert!(!wf.run_smoke);

        let wf = parse(
            r#"
[[gate.smoke]]
name = "service"
start_cmd = "./srv"
health_cmd = "curl -fsS http://127.0.0.1:1/"
ready_timeout = "5s"
health_interval = "100ms"
"#,
        )
        .expect("valid service smoke must parse");
        assert!(matches!(
            wf.smoke_gates[0].mode,
            smoke::SmokeMode::Service { .. }
        ));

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
            r#"
[[gate.smoke]]
name = "none"
"#,
        ] {
            let errs = parse(invalid).expect_err("invalid smoke combination must fail");
            assert!(errs.iter().any(|e| e.contains("gate.smoke")), "{errs:?}");
        }
    }

    #[test]
    fn workflow_name_is_safe_for_branches_and_paths() {
        assert!(parse_workflow(&two_stage("ok-1", GATE_OK), &RoleDefaults::new()).is_ok());
        for name in [
            "../x", "a/b", "a b", "-x", "x..y", "x.lock", "A", "á", "a\\nb",
        ] {
            assert!(errors(&two_stage(name, GATE_OK)).contains("name"), "{name}");
        }
        assert!(errors(&two_stage(&"x".repeat(49), GATE_OK)).contains("name"));
    }

    #[test]
    fn only_a_gate_approval_may_finish_and_retry_never_does() {
        let retry_done = two_stage("w", "on_pass = \"done\"\non_retry = \"done\"");
        assert!(errors(&retry_done).contains("on_retry"));
        let no_gate = "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nprovider = \"claude\"\nnext = \"done\"\n";
        assert!(errors(no_gate).contains("verdict_gate"));
    }

    #[test]
    fn a_cycle_that_only_follows_approvals_is_rejected() {
        // PASS would loop forever: only RETRY counts as a cycle.
        let raw = r#"name = "w"
[[stages]]
id = "a"
role = "critic"
provider = "claude"
writes = "a.md"
verdict_gate = true
on_pass = "b"
on_retry = "c"
[[stages]]
id = "b"
role = "worker"
provider = "claude"
next = "a"
[[stages]]
id = "c"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        assert!(errors(raw).contains("ciclo"));
    }

    #[test]
    fn artifact_and_role_names_are_plain() {
        for bad in [
            "a\\nb.md",
            "a b.md",
            "logs",
            "c1-review.md",
            "-x.md",
            "é.md",
        ] {
            let raw = two_stage("w", GATE_OK).replace("critic.md", bad);
            assert!(errors(&raw).contains("artefato"), "{bad}");
        }
        for bad in ["a b", "a\\nb", "-x", "á"] {
            let raw = two_stage("w", GATE_OK).replace("\"worker\"", &format!("\"{bad}\""));
            assert!(errors(&raw).contains("role"), "{bad}");
        }
    }

    #[test]
    fn limits_have_an_upper_bound() {
        for limit in [
            "max_cycles = 21",
            "stage_timeout_secs = 604801",
            "stall_secs = 9223372036854775807",
            "max_duration_secs = 604801",
        ] {
            let raw = two_stage("w", GATE_OK).replacen("name", &format!("{limit}\nname"), 1);
            let key = limit.split(' ').next().unwrap();
            assert!(errors(&raw).contains(key), "{limit}");
        }
    }

    #[test]
    fn model_without_provider_is_rejected_and_unresolved_keeps_missing_provider() {
        let missing_provider_for_model = r#"
name = "w"
[[stages]]
id = "a"
role = "worker"
model = "claude-sonnet-4"
edits = true
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        let errs = parse_workflow_unresolved(missing_provider_for_model).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("model") && e.contains("provider")),
            "expected error about model without provider, got: {errs:?}"
        );
        let errs2 = parse_workflow(missing_provider_for_model, &full_defaults()).unwrap_err();
        assert!(
            errs2
                .iter()
                .any(|e| e.contains("model") && e.contains("provider")),
            "expected parse_workflow error about model without provider, got: {errs2:?}"
        );

        let preset = PRESET_WORKFLOWS[0].1;
        let unresolved = parse_workflow_unresolved(preset).expect("preset parses unresolved");
        assert!(unresolved.stages.iter().all(|s| s.provider.is_none()));
    }

    #[test]
    fn workflow_refuses_preflight_section() {
        let raw = r#"
name = "w"
[preflight]
mode = "free"
[[stages]]
id = "a"
role = "worker"
provider = "claude"
edits = true
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        assert!(parse_workflow_unresolved(raw).is_err());
    }

    #[test]
    fn parse_model_choice_accepts_valid_and_rejects_invalid() {
        assert_eq!(
            parse_model_choice("claude"),
            Ok(ModelChoice {
                provider: Provider::Claude,
                model: None
            })
        );
        assert_eq!(
            parse_model_choice("agy:gemini-4-hydrogen"),
            Ok(ModelChoice {
                provider: Provider::Agy,
                model: Some("gemini-4-hydrogen".into())
            })
        );
        assert_eq!(
            parse_model_choice("pi:opencode-go/glm-5.3:high"),
            Ok(ModelChoice {
                provider: Provider::Pi,
                model: Some("opencode-go/glm-5.3:high".into())
            })
        );
        for bad in [
            "",
            ":model",
            "unknown",
            "claude:",
            "claude:-bad",
            "pi",
            "pi:glm-5.3",
        ] {
            assert!(parse_model_choice(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn role_default_and_cycle_escalation_roundtrip_toml_and_json() {
        let raw = r#"
provider = "claude"
model = "claude-sonnet-4"
fallback = ["agy:gemini-4-hydrogen", "opencode"]
escalate = [
  { from_cycle = 2, use = "pi:opencode-go/glm-5.3:high" },
]
"#;
        let def: RoleDefault = toml::from_str(raw).unwrap();
        assert_eq!(def.fallback.len(), 2);
        assert_eq!(def.escalate.len(), 1);
        assert_eq!(def.escalate[0].from_cycle, 2);
        let json = serde_json::to_string(&def).unwrap();
        let back: RoleDefault = serde_json::from_str(&json).unwrap();
        assert_eq!(back, def);

        let bad_esc: Result<CycleEscalation, _> =
            toml::from_str(r#"from_cycle = 2, use = "claude", extra = 1"#);
        assert!(bad_esc.is_err());
    }

    #[test]
    fn role_ladder_supplies_provider_without_an_explicit_one() {
        let def: RoleDefault =
            toml::from_str(r#"ladder = ["pi:opencode-go/glm-5.3", "claude:sonnet"]"#).unwrap();
        assert_eq!(def.provider, Provider::Pi);
        assert_eq!(def.model, None);
        assert_eq!(def.ladder.len(), 2);
        assert!(ladder_primary(&def.ladder).is_some());
        assert_eq!(ladder_escalations(&def.ladder)[0].from_cycle, 2);
    }

    #[test]
    fn command_stage_parses_and_allows_reads_from_command_writes() {
        let raw = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
reads = ["input.md", "gate.log"]
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "cargo test"
timeout_secs = 1500
writes = "gate.log"
edits = false
on_pass = "done"
on_fail = "implement"
"#;
        let wf = parse_workflow(raw, &RoleDefaults::new()).expect("valid command stage");
        assert!(!wf.stages[0].is_command());
        assert!(wf.stages[1].is_command());
        assert_eq!(wf.stages[1].role, "");
        assert_eq!(wf.stages[1].provider, None);
        assert_eq!(wf.stages[1].command.as_deref(), Some("cargo test"));
        assert_eq!(wf.stages[1].timeout_secs, Some(1500));
        assert_eq!(wf.stages[1].writes.as_deref(), Some("gate.log"));
        assert_eq!(wf.stages[1].on_pass.as_deref(), Some("done"));
        assert_eq!(wf.stages[1].on_fail.as_deref(), Some("implement"));
    }

    #[test]
    fn command_stage_and_timeout_and_on_fail_rules() {
        let too_long = "x".repeat(MAX_COMMAND_BYTES + 1);
        let long_cmd = format!(
            "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"{too_long}\"\non_pass = \"done\"\non_fail = \"g\"\n"
        );
        assert!(errors(&long_cmd).contains("4096"));

        let cases: &[(&str, &str)] = &[
            (
                "empty command",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"   \"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "command with role",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nrole = \"worker\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "command with provider",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nprovider = \"claude\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "command with next",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nnext = \"done\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "command with fallback",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nfallback = [\"claude\"]\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "command with escalate",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nescalate = [{ from_cycle = 2, use = \"claude\" }]\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "command missing on_pass",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\non_fail = \"g\"\n",
            ),
            (
                "command missing on_fail",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\non_pass = \"done\"\n",
            ),
            (
                "command on_fail = done",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\non_pass = \"done\"\non_fail = \"done\"\n",
            ),
            (
                "llm stage with on_fail",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nprovider = \"claude\"\nnext = \"done\"\non_fail = \"a\"\n",
            ),
            (
                "timeout_secs zero",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\ntimeout_secs = 0\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "timeout_secs over limit",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\ntimeout_secs = 604801\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "cycle via command on_pass without on_fail",
                "name = \"w\"\n[[stages]]\nid = \"a\"\ncommand = \"true\"\non_pass = \"b\"\non_fail = \"done_gate\"\n[[stages]]\nid = \"b\"\nrole = \"worker\"\nprovider = \"claude\"\nnext = \"a\"\n[[stages]]\nid = \"done_gate\"\ncommand = \"true\"\non_pass = \"done\"\non_fail = \"a\"\n",
            ),
        ];
        for (label, raw) in cases {
            assert!(
                parse_workflow(raw, &RoleDefaults::new()).is_err(),
                "expected '{label}' to fail"
            );
        }
    }

    #[test]
    fn workflow_fallback_and_escalate_rules_and_helpers() {
        let valid = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
escalate = [
  { from_cycle = 3, use = "claude:claude-sonnet-5-5" },
  { from_cycle = 2, use = "agy:gemini-4-hydrogen-medium" },
]
edits = true
next = "audit"

[[stages]]
id = "audit"
role = "critic"
provider = "claude"
fallback = ["agy:gemini-4-hydrogen", "pi:opencode-go/glm-5.3:high"]
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let unres = parse_workflow_unresolved(valid).expect("escalate without provider is valid");
        assert_eq!(unres.stages[0].escalate[0].from_cycle, 2);
        assert_eq!(unres.stages[0].escalate[1].from_cycle, 3);
        assert_eq!(unres.stages[1].fallback.len(), 2);

        let wf = parse_workflow(valid, &full_defaults()).unwrap();
        let audit_choices = wf.stages[1].primary_and_escalate_choices();
        assert_eq!(audit_choices.len(), 1);
        assert_eq!(audit_choices[0].provider, Provider::Claude);
        assert_eq!(wf.stages[1].fallback_choices().len(), 2);

        // fallback without provider in workflow is rejected
        let fb_no_prov = r#"
name = "w"
[[stages]]
id = "a"
role = "worker"
fallback = ["claude"]
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        assert!(parse_workflow(fb_no_prov, &full_defaults()).is_err());

        // > 5 fallbacks rejected
        let too_many_fb = r#"
name = "w"
[[stages]]
id = "a"
role = "worker"
provider = "claude"
fallback = ["claude", "agy", "opencode", "claude:a", "agy:b", "opencode:c"]
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        assert!(parse_workflow_unresolved(too_many_fb).is_err());

        // from_cycle < 2 and duplicate from_cycle rejected
        let bad_cycle = r#"
name = "w"
[[stages]]
id = "a"
role = "worker"
escalate = [{ from_cycle = 1, use = "claude" }]
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        assert!(parse_workflow_unresolved(bad_cycle).is_err());

        let dup_cycle = r#"
name = "w"
[[stages]]
id = "a"
role = "worker"
escalate = [
  { from_cycle = 2, use = "claude" },
  { from_cycle = 2, use = "agy" },
]
next = "b"
[[stages]]
id = "b"
role = "critic"
provider = "claude"
writes = "c.md"
verdict_gate = true
on_pass = "done"
on_retry = "a"
"#;
        assert!(parse_workflow_unresolved(dup_cycle).is_err());
    }

    #[test]
    fn command_stage_max_output_bytes_and_gate_retries_rules() {
        let valid = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "cargo test"
max_output_bytes = 1024
gate_retries = 0
on_pass = "gate2"
on_fail = "implement"

[[stages]]
id = "gate2"
command = "cargo clippy"
max_output_bytes = 65536
gate_retries = 10
on_pass = "done"
on_fail = "implement"
"#;
        let wf = parse_workflow(valid, &RoleDefaults::new()).expect("valid bounds should parse");
        assert_eq!(wf.stages[0].max_output_bytes, None);
        assert_eq!(wf.stages[0].gate_retries, 0);
        assert_eq!(wf.stages[1].max_output_bytes, Some(1024));
        assert_eq!(wf.stages[1].gate_retries, 0);
        assert_eq!(wf.stages[2].max_output_bytes, Some(65536));
        assert_eq!(wf.stages[2].gate_retries, 10);

        let default_cmd = r#"
name = "w"
[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#;
        let wf_def = parse_workflow(default_cmd, &RoleDefaults::new()).unwrap();
        assert_eq!(wf_def.stages[0].max_output_bytes, None);
        assert_eq!(wf_def.stages[0].gate_retries, 0);

        // Serialization skips default values (None / 0)
        let json = serde_json::to_string(&wf_def.stages[0]).unwrap();
        assert!(!json.contains("max_output_bytes"));
        assert!(!json.contains("gate_retries"));

        let invalid_cases: &[(&str, &str)] = &[
            (
                "max_output_bytes on llm stage",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nprovider = \"claude\"\nmax_output_bytes = 4096\nnext = \"done\"\n",
            ),
            (
                "gate_retries on llm stage",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nprovider = \"claude\"\ngate_retries = 2\nnext = \"done\"\n",
            ),
            (
                "max_output_bytes below 1024",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nmax_output_bytes = 1023\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "max_output_bytes above 65536",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nmax_output_bytes = 65537\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "max_output_bytes wrong type",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nmax_output_bytes = \"4096\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "gate_retries negative",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\ngate_retries = -1\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "gate_retries above 10",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\ngate_retries = 11\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "gate_retries wrong type",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\ngate_retries = \"2\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
        ];

        for (label, raw) in invalid_cases {
            assert!(
                parse_workflow(raw, &RoleDefaults::new()).is_err(),
                "expected '{label}' to fail"
            );
        }
    }

    #[test]
    fn gate_checks_mode_expect_fail_and_template_roundtrip() {
        let raw = r#"
name = "multi-gate"
[[stages]]
id = "implement"
role = "worker"
edits = true
next = "checks"

[[stages]]
id = "checks"
checks = ["cargo build", "cargo test"]
gate_mode = "collect_all"
expect_fail = true
writes = "checks.log"
on_pass = "done"
on_fail = "implement"
"#;
        let wf = parse_workflow(raw, &full_defaults()).unwrap();
        assert!(wf.stages[1].is_command());
        assert_eq!(wf.stages[1].checks, vec!["cargo build", "cargo test"]);
        assert_eq!(wf.stages[1].gate_mode, GateMode::CollectAll);
        assert!(wf.stages[1].expect_fail);

        // Mutual exclusivity and gate-only fields
        for bad in [
            "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"a\"\nchecks = [\"b\"]\non_pass = \"done\"\non_fail = \"g\"\n",
            "name = \"w\"\n[[stages]]\nid = \"g\"\nchecks = []\non_pass = \"done\"\non_fail = \"g\"\n",
            "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\ngate_mode = \"collect_all\"\nnext = \"done\"\n",
            "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nexpect_fail = true\nnext = \"done\"\n",
        ] {
            assert!(parse_workflow_unresolved(bad).is_err(), "should fail: {bad}");
        }

        // GateTemplate roundtrip
        let tpl = GateTemplate {
            name: "rust-standard-gate".into(),
            description: "Build, testes e clippy".into(),
            gate_mode: GateMode::CollectAll,
            expect_fail: false,
            checks: vec!["cargo build".into(), "cargo test".into()],
            timeout_secs: Some(600),
            writes: Some("gate.log".into()),
        };
        let serialized = serialize_gate_template(&tpl).unwrap();
        let parsed = parse_gate_template(&serialized).unwrap();
        assert_eq!(parsed, tpl);
    }

    #[test]
    fn validate_loop_for_tui_distinguishes_errors_and_warnings() {
        let mut roles = BTreeMap::new();
        roles.insert("worker".into(), "You are worker.".into());
        roles.insert("planner".into(), "You are planner.".into());
        roles.insert(
            "reviewer".into(),
            "You are reviewer.\nVERDICT: PASS / VERDICT: RETRY".into(),
        );
        roles.insert(
            "no-verdict".into(),
            "You are reviewer without marker.".into(),
        );

        // Blocking errors
        let blocking_cases = [
            (
                "unknown role",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"ghost\"\nnext = \"b\"\n[[stages]]\nid = \"b\"\nrole = \"reviewer\"\nwrites = \"r.md\"\nverdict_gate = true\non_pass = \"done\"\non_retry = \"a\"\n",
            ),
            (
                "invalid target",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nnext = \"missing\"\n",
            ),
            (
                "verdict_gate without on_retry",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"reviewer\"\nwrites = \"r.md\"\nverdict_gate = true\non_pass = \"done\"\n",
            ),
            (
                "no path to done",
                "name = \"w\"\n[[stages]]\nid = \"a\"\nrole = \"worker\"\nnext = \"b\"\n[[stages]]\nid = \"b\"\nrole = \"worker\"\nnext = \"a\"\n",
            ),
            (
                "max_cycles < 1",
                "name = \"w\"\nmax_cycles = 0\n[[stages]]\nid = \"a\"\nrole = \"reviewer\"\nwrites = \"r.md\"\nverdict_gate = true\non_pass = \"done\"\non_retry = \"a\"\n",
            ),
            (
                "stall_secs > stage_timeout_secs",
                "name = \"w\"\nstage_timeout_secs = 60\nstall_secs = 120\n[[stages]]\nid = \"a\"\nrole = \"reviewer\"\nwrites = \"r.md\"\nverdict_gate = true\non_pass = \"done\"\non_retry = \"a\"\n",
            ),
            (
                "stage.timeout_secs > max_duration_secs",
                "name = \"w\"\nmax_duration_secs = 100\n[[stages]]\nid = \"a\"\nrole = \"reviewer\"\ntimeout_secs = 200\nwrites = \"r.md\"\nverdict_gate = true\non_pass = \"done\"\non_retry = \"a\"\n",
            ),
        ];
        for (label, raw) in blocking_cases {
            let rep = validate_loop_for_tui(raw, &roles, false);
            assert!(
                !rep.errors.is_empty(),
                "expected blocking error for '{label}'"
            );
        }

        // Non-blocking warnings (with zero blocking errors)
        let warn_raw = r#"
name = "warn-loop"
[[stages]]
id = "plan"
role = "planner"
edits = false
reads = ["review.md"]
writes = "plan.md"
next = "implement"

[[stages]]
id = "implement"
role = "worker"
edits = true
reads = ["plan.md", "review.md"]
writes = "notes.md"
next = "gate"

[[stages]]
id = "gate"
checks = ["cargo test"]
writes = "gate.log"
on_pass = "review"
on_fail = "implement"

[[stages]]
id = "review"
role = "no-verdict"
reads = ["input.md", "current.diff", "plan.md", "gate.log", "notes.md"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let rep = validate_loop_for_tui(warn_raw, &roles, true);
        assert!(rep.errors.is_empty(), "unexpected errors: {:?}", rep.errors);
        let codes: Vec<&str> = rep.warnings.iter().map(|w| w.code.as_str()).collect();
        assert!(codes.contains(&"reads_future_artifact"), "codes: {codes:?}");
        assert!(
            codes.contains(&"missing_verdict_marker"),
            "codes: {codes:?}"
        );
        assert!(
            codes.contains(&"reviewer_context_isolation"),
            "codes: {codes:?}"
        );
        assert!(
            codes.contains(&"pending_repo_confirmation"),
            "codes: {codes:?}"
        );

        // Only worker/edits=true artifact triggers reviewer_context_isolation, not plan.md or gate.log
        let isolation_warnings: Vec<_> = rep
            .warnings
            .iter()
            .filter(|w| w.code == "reviewer_context_isolation")
            .collect();
        assert_eq!(isolation_warnings.len(), 1);
        assert!(isolation_warnings[0].message.contains("notes.md"));
    }

    #[test]
    fn inject_gate_cmds_updates_command_and_checks_gates_and_dedups() {
        let raw = r#"
name = "gate-test"
max_cycles = 2

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "cargo test --lib"
on_pass = "done"
on_fail = "implement"
"#;
        let mut wf = parse_workflow(raw, &RoleDefaults::default()).unwrap();

        assert!(wf.inject_gate_cmds(&[
            "cargo test --lib".to_string(),
            "cargo test --test api".to_string(),
            "   ".to_string(),
        ]));
        assert_eq!(wf.stages[1].command, None);
        assert_eq!(
            wf.stages[1].checks,
            vec![
                "cargo test --lib".to_string(),
                "cargo test --test api".to_string(),
            ]
        );

        let no_gate_raw = r#"
name = "no-gate"
max_cycles = 1

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let mut wf_ng = parse_workflow(no_gate_raw, &RoleDefaults::default()).unwrap();
        assert!(!wf_ng.inject_gate_cmds(&["cargo test".to_string()]));
    }

    #[test]
    fn validate_loop_for_tui_allows_cycle_feedback_artifacts() {
        let mut roles = BTreeMap::new();
        for r in ["planner", "worker", "reviewer", "critic"] {
            roles.insert(r.to_string(), "VERDICT: PASS\nVERDICT: RETRY\n".to_string());
        }

        for (name, raw) in PRESET_WORKFLOWS {
            let rep = validate_loop_for_tui(raw, &roles, false);
            assert!(rep.errors.is_empty(), "errors on {name}: {:?}", rep.errors);
            assert!(
                !rep.warnings
                    .iter()
                    .any(|w| w.code == "reads_future_artifact"),
                "unexpected reads_future_artifact on {name}: {:?}",
                rep.warnings
            );
        }

        // With max_cycles = 1, there is no subsequent cycle, so reading a future artifact warns.
        let single_cycle = r#"
name = "single-cycle"
max_cycles = 1

[[stages]]
id = "implement"
role = "worker"
reads = ["review.md"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
reads = ["current.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let rep_single = validate_loop_for_tui(single_cycle, &roles, false);
        assert!(
            rep_single
                .warnings
                .iter()
                .any(|w| w.code == "reads_future_artifact"),
            "expected reads_future_artifact when max_cycles=1: {:?}",
            rep_single.warnings
        );
    }

    #[test]
    fn parses_model_timeout_tool_cap_and_extension_slice() {
        let raw = r#"
name = "budget"
model_timeout = "30m"
tool_timeout_cap = "60m"
tool_extension_slice = "5m"
max_duration_secs = 7200

[[stages]]
id = "watch"
role = "worker"
next = "gate"
model_timeout = "20m"
tool_timeout_cap = "40m"
tool_extension_slice = "2m"

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#;
        let wf = parse_workflow(raw, &full_defaults()).unwrap();
        assert_eq!(wf.stage_timeout_secs, 1800);
        assert_eq!(wf.tool_timeout_cap_secs, Some(3600));
        assert_eq!(wf.tool_extension_slice_secs, Some(300));
        let watch = wf.stage_timeouts.get("watch").expect("stage override");
        assert_eq!(watch.model_timeout_secs, Some(1200));
        assert_eq!(watch.tool_timeout_cap_secs, Some(2400));
        assert_eq!(watch.tool_extension_slice_secs, Some(120));
        assert_eq!(wf.stages[0].timeout_secs, Some(1200));
    }

    #[test]
    fn stage_timeout_secs_alias_still_works() {
        let raw = r#"
name = "legacy"
stage_timeout_secs = 900

[[stages]]
id = "gate"
command = "true"
timeout_secs = 600
on_pass = "done"
on_fail = "gate"
"#;
        let wf = parse_workflow(raw, &full_defaults()).unwrap();
        assert_eq!(wf.stage_timeout_secs, 900);
        assert_eq!(wf.stages[0].timeout_secs, Some(600));
        assert!(wf.stage_timeouts.is_empty());
    }

    #[test]
    fn rejects_conflicting_or_incoherent_timeouts() {
        let cases = [
            (
                "model + stage alias",
                "name = \"w\"\nmodel_timeout = 60\nstage_timeout_secs = 60\n[[stages]]\nid = \"g\"\ncommand = \"true\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "cap below model",
                "name = \"w\"\nmodel_timeout = 120\ntool_timeout_cap = 60\n[[stages]]\nid = \"g\"\ncommand = \"true\"\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
            (
                "stage model + timeout alias",
                "name = \"w\"\n[[stages]]\nid = \"g\"\ncommand = \"true\"\nmodel_timeout = 60\ntimeout_secs = 60\non_pass = \"done\"\non_fail = \"g\"\n",
            ),
        ];
        for (name, raw) in cases {
            let errs = parse_workflow(raw, &full_defaults()).unwrap_err();
            assert!(!errs.is_empty(), "{name} should be rejected");
        }
    }

    #[test]
    fn ladder_compiles_to_primary_and_cycle_escalations() {
        let raw = two_stage("w", GATE_OK).replacen(
            "provider = \"claude\"\nedits = true",
            "ladder = [\"pi:opencode-go/cheap-model\", \"pi:opencode-go/mid-model\", \"claude:sonnet\"]\nedits = true",
            1,
        );
        let wf = parse_workflow(&raw, &RoleDefaults::new()).expect("ladder should compile");
        let stage = &wf.stages[0];
        assert_eq!(stage.provider, Some(Provider::Pi));
        assert_eq!(stage.model.as_deref(), Some("opencode-go/cheap-model"));
        assert_eq!(stage.escalate.len(), 2);
        assert_eq!(stage.escalate[0].from_cycle, 2);
        assert_eq!(
            stage.escalate[0].choice.display(),
            "pi:opencode-go/mid-model"
        );
        assert_eq!(stage.escalate[1].from_cycle, 3);
        assert_eq!(stage.escalate[1].choice.display(), "claude:sonnet");

        // The compiled form survives the frozen-config round-trip.
        let json = serde_json::to_string(&wf).unwrap();
        let back: Workflow = serde_json::from_str(&json).unwrap();
        assert_eq!(back.stages[0].escalate.len(), 2);
        assert_eq!(
            back.stages[0].model.as_deref(),
            Some("opencode-go/cheap-model")
        );
    }

    #[test]
    fn ladder_and_escalate_are_mutually_exclusive() {
        let raw = two_stage("w", GATE_OK).replacen(
            "provider = \"claude\"\nedits = true",
            "ladder = [\"pi:cheap-model\", \"claude:sonnet\"]\nescalate = [{ from_cycle = 2, use = \"claude:sonnet\" }]\nedits = true",
            1,
        );
        let errs = errors(&raw);
        assert!(
            errs.contains("ladder") && errs.contains("escalate"),
            "{errs}"
        );
    }

    #[test]
    fn effective_stage_timeouts_widen_with_expected_build() {
        let raw = r#"
name = "budget"
model_timeout = "30m"
tool_timeout_cap = "60m"
tool_extension_slice = "5m"
max_duration_secs = 7200

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#;
        let wf = parse_workflow(raw, &RoleDefaults::new()).unwrap();
        let base = wf.effective_stage_timeouts("gate", None);
        assert_eq!(base.model_timeout_secs, 1800);
        assert_eq!(base.tool_timeout_cap_secs, 3600);
        assert_eq!(base.tool_extension_slice_secs, 300);
        assert_eq!(base.max_duration_secs, 7200);

        let widened = wf.effective_stage_timeouts("gate", Some(5400));
        assert_eq!(widened.tool_timeout_cap_secs, 5400);
        assert_eq!(widened.max_duration_secs, 10_800);

        let smaller = wf.effective_stage_timeouts("gate", Some(600));
        assert_eq!(smaller.tool_timeout_cap_secs, 3600);
        assert_eq!(smaller.max_duration_secs, 7200);
    }
    #[test]
    fn diff_only_validation_rejects_command_edits_and_missing_writes() {
        let mut defaults = RoleDefaults::new();
        defaults.insert(
            "reviewer".to_string(),
            RoleDefault {
                provider: Provider::Claude,
                model: Some("test-model".to_string()),
                fallback: Vec::new(),
                escalate: Vec::new(),
                ladder: Vec::new(),
            },
        );

        let gate = r#"
name = "w"
[[stages]]
id = "gate"
command = "true"
diff_only = true
writes = "gate.log"
on_pass = "done"
on_fail = "gate"
"#;
        let errs = parse_workflow(gate, &defaults).unwrap_err().join("\n");
        assert!(errs.contains("diff_only"), "{errs}");

        let edits = r#"
name = "w"
[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
edits = true
diff_only = true
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#;
        let errs = parse_workflow(edits, &defaults).unwrap_err().join("\n");
        assert!(
            errs.contains("diff_only") && errs.contains("edits"),
            "{errs}"
        );

        let no_writes = r#"
name = "w"
[[stages]]
id = "review"
role = "reviewer"
diff_only = true
next = "review"
"#;
        let errs = parse_workflow(no_writes, &defaults).unwrap_err().join("\n");
        assert!(
            errs.contains("diff_only") && errs.contains("writes"),
            "{errs}"
        );

        let valid = r#"
name = "w"
[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
diff_only = true
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#;
        let wf = parse_workflow(valid, &defaults).expect("valid diff_only stage");
        assert!(wf.stages[0].diff_only);
    }

    #[test]
    fn autofix_parses_false_true_and_command_and_rejects_llm_or_empty() {
        let workflow = |autofix_line: &str| {
            format!(
                r#"name = "w"
[[stages]]
id = "gate"
command = "true"
{autofix_line}
on_pass = "done"
on_fail = "gate"
"#
            )
        };

        let omitted = parse_workflow(&workflow(""), &RoleDefaults::new()).unwrap();
        assert_eq!(omitted.stages[0].autofix, AutofixMode::Off);

        let off = parse_workflow(&workflow("autofix = false"), &RoleDefaults::new()).unwrap();
        assert_eq!(off.stages[0].autofix, AutofixMode::Off);

        let auto = parse_workflow(&workflow("autofix = true"), &RoleDefaults::new()).unwrap();
        assert_eq!(auto.stages[0].autofix, AutofixMode::Auto);

        let cmd = parse_workflow(
            &workflow(r#"autofix = "cargo fmt --all""#),
            &RoleDefaults::new(),
        )
        .unwrap();
        assert_eq!(
            cmd.stages[0].autofix,
            AutofixMode::Command("cargo fmt --all".to_string())
        );

        let json = serde_json::to_string(&cmd.stages[0]).unwrap();
        assert!(json.contains(r#""autofix":"cargo fmt --all""#));
        let json_default = serde_json::to_string(&off.stages[0]).unwrap();
        assert!(!json_default.contains("autofix"));

        let llm = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
autofix = true
edits = true
next = "done"
"#;
        let errs = parse_workflow(llm, &RoleDefaults::new()).unwrap_err();
        assert!(errs.join("\n").contains("autofix"), "{errs:?}");

        let too_long = format!("autofix = \"{}\"", "x".repeat(MAX_COMMAND_BYTES + 1));
        let invalid = [
            workflow("autofix = \"\""),
            workflow(r#"autofix = "   ""#),
            workflow("autofix = 1"),
            workflow(&too_long),
        ];
        for raw in invalid {
            assert!(
                parse_workflow(&raw, &RoleDefaults::new()).is_err(),
                "expected invalid autofix to fail: {raw}"
            );
        }

        let nul = workflow("autofix = \"a\\u0000b\"");
        assert!(parse_workflow(&nul, &RoleDefaults::new()).is_err());

        let direct: AutofixMode = serde_json::from_str("true").unwrap();
        assert_eq!(direct, AutofixMode::Auto);
        let direct: AutofixMode = serde_json::from_str("false").unwrap();
        assert_eq!(direct, AutofixMode::Off);
        let direct: AutofixMode = serde_json::from_str("\"ruff format\"").unwrap();
        assert_eq!(direct, AutofixMode::Command("ruff format".to_string()));
        assert!(serde_json::from_str::<AutofixMode>("\"\"").is_err());
        assert!(serde_json::from_str::<AutofixMode>("1").is_err());
    }

    #[test]
    fn on_escalate_and_when_validation_rejects_cycles_done_target_and_first_stage_when() {
        let base = |extra: &str| {
            format!(
                r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "review"
[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
{extra}
[[stages]]
id = "critic"
role = "critic"
provider = "claude"
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#
            )
        };
        let defaults = RoleDefaults::new();

        let err = parse_workflow(&base("on_escalate = \"done\""), &defaults).unwrap_err();
        assert!(err.join("\n").contains("on_escalate"), "{err:?}");

        let err = parse_workflow(&base("on_escalate = \"review\""), &defaults).unwrap_err();
        assert!(err.join("\n").contains("própria etapa"), "{err:?}");

        let non_gate = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
next = "done"
on_escalate = "other"
[[stages]]
id = "other"
role = "reviewer"
provider = "claude"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let err = parse_workflow(non_gate, &defaults).unwrap_err();
        assert!(err.join("\n").contains("on_escalate"), "{err:?}");

        let cycle = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "review"
[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
on_escalate = "critic"
[[stages]]
id = "critic"
role = "critic"
provider = "claude"
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
on_escalate = "review"
"#;
        let err = parse_workflow(cycle, &defaults).unwrap_err();
        assert!(err.join("\n").contains("ciclo"), "{err:?}");

        let first_when = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
next = "done"
[stages.when]
on_low_confidence = true
"#;
        let err = parse_workflow(first_when, &defaults).unwrap_err();
        assert!(err.join("\n").contains("primeiro estágio"), "{err:?}");

        let empty_when = r#"
name = "w"
[[stages]]
id = "implement"
role = "worker"
provider = "claude"
next = "review"
[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
[stages.when]
paths = []
"#;
        let err = parse_workflow(empty_when, &defaults).unwrap_err();
        assert!(err.join("\n").contains("gatilho"), "{err:?}");

        let raw = PRESET_WORKFLOWS
            .iter()
            .find(|(name, _)| *name == "worker-reviewer-critic")
            .map(|(_, raw)| *raw)
            .expect("preset");
        let wf = parse_workflow(raw, &full_defaults()).expect("preset parses");
        let review = wf.stages.iter().find(|s| s.id == "review").unwrap();
        assert!(review.diff_only);
        assert_eq!(review.on_escalate.as_deref(), Some("critic"));
        let critic = wf.stages.iter().find(|s| s.id == "critic").unwrap();
        assert_eq!(
            critic.when,
            Some(StageCondition {
                on_low_confidence: true,
                on_truncated_diff: true,
                paths: Vec::new(),
                min_diff_lines: Some(400),
                min_diff_files: Some(10),
            })
        );
    }
    #[test]
    fn warn_stall_secs_rejects_explicit_ge_stall_but_disables_inherited_for_legacy_workflows() {
        let base = |limits: &str| {
            format!(
                "name = \"w\"\n{limits}\n[[stages]]\nid = \"a\"\ncommand = \"true\"\non_pass = \"done\"\non_fail = \"a\"\n"
            )
        };
        let explicit = parse_workflow(
            &base("stall_secs = 60\nwarn_stall_secs = 60"),
            &RoleDefaults::new(),
        );
        let errs = explicit.expect_err("explicit warn_stall_secs >= stall_secs must fail");
        assert!(
            errs.iter().any(|e| e.contains("warn_stall_secs")),
            "{errs:?}"
        );

        let legacy =
            parse_workflow(&base("stall_secs = 60"), &RoleDefaults::new()).expect("legacy parses");
        assert_eq!(legacy.warn_stall_secs, None);
        assert_eq!(effective_warn_stall_secs(&legacy, 300), 0);

        let long =
            parse_workflow(&base("stall_secs = 600"), &RoleDefaults::new()).expect("long parses");
        assert_eq!(long.warn_stall_secs, None);
        assert_eq!(effective_warn_stall_secs(&long, 300), 300);

        let explicit_ok = parse_workflow(
            &base("stall_secs = 600\nwarn_stall_secs = 300"),
            &RoleDefaults::new(),
        )
        .expect("explicit below stall parses");
        assert_eq!(explicit_ok.warn_stall_secs, Some(300));
        assert_eq!(effective_warn_stall_secs(&explicit_ok, 300), 300);

        let disabled = parse_workflow(
            &base("stall_secs = 60\nwarn_stall_secs = 0"),
            &RoleDefaults::new(),
        )
        .expect("explicit zero disables");
        assert_eq!(disabled.warn_stall_secs, Some(0));
        assert_eq!(effective_warn_stall_secs(&disabled, 300), 0);
    }

    #[test]
    fn budget_fields_and_cycle_diff_validation() {
        let defaults = RoleDefaults::new();
        let valid = r#"
name = "budget-wf"
max_cycles = 3
max_turns = 20
max_tokens = 100000
max_cost_usd = 1.5

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
max_turns = 8
max_tokens = 50000
max_cost_usd = 0.75
reads = ["input.md"]
next = "review"

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
reads = ["input.md", "current.diff", "cycle.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;
        let wf = parse_workflow(valid, &defaults).expect("valid budget + cycle.diff parses");
        assert_eq!(wf.max_turns, Some(20));
        assert_eq!(wf.max_tokens, Some(100_000));
        assert_eq!(wf.max_cost_usd, Some(1.5));
        assert_eq!(wf.stages[0].max_turns, Some(8));
        assert_eq!(wf.stages[0].max_tokens, Some(50_000));
        assert_eq!(wf.stages[0].max_cost_usd, Some(0.75));
        assert!(wf.stages[1].reads.contains(&"cycle.diff".to_string()));

        // Zero / negative / NaN budgets rejected.
        for bad in [
            "max_turns = 0",
            "max_tokens = 0",
            "max_cost_usd = 0.0",
            "max_cost_usd = -1.0",
            "max_cost_usd = nan",
            "max_cost_usd = inf",
        ] {
            let toml = format!(
                "name = \"bad\"\n{bad}\n[[stages]]\nid = \"w\"\nrole = \"worker\"\nprovider = \"claude\"\nnext = \"done\"\n"
            );
            assert!(
                parse_workflow(&toml, &defaults).is_err(),
                "expected err for {bad}"
            );
        }

        // Budgets on command stages rejected.
        for bad_stage in ["max_turns = 1", "max_tokens = 10", "max_cost_usd = 0.5"] {
            let toml = format!(
                "name = \"cmd-budget\"\n[[stages]]\nid = \"gate\"\ncommand = \"true\"\n{bad_stage}\non_pass = \"done\"\non_fail = \"gate\"\n"
            );
            let errs = parse_workflow(&toml, &defaults).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.contains("gate") || e.contains("max_")),
                "for {bad_stage}: {errs:?}"
            );
        }

        // cycle.diff forbidden in writes.
        let write_cycle = r#"
name = "w-cycle"
[[stages]]
id = "w"
role = "worker"
provider = "claude"
writes = "cycle.diff"
next = "done"
"#;
        let errs = parse_workflow(write_cycle, &defaults).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("reservado")), "{errs:?}");

        // cycle.diff forbidden in diff_only = true stages.
        let diff_only_cycle = r#"
name = "d-cycle"
[[stages]]
id = "r"
role = "reviewer"
provider = "claude"
diff_only = true
reads = ["input.md", "cycle.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "r"
"#;
        let errs = parse_workflow(diff_only_cycle, &defaults).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("diff_only") && e.contains("cycle.diff")),
            "{errs:?}"
        );
    }
}
