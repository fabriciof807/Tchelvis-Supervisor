//! Infrastructure failure classification, pause latches, and dispatch preflight.
//!
//! A run must not be marked as a failed ticket when the provider is out of credentials, the disk
//! is full, or the sandbox cannot start: those conditions are external to the ticket and resolve
//! themselves once an operator fixes the environment. This module is the single place that
//! recognizes those signals so the engine can end such runs as `PAUSED` and the CLI can suspend
//! further dispatches through a latch in `orch.db`.

use crate::loops::disk::{format_bytes_human, DiskLowError, DiskSpaceProbe};
use crate::loops::state::RunState;
use crate::loops::workflow::{Provider, Workflow};
use std::collections::BTreeSet;
use std::path::Path;

/// How much disk a run is assumed to need when there is no history to average.
///
/// Conservative on purpose: a false "enough space" check turns into a failed run, while a false
/// "low space" only delays the next wave until someone frees room.
pub const DEFAULT_DISK_PER_RUN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The command that clears latches and retakes paused runs.
pub const RESUME_ALL_PAUSED: &str = "tchelvis loop resume --all-paused";

/// What kind of external trouble the run hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfraSignal {
    /// Provider credential revoked, expired, or missing.
    Auth,
    /// Provider quota or rate limit exhausted.
    Quota,
    /// Local disk full or below the configured floor (`ENOSPC`, `DISK_LOW`).
    DiskLow,
    /// `bwrap`/sandbox mount or execution failure.
    Sandbox,
    /// Network unavailable while a model stage was running.
    Network,
    /// A `PAUSED` run whose reason does not match a more specific signal.
    Unknown,
}

impl InfraSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Quota => "quota",
            Self::DiskLow => "disk_low",
            Self::Sandbox => "sandbox",
            Self::Network => "network",
            Self::Unknown => "infra",
        }
    }

    /// Local problems are not worth a model fallback: the fallback would hit the same wall.
    pub fn pauses_before_fallback(self) -> bool {
        matches!(self, Self::DiskLow | Self::Sandbox)
    }

    fn scope(self, provider: Option<Provider>) -> String {
        match self {
            Self::Auth | Self::Quota => provider
                .map(provider_scope)
                .unwrap_or_else(|| global_scope().to_string()),
            _ => global_scope().to_string(),
        }
    }
}

pub fn global_scope() -> &'static str {
    "global"
}

pub fn provider_scope(provider: Provider) -> String {
    format!("provider:{}", provider.as_str())
}

/// A classified infrastructure failure, including the latch scope it should open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfraPause {
    pub signal: InfraSignal,
    pub scope: String,
    pub provider: Option<String>,
    pub reason: String,
}

impl InfraPause {
    pub fn new(signal: InfraSignal, provider: Option<Provider>, reason: impl Into<String>) -> Self {
        Self {
            signal,
            scope: signal.scope(provider),
            provider: provider.map(|p| p.as_str().to_string()),
            reason: reason.into(),
        }
    }
}

/// A row of `infra_pauses`: an active latch that suspends dispatches in one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseLatch {
    pub scope: String,
    pub reason: String,
    pub provider: Option<String>,
    pub paused_at_ms: i64,
    pub sample_run_id: Option<String>,
}

impl PauseLatch {
    pub fn from_pause(
        pause: &InfraPause,
        paused_at_ms: i64,
        sample_run_id: Option<String>,
    ) -> Self {
        Self {
            scope: pause.scope.clone(),
            reason: pause.reason.clone(),
            provider: pause.provider.clone(),
            paused_at_ms,
            sample_run_id,
        }
    }

    pub fn is_global(&self) -> bool {
        self.scope == global_scope()
    }

    /// Whether this latch applies to a dispatch that will use any of `providers`.
    pub fn blocks(&self, providers: &[Provider]) -> bool {
        if self.is_global() {
            return true;
        }
        let Some(raw) = self.scope.strip_prefix("provider:") else {
            return false;
        };
        providers.iter().any(|p| p.as_str() == raw)
    }
}

/// Returns the first latch that blocks a dispatch for `providers`.
pub fn blocking_pause<'a>(
    pauses: &'a [PauseLatch],
    providers: &[Provider],
) -> Option<&'a PauseLatch> {
    pauses.iter().find(|pause| pause.blocks(providers))
}

/// Human-readable refusal used by `loop run` before it creates a workspace.
pub fn refusal_message(pause: &PauseLatch) -> String {
    let scope = if pause.is_global() {
        pause.scope.clone()
    } else {
        pause
            .provider
            .as_deref()
            .map(|p| format!("provider:{p}"))
            .unwrap_or_else(|| pause.scope.clone())
    };
    format!(
        "despacho suspenso por pausa de infraestrutura (escopo {scope}): {}. \
         Novos loops não iniciam até a causa ser corrigida; rode: {RESUME_ALL_PAUSED}",
        pause.reason
    )
}

/// Classifies an error message from a stage or a local operation.
///
/// The same heuristics feed fallback decisions and the `PAUSED` transition, so a message cannot
/// trigger one behavior without the other.
pub fn classify_error(text: &str, provider: Option<Provider>) -> Option<InfraPause> {
    let signal = classify_signal(&text.to_ascii_lowercase())?;
    let reason = text.trim();
    Some(InfraPause::new(
        signal,
        provider,
        if reason.is_empty() {
            signal.as_str()
        } else {
            reason
        },
    ))
}

fn classify_signal(lower: &str) -> Option<InfraSignal> {
    const DISK: &[&str] = &[
        "enospc",
        "no space left",
        "disk_low",
        "disk low",
        "disk quota exceeded",
        "espaço livre em disco insuficiente",
        "espaco livre em disco insuficiente",
        "filesystem full",
    ];
    // Only environment/bubblewrap failure shapes belong here. Generic words like "sandbox" or
    // "namespace" appear in ordinary code, test, and compiler errors, and matching them would
    // pause a run (and open a global latch) for a normal ticket failure.
    const SANDBOX: &[&str] = &[
        "bwrap:",
        "bubblewrap",
        "unshare",
        "sonda bwrap",
        "sonda do sandbox",
        "verificação do sandbox",
        "verificacao do sandbox",
        "setting up uid map",
        "creating new namespace",
        "user namespace",
        "mount namespace",
        "pid namespace",
    ];
    const AUTH: &[&str] = &[
        "oauth",
        "unauthorized",
        "authentication",
        "auth error",
        "auth failed",
        "auth revoked",
        "auth expired",
        "token revoked",
        "token expired",
        "invalid api key",
        "api key invalid",
        "not logged in",
        "login expired",
        "credencial",
        "credentials",
        " 401",
        " 403",
    ];
    const QUOTA: &[&str] = &[
        "quota",
        "rate limit",
        "rate-limit",
        "rate_limit",
        "too many requests",
        "insufficient_quota",
        "limite de uso",
        " 429",
        " 402",
    ];
    const NETWORK: &[&str] = &[
        "enotfound",
        "eai_again",
        "connection refused",
        "connection reset",
        "network is unreachable",
        "network unreachable",
        "no route to host",
        "temporary failure in name resolution",
        "failed to connect",
        "rede indisponível",
        "rede indisponivel",
    ];

    if DISK.iter().any(|needle| lower.contains(needle)) {
        Some(InfraSignal::DiskLow)
    } else if SANDBOX.iter().any(|needle| lower.contains(needle)) {
        Some(InfraSignal::Sandbox)
    } else if AUTH.iter().any(|needle| lower.contains(needle)) {
        Some(InfraSignal::Auth)
    } else if QUOTA.iter().any(|needle| lower.contains(needle)) {
        Some(InfraSignal::Quota)
    } else if NETWORK.iter().any(|needle| lower.contains(needle)) {
        Some(InfraSignal::Network)
    } else {
        None
    }
}

/// Classifies the final reason of a `PAUSED` run. An unrecognized pause is still an
/// infrastructure pause, so it opens a global latch instead of being dropped.
pub fn pause_from_failure(reason: Option<&str>, provider: Option<Provider>) -> InfraPause {
    let reason = reason.unwrap_or("falha de infraestrutura");
    classify_error(reason, provider).unwrap_or_else(|| {
        InfraPause::new(
            InfraSignal::Unknown,
            None,
            if reason.trim().is_empty() {
                "falha de infraestrutura".to_string()
            } else {
                reason.to_string()
            },
        )
    })
}

/// Providers a workflow can use, including fallback and escalation choices.
pub fn providers_in_workflow(workflow: &Workflow) -> Vec<Provider> {
    let mut providers = BTreeSet::new();
    for stage in &workflow.stages {
        if let Some(provider) = stage.provider {
            providers.insert(provider);
        }
        for choice in &stage.fallback {
            providers.insert(choice.provider);
        }
        for escalation in &stage.escalate {
            providers.insert(escalation.choice.provider);
        }
    }
    providers.into_iter().collect()
}

/// Disk a dispatch wave needs: the configured floor or the estimated per-run usage times the
/// number of parallel runs, whichever is larger. Without history the conservative default applies.
pub fn estimated_required_disk_bytes(
    min_free_bytes: u64,
    average_disk_per_run_bytes: Option<u64>,
    parallelism: u32,
) -> u64 {
    let per_run = average_disk_per_run_bytes
        .filter(|bytes| *bytes > 0)
        .unwrap_or(DEFAULT_DISK_PER_RUN_BYTES);
    let parallel = u64::from(parallelism.max(1));
    min_free_bytes.max(per_run.saturating_mul(parallel))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskPreflight {
    pub available_bytes: u64,
    pub required_bytes: u64,
    pub per_run_bytes: u64,
    pub parallelism: u32,
}

impl DiskPreflight {
    pub fn describe(&self) -> String {
        format!(
            "espaço livre {} para {} run(s) paralela(s), mínimo exigido {}",
            format_bytes_human(self.available_bytes),
            self.parallelism,
            format_bytes_human(self.required_bytes)
        )
    }
}

/// Refuses a dispatch wave when the filesystem cannot hold the estimated usage.
pub fn check_disk_preflight(
    probe: &dyn DiskSpaceProbe,
    path: &Path,
    min_free_bytes: u64,
    average_disk_per_run_bytes: Option<u64>,
    parallelism: u32,
) -> std::result::Result<DiskPreflight, DiskLowError> {
    let required_bytes =
        estimated_required_disk_bytes(min_free_bytes, average_disk_per_run_bytes, parallelism);
    let per_run_bytes = average_disk_per_run_bytes
        .filter(|bytes| *bytes > 0)
        .unwrap_or(DEFAULT_DISK_PER_RUN_BYTES);
    let parallelism = parallelism.max(1);
    // An unreadable probe cannot prove the disk is low; the configured guard still applies.
    let available_bytes = probe.free_bytes(path).unwrap_or(u64::MAX);
    if available_bytes < required_bytes {
        Err(DiskLowError {
            path: path.to_path_buf(),
            available_bytes,
            required_bytes,
        })
    } else {
        Ok(DiskPreflight {
            available_bytes,
            required_bytes,
            per_run_bytes,
            parallelism,
        })
    }
}

/// Mean of previously observed run sizes, ignoring zero-byte samples.
pub fn average_disk_per_run_bytes<I>(samples: I) -> Option<u64>
where
    I: IntoIterator<Item = u64>,
{
    let mut total = 0u64;
    let mut count = 0u64;
    for sample in samples {
        if sample > 0 {
            total = total.saturating_add(sample);
            count += 1;
        }
    }
    total.checked_div(count)
}

/// Persists a latch when an engine ends a run as `PAUSED`.
pub trait InfraPauseSink: Send + Sync {
    fn record(&self, pause: &InfraPause, state: &RunState, now_ms: i64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::disk::DiskSpaceProbe;
    use anyhow::Result;

    struct FixedDiskProbe(u64);

    impl DiskSpaceProbe for FixedDiskProbe {
        fn free_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(self.0)
        }
    }

    fn providers(values: &[Provider]) -> Vec<Provider> {
        values.to_vec()
    }

    #[test]
    fn classifies_auth_quota_disk_sandbox_and_network_with_the_right_scope() {
        let auth = classify_error("OAuth token revoked", Some(Provider::Claude)).unwrap();
        assert_eq!(auth.signal, InfraSignal::Auth);
        assert_eq!(auth.scope, "provider:claude");
        assert_eq!(auth.provider.as_deref(), Some("claude"));

        let quota = classify_error("quota exhausted (429)", Some(Provider::Agy)).unwrap();
        assert_eq!(quota.signal, InfraSignal::Quota);
        assert_eq!(quota.scope, "provider:agy");

        let disk = classify_error("ENOSPC: no space left on device", Some(Provider::Pi)).unwrap();
        assert_eq!(disk.signal, InfraSignal::DiskLow);
        assert_eq!(disk.scope, "global");
        assert!(disk.signal.pauses_before_fallback());

        let sandbox = classify_error("bwrap: setting up uid map failed", None).unwrap();
        assert_eq!(sandbox.signal, InfraSignal::Sandbox);
        assert_eq!(sandbox.scope, "global");
        assert!(sandbox.signal.pauses_before_fallback());

        // Ordinary failures that merely mention the words "sandbox" or "namespace" must not
        // pause the run or open a global latch.
        assert!(classify_error("teste em src/loops/sandbox.rs falhou", None).is_none());
        assert!(classify_error("unknown XML namespace prefix", None).is_none());
        assert!(classify_error("código de namespace inválido", None).is_none());

        let network = classify_error("connection refused while contacting provider", None).unwrap();
        assert_eq!(network.signal, InfraSignal::Network);
        assert_eq!(network.scope, "global");
        assert!(!network.signal.pauses_before_fallback());

        assert!(classify_error("veredito ausente", Some(Provider::Claude)).is_none());
    }

    #[test]
    fn auth_without_a_provider_falls_back_to_the_global_scope() {
        let pause = classify_error("authentication failed", None).unwrap();
        assert_eq!(pause.scope, "global");
        assert_eq!(pause.provider, None);
    }

    #[test]
    fn global_and_provider_latches_block_only_the_matching_dispatch() {
        let global = PauseLatch {
            scope: "global".to_string(),
            reason: "DISK_LOW".to_string(),
            provider: None,
            paused_at_ms: 1,
            sample_run_id: Some("r1".to_string()),
        };
        assert!(global.blocks(&providers(&[Provider::Claude])));
        assert!(global.blocks(&[]));

        let provider = PauseLatch {
            scope: "provider:claude".to_string(),
            reason: "OAuth token revoked".to_string(),
            provider: Some("claude".to_string()),
            paused_at_ms: 1,
            sample_run_id: Some("r1".to_string()),
        };
        assert!(provider.blocks(&providers(&[Provider::Claude])));
        assert!(!provider.blocks(&providers(&[Provider::Pi])));

        let pauses = vec![provider.clone()];
        let blocked = blocking_pause(&pauses, &providers(&[Provider::Pi, Provider::Claude]))
            .expect("claude is used");
        assert_eq!(blocked.scope, "provider:claude");
        assert!(refusal_message(blocked).contains(RESUME_ALL_PAUSED));
        assert!(blocking_pause(&pauses, &providers(&[Provider::Agy])).is_none());
    }

    #[test]
    fn disk_estimate_scales_with_parallelism_and_uses_the_configured_floor() {
        assert_eq!(estimated_required_disk_bytes(0, Some(1_000), 3), 3_000);
        assert_eq!(
            estimated_required_disk_bytes(10_000, Some(1_000), 3),
            10_000
        );
        assert_eq!(
            estimated_required_disk_bytes(0, None, 2),
            DEFAULT_DISK_PER_RUN_BYTES * 2
        );
        // No zero parallelism is allowed to collapse the estimate.
        assert_eq!(estimated_required_disk_bytes(0, Some(1_000), 0), 1_000);
    }

    #[test]
    fn disk_preflight_blocks_a_wave_when_free_space_is_insufficient() {
        let probe = FixedDiskProbe(5_000);
        let ok = check_disk_preflight(&probe, Path::new("/state"), 0, Some(1_000), 4)
            .expect("5k holds four 1k runs");
        assert_eq!(ok.required_bytes, 4_000);
        assert_eq!(ok.available_bytes, 5_000);

        let err = check_disk_preflight(&probe, Path::new("/state"), 0, Some(2_000), 4)
            .expect_err("8k does not fit in 5k");
        assert_eq!(err.available_bytes, 5_000);
        assert_eq!(err.required_bytes, 8_000);
        assert!(err.to_string().contains("DISK_LOW"));

        // A configured floor larger than the wave is honored.
        let err = check_disk_preflight(&probe, Path::new("/state"), 9_000, Some(100), 1)
            .expect_err("floor is 9k");
        assert_eq!(err.required_bytes, 9_000);
    }

    #[test]
    fn average_ignores_missing_samples_and_pause_from_unknown_reason_is_global() {
        assert_eq!(average_disk_per_run_bytes([0_u64, 100, 300]), Some(200));
        assert_eq!(average_disk_per_run_bytes(Vec::<u64>::new()), None);

        let pause = pause_from_failure(Some("ENGINE_DIED"), Some(Provider::Claude));
        assert_eq!(pause.signal, InfraSignal::Unknown);
        assert_eq!(pause.scope, "global");
    }

    #[test]
    fn providers_in_workflow_include_fallbacks_and_escalations() {
        use crate::loops::workflow::{parse_workflow, RoleDefaults};

        let wf = parse_workflow(
            r#"
name = "infra-providers"
description = "test"
max_cycles = 1
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
model = "haiku"
fallback = ["agy:gemini"]
escalate = [{ from_cycle = 2, use = "pi:opencode-go/x" }]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#,
            &RoleDefaults::default(),
        )
        .unwrap();
        assert_eq!(
            providers_in_workflow(&wf),
            vec![Provider::Claude, Provider::Agy, Provider::Pi]
        );
    }
}
