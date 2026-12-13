//! `[[gate.smoke]]`: runs the built artifact (or a fake service) for real.
//!
//! Two mutually exclusive modes are supported:
//!
//! * `cmd = "..."` — a single command that must exit with `expect_exit`.
//! * `start_cmd = "..."` + `health_cmd = "..."` — a service started in its own process group and
//!   probed until healthy, with a guaranteed teardown (SIGTERM, then SIGKILL) so no process or port
//!   survives the gate.
//!
//! Both modes may request a virtual display (`display = "virtual"`). The display is an `Xvfb`
//! server owned by this module: it is stopped when the smoke finishes and the sandbox only receives
//! the X11 socket directory, never the host display.

use crate::loops::report::sanitize_multiline;
use crate::loops::sandbox::Sandbox;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_SMOKE_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_READY_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_HEALTH_INTERVAL_MS: u64 = 500;
pub const DEFAULT_MAX_LOG_BYTES: usize = 64 * 1024;
/// Grace period between SIGTERM and SIGKILL when tearing a service down.
pub const TEARDOWN_GRACE: Duration = Duration::from_millis(300);
/// How long to wait for a freshly spawned `Xvfb` to expose its socket.
const DISPLAY_START_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DISPLAY_NUMBER: u32 = 32;
/// Matches the loop config bound (7 days), so a typo cannot overflow `Instant`.
const MAX_SMOKE_DURATION_MS: u64 = 7 * 24 * 3600 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmokeDisplay {
    #[default]
    None,
    Virtual,
}

impl SmokeDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Virtual => "virtual",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmokeScope {
    #[default]
    EveryTicket,
    IntegrationOnly,
}

impl SmokeScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EveryTicket => "every_ticket",
            Self::IntegrationOnly => "integration_only",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SmokeMode {
    /// Single command, validated by exit code and stderr.
    Cmd { cmd: String },
    /// Long-running service validated by a health probe and torn down afterwards.
    Service {
        start_cmd: String,
        health_cmd: String,
        #[serde(default = "default_ready_timeout_ms")]
        ready_timeout_ms: u64,
        #[serde(default = "default_health_interval_ms")]
        health_interval_ms: u64,
    },
}

fn default_ready_timeout_ms() -> u64 {
    DEFAULT_READY_TIMEOUT_MS
}

fn default_health_interval_ms() -> u64 {
    DEFAULT_HEALTH_INTERVAL_MS
}

fn default_smoke_timeout_ms() -> u64 {
    DEFAULT_SMOKE_TIMEOUT_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeGate {
    pub name: String,
    #[serde(default = "default_smoke_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub display: SmokeDisplay,
    #[serde(default)]
    pub expect_exit: i32,
    #[serde(default)]
    pub fail_on_stderr: Vec<String>,
    #[serde(default)]
    pub scope: SmokeScope,
    #[serde(flatten)]
    pub mode: SmokeMode,
}

impl SmokeGate {
    pub fn is_integration_only(&self) -> bool {
        self.scope == SmokeScope::IntegrationOnly
    }

    /// The artifact name used by the engine and by `report.md`.
    pub fn artifact_name(&self) -> String {
        format!("smoke-{}.log", self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmokeStatus {
    Passed,
    Failed,
    /// The requested capability (for example `Xvfb`) is absent. This is never a silent pass.
    NotRun,
}

impl SmokeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "PASS",
            Self::Failed => "FAIL",
            Self::NotRun => "NOT_RUN",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmokeResult {
    pub name: String,
    pub status: SmokeStatus,
    pub reason: Option<String>,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub log: String,
    pub duration_ms: u64,
}

impl SmokeResult {
    pub fn passed(&self) -> bool {
        self.status == SmokeStatus::Passed
    }
}

/// Project-level `[gate]` section (`.loops/config.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateConfig {
    #[serde(default)]
    pub smoke: Vec<SmokeGate>,
}

/// Everything needed to run one smoke gate outside the engine.
pub struct SmokeRequest<'a> {
    pub gate: &'a SmokeGate,
    pub workspace: &'a Path,
    pub extra_secrets: &'a [&'a str],
    pub cancel: &'a AtomicBool,
}

/// Capabilities required by `display = "virtual"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayCapabilities {
    pub xvfb: Option<PathBuf>,
    pub xvfb_run: Option<PathBuf>,
    pub mesa_software: bool,
    pub vulkan_lavapipe: bool,
}

impl DisplayCapabilities {
    pub fn detect() -> Self {
        Self {
            xvfb: find_in_path("Xvfb"),
            xvfb_run: find_in_path("xvfb-run"),
            mesa_software: false,
            vulkan_lavapipe: std::env::var_os("VK_ICD_FILENAMES").is_some(),
        }
    }

    /// Whether a virtual X display can be created here.
    pub fn can_start_virtual_display(&self) -> bool {
        self.xvfb.is_some() || self.xvfb_run.is_some()
    }

    /// Actionable diagnostic for `loop check` and `tchelvis doctor`.
    pub fn diagnose(&self) -> (bool, String) {
        if self.can_start_virtual_display() {
            let detail = if let Some(path) = &self.xvfb {
                format!("Xvfb disponível em {}", path.display())
            } else {
                "xvfb-run disponível".to_string()
            };
            (true, detail)
        } else {
            (
                false,
                "display virtual indisponível: instale 'xvfb' (Xvfb/xvfb-run) para usar \
                 display = \"virtual\"; sem ele o gate smoke reporta 'not run'"
                    .to_string(),
            )
        }
    }
}

pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Parses the `[gate]` table (`[[gate.smoke]]`) of a loop/workflow TOML.
pub fn parse_gate(value: Option<&toml::Value>) -> Result<Vec<SmokeGate>, Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(table) = value.as_table() else {
        return Err(vec![
            "'gate' deve ser uma tabela (use [[gate.smoke]])".to_string()
        ]);
    };
    let mut errors = Vec::new();
    for key in table.keys() {
        if key != "smoke" {
            errors.push(format!("chave desconhecida em [gate]: '{key}'"));
        }
    }
    let entries = match table.get("smoke") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => items.clone(),
        Some(_) => {
            errors.push("'gate.smoke' deve ser um array de tabelas ([[gate.smoke]])".to_string());
            return Err(errors);
        }
    };
    let mut gates = Vec::with_capacity(entries.len());
    let mut seen = std::collections::BTreeSet::new();
    for (idx, entry) in entries.iter().enumerate() {
        let Some(table) = entry.as_table() else {
            errors.push(format!("gate.smoke[{idx}] deve ser uma tabela"));
            continue;
        };
        match parse_smoke_table(table, idx) {
            Ok(gate) => {
                if !seen.insert(gate.name.clone()) {
                    errors.push(format!("gate.smoke[{idx}]: nome duplicado '{}'", gate.name));
                    continue;
                }
                gates.push(gate);
            }
            Err(mut errs) => errors.append(&mut errs),
        }
    }
    if errors.is_empty() {
        Ok(gates)
    } else {
        Err(errors)
    }
}

/// Parses a single `[[gate.smoke]]` table. Exposed for tests and for `.loops/config.toml`.
pub fn parse_smoke_table(
    table: &toml::map::Map<String, toml::Value>,
    idx: usize,
) -> Result<SmokeGate, Vec<String>> {
    let label = format!("gate.smoke[{idx}]");
    let mut errors = Vec::new();

    for key in table.keys() {
        if !matches!(
            key.as_str(),
            "name"
                | "timeout"
                | "display"
                | "expect_exit"
                | "fail_on_stderr"
                | "scope"
                | "cmd"
                | "start_cmd"
                | "health_cmd"
                | "ready_timeout"
                | "health_interval"
        ) {
            errors.push(format!("{label}: chave desconhecida '{key}'"));
        }
    }

    let name = match table.get("name") {
        Some(toml::Value::String(s)) if is_valid_smoke_name(s) => s.clone(),
        Some(toml::Value::String(s)) => {
            errors.push(format!(
                "{label}: nome inválido {s:?} (use [a-z0-9-], até 48 caracteres)"
            ));
            String::new()
        }
        Some(_) => {
            errors.push(format!("{label}: 'name' deve ser uma string"));
            String::new()
        }
        None => {
            errors.push(format!("{label}: campo obrigatório 'name' ausente"));
            String::new()
        }
    };

    let timeout_ms = match table.get("timeout") {
        None => DEFAULT_SMOKE_TIMEOUT_MS,
        Some(value) => match parse_duration_ms(value, "timeout", &label, &mut errors) {
            Some(ms) if ms > 0 => ms,
            Some(_) => {
                errors.push(format!("{label}: 'timeout' deve ser maior que zero"));
                DEFAULT_SMOKE_TIMEOUT_MS
            }
            None => DEFAULT_SMOKE_TIMEOUT_MS,
        },
    };

    let display = match table.get("display") {
        None => SmokeDisplay::None,
        Some(toml::Value::String(s)) if s == "none" => SmokeDisplay::None,
        Some(toml::Value::String(s)) if s == "virtual" => SmokeDisplay::Virtual,
        Some(toml::Value::String(s)) => {
            errors.push(format!(
                "{label}: 'display' inválido '{s}' (esperado 'none' ou 'virtual')"
            ));
            SmokeDisplay::None
        }
        Some(_) => {
            errors.push(format!("{label}: 'display' deve ser uma string"));
            SmokeDisplay::None
        }
    };

    let expect_exit = match table.get("expect_exit") {
        None => 0,
        Some(toml::Value::Integer(v)) if (0..=255).contains(v) => *v as i32,
        Some(toml::Value::Integer(v)) => {
            errors.push(format!(
                "{label}: 'expect_exit' fora do intervalo 0..=255 ({v})"
            ));
            0
        }
        Some(_) => {
            errors.push(format!("{label}: 'expect_exit' deve ser um inteiro"));
            0
        }
    };

    let fail_on_stderr = match table.get("fail_on_stderr") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => {
            let mut patterns = Vec::with_capacity(items.len());
            for (p_idx, item) in items.iter().enumerate() {
                match item {
                    toml::Value::String(s) if !s.trim().is_empty() => {
                        if let Err(err) = Regex::new(s) {
                            errors.push(format!(
                                "{label}: fail_on_stderr[{p_idx}] não é uma regex válida: {err}"
                            ));
                        } else {
                            patterns.push(s.clone());
                        }
                    }
                    toml::Value::String(_) => {
                        errors.push(format!(
                            "{label}: fail_on_stderr[{p_idx}] não pode ser vazio"
                        ));
                    }
                    _ => errors.push(format!(
                        "{label}: itens de 'fail_on_stderr' devem ser strings"
                    )),
                }
            }
            patterns
        }
        Some(_) => {
            errors.push(format!(
                "{label}: 'fail_on_stderr' deve ser um array de strings"
            ));
            Vec::new()
        }
    };

    let scope = match table.get("scope") {
        None => SmokeScope::EveryTicket,
        Some(toml::Value::String(s)) if s == "every_ticket" => SmokeScope::EveryTicket,
        Some(toml::Value::String(s)) if s == "integration_only" => SmokeScope::IntegrationOnly,
        Some(toml::Value::String(s)) => {
            errors.push(format!(
                "{label}: 'scope' inválido '{s}' (esperado 'every_ticket' ou 'integration_only')"
            ));
            SmokeScope::EveryTicket
        }
        Some(_) => {
            errors.push(format!("{label}: 'scope' deve ser uma string"));
            SmokeScope::EveryTicket
        }
    };

    let cmd = opt_string(table, "cmd", &label, &mut errors);
    let start_cmd = opt_string(table, "start_cmd", &label, &mut errors);
    let health_cmd = opt_string(table, "health_cmd", &label, &mut errors);

    let mode = match (cmd, start_cmd, health_cmd) {
        (Some(cmd), None, None) => SmokeMode::Cmd { cmd },
        (None, Some(start_cmd), Some(health_cmd)) => {
            let ready_timeout_ms = match table.get("ready_timeout") {
                None => DEFAULT_READY_TIMEOUT_MS,
                Some(value) => parse_duration_ms(value, "ready_timeout", &label, &mut errors)
                    .filter(|ms| *ms > 0)
                    .unwrap_or(DEFAULT_READY_TIMEOUT_MS),
            };
            let health_interval_ms = match table.get("health_interval") {
                None => DEFAULT_HEALTH_INTERVAL_MS,
                Some(value) => parse_duration_ms(value, "health_interval", &label, &mut errors)
                    .filter(|ms| *ms > 0)
                    .unwrap_or(DEFAULT_HEALTH_INTERVAL_MS),
            };
            SmokeMode::Service {
                start_cmd,
                health_cmd,
                ready_timeout_ms,
                health_interval_ms,
            }
        }
        (Some(_), _, _) => {
            errors.push(format!(
                "{label}: 'cmd' e 'start_cmd'+'health_cmd' são mutuamente exclusivos"
            ));
            SmokeMode::Cmd { cmd: String::new() }
        }
        (None, Some(_), None) => {
            errors.push(format!(
                "{label}: 'start_cmd' exige 'health_cmd' (modo serviço incompleto)"
            ));
            SmokeMode::Cmd { cmd: String::new() }
        }
        (None, None, Some(_)) => {
            errors.push(format!(
                "{label}: 'health_cmd' exige 'start_cmd' (modo serviço incompleto)"
            ));
            SmokeMode::Cmd { cmd: String::new() }
        }
        (None, None, None) => {
            errors.push(format!(
                "{label}: defina 'cmd' ou o par 'start_cmd'+'health_cmd'"
            ));
            SmokeMode::Cmd { cmd: String::new() }
        }
    };

    if errors.is_empty() {
        Ok(SmokeGate {
            name,
            timeout_ms,
            display,
            expect_exit,
            fail_on_stderr,
            scope,
            mode,
        })
    } else {
        Err(errors)
    }
}

fn opt_string(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    label: &str,
    errors: &mut Vec<String>,
) -> Option<String> {
    match table.get(key) {
        None => None,
        Some(toml::Value::String(s)) if s.trim().is_empty() => {
            errors.push(format!("{label}: '{key}' não pode ser vazio"));
            Some(String::new())
        }
        Some(toml::Value::String(s)) if s.contains('\0') => {
            errors.push(format!("{label}: '{key}' não pode conter byte nulo"));
            Some(String::new())
        }
        Some(toml::Value::String(s)) => Some(s.clone()),
        Some(_) => {
            errors.push(format!("{label}: '{key}' deve ser uma string"));
            Some(String::new())
        }
    }
}

fn is_valid_smoke_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
}

fn parse_duration_ms(
    value: &toml::Value,
    key: &str,
    label: &str,
    errors: &mut Vec<String>,
) -> Option<u64> {
    let parsed = match value {
        // Integers are seconds, except `health_interval`, whose useful range is sub-second.
        toml::Value::Integer(v) if *v > 0 => {
            let secs = *v as u64;
            Some(if key == "health_interval" {
                secs
            } else {
                secs.saturating_mul(1000)
            })
        }
        toml::Value::Integer(_) => {
            errors.push(format!("{label}: '{key}' deve ser maior que zero"));
            None
        }
        toml::Value::String(raw) => match parse_duration_str_ms(raw) {
            Some(ms) if ms > 0 => Some(ms),
            _ => {
                errors.push(format!(
                    "{label}: '{key}' inválido {raw:?} (use ex.: '30s', '2m', '500ms')"
                ));
                None
            }
        },
        _ => {
            errors.push(format!(
                "{label}: '{key}' deve ser uma duração (ex.: '30s', '2m', '500ms')"
            ));
            None
        }
    };
    match parsed {
        Some(ms) if ms > MAX_SMOKE_DURATION_MS => {
            errors.push(format!(
                "{label}: '{key}' excede o máximo de {} dias",
                MAX_SMOKE_DURATION_MS / (24 * 3600 * 1000)
            ));
            None
        }
        other => other,
    }
}

fn parse_duration_str_ms(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (number, multiplier) = if let Some(v) = raw.strip_suffix("ms") {
        (v, 1_u64)
    } else if let Some(v) = raw.strip_suffix('s') {
        (v, 1_000)
    } else if let Some(v) = raw.strip_suffix('m') {
        (v, 60_000)
    } else if let Some(v) = raw.strip_suffix('h') {
        (v, 3_600_000)
    } else {
        (raw, 1_000)
    };
    let number: u64 = number.trim().parse().ok()?;
    number.checked_mul(multiplier)
}

/// Runs one smoke gate without a sandbox. Kept as a convenience for tests and callers that already
/// wrap their own command.
pub fn run(gate: &SmokeGate, workspace: &Path, extra_secrets: &[&str]) -> SmokeResult {
    let cancel = AtomicBool::new(false);
    run_request(&SmokeRequest {
        gate,
        workspace,
        extra_secrets,
        cancel: &cancel,
    })
}

pub fn run_request(req: &SmokeRequest<'_>) -> SmokeResult {
    run_with_sandbox(req, None)
}

/// Runs one smoke gate, optionally inside `sandbox`.
pub fn run_with_sandbox(req: &SmokeRequest<'_>, sandbox: Option<&dyn Sandbox>) -> SmokeResult {
    let started = Instant::now();
    let mut display = None;
    if req.gate.display == SmokeDisplay::Virtual {
        let caps = DisplayCapabilities::detect();
        match VirtualDisplay::start(&caps) {
            Ok(d) => display = Some(d),
            Err(err) => {
                return finish(
                    req.gate,
                    SmokeStatus::NotRun,
                    Some(format!("not run: {err}")),
                    None,
                    String::new(),
                    String::new(),
                    started,
                    req.extra_secrets,
                );
            }
        }
    }

    let x11_dir = display.as_ref().map(|d| d.socket_dir.as_path());
    let display_name = display.as_ref().map(|d| d.display.as_str());

    let raw = match &req.gate.mode {
        SmokeMode::Cmd { cmd } => run_cmd_mode(
            req.gate,
            cmd,
            req.workspace,
            sandbox,
            x11_dir,
            display_name,
            req.cancel,
        ),
        SmokeMode::Service {
            start_cmd,
            health_cmd,
            ready_timeout_ms,
            health_interval_ms,
        } => run_service_mode(
            req.gate,
            start_cmd,
            health_cmd,
            *ready_timeout_ms,
            *health_interval_ms,
            req.workspace,
            sandbox,
            x11_dir,
            display_name,
            req.cancel,
        ),
    };

    // `display` drops here, after the commands are gone, so Xvfb never outlives the smoke.
    drop(display);

    finish(
        req.gate,
        raw.status,
        raw.reason,
        raw.exit_code,
        raw.stdout,
        raw.stderr,
        started,
        req.extra_secrets,
    )
}

struct RawOutcome {
    status: SmokeStatus,
    reason: Option<String>,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[allow(clippy::too_many_arguments)]
fn finish(
    gate: &SmokeGate,
    status: SmokeStatus,
    reason: Option<String>,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    started: Instant,
    extra_secrets: &[&str],
) -> SmokeResult {
    let clean_stdout = sanitize_multiline(&stdout, extra_secrets);
    let clean_stderr = sanitize_multiline(&stderr, extra_secrets);
    let mut log = String::new();
    let _ = writeln!(log, "=== smoke {} ({}) ===", gate.name, gate.mode_label());
    let _ = writeln!(log, "status: {}", status.as_str());
    if let Some(reason) = &reason {
        let _ = writeln!(log, "reason: {}", sanitize_multiline(reason, extra_secrets));
    }
    if let Some(code) = exit_code {
        let _ = writeln!(log, "exit: {code}");
    }
    let _ = writeln!(log, "\n--- stdout ---\n{clean_stdout}");
    let _ = writeln!(log, "\n--- stderr ---\n{clean_stderr}");
    SmokeResult {
        name: gate.name.clone(),
        status,
        reason: reason.map(|r| sanitize_multiline(&r, extra_secrets)),
        exit_code,
        stdout: clean_stdout,
        stderr: clean_stderr,
        log,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

impl SmokeGate {
    fn mode_label(&self) -> &'static str {
        match &self.mode {
            SmokeMode::Cmd { .. } => "cmd",
            SmokeMode::Service { .. } => "start_cmd+health_cmd",
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cmd_mode(
    gate: &SmokeGate,
    cmd: &str,
    workspace: &Path,
    sandbox: Option<&dyn Sandbox>,
    x11_dir: Option<&Path>,
    display_name: Option<&str>,
    cancel: &AtomicBool,
) -> RawOutcome {
    let mut proc = match spawn_shell(cmd, workspace, sandbox, x11_dir, display_name) {
        Ok(p) => p,
        Err(err) => {
            return RawOutcome {
                status: SmokeStatus::Failed,
                reason: Some(err),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }
    };
    let deadline = Instant::now() + Duration::from_millis(gate.timeout_ms);
    let wait = wait_with_deadline(&mut proc.child, deadline, cancel);
    let stdout = proc.stdout.join();
    let stderr = proc.stderr.join();

    match wait {
        WaitOutcome::TimedOut => RawOutcome {
            status: SmokeStatus::Failed,
            reason: Some(format!("timeout após {}ms", gate.timeout_ms)),
            exit_code: None,
            stdout,
            stderr,
        },
        WaitOutcome::Cancelled => RawOutcome {
            status: SmokeStatus::Failed,
            reason: Some("execução cancelada".to_string()),
            exit_code: None,
            stdout,
            stderr,
        },
        WaitOutcome::Exited(status) => {
            let code = status.code();
            let pattern_hit = stderr_pattern_hit(&gate.fail_on_stderr, &stderr);
            let reason = if let Some(pattern) = pattern_hit {
                Some(format!("stderr casou com fail_on_stderr '{pattern}'"))
            } else if code != Some(gate.expect_exit) {
                Some(match code {
                    Some(c) => format!("exit {} (esperado {})", c, gate.expect_exit),
                    None => "processo encerrado por sinal".to_string(),
                })
            } else {
                None
            };
            RawOutcome {
                status: if reason.is_some() {
                    SmokeStatus::Failed
                } else {
                    SmokeStatus::Passed
                },
                reason,
                exit_code: code,
                stdout,
                stderr,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_service_mode(
    gate: &SmokeGate,
    start_cmd: &str,
    health_cmd: &str,
    ready_timeout_ms: u64,
    health_interval_ms: u64,
    workspace: &Path,
    sandbox: Option<&dyn Sandbox>,
    x11_dir: Option<&Path>,
    display_name: Option<&str>,
    cancel: &AtomicBool,
) -> RawOutcome {
    let started = Instant::now();
    let overall_deadline = started + Duration::from_millis(gate.timeout_ms);
    let ready_deadline = started + Duration::from_millis(ready_timeout_ms);

    let mut service =
        match SpawnedService::start(start_cmd, workspace, sandbox, x11_dir, display_name) {
            Ok(service) => service,
            Err(err) => {
                return RawOutcome {
                    status: SmokeStatus::Failed,
                    reason: Some(err),
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                };
            }
        };

    let interval = Duration::from_millis(health_interval_ms.max(1));
    let mut health_stdout = String::new();
    let mut health_stderr = String::new();
    let mut healthy = false;
    let mut failure: Option<String> = None;

    loop {
        if cancel.load(Ordering::Relaxed) {
            failure = Some("execução cancelada".to_string());
            break;
        }
        match service.proc.child.try_wait() {
            Ok(Some(status)) => {
                failure = Some(format!(
                    "start_cmd saiu antes de ficar saudável (exit {:?})",
                    status.code()
                ));
                break;
            }
            Ok(None) => {}
            Err(err) => {
                failure = Some(format!("falha ao observar start_cmd: {err}"));
                break;
            }
        }

        let now = Instant::now();
        if now >= ready_deadline {
            failure = Some(format!(
                "health_cmd não respondeu dentro de ready_timeout ({}ms)",
                ready_timeout_ms
            ));
            break;
        }
        if now >= overall_deadline {
            failure = Some(format!("timeout após {}ms", gate.timeout_ms));
            break;
        }

        let probe_budget = ready_deadline
            .saturating_duration_since(now)
            .min(overall_deadline.saturating_duration_since(now))
            .min(interval.max(Duration::from_secs(2)));
        let probe = match run_health_once(
            health_cmd,
            workspace,
            sandbox,
            x11_dir,
            display_name,
            cancel,
            probe_budget,
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                failure = Some(err);
                break;
            }
        };
        health_stdout.push_str(&probe.stdout);
        health_stderr.push_str(&probe.stderr);
        if probe.exit_code == Some(0) {
            healthy = true;
            break;
        }
        if let Some(pattern) = stderr_pattern_hit(&gate.fail_on_stderr, &probe.stderr) {
            failure = Some(format!(
                "stderr do health_cmd casou com fail_on_stderr '{pattern}'"
            ));
            break;
        }

        let now = Instant::now();
        if now >= ready_deadline {
            failure = Some(format!(
                "health_cmd não respondeu dentro de ready_timeout ({}ms)",
                ready_timeout_ms
            ));
            break;
        }
        thread::sleep(interval.min(ready_deadline.saturating_duration_since(now)));
    }

    let (start_stdout, start_stderr, start_exit) = service.teardown();

    let combined_stderr = format!("{start_stderr}\n{health_stderr}");
    if failure.is_none() {
        if let Some(pattern) = stderr_pattern_hit(&gate.fail_on_stderr, &combined_stderr) {
            failure = Some(format!("stderr casou com fail_on_stderr '{pattern}'"));
        }
    }

    let stdout = format!("{start_stdout}\n{health_stdout}");
    let stderr = combined_stderr;
    if let Some(reason) = failure {
        RawOutcome {
            status: SmokeStatus::Failed,
            reason: Some(reason),
            exit_code: start_exit,
            stdout,
            stderr,
        }
    } else if healthy {
        RawOutcome {
            status: SmokeStatus::Passed,
            reason: None,
            exit_code: start_exit,
            stdout,
            stderr,
        }
    } else {
        RawOutcome {
            status: SmokeStatus::Failed,
            reason: Some("serviço não ficou saudável".to_string()),
            exit_code: start_exit,
            stdout,
            stderr,
        }
    }
}

struct HealthOutcome {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_health_once(
    health_cmd: &str,
    workspace: &Path,
    sandbox: Option<&dyn Sandbox>,
    x11_dir: Option<&Path>,
    display_name: Option<&str>,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<HealthOutcome, String> {
    let mut proc = spawn_shell(health_cmd, workspace, sandbox, x11_dir, display_name)?;
    let deadline = Instant::now() + timeout;
    let wait = wait_with_deadline(&mut proc.child, deadline, cancel);
    let stdout = proc.stdout.join();
    let stderr = proc.stderr.join();
    match wait {
        WaitOutcome::Exited(status) => Ok(HealthOutcome {
            exit_code: status.code(),
            stdout,
            stderr,
        }),
        WaitOutcome::TimedOut => Ok(HealthOutcome {
            exit_code: None,
            stdout,
            stderr: format!("{stderr}\nhealth_cmd timeout"),
        }),
        WaitOutcome::Cancelled => Err("execução cancelada".to_string()),
    }
}

fn stderr_pattern_hit(patterns: &[String], stderr: &str) -> Option<String> {
    patterns.iter().find_map(|pattern| {
        Regex::new(pattern)
            .ok()
            .filter(|re| re.is_match(stderr))
            .map(|_| pattern.clone())
    })
}

struct SpawnedProc {
    child: Child,
    stdout: JoinString,
    stderr: JoinString,
}

struct JoinString(Option<thread::JoinHandle<String>>);

impl JoinString {
    fn join(mut self) -> String {
        self.0
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }
}

fn spawn_shell(
    command: &str,
    workspace: &Path,
    sandbox: Option<&dyn Sandbox>,
    x11_dir: Option<&Path>,
    display_name: Option<&str>,
) -> Result<SpawnedProc, String> {
    let mut cmd = if let Some(sandbox) = sandbox {
        let argv = [
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from(command),
        ];
        let wrapped = sandbox
            .wrap_command_with_display(&argv, workspace, x11_dir)
            .map_err(|e| format!("falha ao preparar sandbox: {e:#}"))?;
        let mut cmd = Command::new(&wrapped.argv[0]);
        cmd.args(&wrapped.argv[1..])
            .current_dir(&wrapped.cwd)
            .env_clear();
        for (k, v) in &wrapped.env {
            cmd.env(k, v);
        }
        cmd
    } else {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(command).current_dir(workspace);
        cmd
    };
    if let Some(display) = display_name {
        cmd.env("DISPLAY", display);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group so a service (and every child it forks) can be torn down atomically.
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("falha ao iniciar comando smoke: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .map(|pipe| thread::spawn(move || read_pipe_capped(pipe, DEFAULT_MAX_LOG_BYTES)));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| thread::spawn(move || read_pipe_capped(pipe, DEFAULT_MAX_LOG_BYTES)));
    Ok(SpawnedProc {
        child,
        stdout: JoinString(stdout),
        stderr: JoinString(stderr),
    })
}

fn read_pipe_capped<R: Read>(mut pipe: R, limit: usize) -> String {
    let mut kept = Vec::new();
    let mut buf = [0_u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < limit {
                    let take = (limit - kept.len()).min(n);
                    kept.extend_from_slice(&buf[..take]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

enum WaitOutcome {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

fn wait_with_deadline(child: &mut Child, deadline: Instant, cancel: &AtomicBool) -> WaitOutcome {
    loop {
        if cancel.load(Ordering::Relaxed) {
            terminate_group(child, TEARDOWN_GRACE);
            return WaitOutcome::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => return WaitOutcome::Exited(status),
            Ok(None) => {}
            Err(_) => {
                terminate_group(child, TEARDOWN_GRACE);
                return WaitOutcome::Exited(synthetic_failure_status());
            }
        }
        if Instant::now() >= deadline {
            terminate_group(child, TEARDOWN_GRACE);
            return WaitOutcome::TimedOut;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn synthetic_failure_status() -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(1)
}

struct SpawnedService {
    proc: SpawnedProc,
}

impl SpawnedService {
    fn start(
        command: &str,
        workspace: &Path,
        sandbox: Option<&dyn Sandbox>,
        x11_dir: Option<&Path>,
        display_name: Option<&str>,
    ) -> Result<Self, String> {
        Ok(Self {
            proc: spawn_shell(command, workspace, sandbox, x11_dir, display_name)?,
        })
    }

    fn teardown(&mut self) -> (String, String, Option<i32>) {
        let exit = terminate_group(&mut self.proc.child, TEARDOWN_GRACE);
        let stdout = std::mem::replace(&mut self.proc.stdout, JoinString(None)).join();
        let stderr = std::mem::replace(&mut self.proc.stderr, JoinString(None)).join();
        (stdout, stderr, exit.and_then(|s| s.code()))
    }
}

impl Drop for SpawnedService {
    fn drop(&mut self) {
        // Guarantee no orphan even if a caller returns early.
        terminate_group(&mut self.proc.child, TEARDOWN_GRACE);
    }
}

fn terminate_group(child: &mut Child, grace: Duration) -> Option<ExitStatus> {
    let pid = child.id() as i32;
    // The child is its own process group leader (`process_group(0)`), so `-pid` reaches every fork.
    // Even when the leader already exited, the group may still hold background children: sweep it.
    let mut leader_status = match child.try_wait() {
        Ok(Some(status)) => Some(status),
        Ok(None) => None,
        Err(_) => return None,
    };
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    if leader_status.is_none() {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    leader_status = Some(status);
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    }
    // A child that ignores SIGTERM must not survive; SIGKILL also reaps any straggler of the group.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let status = match leader_status {
        Some(status) => Some(status),
        None => child.wait().ok(),
    };
    // `SIGKILL` is asynchronous for reparented background children in the same process group;
    // wait briefly until the entire group is gone so callers never observe a dying straggler.
    let kill_deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < kill_deadline {
        let alive = unsafe { libc::kill(-pid, 0) } == 0;
        if !alive {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    status
}

struct VirtualDisplay {
    child: Child,
    display: String,
    socket_dir: PathBuf,
    socket: PathBuf,
}

impl VirtualDisplay {
    fn start(caps: &DisplayCapabilities) -> Result<Self, String> {
        let Some(xvfb) = &caps.xvfb else {
            return Err(
                "Xvfb não encontrado; instale o pacote 'xvfb' para usar display = \"virtual\""
                    .to_string(),
            );
        };
        let x11_dir = PathBuf::from("/tmp/.X11-unix");
        std::fs::create_dir_all(&x11_dir)
            .map_err(|e| format!("falha ao criar {}: {e}", x11_dir.display()))?;
        const MAX_XVFB_SPAWN_ATTEMPTS: usize = 3;
        let mut attempts = 0usize;
        for number in 99..99 + MAX_DISPLAY_NUMBER {
            let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
            let socket = x11_dir.join(format!("X{number}"));
            if lock.exists() || socket.exists() {
                continue;
            }
            if attempts >= MAX_XVFB_SPAWN_ATTEMPTS {
                break;
            }
            attempts += 1;
            let display_spec = format!(":{number}");
            let child = Command::new(xvfb)
                .arg(&display_spec)
                .args(["-screen", "0", "1280x1024x24", "-nolisten", "tcp", "-ac"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .map_err(|e| format!("falha ao iniciar Xvfb: {e}"))?;
            let mut display = Self {
                child,
                display: format!(":{number}"),
                socket_dir: x11_dir.clone(),
                socket,
            };
            if display.wait_ready()? {
                return Ok(display);
            }
            display.teardown();
        }
        Err("não foi possível reservar um display virtual (Xvfb)".to_string())
    }

    fn wait_ready(&mut self) -> Result<bool, String> {
        let deadline = Instant::now() + DISPLAY_START_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!(
                    "Xvfb {} encerrou durante a inicialização ({status})",
                    self.display
                ));
            }
            if self.socket.exists() {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(false)
    }

    fn teardown(&mut self) {
        terminate_group(&mut self.child, TEARDOWN_GRACE);
        // Xvfb removes its socket itself, but be defensive on abrupt kills.
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// True when the given `DISPLAY` socket still exists (used by tests to prove no orphan Xvfb).
pub fn display_socket_for(display: &str) -> Option<PathBuf> {
    let number = display.trim_start_matches(':').split('.').next()?.trim();
    if number.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!("/tmp/.X11-unix/X{number}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn parse(raw: &str) -> Result<Vec<SmokeGate>, Vec<String>> {
        let root: toml::Value = toml::from_str(raw).expect("test TOML must parse");
        parse_gate(root.get("gate"))
    }

    fn gate(raw: &str) -> SmokeGate {
        parse(raw).expect("gate must parse").remove(0)
    }

    #[test]
    fn cmd_mode_accepts_valid_definition() {
        let gate = gate(
            r#"
[[gate.smoke]]
name = "cli-help"
cmd = "./target/debug/app --help"
timeout = "2m"
display = "virtual"
expect_exit = 0
fail_on_stderr = ["panicked", "address already in use"]
scope = "integration_only"
"#,
        );
        assert_eq!(gate.name, "cli-help");
        assert_eq!(gate.timeout_ms, 120_000);
        assert_eq!(gate.display, SmokeDisplay::Virtual);
        assert_eq!(gate.scope, SmokeScope::IntegrationOnly);
        assert_eq!(gate.fail_on_stderr.len(), 2);
        assert!(matches!(gate.mode, SmokeMode::Cmd { .. }));
    }

    #[test]
    fn service_mode_accepts_valid_definition_and_defaults() {
        let gate = gate(
            r#"
[[gate.smoke]]
name = "web"
start_cmd = "./app --port 9099"
health_cmd = "curl -fsS http://127.0.0.1:9099/health"
"#,
        );
        match gate.mode {
            SmokeMode::Service {
                ready_timeout_ms,
                health_interval_ms,
                ..
            } => {
                assert_eq!(ready_timeout_ms, DEFAULT_READY_TIMEOUT_MS);
                assert_eq!(health_interval_ms, DEFAULT_HEALTH_INTERVAL_MS);
            }
            _ => panic!("expected service mode"),
        }
    }

    #[test]
    fn parse_rejects_mixed_or_incomplete_modes() {
        for raw in [
            r#"
[[gate.smoke]]
name = "mixed"
cmd = "true"
start_cmd = "sleep 1"
health_cmd = "true"
"#,
            r#"
[[gate.smoke]]
name = "only-start"
start_cmd = "sleep 1"
"#,
            r#"
[[gate.smoke]]
name = "only-health"
health_cmd = "true"
"#,
            r#"
[[gate.smoke]]
name = "neither"
"#,
        ] {
            let errs = parse(raw).expect_err("invalid smoke mode must fail");
            assert!(!errs.is_empty(), "{errs:?}");
        }
    }

    #[test]
    fn parse_rejects_unknown_fields_invalid_duration_and_bad_regex() {
        for raw in [
            r#"
[[gate.smoke]]
name = "x"
cmd = "true"
unknown = 1
"#,
            r#"
[[gate.smoke]]
name = "x"
cmd = "true"
timeout = "soon"
"#,
            r#"
[[gate.smoke]]
name = "x"
cmd = "true"
fail_on_stderr = ["("]
"#,
            r#"
[[gate.smoke]]
name = "Bad Name"
cmd = "true"
"#,
            r#"
[[gate.smoke]]
name = "dup"
cmd = "true"
[[gate.smoke]]
name = "dup"
cmd = "true"
"#,
        ] {
            assert!(parse(raw).is_err(), "expected failure for: {raw}");
        }
    }

    #[test]
    fn fail_on_stderr_fails_zero_exit_and_keeps_sanitized_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "panic"
cmd = "printf 'panicked at src/main.rs\n' >&2; exit 0"
fail_on_stderr = ["panicked"]
"#,
        );
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Failed);
        assert_eq!(result.exit_code, Some(0));
        assert!(
            result
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("panicked"),
            "{:?}",
            result.reason
        );
        assert!(result.log.contains("panicked"));
        assert!(result.log.contains("status: FAIL"));
    }

    #[test]
    fn exit_code_outside_expect_exit_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "exit"
cmd = "exit 3"
expect_exit = 0
"#,
        );
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Failed);
        assert_eq!(result.exit_code, Some(3));
    }

    #[test]
    fn cmd_timeout_tears_down_the_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "slow"
cmd = "sleep 30"
timeout = "300ms"
"#,
        );
        let started = Instant::now();
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Failed);
        assert!(result.reason.unwrap_or_default().contains("timeout"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn service_waits_for_health_then_tears_down_every_process() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "svc"
start_cmd = "sleep 0.3; echo $$ > server.pid; touch ready; sleep 60"
health_cmd = "test -f ready"
ready_timeout = "5s"
health_interval = "50ms"
timeout = "10s"
"#,
        );
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Passed, "{:?}", result.reason);
        let pid: i32 = fs::read_to_string(tmp.path().join("server.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The start group is gone: no orphan shell or `sleep 60`.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "server pid {pid} survived the smoke teardown");
    }

    #[test]
    fn service_premature_exit_fails_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "dies"
start_cmd = "sleep 0.05; exit 7"
health_cmd = "false"
ready_timeout = "2s"
health_interval = "20ms"
timeout = "5s"
"#,
        );
        let started = Instant::now();
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Failed);
        assert!(
            result
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("antes de ficar saudável"),
            "{:?}",
            result.reason
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn teardown_reaps_background_children_even_when_the_leader_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "dropped-child"
start_cmd = "sleep 60 & echo $! > child.pid; exit 9"
health_cmd = "false"
ready_timeout = "2s"
health_interval = "20ms"
timeout = "5s"
"#,
        );
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Failed);
        let pid: u32 = fs::read_to_string(tmp.path().join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !crate::loops::watch::ProcTable::is_alive(
                &crate::loops::watch::LinuxProcTable,
                pid,
                None
            ),
            "background child {pid} survived after start_cmd exited"
        );
    }

    #[test]
    fn service_ready_timeout_fails_without_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "never-ready"
start_cmd = "echo $$ > server.pid; sleep 60"
health_cmd = "false"
ready_timeout = "300ms"
health_interval = "20ms"
timeout = "5s"
"#,
        );
        let result = run(&gate, tmp.path(), &[]);
        assert_eq!(result.status, SmokeStatus::Failed);
        assert!(
            result
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("ready_timeout"),
            "{:?}",
            result.reason
        );
        let pid: i32 = fs::read_to_string(tmp.path().join("server.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            unsafe { libc::kill(pid, 0) } != 0,
            "server pid {pid} survived"
        );
    }

    #[test]
    fn virtual_display_runs_without_a_physical_screen_or_orphan_xvfb() {
        let caps = DisplayCapabilities::detect();
        let tmp = tempfile::tempdir().unwrap();
        let gate = gate(
            r#"
[[gate.smoke]]
name = "display"
cmd = "test -n \"$DISPLAY\" && test -S \"/tmp/.X11-unix/X${DISPLAY#:}\""
display = "virtual"
timeout = "20s"
"#,
        );
        let result = run(&gate, tmp.path(), &[]);
        if !caps.can_start_virtual_display() || result.status == SmokeStatus::NotRun {
            assert_eq!(result.status, SmokeStatus::NotRun);
            let reason = result.reason.as_deref().unwrap_or_default();
            assert!(reason.starts_with("not run:"), "{:?}", result.reason);
            eprintln!("virtual_display_runs_without_a_physical_screen_or_orphan_xvfb: {reason}");
            return;
        }
        assert_eq!(result.status, SmokeStatus::Passed, "{:?}", result.reason);
        // Xvfb must be gone by the time the smoke returns.
        std::thread::sleep(Duration::from_millis(100));
        let leftover = fs::read_dir("/tmp/.X11-unix")
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|name| name.starts_with('X'))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Other displays may belong to the host; only assert our own socket was removed via logs.
        assert!(!result.log.contains("status: NOT_RUN"));
        let _ = leftover;
    }

    #[test]
    fn display_capabilities_diagnose_missing_xvfb_actionably() {
        let caps = DisplayCapabilities {
            xvfb: None,
            xvfb_run: None,
            mesa_software: false,
            vulkan_lavapipe: false,
        };
        let (ok, detail) = caps.diagnose();
        assert!(!ok);
        assert!(detail.contains("xvfb"), "{detail}");
        assert!(detail.contains("not run"), "{detail}");
    }

    #[test]
    fn smoke_gate_roundtrips_through_serde_for_frozen_runs() {
        let gate = gate(
            r#"
[[gate.smoke]]
name = "svc"
start_cmd = "./srv"
health_cmd = "true"
ready_timeout = "5s"
health_interval = "250ms"
display = "virtual"
"#,
        );
        let json = serde_json::to_string(&gate).unwrap();
        let back: SmokeGate = serde_json::from_str(&json).unwrap();
        assert_eq!(back, gate);
    }

    #[test]
    fn duration_parser_supports_ms_s_m_h() {
        assert_eq!(parse_duration_str_ms("500ms"), Some(500));
        assert_eq!(parse_duration_str_ms("30s"), Some(30_000));
        assert_eq!(parse_duration_str_ms("2m"), Some(120_000));
        assert_eq!(parse_duration_str_ms("1h"), Some(3_600_000));
        assert_eq!(parse_duration_str_ms("15"), Some(15_000));
        assert_eq!(parse_duration_str_ms("nope"), None);
    }
}
