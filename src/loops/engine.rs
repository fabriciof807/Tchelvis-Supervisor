use crate::loops::adapters::{
    build_diff_only_prompt, build_prompt, command as adapter_command, command_with_options,
    summarize_gate_output, AdapterResult, CommandOptions, DiffOnlyPromptInput, EventParser,
    PassedGate, UpcomingGate, AGY_DIFF_ONLY_MAX_BYTES, DIFF_ONLY_SYSTEM_PROMPT,
    MAX_PASSED_GATE_CMD_CHARS, PRESET_POLYGLOT_GATE_SUMMARY, STDIN_DIFF_ONLY_MAX_BYTES,
};
use crate::loops::artifacts::{
    collect_output, prepare_exchange, CAMPAIGN_CONTEXT_ARTIFACT, EXCHANGE_DIR, MAX_ARTIFACT_BYTES,
    OUT_DIR,
};
use crate::loops::disk::{check_min_free_disk, DiskSpaceProbe};
use crate::loops::heavy_queue::{AcquireOutcome, HeavyQueue};
use crate::loops::infra::{self, InfraPauseSink};
use crate::loops::interactive::{
    InteractiveEvent, InteractiveIo, InteractivePoll, InteractiveSession, StageBudgetLimits,
};
use crate::loops::models::ModelSource;
use crate::loops::preflight::{ProbeRecord, ProbeTempDir};
use crate::loops::process::{
    run_process_with_budget_and_activity, Clock, DeadlineAction, Limits, Outcome, StopSnapshot,
    ToolExtensionTracker, ToolTimeoutBudget, ToolWatch, DEFAULT_CPU_DELTA_THRESHOLD_MS,
};
use crate::loops::report::{parse_cycle_artifact, render_report_with_secrets, sanitize_multiline};
use crate::loops::routing::RoutingNotice;
use crate::loops::sandbox::{
    apply_extra_env, wrap_for_command, wrap_for_provider, wrap_for_provider_readonly_empty,
    Sandbox, SandboxedCommand,
};
use crate::loops::smoke::{self, SmokeRequest, SmokeResult};
use crate::loops::state::{
    redact_loop_text, sanitize_single_line, save_state, ActiveStage, CallerInfo, Execution,
    FailureKind, ReworkMetrics, RunState, RunStatus, ScopeViolationDetail, StopDiagnostic,
    StopLimit, StopProcess, ToolSignal, ToolSilence, ToolSource, Usage, LOOP_STATE_SCHEMA_VERSION,
};
use crate::loops::usage_report::write_usage_report;
use crate::loops::verdict::{
    parse_confidence, parse_verdict, summary_line, Confidence, MAX_SUMMARY_CHARS,
};
use crate::loops::workflow::{
    format_duration_secs, AutofixMode, EffectiveStageTimeouts, GateMode, ModelChoice, Provider,
    Stage, StageCondition, Workflow, DEFAULT_COMMAND_ARTIFACT_BYTES,
};
use crate::loops::workspace::{DiffStats, Workspace};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const HEARTBEAT_INTERVAL_MS: u64 = 10_000;
pub const PROBE_SAMPLE_INTERVAL_MS: u64 = 10_000;
pub const SILENT_SAMPLE_DELAY_MS: u64 = 30_000;
/// How often the interactive driver samples the stage tree CPU from `/proc`.
const INTERACTIVE_CPU_SAMPLE: Duration = Duration::from_millis(500);
const MAX_PROBE_ENTRIES: usize = 100_000;
const MAX_REASON_CHARS: usize = 500;
/// Upper bounds on what a single stop diagnostic keeps, so a wedged stage cannot bloat the state.
const MAX_STOP_TOOLS: usize = 10;
const MAX_STOP_PROCESSES: usize = 20;
const MAX_STOP_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// One-shot CLI invocation with the whole prompt on `stdin` (historical behavior).
    #[default]
    Headless,
    /// Long-lived structured session with mid-turn messages (e.g. time warnings).
    Interactive,
}

impl ExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Headless => "headless",
            Self::Interactive => "interactive",
        }
    }

    pub fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageOutcome {
    Ok,
    NonZeroExit(i32),
    Signaled(i32),
    TimedOut,
    Stalled,
    BudgetExceeded,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StageResult {
    pub outcome: StageOutcome,
    pub usage: Usage,
    pub error: Option<String>,
    /// Final assistant text captured from the provider stream, when available.
    pub response_text: Option<String>,
    /// Filled only when the engine cut the stage short; see [`StopDiagnostic`].
    pub stop: Option<StopDiagnostic>,
    /// The longest silence past `stall_secs` that an open tool made acceptable.
    pub tool_silence: Option<ToolSilence>,
}

impl Default for StageResult {
    fn default() -> Self {
        Self {
            outcome: StageOutcome::Ok,
            usage: Usage::default(),
            error: None,
            response_text: None,
            stop: None,
            tool_silence: None,
        }
    }
}

/// Run-level input artifacts injected into every stage regardless of its declared `reads`.
/// Resume notes and the feature's shared context always travel with the run.
#[allow(dead_code)]
pub(crate) fn run_level_reads(run_dir: &Path) -> Vec<(String, PathBuf)> {
    collect_run_level_reads(run_dir, false)
}

/// Run-level reads for a specific stage: `resume.md` always travels; `campaign-context.md` is
/// omitted for `diff_only` stages unless explicitly declared in `stage.reads`.
pub fn run_level_reads_for_stage(run_dir: &Path, stage: &Stage) -> Vec<(String, PathBuf)> {
    let omit_campaign =
        stage.diff_only && !stage.reads.iter().any(|r| r == CAMPAIGN_CONTEXT_ARTIFACT);
    collect_run_level_reads(run_dir, omit_campaign)
}

fn collect_run_level_reads(run_dir: &Path, omit_campaign: bool) -> Vec<(String, PathBuf)> {
    let mut reads = Vec::new();
    let names: &[&str] = if omit_campaign {
        &["resume.md"]
    } else {
        &["resume.md", CAMPAIGN_CONTEXT_ARTIFACT]
    };
    for name in names {
        let path = run_dir.join(name);
        if path.is_file() {
            reads.push((name.to_string(), path));
        }
    }
    reads
}

fn latest_archived_artifact(run_dir: &Path, writes: &str) -> Option<String> {
    let entries = fs::read_dir(run_dir).ok()?;
    let mut best: Option<(u32, u32, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((cycle, gate_retry, artifact)) = parse_cycle_artifact(&name) else {
            continue;
        };
        if artifact != writes {
            continue;
        }
        let key = (cycle, gate_retry);
        if best
            .as_ref()
            .is_none_or(|(best_cycle, best_gate, _)| key > (*best_cycle, *best_gate))
        {
            best = Some((cycle, gate_retry, entry.path()));
        }
    }
    best.and_then(|(_, _, path)| fs::read_to_string(path).ok())
}

pub struct StageRequest<'a> {
    pub run_id: &'a str,
    pub cycle: u32,
    pub exec_seq: usize,
    pub stage: &'a Stage,
    /// Specific check command to run when executing a multi-check gate stage.
    pub command_override: Option<&'a str>,
    /// Effective provider/model for this attempt (set by `escalate` or `fallback`); `None` for `command` stages.
    pub choice: Option<ModelChoice>,
    pub workspace: &'a Path,
    pub prompt: &'a str,
    /// True while a `diff_only` stage runs with its inline L1 prompt.
    pub diff_only_active: bool,
    pub log_path: &'a Path,
    pub limits: Limits,
    pub tool_stall: Duration,
    pub budget: StageBudgetLimits,
    pub cancel: &'a AtomicBool,
    pub pulse: &'a dyn Fn(bool),
}

pub trait StageRunner {
    fn run(&mut self, req: StageRequest<'_>) -> StageResult;

    /// Same as [`StageRunner::run`], with a tool-timeout budget the runner may extend.
    fn run_with_budget(
        &mut self,
        req: StageRequest<'_>,
        _budget: Option<&mut ToolTimeoutBudget>,
    ) -> StageResult {
        self.run(req)
    }

    /// Runs a transactional autofix command inside the configured sandbox. The default
    /// implementation delegates to the regular runner so scripted/test runners can observe it.
    fn run_autofix(&mut self, req: StageRequest<'_>, _extra_env: &[(&str, &str)]) -> StageResult {
        self.run_with_budget(req, None)
    }

    /// Runs one `[[gate.smoke]]` entry. The default implementation has no sandbox; the production
    /// runner overrides it to reuse the run's `bwrap` sandbox.
    fn run_smoke_gate(&mut self, req: SmokeRequest<'_>) -> SmokeResult {
        smoke::run_request(&req)
    }
}

pub trait EvidenceRecorder {
    fn record(&mut self, provider: Provider, model: Option<&str>, now_ms: i64);
    fn discard(&mut self, provider: Provider, model: Option<&str>);
}

pub struct ProcessStageRunner<'a> {
    pub sandbox: &'a dyn Sandbox,
    pub clock: &'a dyn Clock,
    pub opencode_api_key: Option<String>,
    pub extra_secrets: Vec<String>,
    pub execution_mode: ExecutionMode,
    pub warn_before_timeout: Duration,
    pub interactive_launcher: Box<dyn InteractiveLauncher + 'a>,
}

/// Creates the structured session used by [`ExecutionMode::Interactive`].
pub trait InteractiveLauncher {
    fn launch(
        &mut self,
        provider: Provider,
        model: Option<&str>,
        sandboxed: &SandboxedCommand,
    ) -> anyhow::Result<Box<dyn InteractiveIo>>;
}

/// Production launcher: spawns the provider CLI inside the already-wrapped sandbox.
pub struct SpawnInteractiveLauncher;

impl InteractiveLauncher for SpawnInteractiveLauncher {
    fn launch(
        &mut self,
        provider: Provider,
        model: Option<&str>,
        sandboxed: &SandboxedCommand,
    ) -> anyhow::Result<Box<dyn InteractiveIo>> {
        Ok(Box::new(InteractiveSession::spawn(
            &sandboxed.argv,
            &sandboxed.env,
            &sandboxed.cwd,
            provider,
            model,
        )?))
    }
}

impl<'a> ProcessStageRunner<'a> {
    pub fn new(sandbox: &'a dyn Sandbox, clock: &'a dyn Clock) -> Self {
        Self {
            sandbox,
            clock,
            opencode_api_key: None,
            extra_secrets: Vec::new(),
            execution_mode: ExecutionMode::Headless,
            warn_before_timeout: Duration::from_secs(
                crate::loops::config::DEFAULT_WARN_BEFORE_TIMEOUT_SECS,
            ),
            interactive_launcher: Box::new(SpawnInteractiveLauncher),
        }
    }

    pub fn with_execution_mode(mut self, mode: ExecutionMode) -> Self {
        self.execution_mode = mode;
        self
    }

    pub fn with_warn_before_timeout(mut self, warn: Duration) -> Self {
        self.warn_before_timeout = warn;
        self
    }

    pub fn with_interactive_launcher(
        mut self,
        launcher: Box<dyn InteractiveLauncher + 'a>,
    ) -> Self {
        self.interactive_launcher = launcher;
        self
    }

    pub fn with_opencode_api_key(mut self, key: Option<String>) -> Self {
        self.opencode_api_key = key.filter(|k| !k.is_empty());
        self
    }

    pub fn with_extra_secrets(mut self, extra_secrets: Vec<String>) -> Self {
        self.extra_secrets = extra_secrets;
        self
    }

    fn run_command_stage(
        &self,
        req: &StageRequest<'_>,
        command: &str,
        extra_refs: &[&str],
        budget: Option<&mut ToolTimeoutBudget>,
        extra_env: &[(&str, &str)],
    ) -> StageResult {
        let mut sandboxed = match wrap_for_command(self.sandbox, command, req.workspace) {
            Ok(s) => s,
            Err(e) => {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
        };
        apply_extra_env(&mut sandboxed.env, extra_env);

        let mut sampler = WorkspaceSampler::new(req.workspace, self.clock)
            .with_extra_dirs(self.sandbox.extra_activity_dirs())
            .with_skip_target(self.sandbox.build_cache_upper().is_some());
        let pulse = req.pulse;
        let limits = Limits {
            timeout: req.limits.timeout,
            stall: req.limits.timeout,
        };
        let mut stop_snapshot: Option<StopSnapshot> = None;
        let proc_res = run_process_with_budget_and_activity(
            sandboxed,
            b"",
            req.log_path,
            limits,
            self.clock,
            req.cancel,
            &mut |_| {
                pulse(true);
            },
            &mut |silent_for_ms| {
                pulse(false);
                if sampler.sample_if_silent(silent_for_ms) {
                    pulse(true);
                    true
                } else {
                    false
                }
            },
            &mut || pulse(true),
            None,
            budget,
            &mut stop_snapshot,
        );

        let interrupted = matches!(
            &proc_res,
            Ok(Outcome::Stalled) | Ok(Outcome::TimedOut) | Ok(Outcome::Cancelled)
        );
        let stop = if interrupted {
            stop_snapshot.map(|snapshot| StopDiagnostic {
                last_event: None,
                last_output_at_ms: snapshot.last_output_at_ms,
                silent_ms: snapshot.silent_ms,
                cli_alive: snapshot.cli_alive,
                running_tools: None,
                processes: snapshot.processes,
                processes_total: snapshot.processes_total,
                limit: snapshot.limit,
                limit_secs: None,
                tool_signal: snapshot.tool_signal,
            })
        } else {
            None
        };

        match proc_res {
            Err(e) => StageResult {
                outcome: StageOutcome::Error,
                usage: Usage::default(),
                error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                response_text: None,
                stop: None,
                tool_silence: None,
            },
            Ok(Outcome::Exited(0)) => StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage::default(),
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            },
            Ok(Outcome::Exited(code)) => {
                let log_error = infra_error_from_log(req.log_path, extra_refs);
                StageResult {
                    outcome: StageOutcome::NonZeroExit(code),
                    usage: Usage::default(),
                    error: prefer_infra_log_error(None, log_error, || {
                        format!("comando retornou código {code}")
                    }),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                }
            }
            Ok(Outcome::Signaled(sig)) => {
                let log_error = infra_error_from_log(req.log_path, extra_refs);
                StageResult {
                    outcome: StageOutcome::Signaled(sig),
                    usage: Usage::default(),
                    error: prefer_infra_log_error(None, log_error, || {
                        format!("processo encerrado pelo sinal {sig}")
                    }),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                }
            }
            Ok(Outcome::TimedOut) => StageResult {
                outcome: StageOutcome::TimedOut,
                usage: Usage::default(),
                error: None,
                response_text: None,
                stop,
                tool_silence: None,
            },
            Ok(Outcome::Stalled) => StageResult {
                outcome: StageOutcome::Stalled,
                usage: Usage::default(),
                error: None,
                response_text: None,
                stop,
                tool_silence: None,
            },
            Ok(Outcome::Cancelled) => StageResult {
                outcome: StageOutcome::Cancelled,
                usage: Usage::default(),
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            },
        }
    }
}

impl<'a> ProcessStageRunner<'a> {
    fn run_interactive_stage(
        &mut self,
        req: &StageRequest<'_>,
        provider: Provider,
        model: Option<&str>,
        extra_refs: &[&str],
        budget: Option<&mut ToolTimeoutBudget>,
    ) -> StageResult {
        let argv = match InteractiveSession::command(provider, model) {
            Ok(argv) => argv,
            Err(e) => {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
        };

        let sandboxed = match wrap_for_provider(
            self.sandbox,
            provider,
            &argv,
            req.workspace,
            &req.log_path.with_extension("scratch"),
            self.opencode_api_key.as_deref(),
        ) {
            Ok(sandboxed) => sandboxed,
            Err(e) => {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
        };

        let mut session = match self
            .interactive_launcher
            .launch(provider, model, &sandboxed)
        {
            Ok(session) => session,
            Err(e) => {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
        };

        if let Some(parent) = req.log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(req.log_path)
            .ok();

        if let Err(e) = session.send_message(req.prompt) {
            let _ = session.cancel();
            return StageResult {
                outcome: StageOutcome::Error,
                usage: session.usage(),
                error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                response_text: None,
                stop: None,
                tool_silence: None,
            };
        }
        write_interactive_log(&mut log, "[interactive] prompt enviado");

        let limit_ms = duration_ms(req.limits.timeout);
        let warn_ms = duration_ms(self.warn_before_timeout);
        let budget_params = budget
            .as_ref()
            .map(|b| (b.cap, b.extension_slice, b.cpu_delta_threshold_ms));
        let mut ext_tracker = budget_params
            .map(|(cap, slice, _)| ToolExtensionTracker::new(req.limits.timeout, cap, slice));
        let cpu_delta_threshold_ms = budget_params
            .map_or(DEFAULT_CPU_DELTA_THRESHOLD_MS, |(_, _, threshold)| {
                threshold
            });
        let mut ext_tool_active_at_timeout = false;
        let mut cpu_previous = if budget_params.is_some() {
            interactive_tree_cpu_ms(&*session, req.workspace)
        } else {
            0
        };
        let mut last_cpu_sample = Instant::now();
        let mut sampler = WorkspaceSampler::new(req.workspace, self.clock)
            .with_extra_dirs(self.sandbox.extra_activity_dirs())
            .with_skip_target(self.sandbox.build_cache_upper().is_some());
        let pulse = req.pulse;
        let started = self.clock.monotonic_ms();
        let mut last_activity = started;
        let mut last_output_at_ms: Option<i64> = None;
        let mut silent_ms = 0u64;
        let mut warned = false;
        let mut timed_out = false;
        let mut stalled = false;
        let mut cancelled = false;
        let mut processes: Vec<StopProcess> = Vec::new();
        let mut processes_total = 0usize;

        loop {
            if req.cancel.load(Ordering::Relaxed) {
                cancelled = true;
                if let Some(pid) = session.child_pid() {
                    processes = crate::loops::process::snapshot_process_tree(pid, req.workspace);
                    processes_total = processes.len();
                }
                let _ = session.cancel();
                break;
            }

            // Workspace writes and child CPU keep a silent but busy tool alive, exactly like
            // the one-shot monitor: silence alone must not fake a stall.
            pulse(false);
            let probe_now = self.clock.monotonic_ms();
            let mut progress = sampler.sample_if_silent(probe_now.saturating_sub(last_activity));
            if budget_params.is_some() && last_cpu_sample.elapsed() >= INTERACTIVE_CPU_SAMPLE {
                let current = interactive_tree_cpu_ms(&*session, req.workspace);
                if current.saturating_sub(cpu_previous) >= cpu_delta_threshold_ms {
                    progress = true;
                }
                cpu_previous = current;
                last_cpu_sample = Instant::now();
            }
            if progress {
                pulse(true);
                last_activity = probe_now;
            }

            let now = self.clock.monotonic_ms();
            let elapsed = now.saturating_sub(started);
            silent_ms = now.saturating_sub(last_activity);
            let open_tool = matches!(
                session.tool_view(),
                crate::loops::adapters::ToolView::Open(_)
            );

            // The deadline slides via `ToolExtensionTracker` up to the effective cap, so the
            // warning is always measured against the deadline that will actually expire.
            if let Some(tracker) = ext_tracker.as_mut() {
                if progress {
                    tracker.record_progress(elapsed);
                }
                match tracker.on_deadline_check(elapsed, open_tool) {
                    DeadlineAction::Continue => {}
                    DeadlineAction::Extend => {
                        write_interactive_log(
                            &mut log,
                            &format!(
                                "[interactive] prazo estendido para {}s",
                                tracker.current_deadline_ms() / 1000
                            ),
                        );
                    }
                    DeadlineAction::Expire { tool_active } => {
                        timed_out = true;
                        ext_tool_active_at_timeout = tool_active;
                        if let Some(pid) = session.child_pid() {
                            processes =
                                crate::loops::process::snapshot_process_tree(pid, req.workspace);
                            processes_total = processes.len();
                        }
                        let _ = session.cancel();
                        break;
                    }
                }
            } else if elapsed >= limit_ms {
                timed_out = true;
                if let Some(pid) = session.child_pid() {
                    processes = crate::loops::process::snapshot_process_tree(pid, req.workspace);
                    processes_total = processes.len();
                }
                let _ = session.cancel();
                break;
            }

            let stall_limit = if open_tool {
                req.tool_stall
            } else {
                req.limits.stall
            };
            if silent_ms >= duration_ms(stall_limit) {
                stalled = true;
                if let Some(pid) = session.child_pid() {
                    processes = crate::loops::process::snapshot_process_tree(pid, req.workspace);
                    processes_total = processes.len();
                }
                let _ = session.cancel();
                break;
            }

            let effective_limit_ms = ext_tracker
                .as_ref()
                .map_or(limit_ms, |tracker| tracker.current_deadline_ms());
            let remaining_ms = effective_limit_ms.saturating_sub(elapsed);
            if !warned && warn_ms > 0 && remaining_ms <= warn_ms {
                let minutes = remaining_ms.div_ceil(60_000).max(1);
                let warning = format!(
                    "Faltam {minutes} min para o limite da etapa: salve o progresso, evite novos rebuilds completos e rode apenas os testes direcionados"
                );
                if let Err(e) = session.send_message(&warning) {
                    let _ = session.cancel();
                    return StageResult {
                        outcome: StageOutcome::Error,
                        usage: session.usage(),
                        error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                        response_text: None,
                        stop: None,
                        tool_silence: None,
                    };
                }
                warned = true;
                write_interactive_log(
                    &mut log,
                    &format!("[interactive] aviso de tempo enviado ({minutes} min)"),
                );
            }

            match session.poll_event(Duration::from_millis(100)) {
                Ok(InteractivePoll::Event(event)) => {
                    let event_now = self.clock.monotonic_ms();
                    last_activity = event_now;
                    last_output_at_ms = Some(self.clock.now_ms());
                    pulse(true);
                    if let Some(tracker) = ext_tracker.as_mut() {
                        // A streamed event is the interactive analog of a stdout byte: it
                        // proves the CLI is still doing work and may extend the deadline.
                        tracker.record_progress(event_now.saturating_sub(started));
                    }
                    log_interactive_event(&mut log, &event);
                    if !req.budget.is_empty()
                        && matches!(
                            event,
                            InteractiveEvent::UsageUpdated(_)
                                | InteractiveEvent::TurnComplete { .. }
                        )
                    {
                        let current_usage = session.usage();
                        if let Some(reason) = req.budget.exceeded_reason(&current_usage) {
                            write_interactive_log(
                                &mut log,
                                &format!("[interactive] orçamento excedido: {reason}"),
                            );
                            let _ = session.cancel();
                            return StageResult {
                                outcome: StageOutcome::BudgetExceeded,
                                usage: current_usage,
                                error: Some(sanitize_reason(&reason, extra_refs)),
                                response_text: None,
                                stop: None,
                                tool_silence: None,
                            };
                        }
                    }
                    if matches!(event, InteractiveEvent::TurnComplete { .. })
                        && !session.has_active_turn()
                    {
                        break;
                    }
                }
                Ok(InteractivePoll::Timeout) => {}
                Ok(InteractivePoll::Eof) => break,
                Err(e) => {
                    let _ = session.cancel();
                    return StageResult {
                        outcome: StageOutcome::Error,
                        usage: session.usage(),
                        error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                        response_text: None,
                        stop: None,
                        tool_silence: None,
                    };
                }
            }
        }

        if let Some(budget) = budget {
            budget.extensions_granted = ext_tracker
                .as_ref()
                .map_or(0, ToolExtensionTracker::extensions_granted);
            budget.tool_active_at_timeout = ext_tool_active_at_timeout;
        }

        if timed_out || stalled || cancelled {
            let stream = session.finish_interrupted();
            let has_open_tool = stream
                .running_tools
                .as_ref()
                .is_some_and(|tools| tools.iter().any(|t| !t.trim().is_empty()));
            let stop = StopDiagnostic {
                last_event: stream.last_event.clone(),
                last_output_at_ms,
                silent_ms,
                cli_alive: true,
                running_tools: stream.running_tools.clone(),
                processes,
                processes_total,
                limit: stalled.then_some(if has_open_tool {
                    StopLimit::ToolStall
                } else {
                    StopLimit::Stall
                }),
                limit_secs: stalled.then_some(
                    duration_ms(if has_open_tool {
                        req.tool_stall
                    } else {
                        req.limits.stall
                    }) / 1000,
                ),
                tool_signal: None,
            };
            let outcome = if cancelled {
                StageOutcome::Cancelled
            } else if timed_out {
                StageOutcome::TimedOut
            } else {
                StageOutcome::Stalled
            };
            let tool_silence = (stalled && has_open_tool).then_some(ToolSilence {
                longest_ms: silent_ms,
                source: ToolSource::Events,
            });
            return StageResult {
                outcome,
                usage: stream.usage,
                error: stream.error.map(|e| sanitize_reason(&e, extra_refs)),
                response_text: None,
                stop: (!cancelled).then_some(stop),
                tool_silence,
            };
        }

        // A `TurnComplete` (or an early EOF) leaves the long-lived CLI waiting on stdin.
        // Close it, drain the rest of the stream and reap the child so its exit status can
        // be validated by `finish`.
        if let Err(e) = session.shutdown() {
            return StageResult {
                outcome: StageOutcome::Error,
                usage: session.usage(),
                error: Some(sanitize_reason(&format!("{e:#}"), extra_refs)),
                response_text: None,
                stop: None,
                tool_silence: None,
            };
        }
        let parsed = session.finish();
        let outcome = if parsed.error.is_some() {
            StageOutcome::Error
        } else {
            StageOutcome::Ok
        };
        StageResult {
            outcome,
            usage: parsed.usage,
            error: parsed.error.map(|e| sanitize_reason(&e, extra_refs)),
            response_text: parsed.response_text,
            stop: None,
            tool_silence: None,
        }
    }

    fn run_inner(
        &mut self,
        req: StageRequest<'_>,
        budget: Option<&mut ToolTimeoutBudget>,
    ) -> StageResult {
        if let Some(cmd_str) = req
            .command_override
            .or(req.stage.command.as_deref())
            .or_else(|| req.stage.checks.first().map(String::as_str))
        {
            let extra_refs: Vec<&str> = self.extra_secrets.iter().map(|s| s.as_str()).collect();
            return self.run_command_stage(&req, cmd_str, &extra_refs, budget, &[]);
        }

        let choice = req.choice.clone().unwrap_or_else(|| ModelChoice {
            provider: req.stage.provider.expect("LLM stage has provider"),
            model: req.stage.model.clone(),
        });
        let provider = choice.provider;

        // `diff_only` is always one-shot headless, even when the run is in interactive mode.
        if self.execution_mode.is_interactive() && !req.stage.diff_only {
            let secrets = self.extra_secrets.clone();
            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            return self.run_interactive_stage(
                &req,
                provider,
                choice.model.as_deref(),
                &refs,
                budget,
            );
        }
        let extra_refs: Vec<&str> = self.extra_secrets.iter().map(|s| s.as_str()).collect();
        let toolless_diff_only =
            req.diff_only_active && matches!(provider, Provider::Claude | Provider::Pi);

        let cmd = match if toolless_diff_only {
            command_with_options(
                provider,
                choice.model.as_deref(),
                req.prompt,
                CommandOptions {
                    no_tools: true,
                    system_prompt: Some(DIFF_ONLY_SYSTEM_PROMPT),
                },
            )
        } else {
            adapter_command(provider, choice.model.as_deref(), req.prompt)
        } {
            Ok(c) => c,
            Err(e) => {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(&format!("{e:#}"), &extra_refs)),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
        };

        let scratch = req.log_path.with_extension("scratch");
        let mut isolated_dir: Option<ProbeTempDir> = None;
        let sandboxed = if toolless_diff_only {
            let log_dir = req.log_path.parent().unwrap_or_else(|| Path::new("."));
            let run_dir = if log_dir.file_name().and_then(|n| n.to_str()) == Some("logs") {
                log_dir.parent().unwrap_or(log_dir)
            } else {
                log_dir
            };
            let scratch_root = run_dir.join("scratch");
            if let Err(e) = fs::create_dir_all(&scratch_root) {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(
                        &format!("falha ao criar diretório isolado para diff_only: {e:#}"),
                        &extra_refs,
                    )),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
            let dir = match ProbeTempDir::new_in(&scratch_root, "tchelvis-diff-only-") {
                Ok(d) => d,
                Err(e) => {
                    return StageResult {
                        outcome: StageOutcome::Error,
                        usage: Usage::default(),
                        error: Some(sanitize_reason(
                            &format!("falha ao criar diretório temporário para diff_only: {e:#}"),
                            &extra_refs,
                        )),
                        response_text: None,
                        stop: None,
                        tool_silence: None,
                    };
                }
            };
            let wrapped = wrap_for_provider_readonly_empty(
                self.sandbox,
                provider,
                &cmd.argv,
                dir.path(),
                &scratch,
                self.opencode_api_key.as_deref(),
            );
            isolated_dir = Some(dir);
            wrapped
        } else {
            wrap_for_provider(
                self.sandbox,
                provider,
                &cmd.argv,
                req.workspace,
                // One scratch directory per stage execution, so a stage never inherits another's files.
                &scratch,
                self.opencode_api_key.as_deref(),
            )
        };
        let sandboxed = match sandboxed {
            Ok(s) => s,
            Err(e) => {
                return StageResult {
                    outcome: StageOutcome::Error,
                    usage: Usage::default(),
                    error: Some(sanitize_reason(&format!("{e:#}"), &extra_refs)),
                    response_text: None,
                    stop: None,
                    tool_silence: None,
                };
            }
        };
        let _isolated_dir = isolated_dir;

        // The monitor asks the parser what is open while `on_line` feeds it, so the parser is
        // shared through a `RefCell` rather than moved into one closure.
        let parser = RefCell::new(EventParser::new(provider));
        let mut sampler = if toolless_diff_only {
            None
        } else {
            Some(
                WorkspaceSampler::new(req.workspace, self.clock)
                    .with_extra_dirs(self.sandbox.extra_activity_dirs())
                    .with_skip_target(self.sandbox.build_cache_upper().is_some()),
            )
        };
        let pulse = req.pulse;
        let mut tool_watch = ToolWatch {
            limit: req.tool_stall,
            view: &mut || parser.borrow().tool_view(),
            silence: None,
        };

        let mut stop_snapshot: Option<StopSnapshot> = None;
        let proc_res = run_process_with_budget_and_activity(
            sandboxed,
            &cmd.stdin,
            req.log_path,
            req.limits,
            self.clock,
            req.cancel,
            &mut |line| {
                parser.borrow_mut().line(line);
                pulse(true);
            },
            &mut |silent_for_ms| {
                pulse(false);
                if let Some(sampler) = sampler.as_mut() {
                    if sampler.sample_if_silent(silent_for_ms) {
                        pulse(true);
                        return true;
                    }
                }
                false
            },
            &mut || pulse(true),
            Some(&mut tool_watch),
            budget,
            &mut stop_snapshot,
        );
        let tool_silence = tool_watch.silence;
        let parser = parser.into_inner();

        // A stage the engine ended never reaches its own settled event, so the parser must not
        // report the resulting silence as a provider failure.
        let interrupted = matches!(
            &proc_res,
            Ok(Outcome::Stalled) | Ok(Outcome::TimedOut) | Ok(Outcome::Cancelled)
        );
        let (parsed, stop) = if interrupted {
            let stream = parser.finish_interrupted();
            let stop = stop_snapshot.map(|snapshot| StopDiagnostic {
                last_event: stream.last_event.clone(),
                last_output_at_ms: snapshot.last_output_at_ms,
                silent_ms: snapshot.silent_ms,
                cli_alive: snapshot.cli_alive,
                running_tools: stream.running_tools.clone(),
                processes: snapshot.processes,
                processes_total: snapshot.processes_total,
                limit: snapshot.limit,
                limit_secs: (snapshot.limit == Some(StopLimit::ToolStall))
                    .then_some(req.tool_stall.as_secs()),
                tool_signal: snapshot.tool_signal,
            });
            (
                AdapterResult {
                    usage: stream.usage,
                    error: stream.error,
                    response_text: None,
                },
                stop,
            )
        } else {
            (parser.finish(), None)
        };

        let parsed_error = parsed.error.map(|e| sanitize_reason(&e, &extra_refs));
        let parsed_response_text = parsed.response_text;
        let log_error = infra_error_from_log(req.log_path, &extra_refs);
        match proc_res {
            Err(e) => StageResult {
                outcome: StageOutcome::Error,
                usage: parsed.usage,
                error: Some(sanitize_reason(&format!("{e:#}"), &extra_refs)),
                response_text: parsed_response_text,
                stop: None,
                tool_silence,
            },
            Ok(Outcome::Exited(0)) => {
                if parsed_error.is_some() {
                    StageResult {
                        outcome: StageOutcome::Error,
                        usage: parsed.usage,
                        error: parsed_error,
                        response_text: parsed_response_text,
                        stop: None,
                        tool_silence,
                    }
                } else {
                    StageResult {
                        outcome: StageOutcome::Ok,
                        usage: parsed.usage,
                        error: None,
                        response_text: parsed_response_text,
                        stop: None,
                        tool_silence,
                    }
                }
            }
            Ok(Outcome::Exited(code)) => StageResult {
                outcome: StageOutcome::NonZeroExit(code),
                usage: parsed.usage,
                error: prefer_infra_log_error(parsed_error, log_error, || {
                    format!("processo retornou código de saída {code}")
                }),
                response_text: parsed_response_text,
                stop: None,
                tool_silence,
            },
            Ok(Outcome::Signaled(sig)) => StageResult {
                outcome: StageOutcome::Signaled(sig),
                usage: parsed.usage,
                error: prefer_infra_log_error(parsed_error, log_error, || {
                    format!("processo encerrado pelo sinal {sig}")
                }),
                response_text: parsed_response_text,
                stop: None,
                tool_silence,
            },
            Ok(Outcome::TimedOut) => StageResult {
                outcome: StageOutcome::TimedOut,
                usage: parsed.usage,
                error: parsed_error,
                response_text: parsed_response_text,
                stop,
                tool_silence,
            },
            Ok(Outcome::Stalled) => StageResult {
                outcome: StageOutcome::Stalled,
                usage: parsed.usage,
                error: parsed_error,
                response_text: parsed_response_text,
                stop,
                tool_silence,
            },
            Ok(Outcome::Cancelled) => StageResult {
                outcome: StageOutcome::Cancelled,
                usage: parsed.usage,
                error: parsed_error,
                response_text: parsed_response_text,
                stop: None,
                tool_silence,
            },
        }
    }
}

impl<'a> StageRunner for ProcessStageRunner<'a> {
    fn run(&mut self, req: StageRequest<'_>) -> StageResult {
        self.run_inner(req, None)
    }

    fn run_with_budget(
        &mut self,
        req: StageRequest<'_>,
        budget: Option<&mut ToolTimeoutBudget>,
    ) -> StageResult {
        self.run_inner(req, budget)
    }

    fn run_autofix(&mut self, req: StageRequest<'_>, extra_env: &[(&str, &str)]) -> StageResult {
        let Some(cmd_str) = req
            .command_override
            .or(req.stage.command.as_deref())
            .or_else(|| req.stage.checks.first().map(String::as_str))
        else {
            return StageResult {
                outcome: StageOutcome::Error,
                usage: Usage::default(),
                error: Some("comando de autofix ausente".to_string()),
                response_text: None,
                stop: None,
                tool_silence: None,
            };
        };
        let extra_refs: Vec<&str> = self.extra_secrets.iter().map(|s| s.as_str()).collect();
        self.run_command_stage(&req, cmd_str, &extra_refs, None, extra_env)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkspaceFingerprint {
    entries: usize,
    total_bytes: u64,
    hash: u64,
}

fn fnv1a_mix(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(1_099_511_628_211);
    }
    h
}

/// Samples the workspace without following symlinks and without running `git`.
fn compute_workspace_fingerprint(root: &Path, skip_target: bool) -> WorkspaceFingerprint {
    let mut stack = vec![root.to_path_buf()];
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut hash = 14_695_981_039_346_656_037u64;

    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = read_dir
            .flatten()
            .filter_map(|ent| {
                let name = ent.file_name();
                let ignored = name == std::ffi::OsStr::new(".git")
                    || name == std::ffi::OsStr::new("node_modules")
                    || name == std::ffi::OsStr::new(".venv")
                    || name == std::ffi::OsStr::new("dist")
                    || name == std::ffi::OsStr::new(".next")
                    || (skip_target && name == std::ffi::OsStr::new("target"));
                if ignored {
                    None
                } else {
                    Some(ent.path())
                }
            })
            .collect();
        children.sort();

        for path in children {
            if entries >= MAX_PROBE_ENTRIES {
                return WorkspaceFingerprint {
                    entries,
                    total_bytes,
                    hash,
                };
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            entries += 1;
            let rel = path.strip_prefix(root).unwrap_or(&path);
            hash = fnv1a_mix(hash, rel.as_os_str().as_encoded_bytes());
            hash = fnv1a_mix(hash, b"|");

            let ft = meta.file_type();
            let kind_tag: u8 = if ft.is_symlink() {
                b'L'
            } else if ft.is_dir() {
                b'D'
            } else {
                b'F'
            };
            hash = fnv1a_mix(hash, &[kind_tag]);

            if !ft.is_symlink() && ft.is_dir() {
                stack.push(path);
            } else {
                let len = meta.len();
                total_bytes = total_bytes.saturating_add(len);
                hash = fnv1a_mix(hash, &len.to_le_bytes());
                if let Ok(mtime) = meta.modified() {
                    if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                        hash = fnv1a_mix(hash, &dur.as_secs().to_le_bytes());
                        hash = fnv1a_mix(hash, &dur.subsec_nanos().to_le_bytes());
                    }
                }
            }
        }
    }

    WorkspaceFingerprint {
        entries,
        total_bytes,
        hash,
    }
}

pub struct WorkspaceSampler<'a> {
    workspace: PathBuf,
    extra_dirs: Vec<PathBuf>,
    clock: &'a dyn Clock,
    skip_target: bool,
    last_sample_mono_ms: u64,
    last_sample_silent_ms: u64,
    last_fingerprint: Option<WorkspaceFingerprint>,
    last_extra_fingerprints: Vec<WorkspaceFingerprint>,
}

impl<'a> WorkspaceSampler<'a> {
    pub fn new(workspace: &Path, clock: &'a dyn Clock) -> Self {
        let now = clock.monotonic_ms();
        Self {
            workspace: workspace.to_path_buf(),
            extra_dirs: Vec::new(),
            clock,
            skip_target: false,
            last_sample_mono_ms: now,
            last_sample_silent_ms: 0,
            last_fingerprint: None,
            last_extra_fingerprints: Vec::new(),
        }
    }

    pub fn with_extra_dir(self, extra_dir: Option<PathBuf>) -> Self {
        self.with_extra_dirs(extra_dir.into_iter().collect())
    }

    pub fn with_extra_dirs(mut self, extra_dirs: Vec<PathBuf>) -> Self {
        self.extra_dirs = extra_dirs;
        self
    }

    pub fn with_skip_target(mut self, skip_target: bool) -> Self {
        self.skip_target = skip_target;
        self
    }

    pub fn reset_silence(&mut self, now_mono_ms: u64) {
        self.last_sample_mono_ms = now_mono_ms;
        self.last_sample_silent_ms = 0;
        self.last_fingerprint = None;
        self.last_extra_fingerprints.clear();
    }

    fn fingerprint(&self, dir: &Path) -> WorkspaceFingerprint {
        compute_workspace_fingerprint(dir, self.skip_target)
    }

    pub fn sample_if_silent(&mut self, silent_for_ms: u64) -> bool {
        if silent_for_ms < SILENT_SAMPLE_DELAY_MS {
            self.last_fingerprint = None;
            self.last_extra_fingerprints.clear();
            self.last_sample_silent_ms = 0;
            return false;
        }
        let now = self.clock.monotonic_ms();
        if self.last_fingerprint.is_none() {
            self.last_fingerprint = Some(self.fingerprint(&self.workspace));
            self.last_extra_fingerprints = self
                .extra_dirs
                .iter()
                .map(|dir| self.fingerprint(dir))
                .collect();
            self.last_sample_mono_ms = now;
            self.last_sample_silent_ms = silent_for_ms;
            return false;
        }
        let clock_ready = now.saturating_sub(self.last_sample_mono_ms) >= PROBE_SAMPLE_INTERVAL_MS;
        let silence_ready =
            silent_for_ms.saturating_sub(self.last_sample_silent_ms) >= PROBE_SAMPLE_INTERVAL_MS;
        if !clock_ready && !silence_ready {
            return false;
        }
        self.last_sample_mono_ms = now;
        self.last_sample_silent_ms = silent_for_ms;
        let mut changed = false;
        let fp = self.fingerprint(&self.workspace);
        if self.last_fingerprint != Some(fp) {
            self.last_fingerprint = Some(fp);
            changed = true;
        }
        if self.last_extra_fingerprints.len() != self.extra_dirs.len() {
            self.last_extra_fingerprints = self
                .extra_dirs
                .iter()
                .map(|dir| compute_workspace_fingerprint(dir, self.skip_target))
                .collect();
        }
        for (dir, last_fp) in self
            .extra_dirs
            .iter()
            .zip(self.last_extra_fingerprints.iter_mut())
        {
            let efp = compute_workspace_fingerprint(dir, self.skip_target);
            if *last_fp != efp {
                *last_fp = efp;
                changed = true;
            }
        }
        changed
    }
}

pub struct EngineConfig {
    pub run_id: String,
    pub workflow: Workflow,
    pub roles: BTreeMap<String, String>,
    pub run_dir: PathBuf,
    pub usage_dir: Option<PathBuf>,
    pub input_prompt: String,
    pub sandbox_kind: String,
    pub sandbox_exposures: Vec<String>,
    pub branch: String,
    pub base_commit: Option<String>,
    pub caller: Option<CallerInfo>,
    pub cancel: Arc<AtomicBool>,
    pub allowed_files: Vec<String>,
    pub scope_ignore: Vec<String>,
    pub domain_skills: BTreeMap<String, String>,
    pub critic_sensitive_paths: Vec<String>,
    /// How long an active stage may stay silent before foreground warnings are emitted.
    pub warn_stall_secs: u64,
    #[doc(hidden)]
    pub routing_notices: Vec<RoutingNotice>,
}

fn normalize_rel_path(raw: &str) -> &str {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s
}

fn stage_condition_triggered(
    cond: &StageCondition,
    critic_sensitive_paths: &[String],
    last_review_confidence: Option<Confidence>,
    last_diff_truncated: bool,
    stats: Option<&DiffStats>,
) -> bool {
    if cond.on_low_confidence && last_review_confidence == Some(Confidence::Low) {
        return true;
    }
    if cond.on_truncated_diff && last_diff_truncated {
        return true;
    }
    let Some(stats) = stats else {
        return false;
    };
    for pattern in cond.paths.iter().chain(critic_sensitive_paths.iter()) {
        if stats
            .touched_paths
            .iter()
            .any(|path| pattern_matches_path(path, pattern))
        {
            return true;
        }
    }
    if let Some(min_lines) = cond.min_diff_lines {
        if stats.added_lines.saturating_add(stats.deleted_lines) > min_lines {
            return true;
        }
    }
    if let Some(min_files) = cond.min_diff_files {
        if stats.non_noisy_files > min_files {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassItem {
    Char(char),
    Range(char, char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobToken {
    Lit(char),
    Any,
    Star,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

/// Parses a glob class (`[abc]`, `[a-z]`, `[!abc]`) starting at `start` (the `[`).
/// Returns the negation flag, its items and the index just past the closing `]`.
fn parse_glob_class(chars: &[char], start: usize) -> Option<(bool, Vec<ClassItem>, usize)> {
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let mut idx = start + 1;
    let mut negated = false;
    if matches!(chars.get(idx), Some('!') | Some('^')) {
        negated = true;
        idx += 1;
    }
    let content_start = idx;
    while idx < chars.len() && chars[idx] != ']' {
        idx += 1;
    }
    if idx == content_start || idx >= chars.len() {
        return None;
    }
    let content = &chars[content_start..idx];
    let mut items = Vec::with_capacity(content.len());
    let mut c = 0;
    while c < content.len() {
        if c + 2 < content.len() && content[c + 1] == '-' {
            items.push(ClassItem::Range(content[c], content[c + 2]));
            c += 3;
        } else {
            items.push(ClassItem::Char(content[c]));
            c += 1;
        }
    }
    Some((negated, items, idx + 1))
}

fn class_accepts(negated: bool, items: &[ClassItem], ch: char) -> bool {
    if ch == '/' {
        return false;
    }
    let listed = items.iter().any(|item| match item {
        ClassItem::Char(c) => *c == ch,
        ClassItem::Range(start, end) => *start <= ch && ch <= *end,
    });
    listed != negated
}

fn class_has_any(negated: bool, items: &[ClassItem]) -> bool {
    if negated {
        return true;
    }
    !items.is_empty()
}

fn push_class_char(out: &mut String, ch: char) {
    match ch {
        '\\' | ']' | '[' | '^' => {
            out.push('\\');
            out.push(ch);
        }
        '-' => out.push_str("\\-"),
        _ => out.push(ch),
    }
}

fn class_to_regex(negated: bool, items: &[ClassItem]) -> String {
    let mut out = String::from("[");
    if negated {
        // Never let a negated class cross a path separator.
        out.push('^');
        out.push('/');
    }
    for item in items {
        match item {
            ClassItem::Char(ch) => push_class_char(&mut out, *ch),
            ClassItem::Range(start, end) => {
                push_class_char(&mut out, *start);
                out.push('-');
                push_class_char(&mut out, *end);
            }
        }
    }
    out.push(']');
    out
}

fn glob_to_regex(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut idx = 0;
    while idx < chars.len() {
        match chars[idx] {
            '*' => {
                let start = idx;
                while idx < chars.len() && chars[idx] == '*' {
                    idx += 1;
                }
                if idx - start >= 2 {
                    if chars.get(idx) == Some(&'/') {
                        // `**/` may span zero or more directories.
                        out.push_str("(?:.*/)?");
                        idx += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => {
                out.push_str("[^/]");
                idx += 1;
            }
            '[' => match parse_glob_class(&chars, idx) {
                Some((negated, items, next)) => {
                    out.push_str(&class_to_regex(negated, &items));
                    idx = next;
                }
                None => {
                    out.push_str("\\[");
                    idx += 1;
                }
            },
            ch => {
                out.push_str(&regex::escape(&ch.to_string()));
                idx += 1;
            }
        }
    }
    out.push('$');
    out
}

pub(crate) fn pattern_matches_path(path: &str, raw_pattern: &str) -> bool {
    let pat = normalize_rel_path(raw_pattern);
    if pat.is_empty() {
        return false;
    }
    if path == pat {
        return true;
    }
    // A trailing slash means "the whole directory", preserving the historical `dir/` syntax.
    let effective = if pat.ends_with('/') {
        format!("{pat}**")
    } else {
        pat.to_string()
    };
    let regex = glob_to_regex(&effective);
    Regex::new(&regex).is_ok_and(|re| re.is_match(path))
}

fn glob_segments(raw: &str) -> Vec<String> {
    let pat = normalize_rel_path(raw);
    if pat.is_empty() {
        return Vec::new();
    }
    let trailing_slash = pat.ends_with('/');
    let trimmed = pat.trim_end_matches('/');
    let mut segments: Vec<String> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    if trailing_slash {
        segments.push("**".to_string());
    }
    segments
}

fn parse_segment_tokens(segment: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut idx = 0;
    while idx < chars.len() {
        match chars[idx] {
            '*' => {
                while idx < chars.len() && chars[idx] == '*' {
                    idx += 1;
                }
                tokens.push(GlobToken::Star);
            }
            '?' => {
                tokens.push(GlobToken::Any);
                idx += 1;
            }
            '[' => match parse_glob_class(&chars, idx) {
                Some((negated, items, next)) => {
                    tokens.push(GlobToken::Class { negated, items });
                    idx = next;
                }
                None => {
                    tokens.push(GlobToken::Lit('['));
                    idx += 1;
                }
            },
            ch => {
                tokens.push(GlobToken::Lit(ch));
                idx += 1;
            }
        }
    }
    tokens
}

fn token_can_consume_some(token: &GlobToken) -> bool {
    match token {
        GlobToken::Lit(ch) => *ch != '/',
        GlobToken::Any | GlobToken::Star => true,
        GlobToken::Class { negated, items } => class_has_any(*negated, items),
    }
}

fn tokens_can_share_char(a: &GlobToken, b: &GlobToken) -> bool {
    match (a, b) {
        (GlobToken::Lit(ca), GlobToken::Lit(cb)) => ca == cb && *ca != '/',
        (GlobToken::Lit(c), GlobToken::Any)
        | (GlobToken::Any, GlobToken::Lit(c))
        | (GlobToken::Lit(c), GlobToken::Star)
        | (GlobToken::Star, GlobToken::Lit(c)) => *c != '/',
        (GlobToken::Any, GlobToken::Any)
        | (GlobToken::Any, GlobToken::Star)
        | (GlobToken::Star, GlobToken::Any)
        | (GlobToken::Star, GlobToken::Star) => true,
        (GlobToken::Lit(c), GlobToken::Class { negated, items })
        | (GlobToken::Class { negated, items }, GlobToken::Lit(c)) => {
            class_accepts(*negated, items, *c)
        }
        (GlobToken::Any, GlobToken::Class { negated, items })
        | (GlobToken::Class { negated, items }, GlobToken::Any)
        | (GlobToken::Star, GlobToken::Class { negated, items })
        | (GlobToken::Class { negated, items }, GlobToken::Star) => class_has_any(*negated, items),
        (
            GlobToken::Class {
                negated: na,
                items: ia,
            },
            GlobToken::Class {
                negated: nb,
                items: ib,
            },
        ) => {
            let mut candidates =
                String::from("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-");
            for items in [ia, ib] {
                for item in items {
                    match item {
                        ClassItem::Char(ch) => candidates.push(*ch),
                        ClassItem::Range(start, end) => {
                            let mut ch = *start;
                            let mut seen = 0;
                            while ch <= *end && seen < 256 {
                                candidates.push(ch);
                                let Some(next) = char::from_u32(ch as u32 + 1) else {
                                    break;
                                };
                                ch = next;
                                seen += 1;
                            }
                        }
                    }
                }
            }
            candidates
                .chars()
                .any(|ch| class_accepts(*na, ia, ch) && class_accepts(*nb, ib, ch))
        }
    }
}

fn rest_matches_empty(tokens: &[GlobToken], from: usize) -> bool {
    tokens[from..]
        .iter()
        .all(|token| matches!(token, GlobToken::Star))
}

fn segment_patterns_may_overlap(a: &str, b: &str) -> bool {
    let a = parse_segment_tokens(a);
    let b = parse_segment_tokens(b);
    fn go(
        a: &[GlobToken],
        b: &[GlobToken],
        i: usize,
        j: usize,
        failed: &mut BTreeSet<(usize, usize)>,
    ) -> bool {
        if failed.contains(&(i, j)) {
            return false;
        }
        if i < a.len() && matches!(a[i], GlobToken::Star) && go(a, b, i + 1, j, failed) {
            return true;
        }
        if j < b.len() && matches!(b[j], GlobToken::Star) && go(a, b, i, j + 1, failed) {
            return true;
        }
        if i == a.len() && j == b.len() {
            return true;
        }
        if i == a.len() {
            return rest_matches_empty(b, j);
        }
        if j == b.len() {
            return rest_matches_empty(a, i);
        }

        let a_star = matches!(a[i], GlobToken::Star);
        let b_star = matches!(b[j], GlobToken::Star);
        let next = if a_star && !b_star {
            token_can_consume_some(&b[j]).then(|| (i, j + 1))
        } else if b_star && !a_star {
            token_can_consume_some(&a[i]).then(|| (i + 1, j))
        } else if !a_star && !b_star {
            tokens_can_share_char(&a[i], &b[j]).then(|| (i + 1, j + 1))
        } else {
            None
        };
        if next.is_some_and(|(ni, nj)| go(a, b, ni, nj, failed)) {
            return true;
        }
        failed.insert((i, j));
        false
    }
    go(&a, &b, 0, 0, &mut BTreeSet::new())
}

fn segments_may_overlap(a: &[String], b: &[String]) -> bool {
    fn go(
        a: &[String],
        b: &[String],
        i: usize,
        j: usize,
        failed: &mut BTreeSet<(usize, usize)>,
    ) -> bool {
        if i == a.len() && j == b.len() {
            return true;
        }
        if failed.contains(&(i, j)) {
            return false;
        }
        if i == a.len() {
            let rest = &b[j..];
            if rest.iter().all(|segment| segment == "**") {
                return true;
            }
            failed.insert((i, j));
            return false;
        }
        if j == b.len() {
            let rest = &a[i..];
            if rest.iter().all(|segment| segment == "**") {
                return true;
            }
            failed.insert((i, j));
            return false;
        }

        let a_globstar = a[i] == "**";
        let b_globstar = b[j] == "**";
        let candidates: Vec<(usize, usize)> = if a_globstar {
            vec![(i + 1, j), (i, j + 1)]
        } else if b_globstar {
            vec![(i, j + 1), (i + 1, j)]
        } else if segment_patterns_may_overlap(&a[i], &b[j]) {
            vec![(i + 1, j + 1)]
        } else {
            Vec::new()
        };
        if candidates
            .into_iter()
            .any(|(ni, nj)| go(a, b, ni, nj, failed))
        {
            return true;
        }
        failed.insert((i, j));
        false
    }
    go(a, b, 0, 0, &mut BTreeSet::new())
}

/// Whether two `files:` patterns can match at least one common path.
pub(crate) fn patterns_may_overlap(a: &str, b: &str) -> bool {
    let pa = normalize_rel_path(a);
    let pb = normalize_rel_path(b);
    if pa.is_empty() || pb.is_empty() {
        return false;
    }
    if pa == pb {
        return true;
    }
    let sa = glob_segments(pa);
    let sb = glob_segments(pb);
    segments_may_overlap(&sa, &sb)
}

#[allow(dead_code)]
pub(crate) fn find_scope_violations(changed: &[String], allowed: &[String]) -> Vec<String> {
    find_scope_violations_with_ignore(changed, allowed, &[])
}

pub(crate) fn find_scope_violations_with_ignore(
    changed: &[String],
    allowed: &[String],
    scope_ignore: &[String],
) -> Vec<String> {
    if allowed.is_empty() {
        return Vec::new();
    }
    let mut violations = Vec::new();
    for raw in changed {
        let path = normalize_rel_path(raw);
        if path.is_empty() {
            continue;
        }
        let base = path.rsplit('/').next().unwrap_or(path);
        if base == ".gitattributes" || base == ".gitmodules" {
            violations.push(path.to_string());
            continue;
        }
        if scope_ignore
            .iter()
            .any(|pat| pattern_matches_path(path, pat))
        {
            continue;
        }
        if !allowed.iter().any(|pat| pattern_matches_path(path, pat)) {
            violations.push(path.to_string());
        }
    }
    violations
}

const MAX_SCOPE_STAT_CHARS: usize = 4_000;
const MAX_SCOPE_DIFF_CHARS: usize = 2_000;

fn truncate_chars(text: &str, max_chars: usize, marker: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str(marker);
    out
}

fn yaml_scalar(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | '+' | '@'))
    {
        value.to_string()
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
    }
}

fn scope_files_suggestion(allowed: &[String], violations: &[String]) -> String {
    let mut files: Vec<&str> = Vec::new();
    for file in allowed.iter().chain(violations.iter()) {
        let file = file.trim();
        if !file.is_empty() && !files.contains(&file) {
            files.push(file);
        }
    }
    let mut out = String::from("files:\n");
    for file in files {
        out.push_str("  - ");
        out.push_str(&yaml_scalar(file));
        out.push('\n');
    }
    out
}

fn scope_diff_excerpt(diff: &str, violations: &[String], max_chars: usize) -> String {
    let mut selected = String::new();
    let mut include = false;
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            include = violations.iter().any(|path| {
                header.contains(&format!("a/{path}")) || header.contains(&format!("b/{path}"))
            });
        }
        if include {
            selected.push_str(line);
            selected.push('\n');
        }
    }
    let excerpt = if selected.trim().is_empty() {
        diff
    } else {
        selected.as_str()
    };
    truncate_chars(
        excerpt.trim_end(),
        max_chars,
        "\n[tchelvis: diff truncado]\n",
    )
}

pub type FinalHook = Box<dyn FnOnce(&RunState) + Send>;

#[allow(dead_code)]
struct TreeDiffCache {
    tree: String,
    changed_files: Option<Vec<String>>,
    diff_stat_all: Option<String>,
    diff_numstat: Option<DiffStats>,
    diffs: BTreeMap<u32, String>,
}

#[allow(dead_code)]
impl TreeDiffCache {
    fn new(tree: impl Into<String>) -> Self {
        Self {
            tree: tree.into(),
            changed_files: None,
            diff_stat_all: None,
            diff_numstat: None,
            diffs: BTreeMap::new(),
        }
    }

    fn changed_files<W: Workspace>(&mut self, workspace: &W) -> anyhow::Result<Vec<String>> {
        if let Some(files) = &self.changed_files {
            return Ok(files.clone());
        }
        let files = workspace.changed_files(&self.tree)?;
        self.changed_files = Some(files.clone());
        Ok(files)
    }

    fn diff_stat_all<W: Workspace>(&mut self, workspace: &W) -> anyhow::Result<String> {
        if let Some(stat) = &self.diff_stat_all {
            return Ok(stat.clone());
        }
        let stat = workspace.diff_stat_all(&self.tree)?;
        self.diff_stat_all = Some(stat.clone());
        Ok(stat)
    }

    fn diff_numstat<W: Workspace>(&mut self, workspace: &W) -> anyhow::Result<DiffStats> {
        if let Some(stats) = &self.diff_numstat {
            return Ok(stats.clone());
        }
        let stats = workspace.diff_numstat(&self.tree)?;
        self.diff_numstat = Some(stats.clone());
        Ok(stats)
    }

    fn diff_with_context<W: Workspace>(
        &mut self,
        workspace: &W,
        context_lines: u32,
    ) -> anyhow::Result<String> {
        if let Some(diff) = self.diffs.get(&context_lines) {
            return Ok(diff.clone());
        }
        let diff = workspace.diff_with_context(&self.tree, context_lines)?;
        self.diffs.insert(context_lines, diff.clone());
        Ok(diff)
    }
}

fn current_tree_cache<'a>(
    cache: &'a mut Option<TreeDiffCache>,
    tree: &str,
) -> &'a mut TreeDiffCache {
    if cache.as_ref().is_none_or(|cached| cached.tree != tree) {
        *cache = Some(TreeDiffCache::new(tree));
    }
    cache.as_mut().expect("tree cache initialized")
}

fn update_current_tree(
    current_tree: &mut Option<String>,
    tree_cache: &mut Option<TreeDiffCache>,
    tree: String,
) {
    if tree_cache
        .as_ref()
        .is_some_and(|cached| cached.tree != tree)
    {
        *tree_cache = None;
    }
    *current_tree = Some(tree);
}

fn path_is_regular_non_symlink(root: &Path, rel: &str) -> bool {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return false;
    }
    let mut cur = root.to_path_buf();
    let mut saw_component = false;
    for component in rel_path.components() {
        match component {
            std::path::Component::Normal(part) => {
                saw_component = true;
                cur.push(part);
                let Ok(meta) = fs::symlink_metadata(&cur) else {
                    return false;
                };
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
            std::path::Component::CurDir => {}
            _ => return false,
        }
    }
    if !saw_component {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(&cur) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.file_type().is_file()
}

fn filter_autofix_changed_files(root: &Path, changed: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in changed {
        let rel = normalize_rel_path(raw);
        if rel.is_empty() || !path_is_regular_non_symlink(root, rel) {
            continue;
        }
        if seen.insert(rel.to_string()) {
            out.push(rel.to_string());
        }
    }
    out
}

fn detect_rust_edition(workspace: &Path) -> String {
    let Ok(raw) = fs::read_to_string(workspace.join("Cargo.toml")) else {
        return "2021".to_string();
    };
    let Ok(value) = toml::from_str::<toml::Value>(&raw) else {
        return "2021".to_string();
    };
    let edition = value
        .get("package")
        .and_then(|p| p.get("edition"))
        .and_then(toml::Value::as_str)
        .or_else(|| {
            value
                .get("workspace")
                .and_then(|w| w.get("package"))
                .and_then(|p| p.get("edition"))
                .and_then(toml::Value::as_str)
        });
    match edition {
        Some(edition) if matches!(edition, "2015" | "2018" | "2021" | "2024") => {
            edition.to_string()
        }
        _ => "2021".to_string(),
    }
}

fn build_auto_autofix_command(workspace: &Path) -> String {
    let edition = detect_rust_edition(workspace);
    format!(
        r#"set -u
f="${{TCHELVIS_CHANGED_FILES:-.tchelvis-loop/in/changed-files.nul}}"
[ -f "$f" ] || exit 0
if command -v rustfmt >/dev/null 2>&1; then
  xargs -0 -- sh -c 'for p do case "$p" in *.rs) printf "%s\0" "$p";; esac; done' < "$f" | xargs -0 -r -- rustfmt --edition {edition} -- || true
fi
if command -v ruff >/dev/null 2>&1; then
  xargs -0 -- sh -c 'for p do case "$p" in *.py) printf "%s\0" "$p";; esac; done' < "$f" | xargs -0 -r -- ruff format -- || true
fi
if [ -x ./node_modules/.bin/biome ]; then
  xargs -0 -- sh -c 'for p do case "$p" in *.js|*.ts|*.jsx|*.tsx|*.json|*.css) printf "%s\0" "$p";; esac; done' < "$f" | xargs -0 -r -- ./node_modules/.bin/biome format --write -- || true
elif [ -x ./node_modules/.bin/prettier ]; then
  xargs -0 -- sh -c 'for p do case "$p" in *.js|*.ts|*.jsx|*.tsx|*.json|*.css) printf "%s\0" "$p";; esac; done' < "$f" | xargs -0 -r -- ./node_modules/.bin/prettier --write -- || true
fi
if command -v gofmt >/dev/null 2>&1; then
  xargs -0 -- sh -c 'for p do case "$p" in *.go) printf "%s\0" "$p";; esac; done' < "$f" | xargs -0 -r -- gofmt -w -- || true
fi
exit 0
"#
    )
}

fn append_log_text(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let needs_newline = fs::read(path)
        .ok()
        .and_then(|bytes| bytes.last().copied())
        .is_some_and(|last| last != b'\n');
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    if needs_newline {
        let _ = file.write_all(b"\n");
    }
    let _ = file.write_all(text.as_bytes());
    if !text.ends_with('\n') {
        let _ = file.write_all(b"\n");
    }
}

pub struct Engine<W: Workspace, R: StageRunner, C: Clock> {
    config: EngineConfig,
    workspace: W,
    runner: R,
    clock: C,
    model_sources: BTreeMap<String, ModelSource>,
    preflight: Vec<ProbeRecord>,
    extra_secrets: Vec<String>,
    on_final: Option<FinalHook>,
    evidence: Option<Box<dyn EvidenceRecorder + Send>>,
    start_cycle: u32,
    start_stage: Option<String>,
    resumed_from: Option<String>,
    parent_branch: Option<String>,
    disk_guard: Option<(u64, PathBuf, Arc<dyn DiskSpaceProbe>)>,
    heavy_queue: Option<Arc<dyn HeavyQueue>>,
    cold_cache: bool,
    rework: ReworkMetrics,
    expected_build_secs: Option<u64>,
    infra_pause_sink: Option<Box<dyn InfraPauseSink>>,
    resume_sticky_stages: Vec<String>,
    resume_force_start_stage: bool,
    resume_rejected_trees: Vec<String>,
    resume_had_prior_retry: bool,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn add_usage(a: &Usage, b: &Usage) -> Usage {
    Usage {
        turns: match (a.turns, b.turns) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        },
        input_tokens: match (a.input_tokens, b.input_tokens) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        },
        output_tokens: match (a.output_tokens, b.output_tokens) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        },
        cache_read_tokens: match (a.cache_read_tokens, b.cache_read_tokens) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        },
        cost_usd: match (a.cost_usd, b.cost_usd) {
            (Some(x), Some(y)) => Some(x + y),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        },
    }
}

fn accumulated_usage(executions: &[Execution]) -> Usage {
    executions
        .iter()
        .fold(Usage::default(), |acc, exec| add_usage(&acc, &exec.usage))
}

/// Provider behind the last failing stage attempt, used to scope an auth/quota pause latch.
fn infra_failure_provider(state: &RunState) -> Option<Provider> {
    state
        .executions
        .iter()
        .rev()
        .find(|exec| {
            exec.provider.is_some() && !matches!(exec.outcome.as_str(), "OK" | "PASS" | "RUNNING")
        })
        .and_then(|exec| exec.provider)
}

/// Total CPU time (ms) currently accounted to the interactive stage's process tree.
fn interactive_tree_cpu_ms(session: &dyn InteractiveIo, workspace: &Path) -> u64 {
    session.child_pid().map_or(0, |pid| {
        crate::loops::process::snapshot_process_tree(pid, workspace)
            .iter()
            .map(|process| process.cpu_ms)
            .sum()
    })
}

fn write_interactive_log(log: &mut Option<std::fs::File>, line: &str) {
    if let Some(file) = log.as_mut() {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

fn log_interactive_event(log: &mut Option<std::fs::File>, event: &InteractiveEvent) {
    match event {
        InteractiveEvent::SessionReady { session_id } => {
            let suffix = session_id
                .as_deref()
                .map(|id| format!(" ({id})"))
                .unwrap_or_default();
            write_interactive_log(log, &format!("[interactive] sessão pronta{suffix}"));
        }
        InteractiveEvent::ToolStarted { name, .. } => {
            write_interactive_log(log, &format!("[tool] início: {name}"));
        }
        InteractiveEvent::ToolFinished { name, .. } => {
            write_interactive_log(log, &format!("[tool] fim: {name}"));
        }
        InteractiveEvent::Activity { event } => {
            write_interactive_log(log, &format!("[event] {event}"));
        }
        InteractiveEvent::UsageUpdated(usage) => {
            write_interactive_log(
                log,
                &format!(
                    "[usage] turnos: {:?}, entrada: {:?}, saída: {:?}",
                    usage.turns, usage.input_tokens, usage.output_tokens
                ),
            );
        }
        InteractiveEvent::TurnComplete { usage, error } => {
            write_interactive_log(
                log,
                &format!("[turn] concluído (turnos: {:?})", usage.turns),
            );
            if let Some(error) = error {
                write_interactive_log(log, &format!("[turn] erro: {error}"));
            }
        }
    }
}

fn append_stage_budget_prompt(
    prompt: &mut String,
    budget: &EffectiveStageTimeouts,
    expected_build_secs: Option<u64>,
) {
    use std::fmt::Write as _;
    let _ = writeln!(prompt, "\n## Orçamento da etapa");
    let _ = writeln!(
        prompt,
        "- `model_timeout`: {} ({}s)",
        format_duration_secs(budget.model_timeout_secs),
        budget.model_timeout_secs
    );
    let _ = writeln!(
        prompt,
        "- `tool_timeout_cap`: {} ({}s) (extensões em fatias de {} / {}s enquanto ferramentas/processos filhos progredirem)",
        format_duration_secs(budget.tool_timeout_cap_secs),
        budget.tool_timeout_cap_secs,
        format_duration_secs(budget.tool_extension_slice_secs),
        budget.tool_extension_slice_secs
    );
    if let Some(expected) = expected_build_secs {
        let _ = writeln!(
            prompt,
            "- `expected_build`: {} ({}s)",
            format_duration_secs(expected),
            expected
        );
    }
}

fn sanitize_text(raw: &str, max_chars: Option<usize>, extra_secrets: &[&str]) -> String {
    let single = sanitize_single_line(raw, max_chars);
    let redacted = redact_loop_text(&single, extra_secrets);
    match max_chars {
        Some(limit) => redacted
            .chars()
            .take(limit)
            .collect::<String>()
            .trim()
            .to_string(),
        None => redacted,
    }
}

fn sanitize_reason(raw: &str, extra_secrets: &[&str]) -> String {
    let s = sanitize_text(raw, Some(MAX_REASON_CHARS), extra_secrets);
    if s.is_empty() {
        "erro desconhecido".to_string()
    } else {
        s
    }
}

/// Redacts and caps a diagnostic before it is persisted; process names come from the kernel.
fn sanitize_stop(stop: StopDiagnostic, extra_secrets: &[&str]) -> StopDiagnostic {
    // Redact the whole text before cutting it: a cut secret would no longer be recognised.
    let text = |raw: &str| {
        let full = sanitize_text(raw, None, extra_secrets);
        sanitize_text(&full, Some(MAX_STOP_NAME_CHARS), extra_secrets)
    };
    StopDiagnostic {
        last_event: stop
            .last_event
            .map(|event| text(&event))
            .filter(|event| !event.is_empty()),
        last_output_at_ms: stop.last_output_at_ms,
        silent_ms: stop.silent_ms,
        cli_alive: stop.cli_alive,
        running_tools: stop.running_tools.map(|tools| {
            tools
                .iter()
                .take(MAX_STOP_TOOLS)
                .map(|tool| text(tool))
                .filter(|tool| !tool.is_empty())
                .collect()
        }),
        processes: stop
            .processes
            .iter()
            .take(MAX_STOP_PROCESSES)
            .map(|p| StopProcess {
                name: text(&p.name),
                age_ms: p.age_ms,
                cpu_ms: p.cpu_ms,
                after_last_output: p.after_last_output,
            })
            .collect(),
        processes_total: stop.processes_total,
        limit: stop.limit,
        limit_secs: stop.limit_secs,
        tool_signal: stop.tool_signal.map(|signal| ToolSignal {
            source: signal.source,
            names: signal
                .names
                .iter()
                .take(MAX_STOP_TOOLS)
                .map(|name| text(name))
                .filter(|name| !name.is_empty())
                .collect(),
        }),
    }
}

fn read_self_start_ticks() -> Option<u64> {
    let raw = fs::read_to_string("/proc/self/stat").ok()?;
    let rparen = raw.rfind(')')?;
    let rest = raw.get(rparen + 1..)?.trim_start();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields.get(19)?.parse::<u64>().ok()
}

fn write_text_file(path: &Path, content: &str) -> anyhow::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    Ok(())
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn truncate_sanitized_artifact(clean: &str, log_rel: &str, max_bytes: usize) -> String {
    if clean.len() <= max_bytes {
        return clean.to_string();
    }
    let head_budget = max_bytes / 8;
    let tail_budget = max_bytes.saturating_sub(head_budget);
    let mut head_end = floor_char_boundary(clean, head_budget);
    if let Some(nl) = clean[..head_end].rfind('\n') {
        if nl > 0 {
            head_end = nl;
        }
    }
    let raw_tail_start = ceil_char_boundary(clean, clean.len().saturating_sub(tail_budget));
    let mut tail_start = raw_tail_start;
    if tail_start > 0 && clean.as_bytes().get(tail_start - 1) != Some(&b'\n') {
        if let Some(rel_nl) = clean[tail_start..].find('\n') {
            let candidate = tail_start + rel_nl + 1;
            if candidate < clean.len() {
                tail_start = candidate;
            }
        }
    }
    if head_end >= tail_start {
        tail_start = raw_tail_start;
        if head_end >= tail_start {
            return clean.to_string();
        }
    }
    format!(
        "{}\n[... tchelvis: saída truncada; log completo em {log_rel} ...]\n{}",
        &clean[..head_end],
        &clean[tail_start..]
    )
}

fn capture_command_artifact(
    log_path: &Path,
    log_rel: &str,
    max_bytes: usize,
    extra_secrets: &[&str],
) -> anyhow::Result<String> {
    let bytes = match fs::read(log_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e.into()),
    };
    let raw = String::from_utf8_lossy(&bytes);
    let clean = sanitize_multiline(&raw, extra_secrets);
    Ok(truncate_sanitized_artifact(&clean, log_rel, max_bytes))
}

fn last_non_empty_log_line(log_path: &Path, extra_secrets: &[&str]) -> Option<String> {
    let bytes = fs::read(log_path).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let last = raw.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let redacted = redact_loop_text(last, extra_secrets);
    let clean = sanitize_single_line(&redacted, Some(140));
    (!clean.is_empty()).then_some(clean)
}

/// Scans the tail of a stage log for an infrastructure signal.
///
/// `stderr` is written to the same log as `stdout`, but structured parsers drop non-JSON lines. A
/// `bwrap` mount failure or `ENOSPC` would then vanish behind a generic "process exited" error and
/// bypass both fallback suppression and the `PAUSED` transition.
///
/// Structured JSONL events carry tool output and message payloads, not the CLI's own
/// diagnostics; a test or tool that prints an infra-looking word there must not pause the run.
fn infra_error_from_log(log_path: &Path, extra_secrets: &[&str]) -> Option<String> {
    let bytes = fs::read(log_path).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    for line in raw.lines().rev().take(100) {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_structured_log_line(trimmed) {
            continue;
        }
        if infra::classify_error(trimmed, None).is_none() {
            continue;
        }
        let redacted = redact_loop_text(trimmed, extra_secrets);
        let clean = sanitize_single_line(&redacted, Some(140));
        if !clean.is_empty() {
            return Some(clean);
        }
    }
    None
}

/// A JSON object line in a stage log is an adapter event or a tool payload, never human stderr.
fn is_structured_log_line(line: &str) -> bool {
    line.starts_with('{')
        && line.ends_with('}')
        && serde_json::from_str::<serde_json::Value>(line).is_ok()
}

/// A placeholder the runner itself produces when the process gave no better reason.
fn is_generic_stage_error(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.starts_with("processo retornou código")
        || lower.starts_with("comando retornou código")
        || lower.starts_with("processo encerrado pelo sinal")
}

/// Keeps a structured provider error unless it is generic and the log tail carries an
/// infrastructure signal that must drive fallback suppression and the pause. A specific provider
/// error stays authoritative even when the log tail mentions infrastructure.
fn prefer_infra_log_error(
    parsed: Option<String>,
    log_error: Option<String>,
    fallback: impl FnOnce() -> String,
) -> Option<String> {
    match (parsed, log_error) {
        (Some(parsed), Some(log_error)) => {
            if infra::classify_error(&parsed, None).is_some() {
                Some(parsed)
            } else if is_generic_stage_error(&parsed) {
                Some(log_error)
            } else {
                // Keep the specific provider error, but do not lose a genuine infrastructure
                // signal found on stderr: the run still has to pause and open the latch.
                Some(format!("{parsed} (sinal de infraestrutura: {log_error})"))
            }
        }
        (Some(parsed), None) => Some(parsed),
        (None, Some(log_error)) => Some(log_error),
        (None, None) => Some(fallback()),
    }
}

fn select_stage_candidates(
    stage: &Stage,
    current_cycle: u32,
    failed_models_in_run: &BTreeSet<(Provider, Option<String>)>,
) -> (Vec<ModelChoice>, Option<u32>) {
    let escalated_rule = stage
        .escalate
        .iter()
        .filter(|r| r.from_cycle <= current_cycle)
        .max_by_key(|r| r.from_cycle);
    let escalated_from_cycle = escalated_rule.map(|r| r.from_cycle);
    let primary = escalated_rule
        .map(|r| r.choice.clone())
        .unwrap_or_else(|| ModelChoice {
            provider: stage.provider.expect("LLM stage has provider"),
            model: stage.model.clone(),
        });

    let mut raw_candidates = Vec::with_capacity(1 + stage.fallback.len());
    raw_candidates.push(primary);
    for fb in &stage.fallback {
        if !raw_candidates.contains(fb) {
            raw_candidates.push(fb.clone());
        }
    }

    let mut filtered: Vec<ModelChoice> = raw_candidates
        .iter()
        .filter(|c| !failed_models_in_run.contains(&(c.provider, c.model.clone())))
        .cloned()
        .collect();
    if filtered.is_empty() {
        if let Some(first) = raw_candidates.into_iter().next() {
            filtered.push(first);
        }
    }
    (filtered, escalated_from_cycle)
}

fn should_trigger_fallback(result: &StageResult) -> bool {
    // A full disk or a broken sandbox would fail the fallback the same way; the run must pause and
    // let an operator fix the environment instead of burning a second model attempt.
    if let Some(err) = result.error.as_deref() {
        if infra::classify_error(err, None)
            .is_some_and(|pause| pause.signal.pauses_before_fallback())
        {
            return false;
        }
    }
    matches!(
        result.outcome,
        StageOutcome::NonZeroExit(_) | StageOutcome::Error | StageOutcome::Signaled(_)
    ) || (result.outcome == StageOutcome::Ok && result.error.is_some())
        || (result.outcome == StageOutcome::Stalled
            && result
                .stop
                .as_ref()
                .is_some_and(|s| s.last_output_at_ms.is_none()))
}

struct SharedState {
    run_dir: PathBuf,
    last_heartbeat_mono_ms: u64,
    state: RunState,
    write_error: Option<String>,
    warned_stage_id: Option<String>,
    warned_stage_started_ms: Option<i64>,
    warned_activity_at_ms: Option<i64>,
}

struct HeartbeatSignal {
    stopped: Mutex<bool>,
    cv: Condvar,
}

struct HeartbeatGuard<'a>(&'a HeartbeatSignal);

impl Drop for HeartbeatGuard<'_> {
    fn drop(&mut self) {
        let mut stopped = self.0.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        self.0.cv.notify_all();
    }
}

impl<W: Workspace, R: StageRunner, C: Clock> Engine<W, R, C> {
    pub fn new(config: EngineConfig, workspace: W, runner: R, clock: C) -> Self {
        Self {
            config,
            workspace,
            runner,
            clock,
            model_sources: BTreeMap::new(),
            preflight: Vec::new(),
            extra_secrets: Vec::new(),
            on_final: None,
            evidence: None,
            start_cycle: 1,
            start_stage: None,
            resumed_from: None,
            parent_branch: None,
            disk_guard: None,
            heavy_queue: None,
            cold_cache: false,
            rework: ReworkMetrics::default(),
            expected_build_secs: None,
            infra_pause_sink: None,
            resume_sticky_stages: Vec::new(),
            resume_force_start_stage: false,
            resume_rejected_trees: Vec::new(),
            resume_had_prior_retry: false,
        }
    }

    /// Widens the stage tool ceiling when the ticket declares how long its build is expected to
    /// take (`expected_build` in the frontmatter).
    pub fn with_expected_build_secs(mut self, secs: Option<u64>) -> Self {
        self.expected_build_secs = secs;
        self
    }

    pub fn with_disk_guard(
        mut self,
        min_free_bytes: u64,
        check_path: PathBuf,
        probe: Arc<dyn DiskSpaceProbe>,
    ) -> Self {
        self.disk_guard = Some((min_free_bytes, check_path, probe));
        self
    }

    pub fn with_heavy_queue(mut self, queue: Arc<dyn HeavyQueue>, cold_cache: bool) -> Self {
        self.heavy_queue = Some(queue);
        self.cold_cache = cold_cache;
        self
    }

    /// Seeds the work-redone counters measured by the caller (cache reuse, resume depth).
    /// The engine adds the counters it can derive from the execution list.
    pub fn with_rework_metrics(mut self, metrics: ReworkMetrics) -> Self {
        self.rework = metrics;
        self
    }

    pub fn with_model_sources(mut self, model_sources: BTreeMap<String, ModelSource>) -> Self {
        self.model_sources = model_sources;
        self
    }

    pub fn with_preflight(mut self, preflight: Vec<ProbeRecord>) -> Self {
        self.preflight = preflight;
        self
    }

    pub fn with_extra_secrets(mut self, extra_secrets: Vec<String>) -> Self {
        self.extra_secrets = extra_secrets;
        self
    }

    pub fn with_evidence_recorder<E>(mut self, recorder: E) -> Self
    where
        E: EvidenceRecorder + Send + 'static,
    {
        self.evidence = Some(Box::new(recorder));
        self
    }

    pub fn with_on_final<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(&RunState) + Send + 'static,
    {
        self.on_final = Some(Box::new(hook));
        self
    }

    /// Persists the `infra_pauses` latch when this run ends as `PAUSED`.
    pub fn with_infra_pause_sink(mut self, sink: impl InfraPauseSink + 'static) -> Self {
        self.infra_pause_sink = Some(Box::new(sink));
        self
    }

    pub fn with_resume(
        mut self,
        start_cycle: u32,
        start_stage: Option<String>,
        resumed_from: String,
        parent_branch: Option<String>,
    ) -> Self {
        self.start_cycle = start_cycle.max(1);
        self.start_stage = start_stage;
        self.resumed_from = Some(resumed_from);
        self.parent_branch = parent_branch;
        self.rework.resume_chain_depth = self.rework.resume_chain_depth.max(1);
        self
    }

    /// Carries lazy-stage continuity across `loop resume`: stages that already emitted `RETRY`
    /// in the parent run and whether the resumed start stage was forced by an escalation or
    /// review confidence/truncation signal.
    pub fn with_resume_continuity(
        mut self,
        sticky_stages: Vec<String>,
        force_start_stage: bool,
    ) -> Self {
        self.resume_sticky_stages = sticky_stages;
        self.resume_force_start_stage = force_start_stage;
        self
    }

    /// Carries anti-stagnation guardrail state (`rejected_trees` and whether a retry/gate failure
    /// already occurred) across `loop resume`.
    pub fn with_resume_guardrails(
        mut self,
        rejected_trees: Vec<String>,
        had_prior_retry: bool,
    ) -> Self {
        self.resume_rejected_trees = rejected_trees;
        self.resume_had_prior_retry = had_prior_retry;
        self
    }

    pub fn run(mut self) -> RunState {
        let extra_refs: Vec<&str> = self.extra_secrets.iter().map(|s| s.as_str()).collect();
        let extra_secrets = extra_refs.as_slice();
        let start_now_ms = self.clock.now_ms();
        let start_mono_ms = self.clock.monotonic_ms();
        let logs_dir = self.config.run_dir.join("logs");

        let initial_state = RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: self.config.run_id.clone(),
            workflow: self.config.workflow.name.clone(),
            status: RunStatus::Running,
            failure_kind: None,
            reason: None,
            sandbox: self.config.sandbox_kind.clone(),
            sandbox_exposures: self.config.sandbox_exposures.clone(),
            preflight: self.preflight.clone(),
            current_cycle: self.start_cycle.max(1),
            max_cycles: self.config.workflow.max_cycles,
            branch: None,
            base_commit: self.config.base_commit.clone(),
            engine_pid: Some(std::process::id()),
            engine_start_ticks: read_self_start_ticks(),
            caller: self.config.caller.clone(),
            heartbeat_at_ms: start_now_ms,
            last_activity_at_ms: start_now_ms,
            started_at_ms: start_now_ms,
            finished_at_ms: None,
            executions: Vec::new(),
            files: Vec::new(),
            summary: String::new(),
            active_stage: None,
            resumed_from: self.resumed_from.clone(),
            routing_notices: self.config.routing_notices.clone(),
            rework: self.rework,
            scope_violation: None,
            rejected_trees: self.resume_rejected_trees.clone(),
        };

        let shared = Mutex::new(SharedState {
            run_dir: self.config.run_dir.clone(),
            last_heartbeat_mono_ms: start_mono_ms,
            state: initial_state,
            write_error: None,
            warned_stage_id: None,
            warned_stage_started_ms: None,
            warned_activity_at_ms: None,
        });

        let foreground = self.config.caller.is_none();
        let warn_stall_secs = self.config.warn_stall_secs;
        let warn_stall_ms = warn_stall_secs.saturating_mul(1000);
        let run_id_for_warning = self.config.run_id.clone();
        let pulse = |had_activity: bool| {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if had_activity {
                let activity_now_ms = self.clock.now_ms();
                if guard.state.last_activity_at_ms != activity_now_ms {
                    guard.state.last_activity_at_ms = activity_now_ms;
                    guard.warned_stage_started_ms = None;
                    guard.warned_stage_id = None;
                    guard.warned_activity_at_ms = None;
                }
            }
            if foreground && warn_stall_secs > 0 && guard.state.status == RunStatus::Running {
                let active = guard
                    .state
                    .active_stage
                    .as_ref()
                    .map(|stage| (stage.stage_id.clone(), stage.started_at_ms));
                if let Some((stage_id, started_at_ms)) = active {
                    let idle_ms = self
                        .clock
                        .now_ms()
                        .saturating_sub(guard.state.last_activity_at_ms)
                        .max(0);
                    if idle_ms >= warn_stall_ms as i64 {
                        let same_episode = guard.warned_stage_started_ms == Some(started_at_ms)
                            && guard.warned_stage_id.as_deref() == Some(stage_id.as_str())
                            && guard.warned_activity_at_ms == Some(guard.state.last_activity_at_ms);
                        if !same_episode {
                            eprintln!(
                                "[tchelvis] aviso: etapa '{}' (c{}) sem atividade há {}s — loop continua rodando (use 'tchelvis loop watch {}' ou 'stop')",
                                stage_id,
                                guard.state.current_cycle,
                                idle_ms / 1000,
                                run_id_for_warning,
                            );
                            guard.warned_stage_id = Some(stage_id);
                            guard.warned_stage_started_ms = Some(started_at_ms);
                            guard.warned_activity_at_ms = Some(guard.state.last_activity_at_ms);
                        }
                    }
                }
            }
            let now_mono = self.clock.monotonic_ms();
            if now_mono.saturating_sub(guard.last_heartbeat_mono_ms) >= HEARTBEAT_INTERVAL_MS {
                guard.last_heartbeat_mono_ms = now_mono;
                guard.state.heartbeat_at_ms = self.clock.now_ms();
                if guard.state.status == RunStatus::Running && guard.write_error.is_none() {
                    if let Err(e) = save_state(&guard.run_dir, &guard.state) {
                        guard.write_error = Some(sanitize_reason(
                            &format!("falha ao gravar state.json: {e:#}"),
                            extra_secrets,
                        ));
                    }
                }
            }
        };

        let persist_now = || -> Result<(), String> {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.write_error.clone() {
                return Err(err);
            }
            let now_mono = self.clock.monotonic_ms();
            guard.last_heartbeat_mono_ms = now_mono;
            guard.state.heartbeat_at_ms = self.clock.now_ms();
            save_state(&guard.run_dir, &guard.state).map_err(|e| {
                sanitize_reason(&format!("falha ao gravar state.json: {e:#}"), extra_secrets)
            })
        };

        // A function, so the lock is released before the caller acts on the error.
        let write_error = || -> Option<String> {
            let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.write_error.clone()
        };

        let mut base_tree: Option<String> = None;
        let mut current_tree: Option<String> = None;
        let mut tree_cache: Option<TreeDiffCache> = None;

        let hb_signal = HeartbeatSignal {
            stopped: Mutex::new(false),
            cv: Condvar::new(),
        };

        std::thread::scope(|scope| {
            let hb_ref = &hb_signal;
            let pulse_ref = &pulse;
            scope.spawn(move || {
                let mut stopped = hb_ref.stopped.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (guard, _) = hb_ref
                        .cv
                        .wait_timeout(stopped, Duration::from_secs(10))
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    pulse_ref(false);
                    stopped = hb_ref.stopped.lock().unwrap_or_else(|e| e.into_inner());
                }
            });
            let _hb_guard = HeartbeatGuard(&hb_signal);

            let end_run_with_kind = |status: RunStatus,
                                     failure_kind: FailureKind,
                                     reason: Option<String>,
                                     summary: Option<String>| {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.state.status = status;
                guard.state.failure_kind = if status == RunStatus::Pass {
                    None
                } else {
                    Some(failure_kind)
                };
                guard.state.active_stage = None;
                if let Some(r) = reason {
                    guard.state.reason = Some(sanitize_reason(&r, extra_secrets));
                }
                if let Some(s) = summary {
                    guard.state.summary = sanitize_text(&s, Some(MAX_SUMMARY_CHARS), extra_secrets);
                }
            };

            // The status alone decides the kind for generic failures; paths that know the
            // cause (gate, reviewer, timeout, scope) call `end_run_with_kind` instead.
            let end_run = |status: RunStatus, reason: Option<String>, summary: Option<String>| {
                let kind = FailureKind::for_status(status).unwrap_or(FailureKind::Infra);
                end_run_with_kind(status, kind, reason, summary);
            };

            if let Err(e) = fs::create_dir_all(&logs_dir) {
                end_run(
                    RunStatus::Error,
                    Some(format!("falha ao criar diretório da run: {e:#}")),
                    None,
                );
                return;
            }
            if let Err(e) = write_text_file(
                &self.config.run_dir.join("input.md"),
                &self.config.input_prompt,
            ) {
                end_run(
                    RunStatus::Error,
                    Some(format!("falha ao gravar input.md: {e:#}")),
                    None,
                );
                return;
            }
            for (name, content) in &self.config.domain_skills {
                if let Err(e) = write_text_file(&self.config.run_dir.join(name), content) {
                    end_run(
                        RunStatus::Error,
                        Some(format!("falha ao gravar skill de domínio '{name}': {e:#}")),
                        None,
                    );
                    return;
                }
            }
            if let Err(err) = persist_now() {
                end_run(RunStatus::Error, Some(err), None);
                return;
            }

            match self.workspace.snapshot() {
                Ok(tree) => {
                    base_tree = Some(tree.clone());
                    update_current_tree(&mut current_tree, &mut tree_cache, tree);
                }
                Err(e) => {
                    end_run(
                        RunStatus::Error,
                        Some(format!("falha ao capturar snapshot inicial: {e:#}")),
                        None,
                    );
                    return;
                }
            }

            if self.config.workflow.stages.is_empty() {
                end_run(
                    RunStatus::Error,
                    Some("workflow sem etapas".to_string()),
                    None,
                );
                return;
            }

            let stages_by_id: BTreeMap<&str, &Stage> = self
                .config
                .workflow
                .stages
                .iter()
                .map(|s| (s.id.as_str(), s))
                .collect();

            let mut current_stage_id = self
                .start_stage
                .clone()
                .unwrap_or_else(|| self.config.workflow.stages[0].id.clone());
            let mut current_cycle: u32 = self.start_cycle.max(1);
            let mut exec_seq: usize = 0;
            let mut malformed_retried = false;
            let mut failed_models_in_run: BTreeSet<(Provider, Option<String>)> = BTreeSet::new();
            let mut passed_gates: Vec<PassedGate> = Vec::new();
            let mut gate_retries_used: BTreeMap<String, u32> = BTreeMap::new();
            let mut last_gate_failure: BTreeMap<String, String> = BTreeMap::new();
            let mut rejected_trees: BTreeSet<String> =
                self.resume_rejected_trees.iter().cloned().collect();
            let mut had_prior_retry: bool = self.resume_had_prior_retry || self.start_cycle > 1;
            let mut cycle_start_tree: Option<String> = base_tree.clone();
            let max_dur_ms = self
                .config
                .workflow
                .stages
                .iter()
                .map(|s| {
                    self.config
                        .workflow
                        .effective_stage_timeouts(&s.id, self.expected_build_secs)
                        .max_duration_secs
                })
                .max()
                .unwrap_or(self.config.workflow.max_duration_secs)
                .saturating_mul(1000);
            let stall_ms = self.config.workflow.stall_secs.saturating_mul(1000);
            let mut total_queued_ms: u64 = 0;
            #[allow(unused_assignments)]
            let mut last_review_confidence: Option<Confidence> = None;
            #[allow(unused_assignments)]
            let mut last_diff_truncated = false;
            let mut tool_fallback_used: BTreeSet<String> = BTreeSet::new();
            let mut sticky_stages: BTreeSet<String> =
                self.resume_sticky_stages.iter().cloned().collect();
            let mut entered_via_escalate = false;
            let mut force_start_stage = self.resume_force_start_stage;
            let mut last_verdict_summary = String::new();

            loop {
                if let Some(err) = write_error() {
                    end_run(RunStatus::Error, Some(err), None);
                    break;
                }

                if self.config.cancel.load(Ordering::Relaxed) {
                    end_run(
                        RunStatus::Cancelled,
                        Some("execução cancelada".to_string()),
                        None,
                    );
                    break;
                }

                let elapsed_ms = self
                    .clock
                    .monotonic_ms()
                    .saturating_sub(start_mono_ms)
                    .saturating_sub(total_queued_ms);
                if elapsed_ms >= max_dur_ms {
                    end_run(
                        RunStatus::Escalate,
                        Some("tempo máximo do loop atingido (MAX_DURATION)".to_string()),
                        None,
                    );
                    break;
                }

                let Some(&stage) = stages_by_id.get(current_stage_id.as_str()) else {
                    end_run(
                        RunStatus::Error,
                        Some(format!("etapa desconhecida '{current_stage_id}'")),
                        None,
                    );
                    break;
                };

                let forced_by_continuity =
                    entered_via_escalate || force_start_stage || sticky_stages.contains(&stage.id);
                if let Some(cond) = stage.when.as_ref() {
                    let needs_stats = !cond.paths.is_empty()
                        || !self.config.critic_sensitive_paths.is_empty()
                        || cond.min_diff_lines.is_some()
                        || cond.min_diff_files.is_some();
                    let stats = if needs_stats {
                        let Some(tree) = current_tree.as_deref() else {
                            end_run(
                                RunStatus::Error,
                                Some(format!(
                                    "árvore atual ausente ao avaliar condição da etapa '{}'",
                                    stage.id
                                )),
                                None,
                            );
                            break;
                        };
                        match current_tree_cache(&mut tree_cache, tree)
                            .diff_numstat(&self.workspace)
                        {
                            Ok(stats) => Some(stats),
                            Err(e) => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "falha ao calcular numstat do diff para a etapa '{}': {e:#}",
                                        stage.id
                                    )),
                                    None,
                                );
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    let triggered = forced_by_continuity
                        || stage_condition_triggered(
                            cond,
                            &self.config.critic_sensitive_paths,
                            last_review_confidence,
                            last_diff_truncated,
                            stats.as_ref(),
                        );
                    if !triggered {
                        let now_ms = self.clock.now_ms();
                        {
                            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                            guard.state.executions.push(Execution {
                                cycle: current_cycle,
                                stage_id: stage.id.clone(),
                                role: stage.role.clone(),
                                provider: None,
                                model: None,
                                model_source: None,
                                command: None,
                                fallback_from: None,
                                escalated_from_cycle: None,
                                started_at_ms: now_ms,
                                finished_at_ms: Some(now_ms),
                                duration_ms: 0,
                                usage: Usage::default(),
                                verdict: None,
                                outcome: "SKIPPED".to_string(),
                                error: None,
                                log_file: None,
                                stop: None,
                                tool_silence: None,
                                tool_extensions: None,
                                confidence: None,
                                gate_retry: None,
                            });
                        }
                        let target = stage
                            .on_pass
                            .as_deref()
                            .or(stage.next.as_deref())
                            .map(str::trim)
                            .filter(|t| !t.is_empty());
                        match target {
                            Some("done") => {
                                let summary = (!last_verdict_summary.is_empty())
                                    .then(|| last_verdict_summary.clone());
                                end_run(RunStatus::Pass, None, summary);
                                break;
                            }
                            Some(target) if target != "done" => {
                                current_stage_id = target.to_string();
                                malformed_retried = false;
                                if let Err(err) = persist_now() {
                                    end_run(RunStatus::Error, Some(err), None);
                                    break;
                                }
                                continue;
                            }
                            _ => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "etapa condicional '{}' sem transição válida",
                                        stage.id
                                    )),
                                    None,
                                );
                                break;
                            }
                        }
                    }
                }
                entered_via_escalate = false;
                force_start_stage = false;

                if let Some((min_bytes, ref check_path, ref probe)) = self.disk_guard {
                    if let Err(err) = check_min_free_disk(probe.as_ref(), check_path, min_bytes) {
                        end_run(RunStatus::Paused, Some(err.to_string()), None);
                        break;
                    }
                }

                let is_heavy = stage.heavy || (self.cold_cache && stage.is_command());
                let _heavy_guard = if is_heavy {
                    if let Some(ref queue) = self.heavy_queue {
                        let queue_start_mono = self.clock.monotonic_ms();
                        match queue.acquire(&self.config.cancel, &|| pulse(false)) {
                            Ok(AcquireOutcome::Acquired(guard)) => {
                                let waited =
                                    self.clock.monotonic_ms().saturating_sub(queue_start_mono);
                                total_queued_ms = total_queued_ms.saturating_add(waited);
                                Some(guard)
                            }
                            Ok(AcquireOutcome::Cancelled) => {
                                end_run(
                                    RunStatus::Cancelled,
                                    Some(
                                        "execução cancelada na fila de etapas pesadas".to_string(),
                                    ),
                                    None,
                                );
                                break;
                            }
                            Err(err) => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!("falha na fila de etapas pesadas: {err:#}")),
                                    None,
                                );
                                break;
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                let effective_timeouts = self
                    .config
                    .workflow
                    .effective_stage_timeouts(&stage.id, self.expected_build_secs);
                let stage_timeout_ms = effective_timeouts.model_timeout_secs.saturating_mul(1000);

                if stage.is_command() {
                    let checks_to_run: Vec<String> = stage
                        .effective_checks()
                        .into_iter()
                        .map(str::to_string)
                        .collect();
                    if checks_to_run.is_empty() {
                        end_run(
                            RunStatus::Error,
                            Some(format!("etapa '{}' sem comando ou checks", stage.id)),
                            None,
                        );
                        break;
                    }

                    struct CheckOutcomeRecord {
                        command: String,
                        exit_code: i32,
                        passed: bool,
                        log_rel: String,
                        log_path: PathBuf,
                        raw_log: String,
                        output_summary: String,
                    }

                    let gate_started_mono = self.clock.monotonic_ms();
                    let mut check_records: Vec<CheckOutcomeRecord> =
                        Vec::with_capacity(checks_to_run.len());
                    let mut aborted_gate = false;
                    let is_legacy_single = stage.command.is_some() && checks_to_run.len() == 1;
                    let mut autofix_formatted_count: usize = 0;

                    if stage.autofix != AutofixMode::Off {
                        let pre_autofix_tree =
                            current_tree.as_deref().unwrap_or_default().to_string();
                        let raw_changed = match current_tree_cache(
                            &mut tree_cache,
                            &pre_autofix_tree,
                        )
                        .changed_files(&self.workspace)
                        {
                            Ok(files) => files,
                            Err(e) => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "falha ao listar arquivos alterados para autofix da etapa '{}': {e:#}",
                                        stage.id
                                    )),
                                    None,
                                );
                                break;
                            }
                        };
                        let filtered_changed =
                            filter_autofix_changed_files(self.workspace.path(), &raw_changed);
                        if !filtered_changed.is_empty() {
                            exec_seq += 1;
                            let autofix_log_rel = format!(
                                "logs/c{current_cycle}-{exec_seq:02}-{}-autofix.log",
                                stage.id
                            );
                            let autofix_log_path = self.config.run_dir.join(&autofix_log_rel);
                            let mut nul_bytes = Vec::new();
                            for path in &filtered_changed {
                                nul_bytes.extend_from_slice(path.as_bytes());
                                nul_bytes.push(0);
                            }
                            let temp_path = self
                                .config
                                .run_dir
                                .join(format!(".changed-files-{current_cycle}-{exec_seq}.nul"));
                            if let Err(e) = fs::write(&temp_path, &nul_bytes) {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "falha ao gravar lista de arquivos alterados para autofix da etapa '{}': {e:#}",
                                        stage.id
                                    )),
                                    None,
                                );
                                break;
                            }
                            let prepared = prepare_exchange(
                                self.workspace.path(),
                                &[("changed-files.nul".to_string(), temp_path.clone())],
                            );
                            let _ = fs::remove_file(&temp_path);
                            if let Err(e) = prepared {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "falha ao preparar lista de arquivos alterados para autofix da etapa '{}': {e:#}",
                                        stage.id
                                    )),
                                    None,
                                );
                                break;
                            }
                            let mut autofix_notes = Vec::new();
                            let autofix_command = match &stage.autofix {
                                AutofixMode::Off => unreachable!("autofix off handled above"),
                                AutofixMode::Command(cmd) => cmd.clone(),
                                AutofixMode::Auto => {
                                    let autofix_sh_changed = raw_changed.iter().any(|path| {
                                        normalize_rel_path(path) == ".loops/autofix.sh"
                                    });
                                    let autofix_sh_regular = path_is_regular_non_symlink(
                                        self.workspace.path(),
                                        ".loops/autofix.sh",
                                    );
                                    let autofix_sh_present = fs::symlink_metadata(
                                        self.workspace.path().join(".loops/autofix.sh"),
                                    )
                                    .is_ok()
                                        || fs::symlink_metadata(
                                            self.workspace.path().join(".loops"),
                                        )
                                        .is_ok_and(|meta| meta.file_type().is_symlink());
                                    if autofix_sh_changed {
                                        autofix_notes.push(
                                            "[tchelvis: .loops/autofix.sh foi criado ou alterado pelo worker; script recusado pelo autofix]"
                                                .to_string(),
                                        );
                                    } else if autofix_sh_present && !autofix_sh_regular {
                                        autofix_notes.push(
                                            "[tchelvis: .loops/autofix.sh não é um arquivo regular ou é symlink; script recusado pelo autofix]"
                                                .to_string(),
                                        );
                                    }
                                    if !autofix_sh_changed && autofix_sh_regular {
                                        "sh .loops/autofix.sh".to_string()
                                    } else {
                                        build_auto_autofix_command(self.workspace.path())
                                    }
                                }
                            };
                            let autofix_elapsed =
                                self.clock.monotonic_ms().saturating_sub(gate_started_mono);
                            let autofix_stage_remaining =
                                stage_timeout_ms.saturating_sub(autofix_elapsed);
                            let autofix_loop_elapsed = self
                                .clock
                                .monotonic_ms()
                                .saturating_sub(start_mono_ms)
                                .saturating_sub(total_queued_ms);
                            let autofix_loop_remaining =
                                max_dur_ms.saturating_sub(autofix_loop_elapsed);
                            let autofix_timeout_ms = 60_000u64
                                .min(autofix_stage_remaining)
                                .min(autofix_loop_remaining);
                            if autofix_timeout_ms == 0 {
                                if autofix_loop_remaining == 0 {
                                    end_run(
                                        RunStatus::Escalate,
                                        Some(
                                            "tempo máximo do loop atingido (MAX_DURATION)"
                                                .to_string(),
                                        ),
                                        None,
                                    );
                                } else {
                                    end_run_with_kind(
                                        RunStatus::Escalate,
                                        FailureKind::ToolTimeout,
                                        Some(
                                            "tempo limite da etapa atingido (STAGE_TIMEOUT)"
                                                .to_string(),
                                        ),
                                        None,
                                    );
                                }
                                break;
                            }
                            let result = self.runner.run_autofix(
                                StageRequest {
                                    run_id: &self.config.run_id,
                                    cycle: current_cycle,
                                    exec_seq,
                                    stage,
                                    command_override: Some(autofix_command.as_str()),
                                    choice: None,
                                    workspace: self.workspace.path(),
                                    prompt: "",
                                    diff_only_active: false,
                                    log_path: &autofix_log_path,
                                    limits: Limits {
                                        timeout: Duration::from_millis(autofix_timeout_ms),
                                        stall: Duration::from_millis(autofix_timeout_ms),
                                    },
                                    tool_stall: Duration::from_millis(autofix_timeout_ms),
                                    budget: StageBudgetLimits::default(),
                                    cancel: &self.config.cancel,
                                    pulse: &pulse,
                                },
                                &[(
                                    "TCHELVIS_CHANGED_FILES",
                                    ".tchelvis-loop/in/changed-files.nul",
                                )],
                            );
                            if let Some(err) = write_error() {
                                end_run(RunStatus::Error, Some(err), None);
                                break;
                            }
                            if matches!(result.outcome, StageOutcome::Cancelled) {
                                end_run(
                                    RunStatus::Cancelled,
                                    Some("execução cancelada".to_string()),
                                    None,
                                );
                                break;
                            }
                            let log_infra = if matches!(result.outcome, StageOutcome::Ok) {
                                None
                            } else {
                                infra_error_from_log(&autofix_log_path, extra_secrets)
                            };
                            let infra_candidate = result
                                .error
                                .clone()
                                .filter(|err| infra::classify_error(err, None).is_some())
                                .or(log_infra);
                            if let Some(pause) = infra_candidate
                                .as_deref()
                                .and_then(|err| infra::classify_error(err, None))
                                .filter(|pause| pause.signal.pauses_before_fallback())
                            {
                                let msg = pause.reason;
                                end_run(RunStatus::Paused, Some(msg), None);
                                break;
                            }

                            match self.workspace.snapshot() {
                                Ok(post_autofix_tree) => {
                                    if post_autofix_tree != pre_autofix_tree {
                                        let between = match self.workspace.changed_files_between(
                                            &pre_autofix_tree,
                                            &post_autofix_tree,
                                        ) {
                                            Ok(paths) => paths,
                                            Err(e) => {
                                                end_run(
                                                    RunStatus::Error,
                                                    Some(format!(
                                                        "falha ao verificar alterações do autofix da etapa '{}': {e:#}",
                                                        stage.id
                                                    )),
                                                    None,
                                                );
                                                break;
                                            }
                                        };
                                        let touched: Vec<String> = if let Some(paths) = between {
                                            paths
                                        } else {
                                            let pre_set: BTreeSet<&str> = raw_changed
                                                .iter()
                                                .map(|path| normalize_rel_path(path))
                                                .collect();
                                            let post_changed = match current_tree_cache(
                                                &mut tree_cache,
                                                &post_autofix_tree,
                                            )
                                            .changed_files(&self.workspace)
                                            {
                                                Ok(files) => files,
                                                Err(e) => {
                                                    end_run(
                                                        RunStatus::Error,
                                                        Some(format!(
                                                            "falha ao verificar alterações do autofix da etapa '{}': {e:#}",
                                                            stage.id
                                                        )),
                                                        None,
                                                    );
                                                    break;
                                                }
                                            };
                                            let mut touched = filtered_changed.clone();
                                            for path in post_changed {
                                                if !pre_set.contains(normalize_rel_path(&path)) {
                                                    touched.push(path);
                                                }
                                            }
                                            touched
                                        };
                                        let touched_norm: Vec<String> = touched
                                            .iter()
                                            .map(|path| normalize_rel_path(path).to_string())
                                            .filter(|path| !path.is_empty())
                                            .collect();
                                        let filtered_set: BTreeSet<&str> =
                                            filtered_changed.iter().map(String::as_str).collect();
                                        let mut breach_reasons = Vec::new();
                                        for path in &touched_norm {
                                            if !filtered_set.contains(path.as_str()) {
                                                breach_reasons.push(format!(
                                                    "fora dos arquivos do worker: {path}"
                                                ));
                                            }
                                            let base = path.rsplit('/').next().unwrap_or(path);
                                            if base == ".gitattributes" || base == ".gitmodules" {
                                                breach_reasons
                                                    .push(format!("arquivo git protegido: {path}"));
                                            }
                                        }
                                        let scope_violations = find_scope_violations_with_ignore(
                                            &touched_norm,
                                            &self.config.allowed_files,
                                            &self.config.scope_ignore,
                                        );
                                        if !scope_violations.is_empty() {
                                            breach_reasons.push(format!(
                                                "fora de allowed_files: {}",
                                                scope_violations.join(", ")
                                            ));
                                        }
                                        if breach_reasons.is_empty() {
                                            autofix_formatted_count = touched_norm.len();
                                            update_current_tree(
                                                &mut current_tree,
                                                &mut tree_cache,
                                                post_autofix_tree,
                                            );
                                            passed_gates.clear();
                                        } else {
                                            if let Err(e) =
                                                self.workspace.restore(&pre_autofix_tree)
                                            {
                                                end_run(
                                                    RunStatus::Error,
                                                    Some(format!(
                                                        "falha ao reverter alterações fora do escopo do autofix da etapa '{}': {e:#}",
                                                        stage.id
                                                    )),
                                                    None,
                                                );
                                                break;
                                            }
                                            update_current_tree(
                                                &mut current_tree,
                                                &mut tree_cache,
                                                pre_autofix_tree.clone(),
                                            );
                                            autofix_notes.push(format!(
                                                "[tchelvis: autofix alterou arquivos fora do escopo ({}); alterações revertidas]",
                                                breach_reasons.join("; ")
                                            ));
                                        }
                                    }
                                }
                                Err(e) => {
                                    end_run(
                                        RunStatus::Error,
                                        Some(format!(
                                            "falha ao capturar snapshot após autofix da etapa '{}': {e:#}",
                                            stage.id
                                        )),
                                        None,
                                    );
                                    break;
                                }
                            }
                            if !autofix_notes.is_empty() {
                                append_log_text(
                                    &autofix_log_path,
                                    &format!("{}\n", autofix_notes.join("\n")),
                                );
                            }
                        }
                    }
                    if aborted_gate {
                        break;
                    }

                    for (chk_idx, cmd_str) in checks_to_run.iter().enumerate() {
                        let loop_elapsed = self
                            .clock
                            .monotonic_ms()
                            .saturating_sub(start_mono_ms)
                            .saturating_sub(total_queued_ms);
                        let loop_remaining = max_dur_ms.saturating_sub(loop_elapsed);
                        let stage_elapsed =
                            self.clock.monotonic_ms().saturating_sub(gate_started_mono);
                        let stage_remaining = stage_timeout_ms.saturating_sub(stage_elapsed);
                        let chk_timeout_ms = stage_remaining.min(loop_remaining);
                        if chk_timeout_ms == 0 {
                            if loop_remaining == 0 {
                                end_run(
                                    RunStatus::Escalate,
                                    Some(
                                        "tempo máximo do loop atingido (MAX_DURATION)".to_string(),
                                    ),
                                    None,
                                );
                            } else {
                                end_run_with_kind(
                                    RunStatus::Escalate,
                                    FailureKind::ToolTimeout,
                                    Some(
                                        "tempo limite da etapa atingido (STAGE_TIMEOUT)"
                                            .to_string(),
                                    ),
                                    None,
                                );
                            }
                            aborted_gate = true;
                            break;
                        }

                        exec_seq += 1;
                        let log_rel = if is_legacy_single {
                            format!("logs/c{current_cycle}-{exec_seq:02}-{}.log", stage.id)
                        } else {
                            format!(
                                "logs/c{current_cycle}-{exec_seq:02}-{}-k{}.log",
                                stage.id,
                                chk_idx + 1
                            )
                        };
                        let log_path = self.config.run_dir.join(&log_rel);

                        {
                            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                            guard.state.current_cycle = current_cycle;
                            guard.state.active_stage = Some(ActiveStage {
                                stage_id: stage.id.clone(),
                                role: "command".to_string(),
                                provider: None,
                                started_at_ms: self.clock.now_ms(),
                            });
                        }
                        if let Err(err) = persist_now() {
                            end_run(RunStatus::Error, Some(err), None);
                            aborted_gate = true;
                            break;
                        }

                        let stage_started_now = self.clock.now_ms();
                        let chk_started_mono = self.clock.monotonic_ms();
                        let chk_cap_ms = effective_timeouts
                            .tool_timeout_cap_secs
                            .saturating_mul(1000)
                            .saturating_sub(stage_elapsed)
                            .min(loop_remaining)
                            .max(chk_timeout_ms);
                        let mut budget = ToolTimeoutBudget::new(
                            Duration::from_millis(chk_cap_ms),
                            Duration::from_millis(
                                effective_timeouts
                                    .tool_extension_slice_secs
                                    .saturating_mul(1000),
                            ),
                        );
                        let result = self.runner.run_with_budget(
                            StageRequest {
                                run_id: &self.config.run_id,
                                cycle: current_cycle,
                                exec_seq,
                                stage,
                                command_override: Some(cmd_str.as_str()),
                                choice: None,
                                workspace: self.workspace.path(),
                                prompt: "",
                                diff_only_active: false,
                                log_path: &log_path,
                                limits: Limits {
                                    timeout: Duration::from_millis(chk_timeout_ms),
                                    stall: Duration::from_millis(chk_timeout_ms),
                                },
                                tool_stall: Duration::from_millis(chk_timeout_ms),
                                budget: StageBudgetLimits::default(),
                                cancel: &self.config.cancel,
                                pulse: &pulse,
                            },
                            Some(&mut budget),
                        );
                        let tool_extensions =
                            (budget.extensions_granted > 0).then_some(budget.extensions_granted);
                        let stage_finished_now = self.clock.now_ms();
                        let stage_duration_ms =
                            self.clock.monotonic_ms().saturating_sub(chk_started_mono);

                        let push_cmd_exec =
                            |outcome: &str, err: Option<String>, gate_retry: Option<u32>| {
                                let clean_err = err.map(|e| sanitize_reason(&e, extra_secrets));
                                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                                guard.state.active_stage = None;
                                guard.state.executions.push(Execution {
                                    cycle: current_cycle,
                                    stage_id: stage.id.clone(),
                                    role: "command".to_string(),
                                    provider: None,
                                    model: None,
                                    model_source: None,
                                    command: Some(cmd_str.clone()),
                                    fallback_from: None,
                                    escalated_from_cycle: None,
                                    started_at_ms: stage_started_now,
                                    finished_at_ms: Some(stage_finished_now),
                                    duration_ms: stage_duration_ms,
                                    usage: Usage::default(),
                                    verdict: None,
                                    outcome: outcome.to_string(),
                                    error: clean_err,
                                    log_file: Some(log_rel.clone()),
                                    stop: result
                                        .stop
                                        .clone()
                                        .map(|stop| sanitize_stop(stop, extra_secrets)),
                                    tool_silence: None,
                                    gate_retry,
                                    tool_extensions,
                                    confidence: None,
                                });
                            };

                        if let Some(err) = write_error() {
                            push_cmd_exec("ERROR", Some(err.clone()), None);
                            end_run(RunStatus::Error, Some(err), None);
                            aborted_gate = true;
                            break;
                        }

                        // A command stage can fail because of the environment (mount, ENOSPC)
                        // rather than the code under test. Those errors must pause the run instead
                        // of burning gate retries or escalating.
                        if matches!(
                            result.outcome,
                            StageOutcome::NonZeroExit(_)
                                | StageOutcome::Error
                                | StageOutcome::Signaled(_)
                        ) {
                            if let Some(pause) = result
                                .error
                                .as_deref()
                                .and_then(|err| infra::classify_error(err, None))
                                .filter(|pause| pause.signal.pauses_before_fallback())
                            {
                                let msg = pause.reason;
                                push_cmd_exec("ERROR", Some(msg.clone()), None);
                                end_run(RunStatus::Paused, Some(msg), None);
                                aborted_gate = true;
                                break;
                            }
                        }

                        // Best-effort cleanup if an interrupted command touched a read-only workspace.
                        if !matches!(
                            result.outcome,
                            StageOutcome::Ok | StageOutcome::NonZeroExit(_)
                        ) {
                            if let (Some(prev), Ok(tree)) =
                                (current_tree.as_deref(), self.workspace.snapshot())
                            {
                                if stage.edits {
                                    update_current_tree(&mut current_tree, &mut tree_cache, tree);
                                } else if tree != prev {
                                    let _ = self.workspace.restore(prev);
                                }
                            }
                        }

                        match result.outcome {
                            StageOutcome::Cancelled => {
                                push_cmd_exec("CANCELLED", result.error, None);
                                end_run(
                                    RunStatus::Cancelled,
                                    Some("execução cancelada".to_string()),
                                    None,
                                );
                                aborted_gate = true;
                                break;
                            }
                            StageOutcome::TimedOut => {
                                let total_elapsed =
                                    self.clock.monotonic_ms().saturating_sub(start_mono_ms);
                                if total_elapsed >= max_dur_ms {
                                    push_cmd_exec("MAX_DURATION", result.error, None);
                                    end_run(
                                        RunStatus::Escalate,
                                        Some(
                                            "tempo máximo do loop atingido (MAX_DURATION)"
                                                .to_string(),
                                        ),
                                        None,
                                    );
                                } else {
                                    push_cmd_exec("TIMEOUT", result.error, None);
                                    end_run_with_kind(
                                        RunStatus::Escalate,
                                        FailureKind::ToolTimeout,
                                        Some(
                                            "tempo limite da etapa atingido (STAGE_TIMEOUT)"
                                                .to_string(),
                                        ),
                                        None,
                                    );
                                }
                                aborted_gate = true;
                                break;
                            }
                            StageOutcome::Stalled => {
                                push_cmd_exec("STALLED", result.error, None);
                                end_run_with_kind(
                                    RunStatus::Escalate,
                                    FailureKind::Stalled,
                                    Some("etapa travada sem atividade (STALLED)".to_string()),
                                    None,
                                );
                                aborted_gate = true;
                                break;
                            }
                            StageOutcome::Signaled(sig) => {
                                let msg = result.error.unwrap_or_else(|| {
                                    format!("etapa '{}' encerrada pelo sinal {sig}", stage.id)
                                });
                                push_cmd_exec("ERROR", Some(msg.clone()), None);
                                end_run(RunStatus::Error, Some(msg), None);
                                aborted_gate = true;
                                break;
                            }
                            StageOutcome::Error => {
                                let msg = result
                                    .error
                                    .unwrap_or_else(|| format!("falha na etapa '{}'", stage.id));
                                push_cmd_exec("ERROR", Some(msg.clone()), None);
                                end_run(RunStatus::Error, Some(msg), None);
                                aborted_gate = true;
                                break;
                            }
                            StageOutcome::Ok
                            | StageOutcome::NonZeroExit(_)
                            | StageOutcome::BudgetExceeded => {}
                        }

                        let exit_code = match result.outcome {
                            StageOutcome::Ok => 0,
                            StageOutcome::NonZeroExit(code) => code,
                            _ => unreachable!("handled above"),
                        };
                        let check_passed = if stage.expect_fail {
                            exit_code != 0
                        } else {
                            exit_code == 0
                        };
                        let raw_log = fs::read(&log_path)
                            .map(|b| String::from_utf8_lossy(&b).into_owned())
                            .unwrap_or_default();
                        let output_summary = summarize_gate_output(&raw_log, extra_secrets);

                        let gate_retry_for_exec = if !check_passed {
                            let used = gate_retries_used.get(&stage.id).copied().unwrap_or(0);
                            (used < stage.gate_retries).then_some(used + 1)
                        } else {
                            None
                        };
                        let err_msg = if check_passed {
                            None
                        } else if stage.expect_fail {
                            Some("comando com expect_fail=true retornou código 0".to_string())
                        } else {
                            Some(format!("comando retornou código {exit_code}"))
                        };
                        push_cmd_exec(
                            if check_passed { "PASS" } else { "FAIL" },
                            err_msg,
                            gate_retry_for_exec,
                        );

                        check_records.push(CheckOutcomeRecord {
                            command: cmd_str.clone(),
                            exit_code,
                            passed: check_passed,
                            log_rel,
                            log_path,
                            raw_log,
                            output_summary,
                        });

                        if stage.gate_mode == GateMode::FailFast && !check_passed {
                            break;
                        }
                    }

                    if !aborted_gate && !self.config.workflow.smoke_gates.is_empty() {
                        let gates = self.config.workflow.smoke_gates.clone();
                        let run_integration = self.config.workflow.run_smoke;
                        for gate in &gates {
                            let loop_elapsed = self
                                .clock
                                .monotonic_ms()
                                .saturating_sub(start_mono_ms)
                                .saturating_sub(total_queued_ms);
                            if loop_elapsed >= max_dur_ms {
                                end_run(
                                    RunStatus::Escalate,
                                    Some(
                                        "tempo máximo do loop atingido (MAX_DURATION)".to_string(),
                                    ),
                                    None,
                                );
                                aborted_gate = true;
                                break;
                            }

                            exec_seq += 1;
                            let log_rel = format!(
                                "logs/c{current_cycle}-{exec_seq:02}-smoke-{}.log",
                                gate.name
                            );
                            let log_path = self.config.run_dir.join(&log_rel);
                            let artifact_name = gate.artifact_name();
                            let exec_started = self.clock.now_ms();
                            let smoke_started_mono = self.clock.monotonic_ms();

                            let (outcome, reason, exit_code, raw_log) =
                                if gate.is_integration_only() && !run_integration {
                                    let skipped = format!(
                                        "=== smoke {} ===\nSKIPPED (integration_only)\n",
                                        gate.name
                                    );
                                    (
                                        "SKIPPED",
                                        Some("SKIPPED (integration_only)".to_string()),
                                        0,
                                        skipped,
                                    )
                                } else {
                                    let result = self.runner.run_smoke_gate(SmokeRequest {
                                        gate,
                                        workspace: self.workspace.path(),
                                        extra_secrets,
                                        cancel: &self.config.cancel,
                                    });
                                    let outcome = match result.status {
                                        smoke::SmokeStatus::Passed => "PASS",
                                        smoke::SmokeStatus::NotRun => "NOT_RUN",
                                        smoke::SmokeStatus::Failed => "FAIL",
                                    };
                                    (
                                        outcome,
                                        result.reason.clone(),
                                        result.exit_code.unwrap_or(-1),
                                        result.log,
                                    )
                                };

                            if let Err(err) = write_text_file(&log_path, &raw_log) {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "falha ao salvar log do smoke '{}': {err:#}",
                                        gate.name
                                    )),
                                    None,
                                );
                                aborted_gate = true;
                                break;
                            }
                            if let Err(err) =
                                write_text_file(&self.config.run_dir.join(&artifact_name), &raw_log)
                            {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!(
                                        "falha ao salvar artefato '{}': {err:#}",
                                        artifact_name
                                    )),
                                    None,
                                );
                                aborted_gate = true;
                                break;
                            }
                            let exchange_out =
                                self.workspace.path().join(EXCHANGE_DIR).join(OUT_DIR);
                            if fs::create_dir_all(&exchange_out).is_ok() {
                                let _ =
                                    write_text_file(&exchange_out.join(&artifact_name), &raw_log);
                            }

                            let passed = outcome != "FAIL" && outcome != "NOT_RUN";
                            let exec_finished = self.clock.now_ms();
                            let smoke_duration_ms =
                                self.clock.monotonic_ms().saturating_sub(smoke_started_mono);
                            {
                                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                                guard.state.executions.push(Execution {
                                    cycle: current_cycle,
                                    stage_id: stage.id.clone(),
                                    role: "smoke".to_string(),
                                    provider: None,
                                    model: None,
                                    model_source: None,
                                    command: Some(format!("smoke:{}", gate.name)),
                                    fallback_from: None,
                                    escalated_from_cycle: None,
                                    started_at_ms: exec_started,
                                    finished_at_ms: Some(exec_finished),
                                    duration_ms: smoke_duration_ms,
                                    usage: Usage::default(),
                                    verdict: None,
                                    outcome: outcome.to_string(),
                                    error: reason
                                        .as_ref()
                                        .map(|r| sanitize_reason(r, extra_secrets)),
                                    log_file: Some(log_rel.clone()),
                                    stop: None,
                                    tool_silence: None,
                                    gate_retry: None,
                                    tool_extensions: None,
                                    confidence: None,
                                });
                            }

                            check_records.push(CheckOutcomeRecord {
                                command: if outcome == "SKIPPED" {
                                    format!("smoke:{} (SKIPPED (integration_only))", gate.name)
                                } else {
                                    format!("smoke:{}", gate.name)
                                },
                                exit_code,
                                passed,
                                log_rel,
                                log_path,
                                raw_log: raw_log.clone(),
                                output_summary: reason
                                    .as_deref()
                                    .map(|r| sanitize_reason(r, extra_secrets))
                                    .unwrap_or_else(|| {
                                        if passed {
                                            "PASS".to_string()
                                        } else {
                                            "FAIL".to_string()
                                        }
                                    }),
                            });

                            if stage.gate_mode == GateMode::FailFast && !passed {
                                aborted_gate = false;
                                break;
                            }
                        }

                        if let Err(err) = persist_now() {
                            end_run(RunStatus::Error, Some(err), None);
                            aborted_gate = true;
                        }
                    }

                    if aborted_gate {
                        break;
                    }

                    // Enforce `edits = false` on completed/failed commands before collecting writes.
                    let prev_tree = current_tree.as_deref().unwrap_or_default().to_string();
                    match self.workspace.snapshot() {
                        Ok(new_tree) => {
                            if !stage.edits && new_tree != prev_tree {
                                let restore_err = self.workspace.restore(&prev_tree).err();
                                let msg = match restore_err {
                                    Some(re) => format!(
                                        "etapa '{}' (edits=false) alterou o workspace e falhou ao restaurar: {re:#}",
                                        stage.id
                                    ),
                                    None => format!(
                                        "etapa '{}' (edits=false) alterou o workspace; alterações revertidas",
                                        stage.id
                                    ),
                                };
                                end_run(RunStatus::Error, Some(msg), None);
                                break;
                            }
                            if stage.edits && new_tree != prev_tree {
                                passed_gates.clear();
                            }
                            update_current_tree(&mut current_tree, &mut tree_cache, new_tree);
                        }
                        Err(e) => {
                            let msg =
                                format!("falha ao capturar snapshot após '{}': {e:#}", stage.id);
                            end_run(RunStatus::Error, Some(msg), None);
                            break;
                        }
                    }

                    let gate_passed = check_records.iter().all(|c| c.passed);
                    let gate_retry_attempt = if !gate_passed {
                        let used = gate_retries_used.get(&stage.id).copied().unwrap_or(0);
                        (used < stage.gate_retries).then_some(used + 1)
                    } else {
                        None
                    };

                    if let Some(out_name) = &stage.writes {
                        let max_bytes = stage
                            .max_output_bytes
                            .unwrap_or(DEFAULT_COMMAND_ARTIFACT_BYTES);
                        let content_res: anyhow::Result<String> =
                            if is_legacy_single && check_records.len() == 1 && !stage.expect_fail {
                                let rec = &check_records[0];
                                capture_command_artifact(
                                    &rec.log_path,
                                    &rec.log_rel,
                                    max_bytes,
                                    extra_secrets,
                                )
                            } else {
                                let mut parts = Vec::with_capacity(check_records.len());
                                for rec in &check_records {
                                    let header = match (rec.passed, stage.expect_fail) {
                                        (true, false) => format!("=== [PASS] {} ===", rec.command),
                                        (true, true) => format!(
                                            "=== [PASS expect_fail exit {}] {} ===",
                                            rec.exit_code, rec.command
                                        ),
                                        (false, false) => format!(
                                            "=== [FAIL exit {}] {} ===",
                                            rec.exit_code, rec.command
                                        ),
                                        (false, true) => format!(
                                            "=== [FAIL expect_fail got exit 0] {} ===",
                                            rec.command
                                        ),
                                    };
                                    let clean_body =
                                        sanitize_multiline(&rec.raw_log, extra_secrets);
                                    if clean_body.is_empty() {
                                        parts.push(header);
                                    } else {
                                        parts.push(format!("{header}\n{clean_body}"));
                                    }
                                }
                                let consolidated = parts.join("\n\n");
                                let last_rel = check_records
                                    .last()
                                    .map(|r| r.log_rel.as_str())
                                    .unwrap_or("logs/");
                                Ok(truncate_sanitized_artifact(
                                    &consolidated,
                                    last_rel,
                                    max_bytes,
                                ))
                            };

                        match content_res {
                            Ok(mut content) => {
                                if !gate_passed
                                    && out_name == "gate.log"
                                    && autofix_formatted_count > 0
                                {
                                    content = format!(
                                        "[tchelvis: autofix formatou {} arquivo(s) antes dos checks]\n{}",
                                        autofix_formatted_count, content
                                    );
                                }
                                if let Err(e) =
                                    write_text_file(&self.config.run_dir.join(out_name), &content)
                                {
                                    let msg =
                                        format!("falha ao salvar artefato '{out_name}': {e:#}");
                                    end_run(RunStatus::Error, Some(msg), None);
                                    break;
                                }
                                let archive = match gate_retry_attempt {
                                    Some(g) => format!("c{current_cycle}-g{g}-{out_name}"),
                                    None => format!("c{current_cycle}-{out_name}"),
                                };
                                if let Err(e) =
                                    write_text_file(&self.config.run_dir.join(&archive), &content)
                                {
                                    let msg =
                                        format!("falha ao arquivar artefato '{archive}': {e:#}");
                                    end_run(RunStatus::Error, Some(msg), None);
                                    break;
                                }
                            }
                            Err(e) => {
                                let msg = format!(
                                    "falha ao capturar saída '{}' da etapa '{}': {e:#}",
                                    out_name, stage.id
                                );
                                end_run(RunStatus::Error, Some(msg), None);
                                break;
                            }
                        }
                    }

                    if gate_passed {
                        last_gate_failure.remove(&stage.id);
                        gate_retries_used.remove(&stage.id);
                        passed_gates.retain(|g| g.stage_id != stage.id);
                        for rec in &check_records {
                            passed_gates.push(PassedGate {
                                stage_id: stage.id.clone(),
                                command: rec.command.clone(),
                                exit_code: rec.exit_code,
                                expect_fail: stage.expect_fail,
                                output_summary: rec.output_summary.clone(),
                            });
                        }
                        match stage.on_pass.as_deref() {
                            Some("done") => {
                                end_run(
                                    RunStatus::Pass,
                                    None,
                                    Some(format!("etapa '{}' concluída", stage.id)),
                                );
                                break;
                            }
                            Some(target) => {
                                current_stage_id = target.to_string();
                                malformed_retried = false;
                            }
                            None => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!("etapa '{}' sem 'on_pass'", stage.id)),
                                    None,
                                );
                                break;
                            }
                        }
                    } else {
                        if let Some(tree) = current_tree.as_deref() {
                            if rejected_trees.insert(tree.to_string()) {
                                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                                guard.state.rejected_trees =
                                    rejected_trees.iter().cloned().collect();
                            }
                        }
                        had_prior_retry = true;
                        let failure_sig = check_records
                            .iter()
                            .filter(|r| !r.passed)
                            .map(|r| format!("{}|{}|{}", r.command, r.exit_code, r.output_summary))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let repeated_root_cause = last_gate_failure
                            .get(&stage.id)
                            .is_some_and(|prev_sig| *prev_sig == failure_sig);
                        if repeated_root_cause {
                            let failed_rec = check_records.iter().rfind(|c| !c.passed);
                            let sum = failed_rec
                                .and_then(|r| last_non_empty_log_line(&r.log_path, extra_secrets))
                                .unwrap_or_else(|| {
                                    let code = failed_rec.map(|r| r.exit_code).unwrap_or(1);
                                    format!("comando retornou código {code}")
                                });
                            end_run_with_kind(
                                RunStatus::Escalate,
                                FailureKind::GateFailed,
                                Some(format!(
                                    "etapa '{}' falhou 2 vezes consecutivas pela mesma causa raiz",
                                    stage.id
                                )),
                                Some(sum),
                            );
                            break;
                        }
                        last_gate_failure.insert(stage.id.clone(), failure_sig);

                        if let Some(next_used) = gate_retry_attempt {
                            gate_retries_used.insert(stage.id.clone(), next_used);
                            match stage.on_fail.as_deref() {
                                Some(target) if target != "done" => {
                                    current_stage_id = target.to_string();
                                    malformed_retried = false;
                                }
                                _ => {
                                    end_run(
                                        RunStatus::Error,
                                        Some(format!(
                                            "etapa '{}' com 'on_fail' inválido",
                                            stage.id
                                        )),
                                        None,
                                    );
                                    break;
                                }
                            }
                        } else {
                            if current_cycle >= self.config.workflow.max_cycles {
                                let failed_rec = check_records.iter().rfind(|c| !c.passed);
                                let sum = failed_rec
                                    .and_then(|r| {
                                        last_non_empty_log_line(&r.log_path, extra_secrets)
                                    })
                                    .unwrap_or_else(|| {
                                        if stage.expect_fail {
                                            "comando com expect_fail=true retornou código 0"
                                                .to_string()
                                        } else {
                                            let code = failed_rec.map(|r| r.exit_code).unwrap_or(1);
                                            format!("comando retornou código {code}")
                                        }
                                    });
                                end_run_with_kind(
                                    RunStatus::Escalate,
                                    FailureKind::GateFailed,
                                    Some(format!(
                                        "máximo de ciclos atingido ({}/{})",
                                        current_cycle, self.config.workflow.max_cycles
                                    )),
                                    Some(sum),
                                );
                                break;
                            }
                            match stage.on_fail.as_deref() {
                                Some(target) if target != "done" => {
                                    gate_retries_used.remove(&stage.id);
                                    current_cycle += 1;
                                    cycle_start_tree = current_tree.clone();
                                    current_stage_id = target.to_string();
                                    malformed_retried = false;
                                }
                                _ => {
                                    end_run(
                                        RunStatus::Error,
                                        Some(format!(
                                            "etapa '{}' com 'on_fail' inválido",
                                            stage.id
                                        )),
                                        None,
                                    );
                                    break;
                                }
                            }
                        }
                    }

                    if let Err(err) = persist_now() {
                        end_run(RunStatus::Error, Some(err), None);
                        break;
                    }
                    continue;
                }

                let Some(role_text) = self.config.roles.get(&stage.role) else {
                    end_run(
                        RunStatus::Error,
                        Some(format!("role '{}' não encontrado", stage.role)),
                        None,
                    );
                    break;
                };

                let wf_budget = StageBudgetLimits::from_workflow(&self.config.workflow);
                let pre_stage_usage = {
                    let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                    accumulated_usage(&guard.state.executions)
                };
                if let Some(reason) = wf_budget.exhausted_pre_stage_reason(&pre_stage_usage) {
                    end_run_with_kind(
                        RunStatus::Escalate,
                        FailureKind::BudgetExceeded,
                        Some(format!(
                            "orçamento esgotado antes da etapa '{}': {reason}",
                            stage.id
                        )),
                        None,
                    );
                    break;
                }
                let stage_budget = StageBudgetLimits::remaining_for_stage(
                    &self.config.workflow,
                    stage,
                    &pre_stage_usage,
                );

                let fallback_key = format!("{}:{}", current_cycle, stage.id);
                let diff_only_active =
                    stage.diff_only && !tool_fallback_used.contains(&fallback_key);

                if stage.reads.iter().any(|r| r == "current.diff") {
                    let Some(tree) = current_tree.as_deref() else {
                        end_run(
                            RunStatus::Error,
                            Some("árvore atual ausente ao gerar current.diff".to_string()),
                            None,
                        );
                        break;
                    };
                    let context_lines = if stage.diff_only { 8 } else { 3 };
                    match current_tree_cache(&mut tree_cache, tree)
                        .diff_with_context(&self.workspace, context_lines)
                    {
                        Ok(diff_text) => {
                            if let Err(e) = write_text_file(
                                &self.config.run_dir.join("current.diff"),
                                &diff_text,
                            ) {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!("falha ao gravar current.diff: {e:#}")),
                                    None,
                                );
                                break;
                            }
                        }
                        Err(e) => {
                            end_run(
                                RunStatus::Error,
                                Some(format!("falha ao gerar current.diff: {e:#}")),
                                None,
                            );
                            break;
                        }
                    }
                }

                if !stage.diff_only && stage.reads.iter().any(|r| r == "cycle.diff") {
                    let Some(to_tree) = current_tree.as_deref() else {
                        end_run(
                            RunStatus::Error,
                            Some("árvore atual ausente ao gerar cycle.diff".to_string()),
                            None,
                        );
                        break;
                    };
                    let from_tree = cycle_start_tree
                        .as_deref()
                        .or(base_tree.as_deref())
                        .unwrap_or(to_tree);
                    match self.workspace.diff_between_trees(from_tree, to_tree) {
                        Ok(diff_text) => {
                            if let Err(e) =
                                write_text_file(&self.config.run_dir.join("cycle.diff"), &diff_text)
                            {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!("falha ao gravar cycle.diff: {e:#}")),
                                    None,
                                );
                                break;
                            }
                        }
                        Err(e) => {
                            end_run(
                                RunStatus::Error,
                                Some(format!("falha ao gerar cycle.diff: {e:#}")),
                                None,
                            );
                            break;
                        }
                    }
                }

                let mut available_reads = Vec::new();
                let mut reads_to_copy = Vec::new();
                for name in &stage.reads {
                    let path = self.config.run_dir.join(name);
                    if path.is_file() {
                        available_reads.push(name.clone());
                        reads_to_copy.push((name.clone(), path));
                    }
                }
                // Shared feature context (and resume notes) is injected into every stage,
                // even when the stage does not declare it in its reads.
                for (name, path) in run_level_reads_for_stage(&self.config.run_dir, stage) {
                    if !available_reads.iter().any(|n| n == &name) {
                        available_reads.push(name.clone());
                        reads_to_copy.push((name, path));
                    }
                }
                if stage.diff_only {
                    let l1_path = self.config.run_dir.join("l1-review.md");
                    if l1_path.is_file() && !available_reads.iter().any(|n| n == "l1-review.md") {
                        available_reads.push("l1-review.md".to_string());
                        reads_to_copy.push(("l1-review.md".to_string(), l1_path));
                    }
                }
                if stage.edits || stage.reads.iter().any(|r| r == "domain") {
                    for name in self.config.domain_skills.keys() {
                        let path = self.config.run_dir.join(name);
                        if path.is_file() && !available_reads.iter().any(|n| n == name) {
                            available_reads.push(name.clone());
                            reads_to_copy.push((name.clone(), path));
                        }
                    }
                }

                let is_retry = current_cycle > 1 || gate_retries_used.values().any(|&v| v > 0);
                let upcoming_gate: Option<UpcomingGate> = if stage.edits {
                    stage
                        .next
                        .as_deref()
                        .and_then(|next_id| stages_by_id.get(next_id).copied())
                        .filter(|next_stage| next_stage.is_command())
                        .map(|next_stage| {
                            let checks = next_stage
                                .effective_checks()
                                .into_iter()
                                .map(|cmd| {
                                    if cmd.contains("if [ -f .loops/gate.sh ]")
                                        && cmd.contains("elif [ -f Cargo.toml ]")
                                    {
                                        PRESET_POLYGLOT_GATE_SUMMARY.to_string()
                                    } else {
                                        let redacted = redact_loop_text(cmd, &[]);
                                        sanitize_single_line(
                                            &redacted,
                                            Some(MAX_PASSED_GATE_CMD_CHARS),
                                        )
                                    }
                                })
                                .filter(|cmd| !cmd.is_empty())
                                .collect();
                            UpcomingGate {
                                stage_id: next_stage.id.clone(),
                                checks,
                            }
                        })
                } else {
                    None
                };
                let (candidates, escalated_from_cycle) =
                    select_stage_candidates(stage, current_cycle, &failed_models_in_run);
                let base_model_source = self.model_sources.get(&stage.id).copied();
                let mut exchange_prepared = false;

                struct SettledAttempt {
                    choice: ModelChoice,
                    escalated_from_cycle: Option<u32>,
                    fallback_from: Option<String>,
                    model_source: Option<ModelSource>,
                    result: StageResult,
                    log_rel: String,
                    started_now: i64,
                    finished_now: i64,
                    duration_ms: u64,
                    tool_extensions: Option<u32>,
                    tool_active_at_timeout: bool,
                    diff_truncated: bool,
                }

                let mut prev_failed_display: Option<String> = None;
                let mut settled_attempt: Option<SettledAttempt> = None;
                let mut abort_loop = false;

                for (idx, choice) in candidates.iter().enumerate() {
                    let has_next_candidate = idx + 1 < candidates.len();
                    let attempt_escalated = if idx == 0 { escalated_from_cycle } else { None };
                    let attempt_fallback_from = prev_failed_display.clone();
                    let attempt_model_source = if idx == 0 && escalated_from_cycle.is_none() {
                        base_model_source
                    } else {
                        None
                    };

                    exec_seq += 1;
                    let log_rel = format!("logs/c{current_cycle}-{exec_seq:02}-{}.log", stage.id);
                    let log_path = self.config.run_dir.join(&log_rel);

                    let mut attempt_diff_truncated = false;
                    let prompt = if diff_only_active {
                        let Some(tree) = current_tree.as_deref() else {
                            end_run(
                                RunStatus::Error,
                                Some("árvore atual ausente ao gerar prompt diff_only".to_string()),
                                None,
                            );
                            abort_loop = true;
                            break;
                        };
                        let diff_stat = match current_tree_cache(&mut tree_cache, tree)
                            .diff_stat_all(&self.workspace)
                        {
                            Ok(stat) => stat,
                            Err(e) => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!("falha ao gerar --stat do diff: {e:#}")),
                                    None,
                                );
                                abort_loop = true;
                                break;
                            }
                        };
                        let diff_body = match current_tree_cache(&mut tree_cache, tree)
                            .diff_with_context(&self.workspace, 8)
                        {
                            Ok(diff) => diff,
                            Err(e) => {
                                end_run(
                                    RunStatus::Error,
                                    Some(format!("falha ao gerar diff da revisão: {e:#}")),
                                    None,
                                );
                                abort_loop = true;
                                break;
                            }
                        };
                        let input_md = fs::read_to_string(self.config.run_dir.join("input.md"))
                            .unwrap_or_else(|_| self.config.input_prompt.clone());
                        let design_md = if stage.reads.iter().any(|r| r == "design.md") {
                            fs::read_to_string(self.config.run_dir.join("design.md")).ok()
                        } else {
                            None
                        };
                        let resume_md =
                            fs::read_to_string(self.config.run_dir.join("resume.md")).ok();
                        let campaign_context_md =
                            if stage.reads.iter().any(|r| r == CAMPAIGN_CONTEXT_ARTIFACT) {
                                fs::read_to_string(
                                    self.config.run_dir.join(CAMPAIGN_CONTEXT_ARTIFACT),
                                )
                                .ok()
                            } else {
                                None
                            };
                        let domain_md = if stage.reads.iter().any(|r| r == "domain") {
                            let mut parts = String::new();
                            for (name, content) in &self.config.domain_skills {
                                parts.push_str(&format!("### {name}\n{content}\n\n"));
                            }
                            (!parts.is_empty()).then_some(parts)
                        } else {
                            None
                        };
                        let prior_review = stage
                            .writes
                            .as_deref()
                            .and_then(|w| latest_archived_artifact(&self.config.run_dir, w));
                        let transport_budget = if choice.provider == Provider::Agy {
                            AGY_DIFF_ONLY_MAX_BYTES
                        } else {
                            STDIN_DIFF_ONLY_MAX_BYTES
                        };
                        let mut suffix = String::new();
                        append_stage_budget_prompt(
                            &mut suffix,
                            &effective_timeouts,
                            self.expected_build_secs,
                        );
                        let prompt_budget = transport_budget.saturating_sub(suffix.len());
                        let (mut built, truncated) = build_diff_only_prompt(&DiffOnlyPromptInput {
                            role: role_text,
                            stage,
                            input_md: &input_md,
                            design_md: design_md.as_deref(),
                            resume_md: resume_md.as_deref(),
                            campaign_context_md: campaign_context_md.as_deref(),
                            domain_md: domain_md.as_deref(),
                            prior_review: prior_review.as_deref(),
                            passed_gates: &passed_gates,
                            diff_stat: &diff_stat,
                            diff_body: &diff_body,
                            max_bytes: prompt_budget,
                        });
                        built.push_str(&suffix);
                        attempt_diff_truncated = truncated;
                        built
                    } else {
                        let mut built = build_prompt(
                            role_text,
                            stage,
                            &available_reads,
                            &passed_gates,
                            is_retry,
                            upcoming_gate.as_ref(),
                        );
                        append_stage_budget_prompt(
                            &mut built,
                            &effective_timeouts,
                            self.expected_build_secs,
                        );
                        built
                    };

                    let needs_exchange = !exchange_prepared
                        && (!diff_only_active
                            || !matches!(choice.provider, Provider::Claude | Provider::Pi));
                    if needs_exchange {
                        if let Err(e) = prepare_exchange(self.workspace.path(), &reads_to_copy) {
                            end_run(
                                RunStatus::Error,
                                Some(format!(
                                    "falha ao preparar artefatos de entrada para '{}': {e:#}",
                                    stage.id
                                )),
                                None,
                            );
                            abort_loop = true;
                            break;
                        }
                        exchange_prepared = true;
                    }

                    {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        guard.state.current_cycle = current_cycle;
                        guard.state.active_stage = Some(ActiveStage {
                            stage_id: stage.id.clone(),
                            role: stage.role.clone(),
                            provider: Some(choice.provider),
                            started_at_ms: self.clock.now_ms(),
                        });
                    }
                    if let Err(err) = persist_now() {
                        end_run(RunStatus::Error, Some(err), None);
                        abort_loop = true;
                        break;
                    }

                    let attempt_elapsed = self
                        .clock
                        .monotonic_ms()
                        .saturating_sub(start_mono_ms)
                        .saturating_sub(total_queued_ms);
                    let attempt_remaining = max_dur_ms.saturating_sub(attempt_elapsed);
                    let attempt_timeout_ms = stage_timeout_ms.min(attempt_remaining);
                    let attempt_cap_ms = effective_timeouts
                        .tool_timeout_cap_secs
                        .saturating_mul(1000)
                        .min(attempt_remaining)
                        .max(attempt_timeout_ms);
                    let mut budget = ToolTimeoutBudget::new(
                        Duration::from_millis(attempt_cap_ms),
                        Duration::from_millis(
                            effective_timeouts
                                .tool_extension_slice_secs
                                .saturating_mul(1000),
                        ),
                    );
                    let stage_started_now = self.clock.now_ms();
                    let stage_started_mono = self.clock.monotonic_ms();

                    let result = self.runner.run_with_budget(
                        StageRequest {
                            run_id: &self.config.run_id,
                            cycle: current_cycle,
                            exec_seq,
                            stage,
                            command_override: None,
                            choice: Some(choice.clone()),
                            workspace: self.workspace.path(),
                            prompt: &prompt,
                            diff_only_active,
                            log_path: &log_path,
                            limits: Limits {
                                timeout: Duration::from_millis(attempt_timeout_ms),
                                stall: Duration::from_millis(stall_ms),
                            },
                            tool_stall: Duration::from_millis(
                                self.config.workflow.tool_stall_secs.saturating_mul(1000),
                            ),
                            budget: stage_budget,
                            cancel: &self.config.cancel,
                            pulse: &pulse,
                        },
                        Some(&mut budget),
                    );
                    let tool_extensions =
                        (budget.extensions_granted > 0).then_some(budget.extensions_granted);
                    let tool_active_at_timeout = budget.tool_active_at_timeout;

                    let stage_finished_now = self.clock.now_ms();
                    let stage_duration_ms =
                        self.clock.monotonic_ms().saturating_sub(stage_started_mono);

                    if let Some(rec) = self.evidence.as_mut() {
                        match result.outcome {
                            StageOutcome::Ok if result.error.is_none() => {
                                rec.record(
                                    choice.provider,
                                    choice.model.as_deref(),
                                    stage_finished_now,
                                );
                            }
                            StageOutcome::Cancelled | StageOutcome::BudgetExceeded => {}
                            _ => {
                                rec.discard(choice.provider, choice.model.as_deref());
                            }
                        }
                    }

                    if let Some(err) = write_error() {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        guard.state.active_stage = None;
                        guard.state.executions.push(Execution {
                            cycle: current_cycle,
                            stage_id: stage.id.clone(),
                            role: stage.role.clone(),
                            provider: Some(choice.provider),
                            model: choice.model.clone(),
                            model_source: attempt_model_source,
                            command: None,
                            fallback_from: attempt_fallback_from,
                            escalated_from_cycle: attempt_escalated,
                            started_at_ms: stage_started_now,
                            finished_at_ms: Some(stage_finished_now),
                            duration_ms: stage_duration_ms,
                            usage: result.usage,
                            verdict: None,
                            outcome: "ERROR".to_string(),
                            error: Some(err.clone()),
                            log_file: Some(log_rel),
                            stop: result
                                .stop
                                .clone()
                                .map(|stop| sanitize_stop(stop, extra_secrets)),
                            tool_silence: result.tool_silence,
                            gate_retry: None,
                            tool_extensions,
                            confidence: None,
                        });
                        drop(guard);
                        end_run(RunStatus::Error, Some(err), None);
                        abort_loop = true;
                        break;
                    }

                    if should_trigger_fallback(&result) && has_next_candidate {
                        failed_models_in_run.insert((choice.provider, choice.model.clone()));
                        let fail_outcome = if result.outcome == StageOutcome::Stalled {
                            "STALLED"
                        } else {
                            "ERROR"
                        };
                        let clean_err = result
                            .error
                            .clone()
                            .map(|e| sanitize_reason(&e, extra_secrets));
                        {
                            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                            guard.state.active_stage = None;
                            guard.state.executions.push(Execution {
                                cycle: current_cycle,
                                stage_id: stage.id.clone(),
                                role: stage.role.clone(),
                                provider: Some(choice.provider),
                                model: choice.model.clone(),
                                model_source: attempt_model_source,
                                command: None,
                                fallback_from: attempt_fallback_from,
                                escalated_from_cycle: attempt_escalated,
                                started_at_ms: stage_started_now,
                                finished_at_ms: Some(stage_finished_now),
                                duration_ms: stage_duration_ms,
                                usage: result.usage,
                                verdict: None,
                                outcome: fail_outcome.to_string(),
                                error: clean_err,
                                log_file: Some(log_rel),
                                stop: result.stop.map(|stop| sanitize_stop(stop, extra_secrets)),
                                tool_silence: result.tool_silence,
                                gate_retry: None,
                                tool_extensions,
                                confidence: None,
                            });
                        }

                        let skip_snapshot_for_isolated = diff_only_active
                            && matches!(choice.provider, Provider::Claude | Provider::Pi);
                        if !skip_snapshot_for_isolated {
                            if let Some(prev) = current_tree.as_deref() {
                                match self.workspace.snapshot() {
                                    Ok(tree) if tree != prev => {
                                        if let Err(e) = self.workspace.restore(prev) {
                                            let msg = format!(
                                            "falha ao restaurar workspace antes de fallback em '{}': {e:#}",
                                            stage.id
                                        );
                                            end_run(RunStatus::Error, Some(msg), None);
                                            abort_loop = true;
                                            break;
                                        }
                                    }
                                    Err(e) if stage.edits => {
                                        let msg = format!(
                                        "falha ao capturar snapshot antes de fallback em '{}': {e:#}",
                                        stage.id
                                    );
                                        end_run(RunStatus::Error, Some(msg), None);
                                        abort_loop = true;
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }

                        prev_failed_display = Some(choice.display());
                        continue;
                    }

                    if should_trigger_fallback(&result) {
                        failed_models_in_run.insert((choice.provider, choice.model.clone()));
                    }

                    settled_attempt = Some(SettledAttempt {
                        choice: choice.clone(),
                        escalated_from_cycle: attempt_escalated,
                        fallback_from: attempt_fallback_from,
                        model_source: attempt_model_source,
                        result,
                        log_rel,
                        started_now: stage_started_now,
                        finished_now: stage_finished_now,
                        duration_ms: stage_duration_ms,
                        tool_extensions,
                        tool_active_at_timeout,
                        diff_truncated: attempt_diff_truncated,
                    });
                    break;
                }

                if abort_loop {
                    break;
                }
                let Some(SettledAttempt {
                    choice,
                    escalated_from_cycle: attempt_escalated,
                    fallback_from: attempt_fallback_from,
                    model_source: attempt_model_source,
                    result,
                    log_rel,
                    started_now: stage_started_now,
                    finished_now: stage_finished_now,
                    duration_ms: stage_duration_ms,
                    tool_extensions,
                    tool_active_at_timeout,
                    diff_truncated: settled_diff_truncated,
                }) = settled_attempt
                else {
                    break;
                };

                let isolated_toolless =
                    diff_only_active && matches!(choice.provider, Provider::Claude | Provider::Pi);
                // A stage that did not finish well: an editor's work is kept for the branch, and a
                // reader's edits are undone. Best effort, the run is ending anyway.
                let finished = result.outcome == StageOutcome::Ok && result.error.is_none();
                if !finished && !isolated_toolless {
                    if let Ok(tree) = self.workspace.snapshot() {
                        if stage.edits {
                            update_current_tree(&mut current_tree, &mut tree_cache, tree);
                        } else if let Some(prev) = current_tree.as_deref() {
                            if tree != prev {
                                let _ = self.workspace.restore(prev);
                            }
                        }
                    }
                }

                let execution_confidence = std::cell::Cell::new(None);
                let push_exec = |outcome: &str, verdict: Option<_>, err: Option<String>| {
                    let clean_err = err.map(|e| sanitize_reason(&e, extra_secrets));
                    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                    guard.state.active_stage = None;
                    guard.state.executions.push(Execution {
                        cycle: current_cycle,
                        stage_id: stage.id.clone(),
                        role: stage.role.clone(),
                        provider: Some(choice.provider),
                        model: choice.model.clone(),
                        model_source: attempt_model_source,
                        command: None,
                        fallback_from: attempt_fallback_from.clone(),
                        escalated_from_cycle: attempt_escalated,
                        started_at_ms: stage_started_now,
                        finished_at_ms: Some(stage_finished_now),
                        duration_ms: stage_duration_ms,
                        usage: result.usage.clone(),
                        verdict,
                        outcome: outcome.to_string(),
                        error: clean_err,
                        stop: result
                            .stop
                            .clone()
                            .map(|stop| sanitize_stop(stop, extra_secrets)),
                        log_file: Some(log_rel.clone()),
                        tool_silence: result.tool_silence,
                        gate_retry: None,
                        tool_extensions,
                        confidence: execution_confidence.get(),
                    });
                };

                // The hint names what was likely still holding the stage, so the reason explains
                // a wedge without opening state.json.
                let with_hint = |base: &str| match result.stop.as_ref() {
                    Some(stop) => format!("{base}: {}", stop.hint()),
                    None => base.to_string(),
                };

                match result.outcome {
                    StageOutcome::BudgetExceeded => {
                        let reason = result.error.clone().unwrap_or_else(|| {
                            format!("orçamento excedido na etapa '{}'", stage.id)
                        });
                        push_exec("BUDGET_EXCEEDED", None, Some(reason.clone()));
                        end_run_with_kind(
                            RunStatus::Escalate,
                            FailureKind::BudgetExceeded,
                            Some(reason),
                            None,
                        );
                        break;
                    }
                    StageOutcome::Cancelled => {
                        push_exec("CANCELLED", None, result.error);
                        end_run(
                            RunStatus::Cancelled,
                            Some("execução cancelada".to_string()),
                            None,
                        );
                        break;
                    }
                    StageOutcome::Stalled => {
                        push_exec("STALLED", None, result.error);
                        let base = if result.stop.as_ref().and_then(|s| s.limit)
                            == Some(StopLimit::ToolStall)
                        {
                            "etapa travada sem atividade com ferramenta aberta (STALLED, tool_stall_secs)"
                        } else {
                            "etapa travada sem atividade (STALLED)"
                        };
                        end_run_with_kind(
                            RunStatus::Escalate,
                            FailureKind::Stalled,
                            Some(with_hint(base)),
                            None,
                        );
                        break;
                    }
                    StageOutcome::TimedOut => {
                        let total_elapsed = self.clock.monotonic_ms().saturating_sub(start_mono_ms);
                        let timeout_kind = if tool_active_at_timeout
                            || tool_extensions.is_some()
                            || result
                                .stop
                                .as_ref()
                                .is_some_and(StopDiagnostic::has_open_tool)
                        {
                            FailureKind::ToolTimeout
                        } else {
                            FailureKind::ModelTimeout
                        };
                        if total_elapsed >= max_dur_ms {
                            push_exec("MAX_DURATION", None, result.error);
                            end_run(
                                RunStatus::Escalate,
                                Some(with_hint("tempo máximo do loop atingido (MAX_DURATION)")),
                                None,
                            );
                        } else {
                            push_exec("TIMEOUT", None, result.error);
                            end_run_with_kind(
                                RunStatus::Escalate,
                                timeout_kind,
                                Some(with_hint("tempo limite da etapa atingido (STAGE_TIMEOUT)")),
                                None,
                            );
                        }
                        break;
                    }
                    StageOutcome::NonZeroExit(code) => {
                        let msg = result.error.unwrap_or_else(|| {
                            format!("etapa '{}' retornou código {code}", stage.id)
                        });
                        push_exec("ERROR", None, Some(msg.clone()));
                        end_run(RunStatus::Error, Some(msg), None);
                        break;
                    }
                    StageOutcome::Signaled(sig) => {
                        let msg = result.error.unwrap_or_else(|| {
                            format!("etapa '{}' encerrada pelo sinal {sig}", stage.id)
                        });
                        push_exec("ERROR", None, Some(msg.clone()));
                        end_run(RunStatus::Error, Some(msg), None);
                        break;
                    }
                    StageOutcome::Error => {
                        let msg = result
                            .error
                            .unwrap_or_else(|| format!("falha na etapa '{}'", stage.id));
                        push_exec("ERROR", None, Some(msg.clone()));
                        end_run(RunStatus::Error, Some(msg), None);
                        break;
                    }
                    StageOutcome::Ok if result.error.is_some() => {
                        let msg = result.error.clone().unwrap_or_default();
                        push_exec("ERROR", None, Some(msg.clone()));
                        end_run(RunStatus::Error, Some(msg), None);
                        break;
                    }
                    StageOutcome::Ok => {}
                }

                // Collect declared output artifact.
                let mut collected_output: Option<String> = None;
                if let Some(out_name) = &stage.writes {
                    let content_result: anyhow::Result<String> = if diff_only_active {
                        let response_text = result.response_text.clone();
                        let selected =
                            if matches!(choice.provider, Provider::Agy | Provider::Opencode) {
                                let needs_fallback = response_text
                                    .as_deref()
                                    .is_none_or(|text| parse_verdict(text).is_none());
                                if needs_fallback {
                                    match collect_output(self.workspace.path(), out_name) {
                                        Ok(file_text) => Ok(file_text),
                                        Err(file_err) => match response_text {
                                            Some(text) => Ok(text),
                                            None => Err(file_err),
                                        },
                                    }
                                } else {
                                    Ok(response_text.unwrap_or_default())
                                }
                            } else {
                                response_text.ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "provider '{}' não retornou texto de resposta para '{}'",
                                        choice.provider.as_str(),
                                        out_name
                                    )
                                })
                            };
                        selected.and_then(|raw| {
                            let clean = redact_loop_text(&raw, extra_secrets);
                            if clean.len() > MAX_ARTIFACT_BYTES {
                                anyhow::bail!(
                                    "resposta de '{}' excede o limite de {} bytes ({} bytes)",
                                    out_name,
                                    MAX_ARTIFACT_BYTES,
                                    clean.len()
                                );
                            }
                            Ok(clean)
                        })
                    } else {
                        collect_output(self.workspace.path(), out_name)
                    };

                    match content_result {
                        Ok(content) => {
                            if let Err(e) =
                                write_text_file(&self.config.run_dir.join(out_name), &content)
                            {
                                let msg = format!("falha ao salvar artefato '{out_name}': {e:#}");
                                push_exec("ERROR", None, Some(msg.clone()));
                                end_run(RunStatus::Error, Some(msg), None);
                                break;
                            }
                            let archive = format!("c{current_cycle}-{out_name}");
                            if let Err(e) =
                                write_text_file(&self.config.run_dir.join(&archive), &content)
                            {
                                let msg = format!("falha ao arquivar artefato '{archive}': {e:#}");
                                push_exec("ERROR", None, Some(msg.clone()));
                                end_run(RunStatus::Error, Some(msg), None);
                                break;
                            }
                            collected_output = Some(content);
                        }
                        Err(e) => {
                            // If a read-only stage also touched the workspace, revert before failing.
                            if !stage.edits && !isolated_toolless {
                                if let (Some(prev), Ok(snap)) =
                                    (current_tree.as_deref(), self.workspace.snapshot())
                                {
                                    if snap != prev {
                                        let _ = self.workspace.restore(prev);
                                    }
                                }
                            }
                            let msg = format!(
                                "falha ao recolher saída '{}' da etapa '{}': {e:#}",
                                out_name, stage.id
                            );
                            push_exec("ERROR", None, Some(msg.clone()));
                            end_run(RunStatus::Error, Some(msg), None);
                            break;
                        }
                    }
                }

                // Snapshot and enforce `edits = false`.
                let prev_tree = current_tree.as_deref().unwrap_or_default().to_string();
                if !isolated_toolless {
                    match self.workspace.snapshot() {
                        Ok(new_tree) => {
                            if !stage.edits && new_tree != prev_tree {
                                let restore_err = self.workspace.restore(&prev_tree).err();
                                let msg = match restore_err {
                                Some(re) => format!(
                                    "etapa '{}' (edits=false) alterou o workspace e falhou ao restaurar: {re:#}",
                                    stage.id
                                ),
                                None => format!(
                                    "etapa '{}' (edits=false) alterou o workspace; alterações revertidas",
                                    stage.id
                                ),
                            };
                                push_exec("ERROR", None, Some(msg.clone()));
                                end_run(RunStatus::Error, Some(msg), None);
                                break;
                            }
                            if stage.edits && new_tree != prev_tree {
                                passed_gates.clear();
                            }
                            if stage.edits && !self.config.allowed_files.is_empty() {
                                let changed = current_tree_cache(&mut tree_cache, &new_tree)
                                    .changed_files(&self.workspace);
                                match changed {
                                    Ok(changed) => {
                                        let violations = find_scope_violations_with_ignore(
                                            &changed,
                                            &self.config.allowed_files,
                                            &self.config.scope_ignore,
                                        );
                                        if !violations.is_empty() {
                                            current_tree = Some(new_tree.clone());
                                            let stat = truncate_chars(
                                                self.workspace
                                                    .diff_stat(&new_tree, &violations)
                                                    .unwrap_or_default()
                                                    .trim(),
                                                MAX_SCOPE_STAT_CHARS,
                                                "\n[tchelvis: stat truncado]\n",
                                            );
                                            let diff_excerpt = scope_diff_excerpt(
                                                &current_tree_cache(&mut tree_cache, &new_tree)
                                                    .diff_with_context(&self.workspace, 3)
                                                    .unwrap_or_default(),
                                                &violations,
                                                MAX_SCOPE_DIFF_CHARS,
                                            );
                                            let suggestion = scope_files_suggestion(
                                                &self.config.allowed_files,
                                                &violations,
                                            );
                                            {
                                                let mut guard = shared
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                guard.state.scope_violation =
                                                    Some(ScopeViolationDetail {
                                                        stage_id: stage.id.clone(),
                                                        allowed: self.config.allowed_files.clone(),
                                                        violations: violations.clone(),
                                                        stat: stat.clone(),
                                                        diff_excerpt: diff_excerpt.clone(),
                                                        suggestion: suggestion.clone(),
                                                    });
                                            }
                                            let msg = format!(
                                            "etapa '{}' alterou arquivos fora do escopo permitido (owns/files): {}. --stat: {}. Sugestão para `files:` no frontmatter: {}. Resumo do diff: {}",
                                            stage.id,
                                            violations.join(", "),
                                            stat.replace('\n', " | "),
                                            suggestion.replace('\n', " | "),
                                            diff_excerpt.replace('\n', " | "),
                                        );
                                            push_exec("SCOPE_VIOLATION", None, Some(msg.clone()));
                                            end_run_with_kind(
                                                RunStatus::Escalate,
                                                FailureKind::ScopeViolation,
                                                Some(msg),
                                                None,
                                            );
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        let msg = format!(
                                        "falha ao verificar escopo de arquivos após '{}': {e:#}",
                                        stage.id
                                    );
                                        push_exec("ERROR", None, Some(msg.clone()));
                                        end_run(RunStatus::Error, Some(msg), None);
                                        break;
                                    }
                                }
                            }
                            if stage.edits {
                                let no_change_after_retry =
                                    had_prior_retry && new_tree == prev_tree;
                                let reverted_to_rejected = rejected_trees.contains(&new_tree);
                                if no_change_after_retry || reverted_to_rejected {
                                    update_current_tree(
                                        &mut current_tree,
                                        &mut tree_cache,
                                        new_tree,
                                    );
                                    let msg = if reverted_to_rejected && !no_change_after_retry {
                                        format!(
                                            "etapa '{}' retornou a uma árvore já rejeitada anteriormente (oscilação sem progresso)",
                                            stage.id
                                        )
                                    } else {
                                        format!(
                                            "etapa '{}' (edits=true) não produziu alterações na árvore após RETRY/falha anterior",
                                            stage.id
                                        )
                                    };
                                    push_exec("NO_PROGRESS", None, Some(msg.clone()));
                                    end_run_with_kind(
                                        RunStatus::Escalate,
                                        FailureKind::NoProgress,
                                        Some(msg),
                                        None,
                                    );
                                    break;
                                }
                            }
                            update_current_tree(&mut current_tree, &mut tree_cache, new_tree);
                        }
                        Err(e) => {
                            let msg =
                                format!("falha ao capturar snapshot após '{}': {e:#}", stage.id);
                            push_exec("ERROR", None, Some(msg.clone()));
                            end_run(RunStatus::Error, Some(msg), None);
                            break;
                        }
                    }
                }

                // Post-stage budget check (covers one-shot runners and cumulative workflow limits).
                let stage_own_budget = StageBudgetLimits::from_stage(stage);
                let post_stage_total = add_usage(&pre_stage_usage, &result.usage);
                let budget_violation = stage_own_budget
                    .exceeded_reason(&result.usage)
                    .map(|r| format!("etapa '{}': {r}", stage.id))
                    .or_else(|| {
                        wf_budget
                            .exceeded_reason(&post_stage_total)
                            .map(|r| format!("workflow após etapa '{}': {r}", stage.id))
                    });
                if let Some(reason) = budget_violation {
                    push_exec("BUDGET_EXCEEDED", None, Some(reason.clone()));
                    end_run_with_kind(
                        RunStatus::Escalate,
                        FailureKind::BudgetExceeded,
                        Some(reason),
                        None,
                    );
                    break;
                }

                if stage.verdict_gate {
                    let output_text = collected_output.as_deref().unwrap_or("");
                    let confidence = parse_confidence(output_text);
                    execution_confidence.set(Some(confidence));
                    last_review_confidence = Some(confidence);
                    last_diff_truncated = settled_diff_truncated;
                    match parse_verdict(output_text) {
                        Some(crate::loops::verdict::Verdict::Pass) => {
                            let should_tool_fallback = diff_only_active
                                && stage.diff_only
                                && stage.on_pass.as_deref() == Some("done")
                                && (last_review_confidence == Some(Confidence::Low)
                                    || last_diff_truncated)
                                && !tool_fallback_used.contains(&fallback_key);
                            if should_tool_fallback {
                                if let Err(e) = write_text_file(
                                    &self.config.run_dir.join("l1-review.md"),
                                    output_text,
                                ) {
                                    let msg = format!(
                                        "falha ao salvar revisão L1 para fallback com ferramentas: {e:#}"
                                    );
                                    push_exec("ERROR", None, Some(msg.clone()));
                                    end_run(RunStatus::Error, Some(msg), None);
                                    break;
                                }
                            }
                            push_exec("PASS", Some(crate::loops::verdict::Verdict::Pass), None);
                            let sum = summary_line(output_text);
                            if !sum.is_empty() {
                                last_verdict_summary = sum.clone();
                            }
                            if should_tool_fallback {
                                tool_fallback_used.insert(fallback_key.clone());
                                malformed_retried = false;
                                if let Err(err) = persist_now() {
                                    end_run(RunStatus::Error, Some(err), None);
                                    break;
                                }
                                continue;
                            }
                            match stage.on_pass.as_deref() {
                                Some("done") => {
                                    end_run(RunStatus::Pass, None, Some(sum));
                                    break;
                                }
                                Some(target) => {
                                    current_stage_id = target.to_string();
                                    malformed_retried = false;
                                }
                                None => {
                                    end_run(
                                        RunStatus::Error,
                                        Some(format!("etapa '{}' sem 'on_pass'", stage.id)),
                                        None,
                                    );
                                    break;
                                }
                            }
                        }
                        Some(crate::loops::verdict::Verdict::Retry) => {
                            if let Some(tree) = current_tree.as_deref() {
                                if rejected_trees.insert(tree.to_string()) {
                                    let mut guard =
                                        shared.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.state.rejected_trees =
                                        rejected_trees.iter().cloned().collect();
                                }
                            }
                            had_prior_retry = true;
                            push_exec("RETRY", Some(crate::loops::verdict::Verdict::Retry), None);
                            let sum = summary_line(output_text);
                            sticky_stages.insert(stage.id.clone());
                            if !sum.is_empty() {
                                last_verdict_summary = sum.clone();
                            }
                            if current_cycle >= self.config.workflow.max_cycles {
                                end_run_with_kind(
                                    RunStatus::Escalate,
                                    FailureKind::ReviewRejected,
                                    Some(format!(
                                        "máximo de ciclos atingido ({}/{})",
                                        current_cycle, self.config.workflow.max_cycles
                                    )),
                                    (!sum.is_empty()).then_some(sum),
                                );
                                break;
                            }
                            match stage.on_retry.as_deref() {
                                Some(target) if target != "done" => {
                                    current_cycle += 1;
                                    cycle_start_tree = current_tree.clone();
                                    current_stage_id = target.to_string();
                                    malformed_retried = false;
                                }
                                _ => {
                                    end_run(
                                        RunStatus::Error,
                                        Some(format!(
                                            "etapa '{}' com 'on_retry' inválido",
                                            stage.id
                                        )),
                                        None,
                                    );
                                    break;
                                }
                            }
                        }
                        Some(crate::loops::verdict::Verdict::Escalate) => {
                            push_exec(
                                "ESCALATE",
                                Some(crate::loops::verdict::Verdict::Escalate),
                                None,
                            );
                            let sum = summary_line(output_text);
                            if !sum.is_empty() {
                                last_verdict_summary = sum.clone();
                            }
                            if let Some(target) = stage
                                .on_escalate
                                .as_deref()
                                .map(str::trim)
                                .filter(|t| !t.is_empty() && *t != "done")
                            {
                                entered_via_escalate = true;
                                current_stage_id = target.to_string();
                                malformed_retried = false;
                            } else {
                                let reason = if sum.is_empty() {
                                    format!("etapa '{}' solicitou ESCALATE", stage.id)
                                } else {
                                    format!("etapa '{}' solicitou ESCALATE: {sum}", stage.id)
                                };
                                end_run_with_kind(
                                    RunStatus::Escalate,
                                    FailureKind::ReviewRejected,
                                    Some(reason),
                                    (!sum.is_empty()).then_some(sum),
                                );
                                break;
                            }
                        }
                        None => {
                            let err_msg = "veredito ausente ou malformado".to_string();
                            push_exec("MALFORMED_VERDICT", None, Some(err_msg));
                            if !malformed_retried {
                                malformed_retried = true;
                            } else {
                                end_run(
                                    RunStatus::Error,
                                    Some(
                                        "veredito ausente ou malformado após nova tentativa"
                                            .to_string(),
                                    ),
                                    None,
                                );
                                break;
                            }
                        }
                    }
                } else {
                    push_exec("OK", None, None);
                    match stage.next.as_deref() {
                        Some(target) if target != "done" => {
                            current_stage_id = target.to_string();
                            malformed_retried = false;
                        }
                        _ => {
                            end_run(
                                RunStatus::Error,
                                Some(format!("etapa '{}' sem 'next' válido", stage.id)),
                                None,
                            );
                            break;
                        }
                    }
                }

                if let Err(err) = persist_now() {
                    end_run(RunStatus::Error, Some(err), None);
                    break;
                }
            }
        });

        // Background heartbeat thread has stopped and joined; finalize safely.
        let mut final_state = shared.into_inner().unwrap_or_else(|e| e.into_inner()).state;

        // A stage error classified as infrastructure is not a ticket failure: pause the run so it
        // can be resumed after the operator fixes credentials, disk, or the sandbox.
        if final_state.status == RunStatus::Error
            && final_state.failure_kind == Some(FailureKind::Infra)
        {
            let provider = infra_failure_provider(&final_state);
            if infra::classify_error(final_state.reason.as_deref().unwrap_or_default(), provider)
                .is_some()
            {
                final_state.status = RunStatus::Paused;
            }
        }
        if final_state.status == RunStatus::Paused {
            final_state.failure_kind = Some(FailureKind::Infra);
        }

        if let (Some(base), Some(cur)) = (base_tree.as_deref(), current_tree.as_deref()) {
            let cache = current_tree_cache(&mut tree_cache, cur);
            match cache.changed_files(&self.workspace) {
                Ok(files) => {
                    final_state.files = files
                        .into_iter()
                        .map(|f| sanitize_text(&f, None, extra_secrets))
                        .filter(|f| !f.is_empty())
                        .collect();
                    let should_publish = (!final_state.files.is_empty() || cur != base)
                        && (!self.config.workflow.commit_on_pass
                            || final_state.status == RunStatus::Pass);
                    if should_publish {
                        let commit_msg = format!(
                            "loop({}): {} [{}]",
                            final_state.workflow, final_state.run_id, final_state.status
                        );
                        match self.workspace.publish(cur, &commit_msg) {
                            Ok(()) => {
                                final_state.branch = Some(self.config.branch.clone());
                            }
                            Err(e) => {
                                let pub_err = sanitize_reason(
                                    &format!(
                                        "falha ao publicar branch '{}': {e:#}",
                                        self.config.branch
                                    ),
                                    extra_secrets,
                                );
                                if final_state.status == RunStatus::Pass {
                                    final_state.status = RunStatus::Error;
                                    final_state.failure_kind = Some(FailureKind::Infra);
                                    final_state.reason = Some(pub_err);
                                } else if final_state.reason.is_none() {
                                    final_state.reason = Some(pub_err);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    let diff_err = sanitize_reason(
                        &format!("falha ao listar arquivos alterados: {e:#}"),
                        extra_secrets,
                    );
                    if final_state.status == RunStatus::Pass {
                        final_state.status = RunStatus::Error;
                        final_state.failure_kind = Some(FailureKind::Infra);
                        final_state.reason = Some(diff_err);
                    }
                }
            }

            if let Ok(diff_text) = cache.diff_with_context(&self.workspace, 3) {
                let _ = write_text_file(&self.config.run_dir.join("current.diff"), &diff_text);
            }
        }

        // Publishing the branch or listing changed files can fail for the same environmental
        // reasons as a stage (e.g. ENOSPC). Re-apply the conversion so those failures also pause
        // the run and open the latch instead of ending as `ERROR`.
        if final_state.status == RunStatus::Error
            && final_state.failure_kind == Some(FailureKind::Infra)
        {
            let provider = infra_failure_provider(&final_state);
            if infra::classify_error(final_state.reason.as_deref().unwrap_or_default(), provider)
                .is_some()
            {
                final_state.status = RunStatus::Paused;
            }
        }
        if final_state.status == RunStatus::Paused {
            final_state.failure_kind = Some(FailureKind::Infra);
        }

        if final_state.branch.is_none() {
            if let Some(pb) = &self.parent_branch {
                final_state.branch = Some(pb.clone());
            }
        }

        let finished_now = self.clock.now_ms();
        final_state.finished_at_ms = Some(finished_now);
        final_state.heartbeat_at_ms = finished_now;
        final_state.rework.refresh_derived(
            &final_state.executions,
            self.start_cycle,
            final_state.current_cycle,
        );

        let report_md =
            render_report_with_secrets(&final_state, &self.config.run_dir, extra_secrets);
        let _ = write_text_file(&self.config.run_dir.join("report.md"), &report_md);

        if let Some(usage_dir) = &self.config.usage_dir {
            let _ = write_usage_report(usage_dir, &final_state, extra_secrets);
        }

        if let Err(e) = save_state(&self.config.run_dir, &final_state) {
            final_state.status = RunStatus::Error;
            final_state.failure_kind = Some(FailureKind::Infra);
            if final_state.reason.is_none() {
                final_state.reason = Some(sanitize_reason(
                    &format!("falha ao gravar state.json final: {e:#}"),
                    extra_secrets,
                ));
            }
        }

        // Only now: whoever is told must find the result on disk.
        if final_state.status == RunStatus::Paused {
            if let Some(sink) = self.infra_pause_sink.take() {
                let provider = infra_failure_provider(&final_state);
                let pause = infra::pause_from_failure(final_state.reason.as_deref(), provider);
                sink.record(&pause, &final_state, self.clock.now_ms());
            }
        }
        if let Some(hook) = self.on_final.take() {
            hook(&final_state);
        }

        final_state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::artifacts::{EXCHANGE_DIR, IN_DIR, OUT_DIR};
    use crate::loops::process::SystemClock;
    use crate::loops::state::{load_state, sum_usage, StopLimit, ToolSource, Total};
    use crate::loops::workflow::{parse_workflow, Provider, RoleDefault, RoleDefaults};
    use anyhow::Result;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct FakeClock {
        now_ms: Mutex<i64>,
        mono_ms: Mutex<u64>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                now_ms: Mutex::new(1_700_000_000_000),
                mono_ms: Mutex::new(1_000),
            }
        }

        fn advance(&self, delta_ms: u64) {
            *self.now_ms.lock().unwrap() += delta_ms as i64;
            *self.mono_ms.lock().unwrap() += delta_ms;
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> i64 {
            *self.now_ms.lock().unwrap()
        }

        fn monotonic_ms(&self) -> u64 {
            *self.mono_ms.lock().unwrap()
        }
    }

    impl Clock for Arc<FakeClock> {
        fn now_ms(&self) -> i64 {
            FakeClock::now_ms(self)
        }

        fn monotonic_ms(&self) -> u64 {
            FakeClock::monotonic_ms(self)
        }
    }

    struct FakeWorkspace {
        root: PathBuf,
        base_tree: String,
        current_files: BTreeMap<String, String>,
        published: Vec<(String, String)>,
        restores: Vec<String>,
        snapshot_counter: usize,
        diff_stats: Option<DiffStats>,
    }

    impl FakeWorkspace {
        fn new(root: PathBuf) -> Self {
            fs::create_dir_all(&root).unwrap();
            Self {
                root,
                base_tree: "tree-0".to_string(),
                current_files: BTreeMap::new(),
                published: Vec::new(),
                restores: Vec::new(),
                snapshot_counter: 0,
                diff_stats: None,
            }
        }

        fn with_diff_stats(mut self, stats: DiffStats) -> Self {
            self.diff_stats = Some(stats);
            self
        }

        fn compute_tree(&self) -> String {
            if self.current_files.is_empty() {
                return self.base_tree.clone();
            }
            let mut s = String::new();
            for (k, v) in &self.current_files {
                s.push_str(k);
                s.push('=');
                s.push_str(v);
                s.push(';');
            }
            format!("tree-{:x}-{}", s.len(), s)
        }

        fn sync_disk(&mut self) {
            // Sync tracked files in `root` into `current_files` (excluding `.tchelvis-loop`).
            let mut map = BTreeMap::new();
            if let Ok(entries) = fs::read_dir(&self.root) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == EXCHANGE_DIR || name == ".git" {
                        continue;
                    }
                    if entry.path().is_file() {
                        if let Ok(content) = fs::read_to_string(entry.path()) {
                            map.insert(name, content);
                        }
                    }
                }
            }
            self.current_files = map;
        }
    }

    impl Workspace for FakeWorkspace {
        fn snapshot(&mut self) -> Result<String> {
            self.snapshot_counter += 1;
            self.sync_disk();
            Ok(self.compute_tree())
        }

        fn restore(&mut self, tree: &str) -> Result<()> {
            self.restores.push(tree.to_string());
            if let Ok(entries) = fs::read_dir(&self.root) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == EXCHANGE_DIR || name == ".git" {
                        continue;
                    }
                    let _ = fs::remove_file(entry.path());
                }
            }
            if let Some((_, pairs)) = tree.strip_prefix("tree-").and_then(|s| s.split_once('-')) {
                for item in pairs.split(';').filter(|s| !s.is_empty()) {
                    if let Some((k, v)) = item.split_once('=') {
                        fs::write(self.root.join(k), v)?;
                    }
                }
            }
            self.sync_disk();
            Ok(())
        }

        fn diff(&self, tree: &str) -> Result<String> {
            Ok(format!("diff against {tree}"))
        }

        fn diff_between_trees(&self, from_tree: &str, to_tree: &str) -> Result<String> {
            Ok(format!("diff {from_tree}..{to_tree}"))
        }

        fn changed_files(&self, _tree: &str) -> Result<Vec<String>> {
            Ok(self.current_files.keys().cloned().collect())
        }

        fn diff_numstat(&self, tree: &str) -> Result<DiffStats> {
            if let Some(stats) = &self.diff_stats {
                return Ok(stats.clone());
            }
            let touched_paths = self.changed_files(tree)?;
            Ok(DiffStats {
                added_lines: 0,
                deleted_lines: 0,
                non_noisy_files: touched_paths.len(),
                touched_paths,
            })
        }

        fn diff_stat(&self, _tree: &str, paths: &[String]) -> Result<String> {
            Ok(paths.iter().map(|path| format!("{path} | 1 +\n")).collect())
        }

        fn publish(&mut self, tree: &str, message: &str) -> Result<()> {
            self.published.push((tree.to_string(), message.to_string()));
            Ok(())
        }

        fn path(&self) -> &Path {
            &self.root
        }
    }

    struct CountingWorkspace {
        inner: FakeWorkspace,
        changed_calls: Arc<Mutex<Vec<String>>>,
        diff_calls: Arc<Mutex<Vec<String>>>,
    }

    impl Workspace for CountingWorkspace {
        fn snapshot(&mut self) -> Result<String> {
            self.inner.snapshot()
        }

        fn restore(&mut self, tree: &str) -> Result<()> {
            self.inner.restore(tree)
        }

        fn diff(&self, tree: &str) -> Result<String> {
            self.diff_calls.lock().unwrap().push(tree.to_string());
            self.inner.diff(tree)
        }

        fn changed_files(&self, tree: &str) -> Result<Vec<String>> {
            self.changed_calls.lock().unwrap().push(tree.to_string());
            self.inner.changed_files(tree)
        }

        fn diff_stat(&self, tree: &str, paths: &[String]) -> Result<String> {
            self.inner.diff_stat(tree, paths)
        }

        fn publish(&mut self, tree: &str, message: &str) -> Result<()> {
            self.inner.publish(tree, message)
        }

        fn path(&self) -> &Path {
            self.inner.path()
        }
    }

    type StageAction = Box<dyn FnMut(&StageRequest<'_>) -> StageResult>;

    struct ScriptedRunner {
        actions: VecDeque<StageAction>,
        recorded_prompts: Vec<(String, u32, String)>,
        recorded_ins: Vec<(String, u32, BTreeMap<String, String>)>,
    }

    impl ScriptedRunner {
        fn new() -> Self {
            Self {
                actions: VecDeque::new(),
                recorded_prompts: Vec::new(),
                recorded_ins: Vec::new(),
            }
        }

        fn push(&mut self, f: impl FnMut(&StageRequest<'_>) -> StageResult + 'static) {
            self.actions.push_back(Box::new(f));
        }
    }

    impl StageRunner for ScriptedRunner {
        fn run(&mut self, req: StageRequest<'_>) -> StageResult {
            self.recorded_prompts
                .push((req.stage.id.clone(), req.cycle, req.prompt.to_string()));
            let mut ins = BTreeMap::new();
            let in_dir = req.workspace.join(EXCHANGE_DIR).join(IN_DIR);
            if let Ok(entries) = fs::read_dir(&in_dir) {
                for entry in entries.flatten() {
                    if let Ok(text) = fs::read_to_string(entry.path()) {
                        ins.insert(entry.file_name().to_string_lossy().into_owned(), text);
                    }
                }
            }
            self.recorded_ins
                .push((req.stage.id.clone(), req.cycle, ins));

            let mut action = self
                .actions
                .pop_front()
                .expect("unexpected extra stage execution in ScriptedRunner");
            action(&req)
        }
    }

    struct BudgetProbeRunner {
        seen: Arc<Mutex<Vec<(u64, u64, String)>>>,
        extensions: u32,
        tool_active: bool,
    }

    impl StageRunner for BudgetProbeRunner {
        fn run(&mut self, _req: StageRequest<'_>) -> StageResult {
            StageResult::default()
        }

        fn run_with_budget(
            &mut self,
            req: StageRequest<'_>,
            budget: Option<&mut ToolTimeoutBudget>,
        ) -> StageResult {
            let budget = budget.expect("engine passes a tool budget to the runner");
            self.seen.lock().unwrap().push((
                req.limits.timeout.as_millis() as u64,
                budget.cap.as_millis() as u64,
                req.prompt.to_string(),
            ));
            budget.extensions_granted = self.extensions;
            budget.tool_active_at_timeout = self.tool_active;
            StageResult {
                outcome: StageOutcome::TimedOut,
                ..StageResult::default()
            }
        }
    }

    fn default_roles() -> BTreeMap<String, String> {
        let mut roles = BTreeMap::new();
        roles.insert("worker".to_string(), "Voce e o worker.".to_string());
        roles.insert("reviewer".to_string(), "Voce e o reviewer.".to_string());
        roles.insert("critic".to_string(), "Voce e o critic.".to_string());
        roles
    }

    fn wrc_workflow(max_cycles: u32) -> Workflow {
        let mut defaults: RoleDefaults = BTreeMap::new();
        for role in ["worker", "reviewer", "critic"] {
            defaults.insert(
                role.to_string(),
                RoleDefault {
                    provider: Provider::Claude,
                    model: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    ladder: Vec::new(),
                },
            );
        }
        let raw = format!(
            r#"
name = "worker-reviewer-critic"
description = "test"
max_cycles = {max_cycles}
stage_timeout_secs = 60
stall_secs = 30
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md", "review.md", "critic.md"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
reads = ["input.md", "current.diff"]
writes = "review.md"
next = "audit"

[[stages]]
id = "audit"
role = "critic"
reads = ["input.md", "current.diff", "review.md"]
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#
        );
        parse_workflow(&raw, &defaults).unwrap()
    }

    fn make_config(tmp: &TempDir, wf: Workflow) -> EngineConfig {
        let warn_stall_secs = crate::loops::workflow::effective_warn_stall_secs(
            &wf,
            crate::loops::config::DEFAULT_WARN_STALL_SECS,
        );
        EngineConfig {
            run_id: "20261123-182500-a1b2".to_string(),
            workflow: wf,
            warn_stall_secs,
            roles: default_roles(),
            run_dir: tmp.path().join("run"),
            usage_dir: None,
            input_prompt: "Implemente X".to_string(),
            sandbox_kind: "bwrap".to_string(),
            sandbox_exposures: vec!["rede compartilhada".to_string()],
            branch: "loop/worker-reviewer-critic-20261123-182500-a1b2".to_string(),
            base_commit: Some("deadbeef".to_string()),
            caller: None,
            cancel: Arc::new(AtomicBool::new(false)),
            allowed_files: Vec::new(),
            scope_ignore: Vec::new(),
            domain_skills: BTreeMap::new(),
            critic_sensitive_paths: Vec::new(),
            routing_notices: Vec::new(),
        }
    }

    fn write_out(ws: &Path, name: &str, content: &str) {
        fs::write(ws.join(EXCHANGE_DIR).join(OUT_DIR).join(name), content).unwrap();
    }

    #[test]
    fn tree_diff_cache_reuses_changed_files_and_diff_for_same_tree_and_invalidates_on_edit() {
        let tmp = TempDir::new().unwrap();
        let changed_calls = Arc::new(Mutex::new(Vec::new()));
        let diff_calls = Arc::new(Mutex::new(Vec::new()));
        let ws = CountingWorkspace {
            inner: FakeWorkspace::new(tmp.path().join("ws")),
            changed_calls: changed_calls.clone(),
            diff_calls: diff_calls.clone(),
        };
        let mut runner = ScriptedRunner::new();

        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v1\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "review 1\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "retry\nVERDICT: RETRY\n");
            StageResult::default()
        });
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v2\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "review 2\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "ok\nVERDICT: PASS\n");
            StageResult::default()
        });

        let mut cfg = make_config(&tmp, wrc_workflow(3));
        cfg.allowed_files = vec!["a.rs".to_string()];
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);

        let changed = changed_calls.lock().unwrap().clone();
        let diffs = diff_calls.lock().unwrap().clone();
        assert_eq!(changed.len(), 2, "changed_files calls: {changed:?}");
        assert_eq!(diffs.len(), 2, "diff calls: {diffs:?}");
        assert_ne!(changed[0], changed[1]);
        assert_ne!(diffs[0], diffs[1]);
        assert_eq!(changed[0], diffs[0]);
        assert_eq!(changed[1], diffs[1]);
    }

    #[test]
    fn pass_on_first_cycle() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "pub fn a() {}\n").unwrap();
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(2),
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cache_read_tokens: Some(50),
                    cost_usd: Some(0.01),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "Sem bugs.\n");
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(1),
                    input_tokens: Some(50),
                    output_tokens: Some(10),
                    cache_read_tokens: Some(0),
                    cost_usd: Some(0.005),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });
        runner.push(|req| {
            write_out(
                req.workspace,
                "critic.md",
                "Aprovado no ciclo 1.\nVERDICT: PASS\n",
            );
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(1),
                    input_tokens: Some(60),
                    output_tokens: Some(15),
                    cache_read_tokens: Some(10),
                    cost_usd: Some(0.005),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });

        let cfg = make_config(&tmp, wrc_workflow(3));
        let run_dir = cfg.run_dir.clone();
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();

        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.failure_kind, None);
        assert_eq!(state.current_cycle, 1);
        assert_eq!(
            state.branch.as_deref(),
            Some("loop/worker-reviewer-critic-20261123-182500-a1b2")
        );
        assert_eq!(state.files, vec!["a.rs".to_string()]);
        assert_eq!(state.summary, "Aprovado no ciclo 1.");
        assert_eq!(state.executions.len(), 3);
        assert!(run_dir.join("state.json").is_file());
        assert!(run_dir.join("report.md").is_file());
        assert!(run_dir.join("c1-review.md").is_file());
        assert!(run_dir.join("c1-critic.md").is_file());
    }

    #[test]
    fn retry_then_pass_sums_usage() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        // Cycle 1: worker, reviewer, critic (RETRY)
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v1\n").unwrap();
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(3),
                    input_tokens: Some(1000),
                    output_tokens: Some(100),
                    cache_read_tokens: Some(200),
                    cost_usd: Some(0.10),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "Falta tratamento de erro.\n");
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(1),
                    input_tokens: Some(500),
                    output_tokens: Some(50),
                    cache_read_tokens: None,
                    cost_usd: None,
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });
        runner.push(|req| {
            write_out(
                req.workspace,
                "critic.md",
                "Corrigir erro.\nVERDICT: RETRY\n",
            );
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(1),
                    input_tokens: Some(400),
                    output_tokens: Some(40),
                    cache_read_tokens: Some(100),
                    cost_usd: Some(0.05),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });

        // Cycle 2: worker, reviewer, critic (PASS)
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v2\n").unwrap();
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(2),
                    input_tokens: Some(800),
                    output_tokens: Some(80),
                    cache_read_tokens: Some(300),
                    cost_usd: Some(0.08),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "Tudo certo agora.\n");
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(1),
                    input_tokens: Some(300),
                    output_tokens: Some(30),
                    cache_read_tokens: None,
                    cost_usd: None,
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "Aprovado.\nVERDICT: PASS\n");
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage {
                    turns: Some(1),
                    input_tokens: Some(200),
                    output_tokens: Some(20),
                    cache_read_tokens: Some(50),
                    cost_usd: Some(0.02),
                },
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        });

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);
        assert_eq!(state.executions.len(), 6);

        let totals = sum_usage(&state.executions);
        assert_eq!(
            totals.turns,
            Total {
                value: 9,
                partial: false
            }
        );
        assert_eq!(
            totals.input_tokens,
            Total {
                value: 3200,
                partial: false
            }
        );
        assert_eq!(
            totals.output_tokens,
            Total {
                value: 320,
                partial: false
            }
        );
        assert_eq!(
            totals.cache_read_tokens,
            Total {
                value: 650,
                partial: true
            }
        );
        let cost = totals.cost_usd.unwrap();
        assert!((cost.value - 0.25).abs() < 1e-9);
        assert!(cost.partial);
    }

    #[test]
    fn third_retry_escalates_and_runs_exactly_three_gates() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        for c in 1..=3 {
            runner.push(move |req| {
                fs::write(req.workspace.join("a.rs"), format!("try {c}\n")).unwrap();
                StageResult::default()
            });
            runner.push(move |req| {
                write_out(req.workspace, "review.md", &format!("review {c}\n"));
                StageResult::default()
            });
            runner.push(move |req| {
                write_out(
                    req.workspace,
                    "critic.md",
                    &format!("ainda falha {c}\nVERDICT: RETRY\n"),
                );
                StageResult::default()
            });
        }

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::ReviewRejected));
        assert_eq!(state.current_cycle, 3);
        let gates = state
            .executions
            .iter()
            .filter(|e| e.stage_id == "audit")
            .count();
        assert_eq!(gates, 3);
        assert!(state.branch.is_some());
    }

    #[test]
    fn malformed_verdict_reruns_only_the_gate_once_then_errors() {
        // Case 1: first malformed, rerun passes -> PASS without re-running worker/reviewer
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();

            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "code\n").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "review.md", "ok\n");
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "Esqueci o veredito.\n");
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "Agora sim.\nVERDICT: PASS\n");
                StageResult::default()
            });

            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Pass);
            let ids: Vec<&str> = state
                .executions
                .iter()
                .map(|e| e.stage_id.as_str())
                .collect();
            assert_eq!(ids, vec!["implement", "review", "audit", "audit"]);
            assert_eq!(state.current_cycle, 1);
        }

        // Case 2: malformed twice -> ERROR without running a 3rd time
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();

            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "code\n").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "review.md", "ok\n");
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "Sem veredito 1\n");
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "VERDICT: MAYBE\n");
                StageResult::default()
            });

            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Error);
            let ids: Vec<&str> = state
                .executions
                .iter()
                .map(|e| e.stage_id.as_str())
                .collect();
            assert_eq!(ids, vec!["implement", "review", "audit", "audit"]);
            assert!(state.reason.is_some());
        }
    }

    #[test]
    fn missing_output_is_an_error() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        runner.push(|_| StageResult::default()); // worker
        runner.push(|_| StageResult::default()); // reviewer does NOT write review.md

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Error);
        assert!(state.reason.is_some());
    }

    #[test]
    fn reviewer_that_edits_is_reverted_and_errors() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let ws_path = ws.path().to_path_buf();
        let mut runner = ScriptedRunner::new();

        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "clean\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            // Reviewer illegally edits workspace file
            fs::write(req.workspace.join("a.rs"), "tampered\n").unwrap();
            fs::write(req.workspace.join("extra.rs"), "sneaky\n").unwrap();
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Error);
        assert_eq!(fs::read_to_string(ws_path.join("a.rs")).unwrap(), "clean\n");
        assert!(!ws_path.join("extra.rs").exists());
        assert_eq!(state.files, vec!["a.rs".to_string()]);
    }

    #[test]
    fn stall_timeout_and_max_duration_escalate_with_reason() {
        // Stall
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();
            runner.push(|_| StageResult {
                outcome: StageOutcome::Stalled,
                ..Default::default()
            });
            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(FailureKind::Stalled));
            assert!(state.reason.as_deref().unwrap_or("").contains("STALLED"));
        }

        // Stage timeout
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();
            runner.push(|_| StageResult {
                outcome: StageOutcome::TimedOut,
                ..Default::default()
            });
            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(FailureKind::ModelTimeout));
            assert!(state
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("STAGE_TIMEOUT"));
        }

        // Max duration
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let clock = Arc::new(FakeClock::new());
            let clock_for_stage = Arc::clone(&clock);
            let mut runner = ScriptedRunner::new();
            runner.push(move |_| {
                clock_for_stage.advance(301_000);
                StageResult::default()
            });
            let state = Engine::new(make_config(&tmp, wrc_workflow(3)), ws, runner, clock).run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(FailureKind::Infra));
            assert!(state
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("MAX_DURATION"));
        }
    }

    #[test]
    fn stage_timeout_is_tool_timeout_with_an_open_tool_and_model_timeout_without_one() {
        for (open_tool, expected) in [
            (true, FailureKind::ToolTimeout),
            (false, FailureKind::ModelTimeout),
        ] {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();
            runner.push(move |_| StageResult {
                outcome: StageOutcome::TimedOut,
                stop: Some(StopDiagnostic {
                    last_event: None,
                    last_output_at_ms: None,
                    silent_ms: 60_000,
                    cli_alive: true,
                    running_tools: open_tool.then(|| vec!["bash".to_string()]),
                    processes: Vec::new(),
                    processes_total: 0,
                    limit: None,
                    limit_secs: None,
                    tool_signal: None,
                }),
                ..StageResult::default()
            });
            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(expected));
            assert!(state
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("STAGE_TIMEOUT"));
        }
    }

    #[test]
    fn cancel_ends_as_cancelled() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        let cfg = make_config(&tmp, wrc_workflow(3));
        let cancel = Arc::clone(&cfg.cancel);

        runner.push(move |req| {
            fs::write(req.workspace.join("a.rs"), "partial\n").unwrap();
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            StageResult {
                outcome: StageOutcome::Cancelled,
                ..Default::default()
            }
        });

        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Cancelled);
        assert_eq!(state.failure_kind, Some(FailureKind::Cancelled));
        assert!(state.branch.is_some());

        let persisted = load_state(&tmp.path().join("run")).unwrap();
        assert_eq!(persisted.failure_kind, Some(FailureKind::Cancelled));
        let report = fs::read_to_string(tmp.path().join("run/report.md")).unwrap();
        assert!(report.contains("cancelled"), "{report}");
    }

    #[test]
    fn nonzero_exit_or_adapter_error_is_error() {
        // NonZeroExit
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();
            runner.push(|_| StageResult {
                outcome: StageOutcome::NonZeroExit(2),
                error: Some("cli falhou\nAuthorization: Bearer tok".to_string()),
                ..Default::default()
            });
            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Error);
            let reason = state.reason.unwrap();
            assert!(!reason.contains("tok"));
            assert!(reason.contains("[REDACTED]"));
        }

        // Adapter error with Ok outcome
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();
            runner.push(|_| StageResult {
                outcome: StageOutcome::Error,
                error: Some("modelo invalido".to_string()),
                ..Default::default()
            });
            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Error);
            assert!(state.reason.unwrap().contains("modelo invalido"));
        }
    }

    #[test]
    fn first_cycle_omits_missing_reads() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        runner.push(|req| {
            let in_dir = req.workspace.join(EXCHANGE_DIR).join(IN_DIR);
            assert!(in_dir.join("input.md").is_file());
            assert!(!in_dir.join("review.md").exists());
            assert!(!in_dir.join("critic.md").exists());
            assert!(req.prompt.contains("input.md"));
            assert!(!req.prompt.contains("review.md"));
            assert!(!req.prompt.contains("critic.md"));
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "ok\nVERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Pass);
    }

    #[test]
    fn second_cycle_worker_receives_latest_review() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        // Cycle 1
        runner.push(|_| StageResult::default());
        runner.push(|req| {
            write_out(req.workspace, "review.md", "Review ciclo 1");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(
                req.workspace,
                "critic.md",
                "Critic ciclo 1\nVERDICT: RETRY\n",
            );
            StageResult::default()
        });

        // Cycle 2 worker checks `.tchelvis-loop/in/review.md` and `critic.md`
        runner.push(|req| {
            let in_dir = req.workspace.join(EXCHANGE_DIR).join(IN_DIR);
            assert_eq!(
                fs::read_to_string(in_dir.join("review.md")).unwrap(),
                "Review ciclo 1"
            );
            assert_eq!(
                fs::read_to_string(in_dir.join("critic.md")).unwrap(),
                "Critic ciclo 1\nVERDICT: RETRY\n"
            );
            assert!(req.prompt.contains("review.md"));
            fs::write(req.workspace.join("work.txt"), "cycle 2").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "Review ciclo 2");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "Aprovado\nVERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Pass);
    }

    #[test]
    fn report_failure_does_not_change_status() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        let cfg = make_config(&tmp, wrc_workflow(3));
        // Create `report.md` as a directory so writing the report file fails!
        fs::create_dir_all(cfg.run_dir.join("report.md")).unwrap();

        runner.push(|_| StageResult::default());
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "Aprovado\nVERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
    }

    #[test]
    fn state_that_stops_being_writable_during_a_stage_does_not_hang() {
        let tmp = TempDir::new().unwrap();
        let clock = Arc::new(FakeClock::new());
        let cfg = make_config(&tmp, wrc_workflow(3));
        let root = tmp.path().join("ws");
        let (run_dir, stage_clock) = (cfg.run_dir.clone(), Arc::clone(&clock));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut runner = ScriptedRunner::new();
            runner.push(move |req| {
                fs::remove_dir_all(&run_dir).unwrap();
                stage_clock.advance(HEARTBEAT_INTERVAL_MS + 1);
                (req.pulse)(true);
                StageResult::default()
            });
            let state = Engine::new(cfg, FakeWorkspace::new(root), runner, clock).run();
            let _ = tx.send(state);
        });
        let state = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("engine must return");
        assert_eq!(state.status, RunStatus::Error);
        assert_eq!(state.executions.len(), 1);
    }

    #[test]
    fn an_interrupted_reader_leaves_no_edit_and_a_failed_worker_keeps_its_work() {
        let outcomes = [
            StageOutcome::TimedOut,
            StageOutcome::Stalled,
            StageOutcome::Cancelled,
            StageOutcome::NonZeroExit(3),
            StageOutcome::Error,
        ];
        for outcome in outcomes {
            // The worker itself is interrupted.
            let tmp = TempDir::new().unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(move |req| {
                fs::write(req.workspace.join("a.rs"), "partial\n").unwrap();
                StageResult {
                    outcome,
                    ..Default::default()
                }
            });
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let cfg = make_config(&tmp, wrc_workflow(3));
            let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
            assert_eq!(state.files, ["a.rs"], "{outcome:?}");
            assert!(state.branch.is_some(), "{outcome:?}");

            // The reviewer is interrupted after editing.
            let tmp = TempDir::new().unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "clean\n").unwrap();
                StageResult::default()
            });
            runner.push(move |req| {
                fs::write(req.workspace.join("a.rs"), "tampered\n").unwrap();
                StageResult {
                    outcome,
                    ..Default::default()
                }
            });
            let root = tmp.path().join("ws");
            let ws = FakeWorkspace::new(root.clone());
            let cfg = make_config(&tmp, wrc_workflow(3));
            Engine::new(cfg, ws, runner, FakeClock::new()).run();
            let text = fs::read_to_string(root.join("a.rs")).unwrap();
            assert_eq!(text, "clean\n", "{outcome:?}");
        }
    }

    #[test]
    fn unwritable_run_dir_ends_as_error_without_hanging() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let runner = ScriptedRunner::new();
        let mut cfg = make_config(&tmp, wrc_workflow(3));
        // Point run_dir to an existing regular file so creating/writing inside it fails immediately
        let file_blocking_dir = tmp.path().join("not_a_dir");
        fs::write(&file_blocking_dir, "blocker").unwrap();
        cfg.run_dir = file_blocking_dir;

        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Error);
        assert!(state.reason.is_some());

        // Also test run_dir removed mid-run
        let tmp2 = TempDir::new().unwrap();
        let ws2 = FakeWorkspace::new(tmp2.path().join("ws"));
        let mut runner2 = ScriptedRunner::new();
        let cfg2 = make_config(&tmp2, wrc_workflow(3));
        let run_dir2 = cfg2.run_dir.clone();
        runner2.push(move |_| {
            fs::remove_dir_all(&run_dir2).unwrap();
            StageResult::default()
        });
        let state2 = Engine::new(cfg2, ws2, runner2, FakeClock::new()).run();
        assert_eq!(state2.status, RunStatus::Error);
        assert!(state2.reason.is_some());
    }

    #[test]
    fn heartbeat_and_activity_are_updated() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let clock = Arc::new(FakeClock::new());
        let clock_ref = Arc::clone(&clock);
        let cfg = make_config(&tmp, wrc_workflow(3));
        let run_dir = cfg.run_dir.clone();

        let mut runner = ScriptedRunner::new();
        runner.push(move |req| {
            let initial_on_disk = load_state(&run_dir).unwrap();
            clock_ref.advance(11_000);
            (req.pulse)(true);
            let updated_on_disk = load_state(&run_dir).unwrap();
            assert!(updated_on_disk.heartbeat_at_ms > initial_on_disk.heartbeat_at_ms);
            assert!(updated_on_disk.last_activity_at_ms > initial_on_disk.last_activity_at_ms);
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "ok\nVERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(cfg, ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Pass);
    }

    #[test]
    fn active_stage_is_on_disk_only_while_its_stage_runs() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let cfg = make_config(&tmp, wrc_workflow(3));
        let run_dir = cfg.run_dir.clone();

        let expect_stage = |run_dir: &Path, stage_id: &str, role: &str, cycle: u32| {
            let on_disk = load_state(run_dir).unwrap();
            assert_eq!(on_disk.current_cycle, cycle);
            let stage = on_disk
                .active_stage
                .unwrap_or_else(|| panic!("no active_stage during {stage_id}"));
            assert_eq!(stage.stage_id, stage_id);
            assert_eq!(stage.role, role);
            assert_eq!(stage.provider, Some(Provider::Claude));
        };

        let mut runner = ScriptedRunner::new();
        let d1 = run_dir.clone();
        runner.push(move |req| {
            expect_stage(&d1, "implement", "worker", 1);
            fs::write(req.workspace.join("a.rs"), "pub fn a() {}\n").unwrap();
            StageResult::default()
        });
        let d2 = run_dir.clone();
        runner.push(move |req| {
            expect_stage(&d2, "review", "reviewer", 1);
            write_out(req.workspace, "review.md", "Sem bugs.\n");
            StageResult::default()
        });
        let d3 = run_dir.clone();
        runner.push(move |req| {
            expect_stage(&d3, "audit", "critic", 1);
            write_out(req.workspace, "critic.md", "ok\nVERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.active_stage, None);
        assert_eq!(load_state(&run_dir).unwrap().active_stage, None);
    }

    #[test]
    fn active_stage_is_cleared_when_a_stage_fails() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let cfg = make_config(&tmp, wrc_workflow(3));
        let run_dir = cfg.run_dir.clone();

        let mut runner = ScriptedRunner::new();
        runner.push(|_req| StageResult {
            outcome: StageOutcome::NonZeroExit(2),
            ..Default::default()
        });

        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Error);
        assert_eq!(state.active_stage, None);
        assert_eq!(load_state(&run_dir).unwrap().active_stage, None);
    }

    #[test]
    fn workspace_probe_is_throttled_and_never_follows_symlinks() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::write(outside.join("secret.txt"), "v1").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();

        let clock = FakeClock::new();
        let mut sampler = WorkspaceSampler::new(&ws, &clock);

        // A new sampler is lazy: no fingerprint until 30s of continuous silence.
        clock.advance(5_000);
        assert!(!sampler.sample_if_silent(5_000));
        clock.advance(25_000);
        assert!(!sampler.sample_if_silent(30_000));

        // Modify file in workspace, but fewer than 10s since baseline -> throttled.
        fs::write(ws.join("work.txt"), "step1").unwrap();
        clock.advance(5_000);
        assert!(!sampler.sample_if_silent(35_000));

        // Advance past 10s -> detects work.txt.
        clock.advance(5_000);
        assert!(sampler.sample_if_silent(40_000));

        // Modify file behind symlinked directory -> must NOT be followed or trigger activity.
        fs::write(outside.join("secret.txt"), "v2-much-longer-content").unwrap();
        clock.advance(15_000);
        assert!(!sampler.sample_if_silent(55_000));
    }

    #[test]
    fn workspace_sampler_does_not_walk() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("node_modules")).unwrap();
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("node_modules/foo.js"), "v1").unwrap();
        fs::write(ws.join("src/lib.rs"), "pub fn v1() {}\n").unwrap();

        let clock = FakeClock::new();
        let mut sampler = WorkspaceSampler::new(&ws, &clock);
        assert!(sampler.last_fingerprint.is_none());
        assert!(sampler.last_extra_fingerprints.is_empty());

        assert!(!sampler.sample_if_silent(SILENT_SAMPLE_DELAY_MS - 1));
        assert!(sampler.last_fingerprint.is_none());

        assert!(!sampler.sample_if_silent(SILENT_SAMPLE_DELAY_MS));
        assert!(sampler.last_fingerprint.is_some());

        fs::write(ws.join("node_modules/bar.js"), "v2").unwrap();
        clock.advance(PROBE_SAMPLE_INTERVAL_MS);
        assert!(!sampler.sample_if_silent(SILENT_SAMPLE_DELAY_MS + PROBE_SAMPLE_INTERVAL_MS));

        fs::write(ws.join("src/lib.rs"), "pub fn v2() {}\n").unwrap();
        clock.advance(PROBE_SAMPLE_INTERVAL_MS);
        assert!(sampler.sample_if_silent(SILENT_SAMPLE_DELAY_MS + PROBE_SAMPLE_INTERVAL_MS * 2));

        sampler.reset_silence(clock.monotonic_ms());
        assert!(sampler.last_fingerprint.is_none());
    }

    struct PassthroughSandbox {
        bin_dir: PathBuf,
    }

    impl crate::loops::sandbox::Sandbox for PassthroughSandbox {
        fn kind(&self) -> &'static str {
            "test"
        }

        fn check(&self, _workspace: &Path) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn wrap(
            &self,
            argv: &[std::ffi::OsString],
            workspace: &Path,
        ) -> Result<crate::loops::sandbox::SandboxedCommand> {
            let mut new_argv = argv.to_vec();
            new_argv[0] = self.bin_dir.join(&argv[0]).into_os_string();
            Ok(crate::loops::sandbox::SandboxedCommand {
                argv: new_argv,
                env: vec![
                    (
                        std::ffi::OsString::from("PATH"),
                        std::env::var_os("PATH")
                            .unwrap_or_else(|| std::ffi::OsString::from("/usr/bin:/bin")),
                    ),
                    (
                        std::ffi::OsString::from("HOME"),
                        std::env::var_os("HOME")
                            .unwrap_or_else(|| std::ffi::OsString::from("/tmp")),
                    ),
                ],
                cwd: workspace.to_path_buf(),
            })
        }
    }

    #[test]
    fn process_stage_runner_cleans_up_child_on_error() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let child_pid_file = tmp.path().join("bg.pid");
        crate::test_support::write_executable(
            bin_dir.join("claude"),
            format!(
                "#!/usr/bin/env sh\n\
                 setsid sleep 60 </dev/null >/dev/null 2>&1 &\n\
                 echo $! > \"{}\"\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"is_error\":true,\"num_turns\":1,\"result\":\"falha simulada\"}}'\n\
                 exit 1\n",
                child_pid_file.display()
            ),
        );

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox { bin_dir };
        let clock = SystemClock::new();
        let runner = ProcessStageRunner::new(&sb, &clock);
        let cfg = make_config(&tmp, wrc_workflow(3));
        let state = Engine::new(cfg, ws, runner, SystemClock::new()).run();
        assert_eq!(state.status, RunStatus::Error);
        assert!(state
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("falha simulada"));

        if let Ok(raw) = fs::read_to_string(&child_pid_file) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                for _ in 0..40 {
                    let stat_path = format!("/proc/{pid}/stat");
                    let alive = match fs::read_to_string(&stat_path) {
                        Ok(s) => {
                            s.rfind(')')
                                .and_then(|i| s[i + 1..].trim_start().chars().next())
                                != Some('Z')
                        }
                        Err(_) => unsafe { libc::kill(pid, 0) == 0 },
                    };
                    if !alive {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                panic!("background process {pid} survived engine exit");
            }
        }
    }

    #[test]
    fn llm_stage_stderr_infra_signal_pauses_the_run() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        crate::test_support::write_executable(
            bin_dir.join("claude"),
            "#!/usr/bin/env sh\n\
             echo 'ENOSPC: no space left on device' >&2\n\
             exit 1\n",
        );

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox { bin_dir };
        let clock = SystemClock::new();
        let runner = ProcessStageRunner::new(&sb, &clock);
        let cfg = make_config(&tmp, wrc_workflow(1));
        let state = Engine::new(cfg, ws, runner, SystemClock::new()).run();

        assert_eq!(state.status, RunStatus::Paused);
        assert_eq!(state.failure_kind, Some(FailureKind::Infra));
        assert!(
            state.reason.as_deref().unwrap_or("").contains("ENOSPC"),
            "stderr must survive into the reason: {:?}",
            state.reason
        );
    }

    #[test]
    fn command_stage_stderr_sandbox_failure_pauses_without_gate_retries() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "cmd-infra"
max_cycles = 3
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "gate"
command = "echo 'bwrap: setting up uid map failed' >&2; exit 1"
on_pass = "done"
on_fail = "gate"
"#,
            &base_defaults(),
        )
        .unwrap();
        let sb = PassthroughSandbox { bin_dir };
        let clock = SystemClock::new();
        let runner = ProcessStageRunner::new(&sb, &clock);
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, SystemClock::new()).run();

        assert_eq!(state.status, RunStatus::Paused);
        assert_eq!(state.failure_kind, Some(FailureKind::Infra));
        assert_eq!(
            state.executions.len(),
            1,
            "infra must not burn gate retries"
        );
        assert!(
            state.reason.as_deref().unwrap_or("").contains("bwrap"),
            "stderr must survive into the reason: {:?}",
            state.reason
        );
    }

    #[test]
    fn infra_log_scan_ignores_structured_payloads_but_keeps_stderr() {
        let tmp = TempDir::new().unwrap();
        let log = tmp.path().join("stage.log");
        let payload = serde_json::json!({
            "type": "tool_execution_update",
            "output": "store projeto em src/sandbox.rs; ENOSPC aparece num teste"
        });
        fs::write(
            &log,
            format!(
                "{payload}\n{{\"type\":\"agent_message\",\"message\":\"namespace inválido\"}}\n",
            ),
        )
        .unwrap();
        assert_eq!(infra_error_from_log(&log, &[]), None);

        let mut handle = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(handle, "bwrap: creating new namespace failed").unwrap();
        drop(handle);
        assert_eq!(
            infra_error_from_log(&log, &[]).as_deref(),
            Some("bwrap: creating new namespace failed")
        );
    }

    #[test]
    fn prefer_infra_log_error_keeps_a_specific_provider_error() {
        let kept = prefer_infra_log_error(
            Some("modelo invalido".to_string()),
            Some("ENOSPC: no space left on device".to_string()),
            || "fallback".to_string(),
        )
        .unwrap();
        assert!(kept.starts_with("modelo invalido"), "got: {kept}");
        assert!(kept.contains("ENOSPC"), "got: {kept}");
        assert_eq!(
            prefer_infra_log_error(
                Some("processo retornou código 1".to_string()),
                Some("ENOSPC: no space left on device".to_string()),
                || "fallback".to_string(),
            )
            .as_deref(),
            Some("ENOSPC: no space left on device")
        );
    }

    #[test]
    fn engine_persists_model_sources_and_preflight_in_state_and_report() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        runner.push(|_req| StageResult::default());
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "aprovado\nVERDICT: PASS\n");
            StageResult::default()
        });

        let mut sources = BTreeMap::new();
        sources.insert("implement".to_string(), ModelSource::RunFlag);
        sources.insert("audit".to_string(), ModelSource::ProjectStage);

        let probes = vec![ProbeRecord {
            provider: crate::loops::workflow::Provider::Claude,
            model: Some("haiku".to_string()),
            method: crate::loops::preflight::ProbeMethod::Probe,
            usage: Usage {
                turns: Some(1),
                input_tokens: Some(400),
                output_tokens: Some(20),
                cache_read_tokens: Some(0),
                cost_usd: Some(0.002),
            },
            duration_ms: 1200,
        }];

        let cfg = make_config(&tmp, wrc_workflow(3));
        let state = Engine::new(cfg, ws, runner, FakeClock::new())
            .with_model_sources(sources)
            .with_preflight(probes.clone())
            .run();

        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.preflight, probes);
        assert_eq!(state.executions[0].model_source, Some(ModelSource::RunFlag));
        assert_eq!(state.executions[1].model_source, None);
        assert_eq!(
            state.executions[2].model_source,
            Some(ModelSource::ProjectStage)
        );
        let report = fs::read_to_string(tmp.path().join("run/report.md")).unwrap();
        assert!(report.contains("Pré-teste de modelos"));
        assert!(report.contains("--use"));
        assert!(report.contains("projeto (.loops/models.toml etapa)"));
    }

    #[test]
    fn pi_bad_model_with_exit_zero_fails_stage() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let bad = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/loop/pi_bad_model.jsonl"
        );
        crate::test_support::write_executable(
            bin_dir.join("pi"),
            format!("#!/usr/bin/env sh\ncat \"{bad}\"\nexit 0\n"),
        );

        let mut wf = wrc_workflow(1);
        wf.stages[0].provider = Some(Provider::Pi);
        wf.stages[0].model = Some("opencode-go/glm-5.3".into());

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox { bin_dir };
        let clock = SystemClock::new();
        let runner = ProcessStageRunner::new(&sb, &clock);
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, SystemClock::new()).run();

        assert_eq!(state.status, RunStatus::Error);
        let reason = state.reason.unwrap_or_default();
        assert!(reason.contains("isn't included"), "got: {reason}");
    }

    #[test]
    fn engine_passes_opencode_api_key_only_to_opencode_and_redacts_from_state_errors_and_report() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let secret = "sk-engine-opencode-topsecret-888";
        let opencode_saw = tmp.path().join("opencode_env_key");
        let claude_saw = tmp.path().join("claude_env_key");

        crate::test_support::write_executable(
            bin_dir.join("opencode"),
            format!(
                "#!/usr/bin/env sh\n\
                 printf '%s' \"${{OPENCODE_API_KEY:-ABSENT}}\" > \"{}\"\n\
                 printf '%s\\n' '{{\"type\":\"step_finish\",\"part\":{{\"tokens\":{{\"input\":5,\"output\":5,\"cache\":{{\"read\":0}}}},\"cost\":0.0}}}}'\n\
                 printf 'done\\n' > \"$PWD/.tchelvis-loop/out/review.md\" 2>/dev/null || true\n",
                opencode_saw.display()
            ),
        );
        crate::test_support::write_executable(
            bin_dir.join("claude"),
            format!(
                "#!/usr/bin/env sh\n\
                 printf '%s' \"${{OPENCODE_API_KEY:-ABSENT}}\" > \"{}\"\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"is_error\":true,\"num_turns\":1,\"result\":\"bad key {secret}\"}}'\n\
                 exit 1\n",
                claude_saw.display()
            ),
        );

        let mut wf = wrc_workflow(2);
        wf.stages[0].provider = Some(crate::loops::workflow::Provider::Opencode);
        wf.stages[0].model = Some("zai/glm".into());
        wf.stages[1].provider = Some(crate::loops::workflow::Provider::Claude);

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox { bin_dir };
        let clock = SystemClock::new();
        let runner =
            ProcessStageRunner::new(&sb, &clock).with_opencode_api_key(Some(secret.into()));
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, SystemClock::new())
            .with_extra_secrets(vec![secret.to_string()])
            .run();

        assert_eq!(state.status, RunStatus::Error);
        assert_eq!(fs::read_to_string(&opencode_saw).unwrap(), secret);
        assert_eq!(fs::read_to_string(&claude_saw).unwrap(), "ABSENT");

        let raw_state = fs::read_to_string(tmp.path().join("run/state.json")).unwrap();
        assert!(!raw_state.contains(secret), "secret leaked into state.json");
        assert!(raw_state.contains("[REDACTED]"));

        let raw_report = fs::read_to_string(tmp.path().join("run/report.md")).unwrap();
        assert!(!raw_report.contains(secret), "secret leaked into report.md");
        assert!(raw_report.contains("[REDACTED]"));
    }

    #[test]
    fn the_result_is_on_disk_before_anyone_is_told() {
        let tmp = TempDir::new().unwrap();
        let cfg = make_config(&tmp, wrc_workflow(1));
        cfg.cancel.store(true, Ordering::Relaxed);
        let dir = cfg.run_dir.clone();
        let seen = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&seen);
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        Engine::new(cfg, ws, ScriptedRunner::new(), FakeClock::new())
            .with_on_final(move |_| {
                *sink.lock().unwrap() = load_state(&dir).ok().map(|s| s.status);
            })
            .run();
        assert_eq!(*seen.lock().unwrap(), Some(RunStatus::Cancelled));
    }

    type EvidenceEvent = (String, Provider, Option<String>);

    #[derive(Clone, Default)]
    struct RecordingEvidence(Arc<Mutex<Vec<EvidenceEvent>>>);

    impl EvidenceRecorder for RecordingEvidence {
        fn record(&mut self, provider: Provider, model: Option<&str>, _now_ms: i64) {
            self.0
                .lock()
                .unwrap()
                .push(("record".into(), provider, model.map(str::to_string)));
        }

        fn discard(&mut self, provider: Provider, model: Option<&str>) {
            self.0
                .lock()
                .unwrap()
                .push(("discard".into(), provider, model.map(str::to_string)));
        }
    }

    #[test]
    fn engine_records_ok_discards_only_failing_pair_and_keeps_on_cancel_missing_and_malformed() {
        let mut wf = wrc_workflow(2);
        wf.stages[0].provider = Some(Provider::Claude);
        wf.stages[0].model = Some("sonnet".into());
        wf.stages[1].provider = Some(Provider::Agy);
        wf.stages[1].model = None;
        wf.stages[2].provider = Some(Provider::Claude);
        wf.stages[2].model = Some("haiku".into());

        // 1. Failing stage discards ONLY its own (provider, model) pair; earlier OK stage records its own.
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("a.txt"), "ok").unwrap();
            StageResult::default()
        });
        runner.push(|_req| StageResult {
            outcome: StageOutcome::NonZeroExit(1),
            usage: Usage::default(),
            error: Some("quota exhausted".into()),
            response_text: None,
            stop: None,
            tool_silence: None,
        });
        let events = RecordingEvidence::default();
        let state = Engine::new(make_config(&tmp, wf.clone()), ws, runner, FakeClock::new())
            .with_evidence_recorder(events.clone())
            .run();
        // A quota error with no fallback candidate is infrastructure, not a ticket failure.
        assert_eq!(state.status, RunStatus::Paused);
        assert_eq!(state.failure_kind, Some(FailureKind::Infra));
        assert_eq!(
            *events.0.lock().unwrap(),
            vec![
                ("record".into(), Provider::Claude, Some("sonnet".into())),
                ("discard".into(), Provider::Agy, None),
            ]
        );

        // 2. Cancelled stage touches neither record nor discard.
        let tmp2 = TempDir::new().unwrap();
        let ws2 = FakeWorkspace::new(tmp2.path().join("ws"));
        let mut runner2 = ScriptedRunner::new();
        runner2.push(|_req| StageResult {
            outcome: StageOutcome::Cancelled,
            usage: Usage::default(),
            error: None,
            response_text: None,
            stop: None,
            tool_silence: None,
        });
        let events2 = RecordingEvidence::default();
        let state2 = Engine::new(
            make_config(&tmp2, wf.clone()),
            ws2,
            runner2,
            FakeClock::new(),
        )
        .with_evidence_recorder(events2.clone())
        .run();
        assert_eq!(state2.status, RunStatus::Cancelled);
        assert!(events2.0.lock().unwrap().is_empty());

        // 3. Missing artifact: model exited 0 without error -> keeps/records evidence, never discards.
        let tmp3 = TempDir::new().unwrap();
        let ws3 = FakeWorkspace::new(tmp3.path().join("ws"));
        let mut runner3 = ScriptedRunner::new();
        runner3.push(|_| StageResult::default());
        runner3.push(|_| StageResult::default()); // does NOT write review.md!
        let events3 = RecordingEvidence::default();
        let state3 = Engine::new(
            make_config(&tmp3, wf.clone()),
            ws3,
            runner3,
            FakeClock::new(),
        )
        .with_evidence_recorder(events3.clone())
        .run();
        assert_eq!(state3.status, RunStatus::Error);
        assert_eq!(
            *events3.0.lock().unwrap(),
            vec![
                ("record".into(), Provider::Claude, Some("sonnet".into())),
                ("record".into(), Provider::Agy, None),
            ]
        );

        // 4. Malformed verdict: model responded cleanly -> keeps/records evidence, never discards.
        let tmp4 = TempDir::new().unwrap();
        let ws4 = FakeWorkspace::new(tmp4.path().join("ws"));
        let mut runner4 = ScriptedRunner::new();
        runner4.push(|_| StageResult::default());
        runner4.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner4.push(|req| {
            write_out(req.workspace, "critic.md", "bad verdict without marker\n");
            StageResult::default()
        });
        runner4.push(|req| {
            write_out(req.workspace, "critic.md", "still malformed\n");
            StageResult::default()
        });
        let events4 = RecordingEvidence::default();
        let state4 = Engine::new(make_config(&tmp4, wf), ws4, runner4, FakeClock::new())
            .with_evidence_recorder(events4.clone())
            .run();
        assert_eq!(state4.status, RunStatus::Error);
        assert!(events4
            .0
            .lock()
            .unwrap()
            .iter()
            .all(|(kind, _, _)| kind == "record"));
    }

    /// Runs one stage with a fake CLI. Once `lines` lines were read, each probe advances the clock by
    /// 100 s, `steps` times; on the last one the file `@GO@` appears. `stall` 600 s, `tool_stall` 1200 s.
    fn run_silent_stage(provider: Provider, lines: u32, steps: u32, body: &str) -> StageResult {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let go = tmp.path().join("go");
        let wait = "i=0; while [ ! -f \"@GO@\" ]; do i=$((i+1)); [ $i -gt 500 ] && exit 9; sleep 0.02; done";
        let script = format!("#!/usr/bin/env sh\n{}\n", body.replace("@WAIT@", wait))
            .replace("@GO@", &go.display().to_string());
        crate::test_support::write_executable(bin_dir.join(provider.as_str()), script);

        let mut stage = wrc_workflow(1).stages[0].clone();
        stage.provider = Some(provider);
        stage.model = (provider == Provider::Pi).then(|| "opencode-go/glm-5.3".to_string());

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox { bin_dir };
        let clock = FakeClock::new();
        let (seen, stepped) = (std::cell::Cell::new(0u32), std::cell::Cell::new(0u32));
        let pulse = |active: bool| {
            if active {
                seen.set(seen.get() + 1);
            } else if seen.get() >= lines && stepped.get() < steps {
                clock.advance(100_000);
                stepped.set(stepped.get() + 1);
                if stepped.get() == steps {
                    fs::write(&go, "").unwrap();
                }
            }
        };
        let cancel = AtomicBool::new(false);
        let log_path = tmp.path().join("stage.log");
        let result = ProcessStageRunner::new(&sb, &clock).run(StageRequest {
            run_id: "20261125-000000-tst0",
            cycle: 1,
            exec_seq: 1,
            stage: &stage,
            command_override: None,
            choice: None,
            workspace: ws.path(),
            prompt: "faça algo",
            diff_only_active: false,
            log_path: &log_path,
            limits: Limits {
                timeout: Duration::from_secs(100_000),
                stall: Duration::from_secs(600),
            },
            tool_stall: Duration::from_secs(1200),
            cancel: &cancel,
            pulse: &pulse,
            budget: StageBudgetLimits::default(),
        });
        result
    }

    const PI_START: &str = r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash"}"#;
    const PI_END: &str = r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"bash"}"#;
    const PI_RESULT: &str = r#"{"type":"agent_settled"}"#;
    const CLAUDE_START: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash"}]}}"#;
    const CLAUDE_END: &str =
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}"#;
    const CLAUDE_RESULT: &str = r#"{"type":"result","is_error":false,"num_turns":1}"#;
    const AGY_START: &str = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"shell"}}"#;
    const AGY_END: &str = r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"shell"}}"#;
    const AGY_RESULT: &str = r#"{"event":"result","result":{"status":"SUCCESS"}}"#;

    fn printed(lines: &[&str]) -> String {
        let mut out = String::from("printf '%s\\n'");
        for line in lines {
            out.push(' ');
            out.push_str(&format!("'{}'", line.replace('\'', "'\\''")));
        }
        out
    }

    #[test]
    fn silent_open_tool_survives_stall_and_is_recorded() {
        for (provider, start, end, result) in [
            (Provider::Pi, PI_START, PI_END, PI_RESULT),
            (Provider::Claude, CLAUDE_START, CLAUDE_END, CLAUDE_RESULT),
            (Provider::Agy, AGY_START, AGY_END, AGY_RESULT),
        ] {
            let body = format!(
                "{}\n@WAIT@\n{}\n{}",
                printed(&[start]),
                printed(&[end, result]),
                ""
            );
            let out = run_silent_stage(provider, 1, 8, &body);
            assert_eq!(out.outcome, StageOutcome::Ok, "{provider:?}");
            assert_eq!(out.error, None, "{provider:?}");
            assert_eq!(
                out.tool_silence,
                Some(ToolSilence {
                    longest_ms: 700_000,
                    source: ToolSource::Events,
                }),
                "{provider:?}"
            );
            assert_eq!(out.stop, None, "{provider:?}");
        }
    }

    #[test]
    fn closed_tool_with_a_background_shell_stalls_at_stall() {
        for (provider, start, end) in [
            (Provider::Pi, PI_START, PI_END),
            (Provider::Claude, CLAUDE_START, CLAUDE_END),
            (Provider::Agy, AGY_START, AGY_END),
        ] {
            let body = format!(
                "sleep 60 >/dev/null 2>&1 &\n{}\n@WAIT@",
                printed(&[start, end])
            );
            let out = run_silent_stage(provider, 2, 30, &body);
            assert_eq!(out.outcome, StageOutcome::Stalled, "{provider:?}");
            let stop = out.stop.expect("a stalled stage records a stop");
            assert_eq!(stop.limit, Some(StopLimit::Stall));
            assert_eq!(stop.limit_secs, None);
            assert_eq!(stop.tool_signal, None);
            assert_eq!(out.tool_silence, None);
            assert_eq!(stop.silent_ms, 700_000, "{provider:?}");
        }
    }

    #[test]
    fn silent_opencode_stage_stalls_as_before() {
        let body = "printf '%s\\n' '{\"type\":\"step_start\"}'\nsleep 60 >/dev/null 2>&1 &\n@WAIT@"
            .to_string();
        let out = run_silent_stage(Provider::Opencode, 1, 30, &body);
        assert_eq!(out.outcome, StageOutcome::Stalled);
        let stop = out.stop.expect("a stalled stage records a stop");
        assert_eq!(stop.limit, Some(StopLimit::Stall));
        assert_eq!(stop.limit_secs, None);
        assert_eq!(stop.tool_signal, None);
        assert_eq!(out.tool_silence, None);
        assert_eq!(stop.silent_ms, 700_000);
    }

    #[test]
    fn open_tool_that_never_ends_stops_at_the_ceiling() {
        let body = format!("{}\n@WAIT@", printed(&[PI_START]));
        let out = run_silent_stage(Provider::Pi, 1, 30, &body);
        assert_eq!(out.outcome, StageOutcome::Stalled);
        let stop = out.stop.expect("a stalled stage records a stop");
        assert_eq!(stop.limit, Some(StopLimit::ToolStall));
        assert_eq!(stop.limit_secs, Some(1200));
        assert_eq!(
            stop.tool_signal,
            Some(ToolSignal {
                source: ToolSource::Events,
                names: vec!["bash".to_string()],
            })
        );
        assert_eq!(
            out.tool_silence,
            Some(ToolSilence {
                longest_ms: 1_200_000,
                source: ToolSource::Events,
            })
        );
    }

    #[test]
    fn failed_stage_keeps_its_tool_silence() {
        let body = format!("{}\n@WAIT@\nexit 3", printed(&[PI_START]));
        let out = run_silent_stage(Provider::Pi, 1, 8, &body);
        assert_eq!(out.outcome, StageOutcome::NonZeroExit(3));
        assert_eq!(
            out.tool_silence,
            Some(ToolSilence {
                longest_ms: 700_000,
                source: ToolSource::Events,
            })
        );
    }

    #[test]
    fn stage_request_carries_tool_stall_and_max_duration_still_wins() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let clock = Arc::new(FakeClock::new());
        let clock_for_stage = Arc::clone(&clock);
        let mut runner = ScriptedRunner::new();
        runner.push(move |_| {
            clock_for_stage.advance(250_000);
            StageResult::default()
        });
        let clock_for_stage = Arc::clone(&clock);
        runner.push(move |req| {
            assert_eq!(req.tool_stall, Duration::from_secs(1200));
            assert_eq!(req.limits.stall, Duration::from_secs(30));
            assert_eq!(req.limits.timeout, Duration::from_secs(50));
            clock_for_stage.advance(50_000);
            StageResult {
                outcome: StageOutcome::TimedOut,
                ..Default::default()
            }
        });
        let state = Engine::new(make_config(&tmp, wrc_workflow(3)), ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert!(state
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("MAX_DURATION"));
    }

    #[test]
    fn tool_stall_reason_and_silence_reach_the_state_without_a_secret() {
        let secret = "sk-tool-secret-123456";
        let run = |limit: Option<StopLimit>| {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();
            runner.push(move |_| StageResult {
                outcome: StageOutcome::Stalled,
                stop: Some(StopDiagnostic {
                    last_event: Some("tool_execution_start (bash)".into()),
                    last_output_at_ms: Some(0),
                    silent_ms: 1_200_000,
                    cli_alive: true,
                    running_tools: Some(vec!["bash".to_string()]),
                    processes: Vec::new(),
                    processes_total: 0,
                    limit,
                    limit_secs: limit.map(|_| 1200),
                    tool_signal: Some(ToolSignal {
                        source: ToolSource::Events,
                        names: vec![format!("bash {secret}")],
                    }),
                }),
                tool_silence: Some(ToolSilence {
                    longest_ms: 1_200_000,
                    source: ToolSource::Events,
                }),
                ..Default::default()
            });
            let state = Engine::new(
                make_config(&tmp, wrc_workflow(3)),
                ws,
                runner,
                FakeClock::new(),
            )
            .with_extra_secrets(vec![secret.to_string()])
            .run();
            (tmp, state)
        };

        let (tmp, state) = run(Some(StopLimit::ToolStall));
        assert_eq!(state.status, RunStatus::Escalate);
        let reason = state.reason.clone().unwrap_or_default();
        assert!(
            reason.contains(
                "etapa travada sem atividade com ferramenta aberta (STALLED, tool_stall_secs): ferramenta em execução: bash"
            ),
            "got: {reason}"
        );
        let stop = state.executions[0]
            .stop
            .clone()
            .expect("a cut stage records a stop");
        assert_eq!(stop.limit, Some(StopLimit::ToolStall));
        assert_eq!(stop.limit_secs, Some(1200));
        let loaded = load_state(&tmp.path().join("run")).unwrap();
        assert_eq!(
            loaded.executions[0].stop.as_ref().unwrap().limit,
            Some(StopLimit::ToolStall)
        );
        assert_eq!(
            loaded.executions[0].tool_silence,
            Some(ToolSilence {
                longest_ms: 1_200_000,
                source: ToolSource::Events,
            })
        );
        let raw_state = fs::read_to_string(tmp.path().join("run/state.json")).unwrap();
        assert!(!raw_state.contains(secret), "secret leaked into state.json");
        let raw_report = fs::read_to_string(tmp.path().join("run/report.md")).unwrap();
        assert!(!raw_report.contains(secret), "secret leaked into report.md");

        let (_tmp, state) = run(Some(StopLimit::Stall));
        let reason = state.reason.clone().unwrap_or_default();
        assert!(
            reason.contains("etapa travada sem atividade (STALLED): ferramenta em execução: bash"),
            "got: {reason}"
        );
    }

    #[test]
    fn stalled_stage_records_stop_and_hint_without_leaking_a_secret() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let secret = "sk-stop-secret-123456";
        let mut runner = ScriptedRunner::new();
        runner.push(move |_| StageResult {
            outcome: StageOutcome::Stalled,
            usage: Usage::default(),
            error: None,
            response_text: None,
            stop: Some(StopDiagnostic {
                last_event: Some("tool_execution_update (bash)".into()),
                last_output_at_ms: Some(1_000),
                silent_ms: 1_500,
                cli_alive: true,
                running_tools: Some(vec![
                    format!("bash {secret}"),
                    format!("{}{secret}", "x".repeat(55)),
                ]),
                processes: vec![StopProcess {
                    name: format!("tool-{secret}"),
                    age_ms: 100,
                    cpu_ms: 5,
                    after_last_output: true,
                }],
                processes_total: 3,
                limit: None,
                limit_secs: None,
                tool_signal: None,
            }),
            tool_silence: None,
        });

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .with_extra_secrets(vec![secret.to_string()])
        .run();

        assert_eq!(state.status, RunStatus::Escalate);
        let reason = state.reason.clone().unwrap_or_default();
        assert!(
            reason.contains("etapa travada sem atividade (STALLED): ferramenta em execução: bash"),
            "got: {reason}"
        );
        assert!(
            !reason.contains(secret),
            "secret leaked into reason: {reason}"
        );

        let stop = state.executions[0]
            .stop
            .clone()
            .expect("a cut stage must record a stop");
        assert_eq!(stop.silent_ms, 1_500);
        assert_eq!(stop.processes_total, 3);
        assert!(stop.cli_alive);
        assert!(
            !format!("{stop:?}").contains("sk-stop"),
            "secret kept in state"
        );

        let raw_state = fs::read_to_string(tmp.path().join("run/state.json")).unwrap();
        assert!(!raw_state.contains(secret), "secret leaked into state.json");
        assert!(raw_state.contains("[REDACTED]"));
        let raw_report = fs::read_to_string(tmp.path().join("run/report.md")).unwrap();
        assert!(!raw_report.contains(secret), "secret leaked into report.md");
        assert!(
            raw_report.contains("## Etapas interrompidas"),
            "{raw_report}"
        );
        assert!(raw_report.contains("[REDACTED]"), "{raw_report}");
    }

    #[test]
    fn sanitize_stop_cleans_the_tool_signal() {
        let secret = "sk-signal-secret-1";
        let mut names: Vec<String> = (0..10).map(|i| format!("tool{i}")).collect();
        names.push(format!("bash {secret}"));
        names.push("\n".to_string());
        let stop = StopDiagnostic {
            last_event: None,
            last_output_at_ms: None,
            silent_ms: 0,
            cli_alive: true,
            running_tools: None,
            processes: Vec::new(),
            processes_total: 0,
            limit: Some(StopLimit::ToolStall),
            limit_secs: Some(1200),
            tool_signal: Some(ToolSignal {
                source: ToolSource::Events,
                names,
            }),
        };

        let out = sanitize_stop(stop, &[secret]);
        let signal = out.tool_signal.expect("the signal survives sanitizing");
        assert!(signal.names.len() <= MAX_STOP_TOOLS, "{signal:?}");
        assert!(
            signal
                .names
                .iter()
                .all(|n| !n.contains(secret) && !n.is_empty()),
            "{signal:?}"
        );
        assert_eq!(out.limit, Some(StopLimit::ToolStall));
        assert_eq!(out.limit_secs, Some(1200));
        assert_eq!(signal.source, ToolSource::Events);
    }

    #[test]
    fn interrupted_pi_stage_hides_the_missing_settled_error() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        crate::test_support::write_executable(
            bin_dir.join("pi"),
            "#!/usr/bin/env sh\n\
             printf '%s\\n' '{\"type\":\"tool_execution_start\",\"toolCallId\":\"c1\",\"toolName\":\"bash\"}'\n\
             printf '%s\\n' '{\"type\":\"tool_execution_update\",\"toolCallId\":\"c1\",\"toolName\":\"bash\"}'\n\
             sleep 30\n",
        );

        let mut wf = wrc_workflow(1);
        wf.stages[0].provider = Some(Provider::Pi);
        wf.stages[0].model = Some("opencode-go/glm-5.3".into());
        let stage = wf.stages[0].clone();

        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox { bin_dir };
        let clock = SystemClock::new();
        let mut runner = ProcessStageRunner::new(&sb, &clock);
        let log_path = tmp.path().join("implement.log");
        let cancel = AtomicBool::new(false);
        let pulse = |_active: bool| {};
        let result = runner.run(StageRequest {
            run_id: "20261125-000000-tst0",
            cycle: 1,
            exec_seq: 1,
            stage: &stage,
            command_override: None,
            choice: None,
            workspace: ws.path(),
            prompt: "faça algo",
            diff_only_active: false,
            log_path: &log_path,
            limits: Limits {
                timeout: Duration::from_secs(30),
                stall: Duration::from_millis(800),
            },
            tool_stall: Duration::from_millis(800),
            cancel: &cancel,
            pulse: &pulse,
            budget: StageBudgetLimits::default(),
        });

        assert_eq!(result.outcome, StageOutcome::Stalled);
        assert_eq!(
            result.error, None,
            "an interrupted stage must not report the missing settled event"
        );
        let stop = result.stop.expect("a cut stage must record a stop");
        assert_eq!(stop.running_tools, Some(vec!["bash".to_string()]));
        assert_eq!(
            stop.last_event.as_deref(),
            Some("tool_execution_update (bash)")
        );
        assert!(stop.cli_alive, "the fake pi is still sleeping");
        assert!(
            stop.silent_ms >= 800,
            "silent_ms {} must cover the stall threshold",
            stop.silent_ms
        );
        assert_eq!(stop.hint(), "ferramenta em execução: bash");
    }

    struct FakeInteractiveSession {
        events: VecDeque<InteractiveEvent>,
        sent: Arc<Mutex<Vec<String>>>,
        usage: Usage,
        open_tools: Vec<String>,
        clock: Arc<FakeClock>,
        advance_ms: u64,
        /// When the scripted events end, keep answering `Timeout` (instead of EOF)
        /// so the engine's stall/timeout monitors get a chance to fire.
        stall_when_empty: bool,
        cancelled: bool,
        shutdowns: Arc<Mutex<u32>>,
    }

    impl InteractiveIo for FakeInteractiveSession {
        fn send_message(&mut self, message: &str) -> Result<()> {
            self.sent.lock().unwrap().push(message.to_string());
            Ok(())
        }

        fn poll_event(&mut self, _timeout: Duration) -> Result<InteractivePoll> {
            self.clock.advance(self.advance_ms);
            if self.cancelled {
                return Ok(InteractivePoll::Eof);
            }
            match self.events.pop_front() {
                Some(event) => {
                    if let InteractiveEvent::ToolStarted { name, .. } = &event {
                        self.open_tools.push(name.clone());
                    }
                    if let InteractiveEvent::ToolFinished { name, .. } = &event {
                        self.open_tools.retain(|tool| tool != name);
                    }
                    Ok(InteractivePoll::Event(event))
                }
                None if self.stall_when_empty => Ok(InteractivePoll::Timeout),
                None => Ok(InteractivePoll::Eof),
            }
        }

        fn usage(&self) -> Usage {
            self.usage.clone()
        }

        fn tool_view(&self) -> crate::loops::adapters::ToolView {
            if self.open_tools.is_empty() {
                crate::loops::adapters::ToolView::NoneOpen
            } else {
                crate::loops::adapters::ToolView::Open(self.open_tools.clone())
            }
        }

        fn stream_state(&self) -> crate::loops::adapters::StreamState {
            crate::loops::adapters::StreamState {
                last_event: Some("tool_execution_start (bash)".to_string()),
                running_tools: Some(self.open_tools.clone()),
                usage: self.usage(),
                error: None,
            }
        }

        fn finish(&self) -> AdapterResult {
            AdapterResult {
                usage: self.usage(),
                error: None,
                response_text: None,
            }
        }

        fn finish_interrupted(&self) -> crate::loops::adapters::StreamState {
            self.stream_state()
        }

        fn cancel(&mut self) -> Result<()> {
            self.cancelled = true;
            Ok(())
        }

        fn has_active_turn(&self) -> bool {
            false
        }

        fn shutdown(&mut self) -> Result<()> {
            *self.shutdowns.lock().unwrap() += 1;
            Ok(())
        }
    }

    type LaunchedSessions = Arc<Mutex<Vec<(Provider, Option<String>)>>>;

    struct FakeInteractiveLauncher {
        session: Option<Box<dyn InteractiveIo>>,
        launched: LaunchedSessions,
    }

    impl InteractiveLauncher for FakeInteractiveLauncher {
        fn launch(
            &mut self,
            provider: Provider,
            model: Option<&str>,
            _sandboxed: &SandboxedCommand,
        ) -> Result<Box<dyn InteractiveIo>> {
            self.launched
                .lock()
                .unwrap()
                .push((provider, model.map(str::to_string)));
            Ok(self
                .session
                .take()
                .expect("FakeInteractiveLauncher used more than once"))
        }
    }

    #[test]
    fn interactive_mode_warns_once_and_collects_usage() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox {
            bin_dir: tmp.path().join("bin"),
        };
        let clock = Arc::new(FakeClock::new());
        let usage = Usage {
            turns: Some(3),
            input_tokens: Some(1_200),
            output_tokens: Some(240),
            cache_read_tokens: Some(300),
            cost_usd: Some(0.02),
        };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let launched = Arc::new(Mutex::new(Vec::new()));
        let shutdowns = Arc::new(Mutex::new(0u32));
        let events = VecDeque::from([
            InteractiveEvent::ToolStarted {
                id: "t1".to_string(),
                name: "bash".to_string(),
            },
            InteractiveEvent::Activity {
                event: "step 1".to_string(),
            },
            InteractiveEvent::Activity {
                event: "step 2".to_string(),
            },
            InteractiveEvent::Activity {
                event: "step 3".to_string(),
            },
            InteractiveEvent::Activity {
                event: "step 4".to_string(),
            },
            InteractiveEvent::Activity {
                event: "step 5".to_string(),
            },
            InteractiveEvent::ToolFinished {
                id: "t1".to_string(),
                name: "bash".to_string(),
            },
            InteractiveEvent::UsageUpdated(usage.clone()),
            InteractiveEvent::TurnComplete {
                usage: usage.clone(),
                error: None,
            },
        ]);
        let session = FakeInteractiveSession {
            events,
            sent: sent.clone(),
            usage: usage.clone(),
            open_tools: Vec::new(),
            clock: clock.clone(),
            advance_ms: 45_000,
            stall_when_empty: false,
            cancelled: false,
            shutdowns: shutdowns.clone(),
        };
        let launcher = FakeInteractiveLauncher {
            session: Some(Box::new(session)),
            launched: launched.clone(),
        };

        let mut stage = wrc_workflow(1).stages[0].clone();
        stage.provider = Some(Provider::Claude);
        let cancel = AtomicBool::new(false);
        let pulse = |_active: bool| {};
        let log_path = tmp.path().join("interactive.log");
        let result = ProcessStageRunner::new(&sb, &clock)
            .with_execution_mode(ExecutionMode::Interactive)
            .with_warn_before_timeout(Duration::from_secs(300))
            .with_interactive_launcher(Box::new(launcher))
            .run(StageRequest {
                run_id: "20261125-000000-tst0",
                cycle: 1,
                exec_seq: 1,
                stage: &stage,
                command_override: None,
                choice: Some(ModelChoice {
                    provider: Provider::Claude,
                    model: None,
                }),
                workspace: ws.path(),
                prompt: "faça algo",
                diff_only_active: false,
                log_path: &log_path,
                limits: Limits {
                    timeout: Duration::from_secs(600),
                    stall: Duration::from_secs(3_600),
                },
                tool_stall: Duration::from_secs(3_600),
                cancel: &cancel,
                pulse: &pulse,
                budget: StageBudgetLimits::default(),
            });

        assert_eq!(result.outcome, StageOutcome::Ok);
        assert_eq!(result.usage, usage);
        assert_eq!(result.error, None);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.first().map(String::as_str), Some("faça algo"));
        let warnings: Vec<&String> = sent
            .iter()
            .filter(|message| message.contains("limite da etapa"))
            .collect();
        assert_eq!(warnings.len(), 1, "sent: {sent:?}");
        assert!(
            warnings[0].contains("Faltam")
                && warnings[0].contains("salve o progresso")
                && warnings[0].contains("rode apenas os testes direcionados"),
            "{}",
            warnings[0]
        );
        assert_eq!(
            launched.lock().unwrap().as_slice(),
            &[(Provider::Claude, None)]
        );
        assert_eq!(
            *shutdowns.lock().unwrap(),
            1,
            "a completed turn must close stdin and reap the child exactly once"
        );
    }

    #[test]
    fn interactive_mode_records_open_tools_when_it_stalls() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox {
            bin_dir: tmp.path().join("bin"),
        };
        let clock = Arc::new(FakeClock::new());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let session = FakeInteractiveSession {
            events: VecDeque::from([InteractiveEvent::ToolStarted {
                id: "t1".to_string(),
                name: "bash".to_string(),
            }]),
            sent,
            usage: Usage::default(),
            open_tools: Vec::new(),
            clock: clock.clone(),
            advance_ms: 60_000,
            stall_when_empty: true,
            cancelled: false,
            shutdowns: Arc::new(Mutex::new(0u32)),
        };
        let launcher = FakeInteractiveLauncher {
            session: Some(Box::new(session)),
            launched: Arc::new(Mutex::new(Vec::new())),
        };

        let mut stage = wrc_workflow(1).stages[0].clone();
        stage.provider = Some(Provider::Claude);
        let cancel = AtomicBool::new(false);
        let pulse = |_active: bool| {};
        let log_path = tmp.path().join("interactive-stall.log");
        let result = ProcessStageRunner::new(&sb, &clock)
            .with_execution_mode(ExecutionMode::Interactive)
            .with_interactive_launcher(Box::new(launcher))
            .run(StageRequest {
                run_id: "20261125-000000-tst0",
                cycle: 1,
                exec_seq: 1,
                stage: &stage,
                command_override: None,
                choice: Some(ModelChoice {
                    provider: Provider::Claude,
                    model: None,
                }),
                workspace: ws.path(),
                prompt: "faça algo",
                diff_only_active: false,
                log_path: &log_path,
                limits: Limits {
                    timeout: Duration::from_secs(3_600),
                    stall: Duration::from_secs(60),
                },
                tool_stall: Duration::from_secs(200),
                cancel: &cancel,
                pulse: &pulse,
                budget: StageBudgetLimits::default(),
            });

        assert_eq!(result.outcome, StageOutcome::Stalled);
        let stop = result
            .stop
            .expect("a stalled interactive stage records a stop");
        assert_eq!(stop.running_tools, Some(vec!["bash".to_string()]));
        assert_eq!(stop.limit, Some(StopLimit::ToolStall));
        assert!(stop.silent_ms >= 200_000, "silent_ms {}", stop.silent_ms);
        assert!(
            stop.last_output_at_ms.is_some(),
            "an event was streamed before the stall"
        );
    }

    #[test]
    fn interactive_mode_stall_without_events_keeps_output_unset_for_fallback() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox {
            bin_dir: tmp.path().join("bin"),
        };
        let clock = Arc::new(FakeClock::new());
        let session = FakeInteractiveSession {
            events: VecDeque::new(),
            sent: Arc::new(Mutex::new(Vec::new())),
            usage: Usage::default(),
            open_tools: Vec::new(),
            clock: clock.clone(),
            advance_ms: 60_000,
            stall_when_empty: true,
            cancelled: false,
            shutdowns: Arc::new(Mutex::new(0u32)),
        };
        let launcher = FakeInteractiveLauncher {
            session: Some(Box::new(session)),
            launched: Arc::new(Mutex::new(Vec::new())),
        };

        let mut stage = wrc_workflow(1).stages[0].clone();
        stage.provider = Some(Provider::Claude);
        let cancel = AtomicBool::new(false);
        let pulse = |_active: bool| {};
        let log_path = tmp.path().join("interactive-silent-stall.log");
        let result = ProcessStageRunner::new(&sb, &clock)
            .with_execution_mode(ExecutionMode::Interactive)
            .with_interactive_launcher(Box::new(launcher))
            .run(StageRequest {
                run_id: "20261125-000000-tst0",
                cycle: 1,
                exec_seq: 1,
                stage: &stage,
                command_override: None,
                choice: Some(ModelChoice {
                    provider: Provider::Claude,
                    model: None,
                }),
                workspace: ws.path(),
                prompt: "faça algo",
                diff_only_active: false,
                log_path: &log_path,
                limits: Limits {
                    timeout: Duration::from_secs(3_600),
                    stall: Duration::from_secs(60),
                },
                tool_stall: Duration::from_secs(200),
                cancel: &cancel,
                pulse: &pulse,
                budget: StageBudgetLimits::default(),
            });

        assert_eq!(result.outcome, StageOutcome::Stalled);
        let stop = result
            .stop
            .as_ref()
            .expect("a stalled interactive stage records a stop");
        assert_eq!(
            stop.last_output_at_ms, None,
            "a CLI that never streamed an event has no output timestamp"
        );
        assert!(stop.silent_ms >= 60_000, "silent_ms {}", stop.silent_ms);
        assert!(
            should_trigger_fallback(&result),
            "a silent interactive stall must allow fallback"
        );
    }

    #[test]
    fn interactive_mode_extends_the_deadline_with_streamed_progress() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let sb = PassthroughSandbox {
            bin_dir: tmp.path().join("bin"),
        };
        let clock = Arc::new(FakeClock::new());
        let usage = Usage {
            turns: Some(1),
            input_tokens: Some(10),
            output_tokens: Some(2),
            cache_read_tokens: None,
            cost_usd: None,
        };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdowns = Arc::new(Mutex::new(0u32));
        let mut events: VecDeque<InteractiveEvent> = (1..=12)
            .map(|i| InteractiveEvent::Activity {
                event: format!("step {i}"),
            })
            .collect();
        events.push_back(InteractiveEvent::UsageUpdated(usage.clone()));
        events.push_back(InteractiveEvent::TurnComplete {
            usage: usage.clone(),
            error: None,
        });
        let session = FakeInteractiveSession {
            events,
            sent: sent.clone(),
            usage: usage.clone(),
            open_tools: Vec::new(),
            clock: clock.clone(),
            advance_ms: 60_000,
            stall_when_empty: false,
            cancelled: false,
            shutdowns: shutdowns.clone(),
        };
        let launcher = FakeInteractiveLauncher {
            session: Some(Box::new(session)),
            launched: Arc::new(Mutex::new(Vec::new())),
        };

        let mut stage = wrc_workflow(1).stages[0].clone();
        stage.provider = Some(Provider::Claude);
        let cancel = AtomicBool::new(false);
        let pulse = |_active: bool| {};
        let log_path = tmp.path().join("interactive-budget.log");
        let mut budget = ToolTimeoutBudget::new(Duration::from_secs(900), Duration::from_secs(300));
        let result = ProcessStageRunner::new(&sb, &clock)
            .with_execution_mode(ExecutionMode::Interactive)
            .with_warn_before_timeout(Duration::from_secs(60))
            .with_interactive_launcher(Box::new(launcher))
            .run_with_budget(
                StageRequest {
                    run_id: "20261125-000000-tst0",
                    cycle: 1,
                    exec_seq: 1,
                    stage: &stage,
                    command_override: None,
                    choice: Some(ModelChoice {
                        provider: Provider::Claude,
                        model: None,
                    }),
                    workspace: ws.path(),
                    prompt: "faça algo",
                    diff_only_active: false,
                    log_path: &log_path,
                    limits: Limits {
                        timeout: Duration::from_secs(300),
                        stall: Duration::from_secs(3_600),
                    },
                    tool_stall: Duration::from_secs(3_600),
                    cancel: &cancel,
                    pulse: &pulse,
                    budget: StageBudgetLimits::default(),
                },
                Some(&mut budget),
            );

        assert_eq!(result.outcome, StageOutcome::Ok, "{:?}", result.error);
        assert_eq!(result.usage, usage);
        assert_eq!(
            budget.extensions_granted, 2,
            "streamed progress must slide the deadline up to the cap"
        );
        assert!(!budget.tool_active_at_timeout);
        let warnings = sent
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.contains("limite da etapa"))
            .count();
        assert_eq!(warnings, 1, "the warning is sent exactly once");
        assert_eq!(*shutdowns.lock().unwrap(), 1);
    }

    fn base_defaults() -> RoleDefaults {
        let mut defaults: RoleDefaults = BTreeMap::new();
        for role in ["worker", "reviewer", "critic"] {
            defaults.insert(
                role.to_string(),
                RoleDefault {
                    provider: Provider::Claude,
                    model: Some("haiku".to_string()),
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    ladder: Vec::new(),
                },
            );
        }
        defaults
    }

    fn ok_result() -> StageResult {
        StageResult {
            outcome: StageOutcome::Ok,
            ..StageResult::default()
        }
    }

    #[test]
    fn command_stage_pass_direct_to_done() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "cmd-only"
description = "test"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "gate"
command = "cargo test --locked"
timeout_secs = 120
on_pass = "done"
on_fail = "gate"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            assert!(req.choice.is_none());
            assert_eq!(req.limits.timeout, Duration::from_secs(120));
            assert_eq!(req.limits.stall, Duration::from_secs(120));
            ok_result()
        });

        let clock = FakeClock::new();
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.executions.len(), 1);
        assert_eq!(state.executions[0].provider, None);
        assert_eq!(
            state.executions[0].command.as_deref(),
            Some("cargo test --locked")
        );
        assert_eq!(state.executions[0].outcome, "PASS");
    }

    #[test]
    fn smoke_integration_only_is_skipped_normally_and_runs_with_smoke() {
        let tmp = TempDir::new().unwrap();
        let raw = r#"
name = "smoke-scope"
description = "test"
max_cycles = 1
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[gate.smoke]]
name = "probe"
cmd = "exit 0"
scope = "integration_only"

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#;
        let wf = parse_workflow(raw, &base_defaults()).unwrap();
        let run_dir = tmp.path().join("run");

        // A normal ticket skips integration-only smoke but records the reason.
        let ws = FakeWorkspace::new(tmp.path().join("ws-skip"));
        let mut runner = ScriptedRunner::new();
        runner.push(|_| ok_result());
        let cfg = make_config(&tmp, wf.clone());
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        let skipped = state
            .executions
            .iter()
            .find(|e| e.command.as_deref() == Some("smoke:probe"))
            .expect("smoke execution recorded");
        assert_eq!(skipped.outcome, "SKIPPED");
        assert!(skipped
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("integration_only"));
        assert!(run_dir.join("smoke-probe.log").is_file());

        // `--smoke` (integration ticket) executes it and writes the sanitized artifact.
        let ws = FakeWorkspace::new(tmp.path().join("ws-run"));
        let mut runner = ScriptedRunner::new();
        runner.push(|_| ok_result());
        let mut wf = wf;
        wf.run_smoke = true;
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        let passed = state
            .executions
            .iter()
            .find(|e| e.command.as_deref() == Some("smoke:probe"))
            .expect("smoke execution recorded");
        assert_eq!(passed.outcome, "PASS");
        let artifact = fs::read_to_string(run_dir.join("smoke-probe.log")).unwrap();
        assert!(artifact.contains("status: PASS"), "{artifact}");
        assert!(tmp
            .path()
            .join("ws-run/.tchelvis-loop/out/smoke-probe.log")
            .is_file());
    }

    #[test]
    fn command_stage_fail_then_implement_then_pass_delivers_gate_log() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "cmd-loop"
description = "test"
max_cycles = 3
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md", "gate.log"]
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "tools/validate.sh"
writes = "gate.log"
on_pass = "done"
on_fail = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        // Cycle 1: implement
        runner.push(|req| {
            fs::write(req.workspace.join("lib.rs"), "pub fn bad() {}\n").unwrap();
            ok_result()
        });
        // Cycle 1: gate fails and writes log
        runner.push(|req| {
            fs::write(req.log_path, "line 1\nerror: test_foo failed\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                error: Some("comando retornou código 1".to_string()),
                ..StageResult::default()
            }
        });
        // Cycle 2: implement receives gate.log
        runner.push(|req| {
            let in_gate = fs::read_to_string(
                req.workspace
                    .join(EXCHANGE_DIR)
                    .join(IN_DIR)
                    .join("gate.log"),
            )
            .unwrap();
            assert!(in_gate.contains("test_foo failed"), "{in_gate}");
            fs::write(req.workspace.join("lib.rs"), "pub fn good() {}\n").unwrap();
            ok_result()
        });
        // Cycle 2: gate passes
        runner.push(|req| {
            fs::write(req.log_path, "all tests ok\n").unwrap();
            ok_result()
        });

        let clock = FakeClock::new();
        let cfg = make_config(&tmp, wf);
        let run_dir = cfg.run_dir.clone();
        let state = Engine::new(cfg, ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);
        assert_eq!(state.executions.len(), 4);
        assert_eq!(state.executions[1].outcome, "FAIL");
        assert_eq!(state.executions[3].outcome, "PASS");
        assert!(run_dir.join("c1-gate.log").is_file());
        assert_eq!(
            fs::read_to_string(run_dir.join("gate.log")).unwrap(),
            "all tests ok"
        );
    }

    #[test]
    fn command_stage_fail_until_max_cycles_escalates_with_last_line() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "cmd-escalate"
description = "test"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "tools/validate.sh"
on_pass = "done"
on_fail = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("work.txt"), "attempt 1").unwrap();
            ok_result()
        });
        runner.push(|req| {
            fs::write(req.log_path, "fail 1\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(2),
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            fs::write(req.workspace.join("work.txt"), "attempt 2").unwrap();
            ok_result()
        });
        runner.push(|req| {
            fs::write(
                req.log_path,
                "detail\nfatal: assertion failed at line 42\n\n",
            )
            .unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(2),
                ..StageResult::default()
            }
        });

        let clock = FakeClock::new();
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::GateFailed));
        assert_eq!(state.summary, "fatal: assertion failed at line 42");
    }

    #[test]
    fn command_stage_truncates_utf8_safely_and_redacts_secrets() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "cmd-truncate"
description = "test"
max_cycles = 1
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "gate"
command = "tools/noisy.sh"
writes = "gate.log"
on_pass = "done"
on_fail = "gate"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            // Mix multibyte UTF-8 ("áé🚀") across 8 KiB and 56 KiB boundaries + secret token.
            let chunk = "áéíóú🚀_0123456789abcdef\n";
            let mut body = String::from("HEAD_TOKEN=ghp_1234567890abcdefghij1234567890abcdef\n");
            while body.len() < 80 * 1024 {
                body.push_str(chunk);
            }
            body.push_str("TAIL_SECRET=super-extra-secret-token-999\n");
            fs::write(req.log_path, body).unwrap();
            ok_result()
        });

        let clock = FakeClock::new();
        let cfg = make_config(&tmp, wf);
        let run_dir = cfg.run_dir.clone();
        let state = Engine::new(cfg, ws, runner, clock)
            .with_extra_secrets(vec!["super-extra-secret-token-999".to_string()])
            .run();
        assert_eq!(state.status, RunStatus::Pass);

        let gate_log = fs::read_to_string(run_dir.join("gate.log")).unwrap();
        assert!(
            gate_log.contains("[... tchelvis: saída truncada; log completo em logs/"),
            "missing truncation marker"
        );
        assert!(!gate_log.contains("ghp_1234567890"), "{gate_log}");
        assert!(
            !gate_log.contains("super-extra-secret-token-999"),
            "{gate_log}"
        );
        assert!(gate_log.contains("[REDACTED]"));
        assert!(gate_log.len() < 66 * 1024);
    }

    #[test]
    fn command_stage_violating_edits_false_restores_and_errors() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let ws_path = ws.path().to_path_buf();
        let wf = parse_workflow(
            r#"
name = "cmd-readonly"
description = "test"
max_cycles = 1
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "gate"
command = "touch dirty.txt"
on_pass = "done"
on_fail = "gate"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("dirty.txt"), "oops").unwrap();
            ok_result()
        });

        let clock = FakeClock::new();
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Error);
        assert!(!ws_path.join("dirty.txt").exists());
    }

    #[test]
    fn fallback_triggers_on_nonzero_result_error_and_silent_stall() {
        for (label, fail_result) in [
            (
                "nonzero",
                StageResult {
                    outcome: StageOutcome::NonZeroExit(1),
                    error: Some("quota exceeded".to_string()),
                    ..StageResult::default()
                },
            ),
            (
                "ok_with_error",
                StageResult {
                    outcome: StageOutcome::Ok,
                    error: Some("OAuth token revoked".to_string()),
                    ..StageResult::default()
                },
            ),
            (
                "silent_stall",
                StageResult {
                    outcome: StageOutcome::Stalled,
                    stop: Some(StopDiagnostic {
                        last_event: None,
                        last_output_at_ms: None,
                        silent_ms: 15_000,
                        cli_alive: true,
                        running_tools: None,
                        processes: vec![],
                        processes_total: 0,
                        limit: Some(StopLimit::Stall),
                        limit_secs: Some(15),
                        tool_signal: None,
                    }),
                    ..StageResult::default()
                },
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "fb"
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
fallback = ["agy:gemini-4-hydrogen"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#,
                &base_defaults(),
            )
            .unwrap();

            let mut runner = ScriptedRunner::new();
            let fail_clone = fail_result.clone();
            runner.push(move |req| {
                assert_eq!(
                    req.choice.as_ref().map(|c| c.display()),
                    Some("claude:haiku".to_string()),
                    "{label}"
                );
                fail_clone.clone()
            });
            runner.push(move |req| {
                assert_eq!(
                    req.choice.as_ref().map(|c| c.display()),
                    Some("agy:gemini-4-hydrogen".to_string()),
                    "{label}"
                );
                write_out(req.workspace, "review.md", "Resumo ok\nVERDICT: PASS\n");
                ok_result()
            });

            let clock = FakeClock::new();
            let cfg = make_config(&tmp, wf);
            let ev = RecordingEvidence::default();
            let state = Engine::new(cfg, ws, runner, clock)
                .with_evidence_recorder(ev.clone())
                .run();
            assert_eq!(state.status, RunStatus::Pass, "{label}");
            assert_eq!(state.executions.len(), 2, "{label}");
            assert_eq!(
                state.executions[1].fallback_from.as_deref(),
                Some("claude:haiku"),
                "{label}"
            );
            assert_eq!(
                *ev.0.lock().unwrap(),
                vec![
                    ("discard".into(), Provider::Claude, Some("haiku".into())),
                    (
                        "record".into(),
                        Provider::Agy,
                        Some("gemini-4-hydrogen".into())
                    ),
                ],
                "{label}"
            );
        }
    }

    #[derive(Clone)]
    struct StorePauseSink(Arc<Mutex<crate::orch::store::OrchStore>>);

    impl crate::loops::infra::InfraPauseSink for StorePauseSink {
        fn record(&self, pause: &crate::loops::infra::InfraPause, state: &RunState, now_ms: i64) {
            let latch = crate::loops::infra::PauseLatch::from_pause(
                pause,
                now_ms,
                Some(state.run_id.clone()),
            );
            let store = self.0.lock().unwrap();
            let inserted = store.record_infra_pause(&latch).unwrap();
            if inserted {
                let caller = state.caller.as_ref();
                store
                    .notify_infra_pause(
                        &latch,
                        caller.map(|c| c.terminal.as_str()),
                        caller.map(|c| c.created_ms),
                        now_ms,
                    )
                    .unwrap();
            }
        }
    }

    #[test]
    fn auth_failure_without_fallback_pauses_and_opens_a_provider_latch() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let ws_path = ws.path().to_path_buf();
        let mut wf = wrc_workflow(1);
        wf.stages.truncate(1);

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("partial.txt"), "preservar").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                error: Some("OAuth token revoked".to_string()),
                ..StageResult::default()
            }
        });
        let store = Arc::new(Mutex::new(
            crate::orch::store::OrchStore::open_in_memory().unwrap(),
        ));
        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new())
            .with_infra_pause_sink(StorePauseSink(Arc::clone(&store)))
            .run();

        assert_eq!(state.status, RunStatus::Paused);
        assert_eq!(state.failure_kind, Some(FailureKind::Infra));
        assert_eq!(
            state.executions.last().and_then(|e| e.provider),
            Some(Provider::Claude)
        );
        assert!(
            ws_path.join("partial.txt").is_file(),
            "workspace must be preserved"
        );

        let store = store.lock().unwrap();
        let latch = store
            .get_infra_pause("provider:claude")
            .unwrap()
            .expect("provider latch");
        assert_eq!(latch.provider.as_deref(), Some("claude"));
        assert_eq!(latch.sample_run_id.as_deref(), Some(state.run_id.as_str()));
        assert!(latch.reason.contains("OAuth token revoked"));
    }

    struct FixedDiskProbe(u64);

    impl DiskSpaceProbe for FixedDiskProbe {
        fn free_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(self.0)
        }
    }

    #[test]
    fn local_disk_low_pauses_before_a_fallback_and_opens_the_global_latch() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let store = Arc::new(Mutex::new(
            crate::orch::store::OrchStore::open_in_memory().unwrap(),
        ));
        let state = Engine::new(
            make_config(&tmp, wrc_workflow(1)),
            ws,
            ScriptedRunner::new(),
            FakeClock::new(),
        )
        .with_disk_guard(
            1_000,
            tmp.path().to_path_buf(),
            Arc::new(FixedDiskProbe(10)),
        )
        .with_infra_pause_sink(StorePauseSink(Arc::clone(&store)))
        .run();

        assert_eq!(state.status, RunStatus::Paused);
        assert_eq!(state.failure_kind, Some(FailureKind::Infra));
        let store = store.lock().unwrap();
        let latch = store
            .get_infra_pause("global")
            .unwrap()
            .expect("global latch");
        assert!(latch.reason.contains("DISK_LOW"));
    }

    #[test]
    fn fallback_restores_workspace_when_edits_true() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let ws_path = ws.path().to_path_buf();
        let wf = parse_workflow(
            r#"
name = "fb-restore"
description = "test"
max_cycles = 1
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
model = "haiku"
fallback = ["pi:openrouter/x"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("half_baked.rs"), "broken").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            assert!(
                !req.workspace.join("half_baked.rs").exists(),
                "workspace must be restored before fallback"
            );
            fs::write(req.workspace.join("clean.rs"), "ok").unwrap();
            ok_result()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\nVERDICT: PASS\n");
            ok_result()
        });

        let clock = FakeClock::new();
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert!(!ws_path.join("half_baked.rs").exists());
        assert!(ws_path.join("clean.rs").exists());
    }

    #[test]
    fn fallback_not_triggered_on_retry_edits_false_timeout_or_output_stall() {
        // 1. RETRY
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "no-fb-retry"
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
fallback = ["agy:gemini-4-hydrogen"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#,
                &base_defaults(),
            )
            .unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                write_out(req.workspace, "review.md", "falta teste\nVERDICT: RETRY\n");
                ok_result()
            });
            let clock = FakeClock::new();
            let state = Engine::new(make_config(&tmp, wf), ws, runner, clock).run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.executions.len(), 1);
        }

        // 2. edits = false violation
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "no-fb-edits"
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
fallback = ["agy:gemini-4-hydrogen"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#,
                &base_defaults(),
            )
            .unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("illegal.rs"), "x").unwrap();
                write_out(req.workspace, "review.md", "ok\nVERDICT: PASS\n");
                ok_result()
            });
            let clock = FakeClock::new();
            let state = Engine::new(make_config(&tmp, wf), ws, runner, clock).run();
            assert_eq!(state.status, RunStatus::Error);
            assert_eq!(state.executions.len(), 1);
        }

        // 3. TimedOut and 4. Stalled with last_output_at_ms.is_some()
        for (label, res) in [
            (
                "timeout",
                StageResult {
                    outcome: StageOutcome::TimedOut,
                    ..StageResult::default()
                },
            ),
            (
                "stall_with_output",
                StageResult {
                    outcome: StageOutcome::Stalled,
                    stop: Some(StopDiagnostic {
                        last_event: Some("text".to_string()),
                        last_output_at_ms: Some(2500),
                        silent_ms: 15_000,
                        cli_alive: true,
                        running_tools: None,
                        processes: vec![],
                        processes_total: 0,
                        limit: Some(StopLimit::Stall),
                        limit_secs: Some(15),
                        tool_signal: None,
                    }),
                    ..StageResult::default()
                },
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "no-fb-stop"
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
fallback = ["agy:gemini-4-hydrogen"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "review"
"#,
                &base_defaults(),
            )
            .unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(move |_| res.clone());
            let clock = FakeClock::new();
            let state = Engine::new(make_config(&tmp, wf), ws, runner, clock).run();
            assert_eq!(state.status, RunStatus::Escalate, "{label}");
            assert_eq!(state.executions.len(), 1, "{label}");
        }
    }

    #[test]
    fn failed_models_in_run_skips_failed_primary_in_cycle_2() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "skip-failed"
description = "test"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
model = "haiku"
fallback = ["agy:gemini-4-hydrogen"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        // Cycle 1 implement: claude fails -> agy succeeds
        runner.push(|req| {
            assert_eq!(req.choice.as_ref().unwrap().provider, Provider::Claude);
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            assert_eq!(req.choice.as_ref().unwrap().provider, Provider::Agy);
            ok_result()
        });
        // Cycle 1 review: RETRY
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ajuste\nVERDICT: RETRY\n");
            ok_result()
        });
        // Cycle 2 implement: skips claude, calls agy directly!
        runner.push(|req| {
            assert_eq!(req.choice.as_ref().unwrap().provider, Provider::Agy);
            fs::write(req.workspace.join("work.txt"), "cycle 2").unwrap();
            ok_result()
        });
        // Cycle 2 review: PASS
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\nVERDICT: PASS\n");
            ok_result()
        });

        let clock = FakeClock::new();
        let state = Engine::new(make_config(&tmp, wf), ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.executions.len(), 5);
        assert_eq!(state.executions[3].provider, Some(Provider::Agy));
        assert_eq!(state.executions[3].fallback_from, None);
    }

    #[test]
    fn escalate_switches_model_in_cycles_2_and_3_and_combines_with_fallback() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "escalate-fb"
description = "test"
max_cycles = 3
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
model = "haiku"
fallback = ["pi:openrouter/x"]
escalate = [
  { from_cycle = 2, use = "agy:gemini-4-hydrogen-medium" },
  { from_cycle = 3, use = "claude:claude-sonnet-5-5" },
]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        // Cycle 1: claude:haiku -> review RETRY
        runner.push(|req| {
            assert_eq!(
                req.choice.as_ref().unwrap().display(),
                "claude:haiku".to_string()
            );
            ok_result()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "c1\nVERDICT: RETRY\n");
            ok_result()
        });
        // Cycle 2: escalated to agy:gemini-4-hydrogen-medium -> fails -> fallback to pi:openrouter/x -> review RETRY
        runner.push(|req| {
            assert_eq!(
                req.choice.as_ref().unwrap().display(),
                "agy:gemini-4-hydrogen-medium".to_string()
            );
            StageResult {
                outcome: StageOutcome::Error,
                error: Some("503".to_string()),
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            assert_eq!(
                req.choice.as_ref().unwrap().display(),
                "pi:openrouter/x".to_string()
            );
            fs::write(req.workspace.join("work.txt"), "cycle 2").unwrap();
            ok_result()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "c2\nVERDICT: RETRY\n");
            ok_result()
        });
        // Cycle 3: escalated to claude:claude-sonnet-5-5 -> PASS
        runner.push(|req| {
            assert_eq!(
                req.choice.as_ref().unwrap().display(),
                "claude:claude-sonnet-5-5".to_string()
            );
            fs::write(req.workspace.join("work.txt"), "cycle 3").unwrap();
            ok_result()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "c3\nVERDICT: PASS\n");
            ok_result()
        });

        let clock = FakeClock::new();
        let state = Engine::new(make_config(&tmp, wf), ws, runner, clock).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.executions.len(), 7);
        assert_eq!(state.executions[0].escalated_from_cycle, None);
        assert_eq!(state.executions[2].escalated_from_cycle, Some(2));
        assert_eq!(state.executions[3].escalated_from_cycle, None);
        assert_eq!(
            state.executions[3].fallback_from.as_deref(),
            Some("agy:gemini-4-hydrogen-medium")
        );
        assert_eq!(state.executions[5].escalated_from_cycle, Some(3));
    }

    #[test]
    fn ladder_switches_model_on_cycles_two_and_three() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "ladder"
description = "test"
max_cycles = 3
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
ladder = ["claude:haiku", "agy:gemini-4-hydrogen-medium", "claude:claude-sonnet-5-5"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        for (idx, (expected, verdict)) in [
            ("claude:haiku", "RETRY"),
            ("agy:gemini-4-hydrogen-medium", "RETRY"),
            ("claude:claude-sonnet-5-5", "PASS"),
        ]
        .into_iter()
        .enumerate()
        {
            runner.push(move |req| {
                assert_eq!(req.choice.as_ref().unwrap().display(), expected);
                fs::write(req.workspace.join("work.txt"), format!("cycle {idx}")).unwrap();
                ok_result()
            });
            runner.push(move |req| {
                write_out(
                    req.workspace,
                    "review.md",
                    &format!("{verdict}\nVERDICT: {verdict}\n"),
                );
                ok_result()
            });
        }

        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.executions[0].escalated_from_cycle, None);
        assert_eq!(state.executions[2].escalated_from_cycle, Some(2));
        assert_eq!(state.executions[4].escalated_from_cycle, Some(3));
    }

    #[test]
    fn routing_notice_is_visible_in_state_and_report() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut cfg = make_config(&tmp, wrc_workflow(2));
        cfg.routing_notices = vec![RoutingNotice {
            stage_id: "implement".to_string(),
            from: "claude:haiku".to_string(),
            to: "agy:gemini".to_string(),
            consecutive_failures: 3,
            window_hours: 24,
        }];
        let mut runner = ScriptedRunner::new();
        runner.push(|_| ok_result());
        runner.push(|req| {
            write_out(req.workspace, "review.md", "PASS\n");
            ok_result()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "PASS\nVERDICT: PASS\n");
            ok_result()
        });
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.routing_notices.len(), 1);
        assert_eq!(state.routing_notices[0].stage_id, "implement");
        let report = render_report_with_secrets(&state, tmp.path(), &[]);
        assert!(report.contains("Roteamento automático"), "{report}");
        assert!(report.contains("agy:gemini"), "{report}");
    }

    #[test]
    fn passed_gates_injected_into_readonly_prompt_and_invalidated_on_edits() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "passed-gates"
description = "test"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "cargo test --quiet"
writes = "gate.log"
on_pass = "fixup"
on_fail = "implement"

[[stages]]
id = "fixup"
role = "worker"
provider = "claude"
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
edits = false
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        // Cycle 1: implement edits workspace
        runner.push(|req| {
            assert!(!req
                .prompt
                .contains("Verificações determinísticas já aprovadas"));
            fs::write(req.workspace.join("a.rs"), "pub fn v1() {}\n").unwrap();
            ok_result()
        });
        // Cycle 1: gate passes -> records passed gate
        runner.push(|req| {
            fs::write(req.log_path, "ok\n").unwrap();
            ok_result()
        });
        // Cycle 1: fixup makes NO edits -> passed_gates preserved
        runner.push(|_| ok_result());
        // Cycle 1: review (readonly) sees passed_gates -> returns RETRY
        runner.push(|req| {
            assert!(
                req.prompt
                    .contains("## Verificações determinísticas já aprovadas"),
                "expected passed_gates in review prompt: {}",
                req.prompt
            );
            assert!(req.prompt.contains("`gate`: `cargo test --quiet`"));
            write_out(req.workspace, "review.md", "retry\nVERDICT: RETRY\n");
            ok_result()
        });
        // Cycle 2: implement edits workspace
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "pub fn v2() {}\n").unwrap();
            ok_result()
        });
        // Cycle 2: gate passes
        runner.push(|req| {
            fs::write(req.log_path, "ok\n").unwrap();
            ok_result()
        });
        // Cycle 2: fixup modifies workspace -> invalidates passed_gates!
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "pub fn v3() {}\n").unwrap();
            ok_result()
        });
        // Cycle 2: review (readonly) must NOT see passed_gates after fixup modified workspace
        runner.push(|req| {
            assert!(
                !req.prompt
                    .contains("## Verificações determinísticas já aprovadas (exit 0)"),
                "passed_gates should have been invalidated after edits=true change: {}",
                req.prompt
            );
            write_out(req.workspace, "review.md", "ok\nVERDICT: PASS\n");
            ok_result()
        });

        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);
    }

    #[test]
    fn capture_command_artifact_strips_ansi_and_respects_default_and_custom_limits() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("cmd.log");

        // 1. ANSI CSI and OSC stripped, within default 16 KiB limit
        let ansi_raw = "\x1b]0;build\x07\x1b[32mCompiling\x1b[0m \x1b[1;31merror[E0001]\x1b[0m: bad\nSECRET=ghp_1234567890abcdefghij1234567890abcdef\n";
        fs::write(&log_path, ansi_raw).unwrap();
        let clean = capture_command_artifact(
            &log_path,
            "logs/cmd.log",
            DEFAULT_COMMAND_ARTIFACT_BYTES,
            &[],
        )
        .unwrap();
        assert!(!clean.contains('\x1b'));
        assert!(clean.contains("Compiling error[E0001]: bad"));
        assert!(!clean.contains("ghp_1234567890"));
        assert!(clean.contains("[REDACTED]"));

        // 2. Exceeds default 16 KiB -> truncated with 1/8 head + 7/8 tail on valid UTF-8
        let mut big = String::from("HEAD_LINE_01\n");
        let chunk = "áéíóú🚀_0123456789abcdef\n";
        while big.len() < 24 * 1024 {
            big.push_str(chunk);
        }
        big.push_str("TAIL_ERROR_LINE\n");
        fs::write(&log_path, &big).unwrap();
        let truncated_default = capture_command_artifact(
            &log_path,
            "logs/c1-01-gate.log",
            DEFAULT_COMMAND_ARTIFACT_BYTES,
            &[],
        )
        .unwrap();
        assert!(truncated_default.contains("HEAD_LINE_01"));
        assert!(truncated_default.contains("TAIL_ERROR_LINE"));
        assert!(truncated_default
            .contains("[... tchelvis: saída truncada; log completo em logs/c1-01-gate.log ...]"));
        assert!(truncated_default.len() <= DEFAULT_COMMAND_ARTIFACT_BYTES + 128);

        // 3. Custom max_output_bytes = 2048 -> 1/8 head (<= 256) + marker + 7/8 tail (<= 1792)
        let truncated_custom =
            capture_command_artifact(&log_path, "logs/custom.log", 2048, &[]).unwrap();
        let marker = "\n[... tchelvis: saída truncada; log completo em logs/custom.log ...]\n";
        let (head, tail) = truncated_custom.split_once(marker).expect("marker present");
        assert!(head.len() <= 256, "head too large: {}", head.len());
        assert!(tail.len() <= 1792, "tail too large: {}", tail.len());
        assert!(tail.contains("TAIL_ERROR_LINE"));
    }

    #[test]
    fn gate_retries_avoid_cycle_increment_and_escalate_until_exhausted() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "gate-retries"
description = "test"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
model = "haiku"
edits = true
next = "gate"
escalate = [{ from_cycle = 2, use = "claude:sonnet" }]

[[stages]]
id = "gate"
command = "cargo test"
writes = "gate.log"
gate_retries = 2
on_pass = "done"
on_fail = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        // Cycle 1, initial implement (haiku)
        runner.push(|req| {
            assert_eq!(req.choice.as_ref().unwrap().display(), "claude:haiku");
            ok_result()
        });
        // Gate fail #1 -> gate_retry = Some(1), cycle stays 1
        runner.push(|req| {
            fs::write(req.log_path, "fail 1\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                ..StageResult::default()
            }
        });
        // Local retry #1: implement still in cycle 1 (haiku, NOT escalated)
        runner.push(|req| {
            assert_eq!(req.cycle, 1);
            assert_eq!(req.choice.as_ref().unwrap().display(), "claude:haiku");
            fs::write(req.workspace.join("work.txt"), "retry 1").unwrap();
            ok_result()
        });
        // Gate fail #2 -> gate_retry = Some(2), cycle stays 1
        runner.push(|req| {
            fs::write(req.log_path, "fail 2\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(2),
                ..StageResult::default()
            }
        });
        // Local retry #2: implement still in cycle 1 (haiku, NOT escalated)
        runner.push(|req| {
            assert_eq!(req.cycle, 1);
            assert_eq!(req.choice.as_ref().unwrap().display(), "claude:haiku");
            fs::write(req.workspace.join("work.txt"), "retry 2").unwrap();
            ok_result()
        });
        // Gate fail #3 -> retries exhausted -> increments cycle to 2, gate_retry = None
        runner.push(|req| {
            fs::write(req.log_path, "fail 3\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(3),
                ..StageResult::default()
            }
        });
        // Cycle 2: implement now escalated to sonnet!
        runner.push(|req| {
            assert_eq!(req.cycle, 2);
            assert_eq!(req.choice.as_ref().unwrap().display(), "claude:sonnet");
            fs::write(req.workspace.join("work.txt"), "cycle 2").unwrap();
            ok_result()
        });
        // Gate passes -> resets counter and finishes
        runner.push(|req| {
            fs::write(req.log_path, "all good\n").unwrap();
            ok_result()
        });

        let cfg = make_config(&tmp, wf);
        let run_dir = cfg.run_dir.clone();
        let state = Engine::new(cfg, ws, runner, FakeClock::new())
            .with_rework_metrics(ReworkMetrics {
                cache_hits: 4,
                cache_misses: 1,
                cold_builds: 1,
                resume_chain_depth: 2,
                ..ReworkMetrics::default()
            })
            .run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);
        assert_eq!(state.rework.command_stage_reruns, 3);
        assert_eq!(state.rework.cycle_retries, 1);
        assert_eq!(state.rework.cache_hits, 4);
        assert_eq!(state.rework.cache_misses, 1);
        assert_eq!(state.rework.cold_builds, 1);
        assert_eq!(state.rework.resume_chain_depth, 2);
        assert!(run_dir.join("c1-g1-gate.log").is_file());
        assert!(run_dir.join("c1-g2-gate.log").is_file());
        assert!(run_dir.join("c1-gate.log").is_file());
        assert!(run_dir.join("c2-gate.log").is_file());
        assert_eq!(state.executions[1].gate_retry, Some(1));
        assert_eq!(state.executions[3].gate_retry, Some(2));
        assert_eq!(state.executions[5].gate_retry, None);
        assert_eq!(state.executions[7].gate_retry, None);
    }

    #[test]
    fn usage_dir_writes_md_and_json_across_all_final_statuses() {
        for (idx, expected_status) in [
            RunStatus::Pass,
            RunStatus::Escalate,
            RunStatus::Error,
            RunStatus::Cancelled,
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "usage-outcomes"
description = "test"
max_cycles = 1
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "gate"
command = "cargo test"
on_pass = "done"
on_fail = "gate"
"#,
                &base_defaults(),
            )
            .unwrap();

            let mut runner = ScriptedRunner::new();
            let outcome = match expected_status {
                RunStatus::Pass => StageOutcome::Ok,
                RunStatus::Escalate => StageOutcome::NonZeroExit(1),
                RunStatus::Error => StageOutcome::Error,
                RunStatus::Cancelled => StageOutcome::Cancelled,
                RunStatus::Running | RunStatus::Paused => unreachable!(),
            };
            runner.push(move |_| StageResult {
                outcome,
                ..StageResult::default()
            });

            let mut cfg = make_config(&tmp, wf);
            cfg.run_id = format!("20261201-15000{idx}-abcd");
            let usage_dir = tmp.path().join("loop-usage");
            cfg.usage_dir = Some(usage_dir.clone());
            let run_id = cfg.run_id.clone();

            let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, expected_status);
            assert!(usage_dir.join(format!("{run_id}.md")).is_file());
            assert!(usage_dir.join(format!("{run_id}.json")).is_file());
        }
    }

    #[test]
    fn gate_fail_fast_stops_at_first_failure() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "fail-fast-gate"
max_cycles = 1
[[stages]]
id = "gate"
checks = ["check1", "check2", "check3"]
gate_mode = "fail_fast"
on_pass = "done"
on_fail = "gate"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            assert_eq!(req.command_override, Some("check1"));
            StageResult {
                outcome: StageOutcome::Ok,
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            assert_eq!(req.command_override, Some("check2"));
            StageResult {
                outcome: StageOutcome::NonZeroExit(2),
                ..StageResult::default()
            }
        });
        // check3 must NOT be called in fail_fast mode

        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.executions.len(), 2);
        assert_eq!(state.executions[0].outcome, "PASS");
        assert_eq!(state.executions[1].outcome, "FAIL");
    }

    #[test]
    fn gate_collect_all_runs_all_and_writes_sanitized_report() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "collect-all-gate"
max_cycles = 1
[[stages]]
id = "gate"
checks = ["check1", "check2", "check3"]
gate_mode = "collect_all"
writes = "checks.log"
on_pass = "done"
on_fail = "gate"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            assert_eq!(req.command_override, Some("check1"));
            fs::write(req.log_path, "\x1b[32mok1\x1b[0m\n").unwrap();
            StageResult {
                outcome: StageOutcome::Ok,
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            assert_eq!(req.command_override, Some("check2"));
            fs::write(req.log_path, "\x1b[31merr2\x1b[0m\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            assert_eq!(req.command_override, Some("check3"));
            fs::write(req.log_path, "ok3\n").unwrap();
            StageResult {
                outcome: StageOutcome::Ok,
                ..StageResult::default()
            }
        });

        let cfg = make_config(&tmp, wf);
        let run_dir = cfg.run_dir.clone();
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.executions.len(), 3);

        let report = fs::read_to_string(run_dir.join("checks.log")).unwrap();
        assert!(!report.contains("\x1b["));
        assert!(report.contains("=== [PASS] check1 ===\nok1"));
        assert!(report.contains("=== [FAIL exit 1] check2 ===\nerr2"));
        assert!(report.contains("=== [PASS] check3 ===\nok3"));
    }

    #[test]
    fn gate_expect_fail_passes_on_nonzero_and_escalates_on_zero() {
        // 1. expect_fail = true passes on non-zero exit
        let tmp1 = TempDir::new().unwrap();
        let ws1 = FakeWorkspace::new(tmp1.path().join("ws"));
        let wf1 = parse_workflow(
            r#"
name = "expect-fail-ok"
max_cycles = 2
[[stages]]
id = "repro"
checks = ["cargo test bug_repro"]
expect_fail = true
on_pass = "done"
on_fail = "repro"
"#,
            &base_defaults(),
        )
        .unwrap();
        let mut runner1 = ScriptedRunner::new();
        runner1.push(|_| StageResult {
            outcome: StageOutcome::NonZeroExit(101),
            ..StageResult::default()
        });
        let state1 = Engine::new(make_config(&tmp1, wf1), ws1, runner1, FakeClock::new()).run();
        assert_eq!(state1.status, RunStatus::Pass);
        assert_eq!(state1.executions[0].outcome, "PASS");

        // 2. expect_fail = true fails when command returns 0, consuming max_cycles -> Escalate
        let tmp2 = TempDir::new().unwrap();
        let ws2 = FakeWorkspace::new(tmp2.path().join("ws"));
        let wf2 = parse_workflow(
            r#"
name = "expect-fail-zero"
max_cycles = 2
[[stages]]
id = "repro"
checks = ["cargo test bug_repro"]
expect_fail = true
on_pass = "done"
on_fail = "repro"
"#,
            &base_defaults(),
        )
        .unwrap();
        let mut runner2 = ScriptedRunner::new();
        runner2.push(|_| StageResult {
            outcome: StageOutcome::Ok,
            ..StageResult::default()
        });
        runner2.push(|_| StageResult {
            outcome: StageOutcome::Ok,
            ..StageResult::default()
        });
        let state2 = Engine::new(make_config(&tmp2, wf2), ws2, runner2, FakeClock::new()).run();
        assert_eq!(state2.status, RunStatus::Escalate);
        assert_eq!(state2.current_cycle, 2);
        assert_eq!(state2.executions.len(), 2);
        assert_eq!(state2.executions[0].outcome, "FAIL");
        assert_eq!(state2.executions[1].outcome, "FAIL");
    }

    #[test]
    fn gate_checks_populates_full_passed_gate_and_clears_on_edits() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "checks-passed-gates"
max_cycles = 2
[[stages]]
id = "gate"
checks = ["cargo test --test foo"]
on_pass = "review"
on_fail = "fixup"

[[stages]]
id = "review"
role = "reviewer"
edits = false
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "fixup"

[[stages]]
id = "fixup"
role = "worker"
edits = true
next = "review"
"#,
            &base_defaults(),
        )
        .unwrap();

        let mut runner = ScriptedRunner::new();
        // Cycle 1: gate passes with test summary
        runner.push(|req| {
            fs::write(
                req.log_path,
                "running 7 tests\ntest result: ok. 7 passed; 0 failed; 0 ignored\n",
            )
            .unwrap();
            StageResult {
                outcome: StageOutcome::Ok,
                ..StageResult::default()
            }
        });
        // Cycle 1: review sees full PassedGate (command + exit 0 + summary), returns RETRY
        runner.push(|req| {
            assert!(
                req.prompt.contains("`cargo test --test foo` (exit 0)"),
                "prompt missing passed gate command/status: {}",
                req.prompt
            );
            assert!(
                req.prompt
                    .contains("test result: ok. 7 passed; 0 failed; 0 ignored"),
                "prompt missing passed gate summary: {}",
                req.prompt
            );
            let out = req.workspace.join(".tchelvis-loop/out/review.md");
            fs::write(out, "needs fix\nVERDICT: RETRY\n").unwrap();
            StageResult::default()
        });
        // Cycle 2: fixup modifies workspace -> invalidates passed_gates
        runner.push(|req| {
            fs::write(req.workspace.join("changed.txt"), "v2").unwrap();
            StageResult::default()
        });
        // Cycle 2: review must NOT see passed_gates
        runner.push(|req| {
            assert!(
                !req.prompt
                    .contains("Verificações determinísticas já aprovadas"),
                "passed_gates should be cleared after edits=true change: {}",
                req.prompt
            );
            let out = req.workspace.join(".tchelvis-loop/out/review.md");
            fs::write(out, "ok\nVERDICT: PASS\n").unwrap();
            StageResult::default()
        });

        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
    }

    #[test]
    fn commit_on_pass_skips_publish_on_failure_and_publishes_on_pass() {
        let raw_wf = r#"
name = "worker-only"
max_cycles = 1
commit_on_pass = true

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md", "gate.log"]
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "true"
writes = "gate.log"
on_pass = "done"
on_fail = "implement"
"#;

        // 1. Failing run with workspace changes -> must NOT publish branch when commit_on_pass=true
        let tmp_fail = TempDir::new().unwrap();
        let ws_fail = FakeWorkspace::new(tmp_fail.path().join("ws"));
        let wf_fail = parse_workflow(raw_wf, &base_defaults()).unwrap();
        assert!(wf_fail.commit_on_pass);
        let mut runner_fail = ScriptedRunner::new();
        runner_fail.push(|req| {
            fs::write(req.workspace.join("a.txt"), "dirty").unwrap();
            StageResult::default()
        });
        runner_fail.push(|_| StageResult {
            outcome: StageOutcome::NonZeroExit(1),
            ..StageResult::default()
        });
        let state_fail = Engine::new(
            make_config(&tmp_fail, wf_fail),
            ws_fail,
            runner_fail,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state_fail.status, RunStatus::Escalate);
        assert!(
            state_fail.branch.is_none(),
            "branch must not be published on non-PASS when commit_on_pass=true, got {:?}",
            state_fail.branch
        );
        assert!(!state_fail.files.is_empty());

        // 2. Passing run with workspace changes -> MUST publish branch
        let tmp_pass = TempDir::new().unwrap();
        let ws_pass = FakeWorkspace::new(tmp_pass.path().join("ws"));
        let wf_pass = parse_workflow(raw_wf, &base_defaults()).unwrap();
        let mut runner_pass = ScriptedRunner::new();
        runner_pass.push(|req| {
            fs::write(req.workspace.join("a.txt"), "good").unwrap();
            StageResult::default()
        });
        runner_pass.push(|_| StageResult {
            outcome: StageOutcome::Ok,
            ..StageResult::default()
        });
        let state_pass = Engine::new(
            make_config(&tmp_pass, wf_pass),
            ws_pass,
            runner_pass,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state_pass.status, RunStatus::Pass);
        assert!(
            state_pass.branch.is_some(),
            "branch must be published on PASS when commit_on_pass=true"
        );
    }

    #[test]
    fn engine_with_resume_starts_at_requested_cycle_and_stage_and_injects_resume_md() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        let wf = wrc_workflow(3);
        let config = make_config(&tmp, wf);
        fs::create_dir_all(&config.run_dir).unwrap();
        fs::write(
            config.run_dir.join("resume.md"),
            "## Contexto de Retomada\nContinuar do ciclo 2 na etapa review.\n",
        )
        .unwrap();

        // Starts directly at `review` in cycle 2 (skipping `implement`) and sees `resume.md`.
        runner.push(|req| {
            assert_eq!(req.stage.id, "review");
            assert_eq!(req.cycle, 2);
            assert!(
                req.prompt.contains("resume.md"),
                "prompt should list resume.md: {}",
                req.prompt
            );
            let copied_resume = req.workspace.join(".tchelvis-loop/in/resume.md");
            assert!(
                copied_resume.is_file(),
                "resume.md should be copied to .tchelvis-loop/in/resume.md"
            );
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        // Then transitions to `audit` in cycle 2 and passes.
        runner.push(|req| {
            assert_eq!(req.stage.id, "audit");
            assert_eq!(req.cycle, 2);
            write_out(req.workspace, "critic.md", "VERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(config, ws, runner, FakeClock::new())
            .with_resume(
                2,
                Some("review".to_string()),
                "20261201-100000-prev".to_string(),
                Some("loop/parent-branch".to_string()),
            )
            .run();

        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);
        assert_eq!(state.resumed_from.as_deref(), Some("20261201-100000-prev"));
        assert_eq!(state.executions.len(), 2);
        assert_eq!(state.executions[0].stage_id, "review");
        assert_eq!(state.executions[0].cycle, 2);
        assert_eq!(state.executions[1].stage_id, "audit");
        assert_eq!(state.executions[1].cycle, 2);
    }

    #[test]
    fn engine_with_resume_preserves_parent_branch_when_no_new_edits() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        let wf = wrc_workflow(3);
        let config = make_config(&tmp, wf);

        // Only `audit` runs (no workspace edits), passes immediately.
        runner.push(|req| {
            assert_eq!(req.stage.id, "audit");
            assert_eq!(req.cycle, 2);
            write_out(req.workspace, "critic.md", "VERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(config, ws, runner, FakeClock::new())
            .with_resume(
                2,
                Some("audit".to_string()),
                "20261201-100000-prev".to_string(),
                Some("loop/parent-branch".to_string()),
            )
            .run();

        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.branch.as_deref(), Some("loop/parent-branch"));
        assert_eq!(state.resumed_from.as_deref(), Some("20261201-100000-prev"));
    }

    #[test]
    fn verdict_escalate_stops_immediately_without_burning_cycles() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "pub fn a() {}\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(
                req.workspace,
                "critic.md",
                "Spec contradiz contrato em disk.\nVERDICT: ESCALATE\n",
            );
            StageResult::default()
        });

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::ReviewRejected));
        assert_eq!(state.current_cycle, 1);
        assert_eq!(state.summary, "Spec contradiz contrato em disk.");
        assert!(state.reason.as_deref().unwrap_or("").contains("ESCALATE"));
        assert_eq!(state.executions.len(), 3);
        assert_eq!(
            state.executions[2].verdict,
            Some(crate::loops::verdict::Verdict::Escalate)
        );
    }

    #[test]
    fn scope_violation_escalates_before_reviewer_runs() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        runner.push(|req| {
            fs::write(req.workspace.join("allowed.rs"), "ok\n").unwrap();
            fs::write(req.workspace.join("outside.rs"), "nope\n").unwrap();
            StageResult::default()
        });

        let mut cfg = make_config(&tmp, wrc_workflow(3));
        cfg.allowed_files = vec!["allowed.rs".to_string()];
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::ScopeViolation));
        assert_eq!(state.executions.len(), 1);
        assert_eq!(state.executions[0].outcome, "SCOPE_VIOLATION");
        assert!(state.reason.as_deref().unwrap_or("").contains("outside.rs"));
        let detail = state.scope_violation.as_ref().expect("scope detail");
        assert_eq!(detail.violations, vec!["outside.rs".to_string()]);
        assert!(detail.stat.contains("outside.rs"), "{}", detail.stat);
        assert!(
            detail.diff_excerpt.contains("tree-"),
            "{}",
            detail.diff_excerpt
        );
        assert!(
            detail.suggestion.contains("files:"),
            "{}",
            detail.suggestion
        );
        assert!(detail.suggestion.contains("outside.rs"));
        let reason = state.reason.as_deref().unwrap_or("");
        assert!(reason.contains("--stat"), "{reason}");
        assert!(reason.contains("files:"), "{reason}");

        assert_eq!(
            find_scope_violations(
                &["src/a.rs".to_string(), ".gitattributes".to_string()],
                &["src/".to_string(), ".gitattributes".to_string()],
            ),
            vec![".gitattributes".to_string()]
        );
    }

    #[test]
    fn scope_globs_match_nested_paths_and_keep_git_metadata_blocked() {
        let allowed = vec![
            "src/**/mod_*.rs".to_string(),
            "assets/**".to_string(),
            "docs/*.md".to_string(),
        ];
        assert!(find_scope_violations(
            &[
                "src/ui/mod_hud.rs".to_string(),
                "src/mod_root.rs".to_string(),
                "assets/sprites/hero.png".to_string(),
                "docs/readme.md".to_string(),
            ],
            &allowed,
        )
        .is_empty());
        assert_eq!(
            find_scope_violations(
                &[
                    "Cargo.toml".to_string(),
                    "docs/nested/readme.md".to_string(),
                ],
                &allowed,
            ),
            vec![
                "Cargo.toml".to_string(),
                "docs/nested/readme.md".to_string()
            ]
        );
        assert_eq!(
            find_scope_violations(
                &[
                    ".gitattributes".to_string(),
                    "crates/ui/.gitmodules".to_string(),
                    "src/ui/mod_ok.rs".to_string(),
                ],
                &["**".to_string()],
            ),
            vec![
                ".gitattributes".to_string(),
                "crates/ui/.gitmodules".to_string()
            ]
        );
    }

    #[test]
    fn scope_ignore_skips_matching_sidecars_but_keeps_security_and_scope_checks() {
        let changed = vec![
            "game/presentation/hud/combat_hud.gd".to_string(),
            "game/presentation/hud/combat_hud.gd.uid".to_string(),
            "game/other.gd".to_string(),
            ".gitattributes".to_string(),
        ];
        let allowed = vec!["game/presentation/hud/combat_hud.gd".to_string()];
        let ignore = vec!["**/*.gd.uid".to_string(), ".gitattributes".to_string()];
        assert_eq!(
            find_scope_violations_with_ignore(&changed, &allowed, &ignore),
            vec!["game/other.gd".to_string(), ".gitattributes".to_string()]
        );
        assert!(find_scope_violations_with_ignore(&changed, &[], &ignore).is_empty());
    }

    #[test]
    fn scope_globs_support_question_marks_and_classes() {
        assert!(find_scope_violations(
            &["src/a1.rs".to_string(), "src/b2.rs".to_string()],
            &["src/[ab]?.rs".to_string()],
        )
        .is_empty());
        assert_eq!(
            find_scope_violations(&["src/c3.rs".to_string()], &["src/[ab]?.rs".to_string()]),
            vec!["src/c3.rs".to_string()]
        );
    }

    #[test]
    fn file_pattern_overlap_detects_parallel_scope_conflicts() {
        assert!(patterns_may_overlap("src/**", "src/ui/mod_hud.rs"));
        assert!(patterns_may_overlap("src/**/mod_*.rs", "src/mod_hud.rs"));
        assert!(patterns_may_overlap("src/a*", "src/*b"));
        assert!(!patterns_may_overlap("src/**", "assets/**"));
        assert!(!patterns_may_overlap("src/*.rs", "src/ui/*.rs"));
    }

    #[test]
    fn repeated_identical_gate_failure_escalates_on_second_failure() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        let mut defaults: RoleDefaults = BTreeMap::new();
        defaults.insert(
            "worker".to_string(),
            RoleDefault {
                provider: Provider::Claude,
                model: None,
                fallback: Vec::new(),
                escalate: Vec::new(),
                ladder: Vec::new(),
            },
        );
        let raw = r#"
name = "gate-repeat"
description = "test"
max_cycles = 5

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md", "gate.log"]
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "cargo test"
writes = "gate.log"
on_pass = "done"
on_fail = "implement"
"#;
        let wf = parse_workflow(raw, &defaults).unwrap();

        // Cycle 1: worker edits, gate fails
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v1\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            fs::write(req.log_path, "error[E0308]: mismatched types\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                ..StageResult::default()
            }
        });
        // Cycle 2: worker edits something else, gate fails with exact same signature
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v2\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            fs::write(req.log_path, "error[E0308]: mismatched types\n").unwrap();
            StageResult {
                outcome: StageOutcome::NonZeroExit(1),
                ..StageResult::default()
            }
        });

        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::GateFailed));
        assert_eq!(state.current_cycle, 2);
        assert!(state
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("2 vezes consecutivas"));
    }

    #[test]
    fn domain_skills_and_retry_micro_block_injected_selectively() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        // Cycle 1: worker (no retry block, gets domain skill), reviewer (no domain skill), critic (RETRY)
        runner.push(|req| {
            assert!(!req.prompt.contains("Protocolo de Retry"));
            assert!(req.prompt.contains("domain-godot-shaders.md"));
            assert!(req
                .workspace
                .join(EXCHANGE_DIR)
                .join(IN_DIR)
                .join("domain-godot-shaders.md")
                .is_file());
            fs::write(req.workspace.join("a.rs"), "v1\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            assert!(!req.prompt.contains("domain-godot-shaders.md"));
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(
                req.workspace,
                "critic.md",
                "Falta edge case.\nVERDICT: RETRY\n",
            );
            StageResult::default()
        });
        // Cycle 2: worker gets retry micro-block + domain skill
        runner.push(|req| {
            assert!(req.prompt.contains("Protocolo de Retry"));
            assert!(req.prompt.contains("domain-godot-shaders.md"));
            fs::write(req.workspace.join("a.rs"), "v2\n").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok\n");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "Tudo certo.\nVERDICT: PASS\n");
            StageResult::default()
        });

        let mut cfg = make_config(&tmp, wrc_workflow(3));
        cfg.domain_skills.insert(
            "domain-godot-shaders.md".to_string(),
            "# Godot Shaders\nUse canvas_item.\n".to_string(),
        );
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass);
        assert_eq!(state.current_cycle, 2);
    }

    #[test]
    fn expected_build_widens_the_tool_budget_and_the_prompt() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let runner = BudgetProbeRunner {
            seen: Arc::clone(&seen),
            extensions: 2,
            tool_active: true,
        };
        let state = Engine::new(
            make_config(&tmp, wrc_workflow(1)),
            ws,
            runner,
            FakeClock::new(),
        )
        .with_expected_build_secs(Some(900))
        .run();

        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::ToolTimeout));
        assert_eq!(state.executions[0].tool_extensions, Some(2));

        let seen = seen.lock().unwrap();
        let (model_timeout_ms, cap_ms, prompt) = &seen[0];
        assert_eq!(*model_timeout_ms, 60_000);
        assert_eq!(*cap_ms, 900_000);
        assert!(prompt.contains("## Orçamento da etapa"), "{prompt}");
        assert!(prompt.contains("`model_timeout`: 1m (60s)"), "{prompt}");
        assert!(
            prompt.contains("`tool_timeout_cap`: 15m (900s)"),
            "{prompt}"
        );
        assert!(prompt.contains("`expected_build`: 15m (900s)"), "{prompt}");
    }
    struct DiffOnlyWorkspace {
        root: PathBuf,
        diff_text: String,
        stat_text: String,
        snapshot_calls: Arc<Mutex<usize>>,
    }

    impl DiffOnlyWorkspace {
        fn new(root: PathBuf, diff_text: String) -> Self {
            fs::create_dir_all(&root).unwrap();
            Self {
                root,
                diff_text,
                stat_text: " src/lib.rs | 3 ++-\n".to_string(),
                snapshot_calls: Arc::new(Mutex::new(0)),
            }
        }
    }

    impl Workspace for DiffOnlyWorkspace {
        fn snapshot(&mut self) -> Result<String> {
            *self.snapshot_calls.lock().unwrap() += 1;
            Ok("tree-0".to_string())
        }

        fn restore(&mut self, _tree: &str) -> Result<()> {
            Ok(())
        }

        fn diff(&self, _tree: &str) -> Result<String> {
            Ok(self.diff_text.clone())
        }

        fn diff_with_context(&self, _tree: &str, _context_lines: u32) -> Result<String> {
            Ok(self.diff_text.clone())
        }

        fn diff_stat_all(&self, _tree: &str) -> Result<String> {
            Ok(self.stat_text.clone())
        }

        fn changed_files(&self, _tree: &str) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn publish(&mut self, _tree: &str, _message: &str) -> Result<()> {
            Ok(())
        }

        fn path(&self) -> &Path {
            &self.root
        }
    }

    fn diff_only_defaults() -> RoleDefaults {
        let mut defaults = RoleDefaults::new();
        defaults.insert(
            "reviewer".to_string(),
            RoleDefault {
                provider: Provider::Claude,
                model: None,
                fallback: Vec::new(),
                escalate: Vec::new(),
                ladder: Vec::new(),
            },
        );
        defaults
    }

    fn single_review_workflow(extra_stage: &str, extra_workflow: &str) -> Workflow {
        let raw = format!(
            r#"
name = "diff-only"
description = "test"
max_cycles = 3
stage_timeout_secs = 60
stall_secs = 30
max_duration_secs = 300
{extra_workflow}

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
reads = ["input.md", "current.diff"]
writes = "review.md"
diff_only = true
verdict_gate = true
on_pass = "done"
on_retry = "review"
{extra_stage}
"#
        );
        parse_workflow(&raw, &diff_only_defaults()).unwrap()
    }

    #[test]
    fn diff_only_cross_provider_fallback_claude_to_agy_rerenders_prompt_under_80k() {
        let tmp = TempDir::new().unwrap();
        let big_diff = format!("{}\n", "diff line with accents ção\n".repeat(6_000));
        assert!(big_diff.len() > 120 * 1024);
        let ws = DiffOnlyWorkspace::new(tmp.path().join("ws"), big_diff);
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let first_prompts = prompts.clone();
        let second_prompts = prompts.clone();
        let mut runner = ScriptedRunner::new();
        runner.push(move |req| {
            first_prompts.lock().unwrap().push(req.prompt.to_string());
            StageResult {
                outcome: StageOutcome::Error,
                error: Some("falha simulada no claude".to_string()),
                ..StageResult::default()
            }
        });
        runner.push(move |req| {
            second_prompts.lock().unwrap().push(req.prompt.to_string());
            StageResult {
                outcome: StageOutcome::Ok,
                response_text: Some("ok\nCONFIDENCE: HIGH\nVERDICT: PASS\n".to_string()),
                ..StageResult::default()
            }
        });
        runner.push(|req| {
            write_out(
                req.workspace,
                "review.md",
                "Revisão com ferramentas\nCONFIDENCE: HIGH\nVERDICT: PASS\n",
            );
            StageResult::default()
        });
        let wf = single_review_workflow("fallback = [\"agy:gemini-test\"]", "");
        let cfg = make_config(&tmp, wf);
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(state.executions.len(), 3, "claude, agy, tool fallback");
        assert_eq!(state.executions[1].provider, Some(Provider::Agy));
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].len() <= STDIN_DIFF_ONLY_MAX_BYTES);
        assert!(
            prompts[1].len() <= AGY_DIFF_ONLY_MAX_BYTES,
            "agy prompt = {}",
            prompts[1].len()
        );
        assert!(prompts[1].contains("[tchelvis: diff truncado]"));
        assert!(prompts[1].contains("--stat"));
    }

    #[test]
    fn diff_only_keeps_resume_md_drops_campaign_context_and_includes_prior_review_on_cycle2() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let first_prompts = prompts.clone();
        let second_prompts = prompts.clone();
        let mut runner = ScriptedRunner::new();
        runner.push(move |req| {
            first_prompts.lock().unwrap().push(req.prompt.to_string());
            StageResult {
                outcome: StageOutcome::Ok,
                response_text: Some(
                    "Revisão inicial\nCONFIDENCE: HIGH\nVERDICT: RETRY\n".to_string(),
                ),
                ..StageResult::default()
            }
        });
        runner.push(move |req| {
            second_prompts.lock().unwrap().push(req.prompt.to_string());
            StageResult {
                outcome: StageOutcome::Ok,
                response_text: Some("Revisão final\nCONFIDENCE: HIGH\nVERDICT: PASS\n".to_string()),
                ..StageResult::default()
            }
        });
        let wf = single_review_workflow("", "");
        let cfg = make_config(&tmp, wf);
        fs::create_dir_all(&cfg.run_dir).unwrap();
        fs::write(cfg.run_dir.join("resume.md"), "nota de retomada preservada").unwrap();
        fs::write(
            cfg.run_dir.join("campaign-context.md"),
            "contexto de campanha omitido",
        )
        .unwrap();
        let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(state.current_cycle, 2);
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        for prompt in prompts.iter() {
            assert!(prompt.contains("nota de retomada preservada"), "{prompt}");
            assert!(!prompt.contains("contexto de campanha omitido"), "{prompt}");
        }
        assert!(prompts[1].contains("Revisão inicial"), "{}", prompts[1]);
        assert!(prompts[1].contains("CONFIDENCE: HIGH"), "{}", prompts[1]);
    }

    #[test]
    fn diff_only_in_criticless_workflow_runs_one_tool_fallback_on_low_confidence_or_truncation() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        runner.push(|_req| StageResult {
            outcome: StageOutcome::Ok,
            response_text: Some("Revisão L1\nCONFIDENCE: LOW\nVERDICT: PASS\n".to_string()),
            ..StageResult::default()
        });
        runner.push(|req| {
            assert!(
                !req.diff_only_active,
                "segunda revisão deve usar ferramentas"
            );
            let l1 = fs::read_to_string(
                req.workspace
                    .join(EXCHANGE_DIR)
                    .join(IN_DIR)
                    .join("l1-review.md"),
            )
            .unwrap();
            assert!(l1.contains("Revisão L1"));
            write_out(
                req.workspace,
                "review.md",
                "Revisão L2\nCONFIDENCE: HIGH\nVERDICT: PASS\n",
            );
            StageResult::default()
        });
        let wf = single_review_workflow("", "");
        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(state.executions.len(), 2);
        assert_eq!(state.executions[0].confidence, Some(Confidence::Low));
        assert_eq!(state.executions[1].confidence, Some(Confidence::High));
    }

    #[test]
    fn diff_only_toolless_claude_uses_isolated_ro_temp_dir_and_skips_post_snapshot() {
        let tmp = TempDir::new().unwrap();
        let ws = DiffOnlyWorkspace::new(tmp.path().join("ws"), "diff body\n".to_string());
        let snapshots = ws.snapshot_calls.clone();
        let mut runner = ScriptedRunner::new();
        runner.push(|_req| StageResult {
            outcome: StageOutcome::Ok,
            response_text: Some("ok\nCONFIDENCE: HIGH\nVERDICT: PASS\n".to_string()),
            ..StageResult::default()
        });
        let wf = single_review_workflow("", "");
        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(*snapshots.lock().unwrap(), 1, "apenas o snapshot inicial");
        let prompts = &state.executions;
        assert_eq!(prompts.len(), 1);
        assert!(
            !tmp.path()
                .join("ws")
                .join(EXCHANGE_DIR)
                .join(IN_DIR)
                .exists(),
            "prepare_exchange deve ser omitido para claude diff_only"
        );
    }

    #[test]
    fn diff_only_tool_capable_agy_falls_back_to_out_file_if_stdout_lacks_verdict() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            write_out(
                req.workspace,
                "review.md",
                "Arquivo de saída\nCONFIDENCE: HIGH\nVERDICT: PASS\n",
            );
            StageResult {
                outcome: StageOutcome::Ok,
                response_text: Some("sem veredito no stdout".to_string()),
                ..StageResult::default()
            }
        });
        let mut wf = single_review_workflow("", "");
        wf.stages[0].provider = Some(Provider::Agy);
        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(state.summary, "Arquivo de saída");
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum AutofixTestEntry {
        File(Vec<u8>),
        Link(PathBuf),
    }

    struct AutofixTestWorkspace {
        root: PathBuf,
        base_tree: Option<String>,
        snapshots: BTreeMap<String, BTreeMap<String, AutofixTestEntry>>,
        restores: Vec<String>,
    }

    impl AutofixTestWorkspace {
        fn new(root: PathBuf) -> Self {
            fs::create_dir_all(&root).unwrap();
            Self {
                root,
                base_tree: None,
                snapshots: BTreeMap::new(),
                restores: Vec::new(),
            }
        }

        fn scan_dir(root: &Path, dir: &Path, out: &mut BTreeMap<String, AutofixTestEntry>) {
            let Ok(read_dir) = fs::read_dir(dir) else {
                return;
            };
            let mut entries: Vec<_> = read_dir.flatten().collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                if dir == root
                    && (name == std::ffi::OsStr::new(".tchelvis-loop")
                        || name == std::ffi::OsStr::new(".git"))
                {
                    continue;
                }
                let path = entry.path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    if let Ok(target) = fs::read_link(&path) {
                        out.insert(rel, AutofixTestEntry::Link(target));
                    }
                } else if meta.file_type().is_dir() {
                    Self::scan_dir(root, &path, out);
                } else if meta.file_type().is_file() {
                    out.insert(rel, AutofixTestEntry::File(fs::read(&path).unwrap()));
                }
            }
        }

        fn scan_all(&self) -> BTreeMap<String, AutofixTestEntry> {
            let mut out = BTreeMap::new();
            Self::scan_dir(&self.root, &self.root, &mut out);
            out
        }

        fn tree_id(entries: &BTreeMap<String, AutofixTestEntry>) -> String {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for (path, entry) in entries {
                path.hash(&mut hasher);
                match entry {
                    AutofixTestEntry::File(bytes) => {
                        0u8.hash(&mut hasher);
                        bytes.hash(&mut hasher);
                    }
                    AutofixTestEntry::Link(target) => {
                        1u8.hash(&mut hasher);
                        target.hash(&mut hasher);
                    }
                }
            }
            format!("tree-{:x}", hasher.finish())
        }

        fn capture(&mut self) -> String {
            let entries = self.scan_all();
            let id = Self::tree_id(&entries);
            self.snapshots.insert(id.clone(), entries);
            if self.base_tree.is_none() {
                self.base_tree = Some(id.clone());
            }
            id
        }

        fn clear_root(&self) {
            let Ok(read_dir) = fs::read_dir(&self.root) else {
                return;
            };
            for entry in read_dir.flatten() {
                let name = entry.file_name();
                if name == std::ffi::OsStr::new(".tchelvis-loop")
                    || name == std::ffi::OsStr::new(".git")
                {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }

        fn diff_maps(
            a: &BTreeMap<String, AutofixTestEntry>,
            b: &BTreeMap<String, AutofixTestEntry>,
        ) -> Vec<String> {
            let mut keys = BTreeSet::new();
            keys.extend(a.keys());
            keys.extend(b.keys());
            keys.into_iter()
                .filter(|key| a.get(*key) != b.get(*key))
                .cloned()
                .collect()
        }

        fn write(&self, rel: &str, content: &str) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
    }

    impl Workspace for AutofixTestWorkspace {
        fn snapshot(&mut self) -> Result<String> {
            Ok(self.capture())
        }

        fn restore(&mut self, tree: &str) -> Result<()> {
            self.restores.push(tree.to_string());
            let entries = self
                .snapshots
                .get(tree)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("tree inexistente: {tree}"))?;
            self.clear_root();
            for (rel, entry) in entries {
                let path = self.root.join(&rel);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                match entry {
                    AutofixTestEntry::File(bytes) => fs::write(path, bytes)?,
                    AutofixTestEntry::Link(target) => {
                        let _ = fs::remove_file(&path);
                        std::os::unix::fs::symlink(target, path)?;
                    }
                }
            }
            Ok(())
        }

        fn diff(&self, _tree: &str) -> Result<String> {
            Ok(String::new())
        }

        fn changed_files(&self, tree: &str) -> Result<Vec<String>> {
            let base = self
                .base_tree
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("base ausente"))?;
            let a = self
                .snapshots
                .get(base)
                .ok_or_else(|| anyhow::anyhow!("snapshot base ausente"))?;
            let b = self
                .snapshots
                .get(tree)
                .ok_or_else(|| anyhow::anyhow!("snapshot ausente: {tree}"))?;
            Ok(Self::diff_maps(a, b))
        }

        fn changed_files_between(&self, from: &str, to: &str) -> Result<Option<Vec<String>>> {
            let a = self
                .snapshots
                .get(from)
                .ok_or_else(|| anyhow::anyhow!("snapshot ausente: {from}"))?;
            let b = self
                .snapshots
                .get(to)
                .ok_or_else(|| anyhow::anyhow!("snapshot ausente: {to}"))?;
            Ok(Some(Self::diff_maps(a, b)))
        }

        fn publish(&mut self, _tree: &str, _message: &str) -> Result<()> {
            Ok(())
        }

        fn path(&self) -> &Path {
            &self.root
        }
    }

    #[test]
    fn autofix_filters_deleted_and_symlinks_refuses_worker_modified_autofix_sh_and_rolls_back_scope_breach(
    ) {
        let wf_raw = |autofix_line: &str, max_cycles: u32| {
            format!(
                r#"name = "autofix-test"
description = "test"
max_cycles = {max_cycles}
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md"]
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "true"
{autofix_line}
writes = "gate.log"
on_pass = "done"
on_fail = "implement"
"#
            )
        };

        // 1. Deleted files and symlinks are filtered out of changed-files.nul; a worker-modified
        //    .loops/autofix.sh is refused with a warning in the autofix log.
        {
            let tmp = TempDir::new().unwrap();
            let ws = AutofixTestWorkspace::new(tmp.path().join("ws"));
            ws.write("allowed.rs", "fn a() {}\n");
            ws.write("deleted.txt", "remove me\n");
            ws.write("link.txt", "will become a symlink\n");
            ws.write(".loops/autofix.sh", "#!/bin/sh\necho base\n");
            let wf = parse_workflow(&wf_raw("autofix = true", 2), &base_defaults()).unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("allowed.rs"), "fn a(){}\n").unwrap();
                fs::remove_file(req.workspace.join("deleted.txt")).unwrap();
                fs::remove_file(req.workspace.join("link.txt")).unwrap();
                std::os::unix::fs::symlink("allowed.rs", req.workspace.join("link.txt")).unwrap();
                fs::write(
                    req.workspace.join(".loops/autofix.sh"),
                    "#!/bin/sh\necho worker-edited\n",
                )
                .unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                let command = req.command_override.unwrap_or("");
                assert!(
                    !command.contains("sh .loops/autofix.sh"),
                    "worker-edited script must not run: {command}"
                );
                let raw =
                    fs::read(req.workspace.join(".tchelvis-loop/in/changed-files.nul")).unwrap();
                let files: Vec<String> = raw
                    .split(|byte| *byte == 0)
                    .filter(|part| !part.is_empty())
                    .map(|part| String::from_utf8_lossy(part).into_owned())
                    .collect();
                assert!(files.iter().any(|path| path == "allowed.rs"), "{files:?}");
                assert!(!files.iter().any(|path| path == "deleted.txt"), "{files:?}");
                assert!(!files.iter().any(|path| path == "link.txt"), "{files:?}");
                StageResult::default()
            });
            runner.push(|_| StageResult::default());
            let cfg = make_config(&tmp, wf);
            let run_dir = cfg.run_dir.clone();
            let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Pass);
            assert_eq!(
                state.executions.len(),
                2,
                "autofix must not add an Execution row"
            );
            let logs_dir = run_dir.join("logs");
            let autofix_log = fs::read_dir(&logs_dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with("-autofix.log"))
                })
                .expect("autofix log");
            let log_text = fs::read_to_string(autofix_log).unwrap();
            assert!(log_text.contains(".loops/autofix.sh"), "{log_text}");
            assert!(log_text.contains("recusado"), "{log_text}");
        }

        // 2. Out-of-scope autofix edits are rolled back silently (no SCOPE_VIOLATION) and logged.
        {
            let tmp = TempDir::new().unwrap();
            let ws = AutofixTestWorkspace::new(tmp.path().join("ws"));
            ws.write("allowed.rs", "base\n");
            let wf =
                parse_workflow(&wf_raw(r#"autofix = "custom-fix""#, 2), &base_defaults()).unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("allowed.rs"), "worker\n").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                fs::write(req.workspace.join("allowed.rs"), "formatted\n").unwrap();
                fs::write(req.workspace.join("outside.txt"), "rogue\n").unwrap();
                StageResult::default()
            });
            runner.push(|_| StageResult::default());
            let mut cfg = make_config(&tmp, wf);
            cfg.allowed_files = vec!["allowed.rs".to_string()];
            let run_dir = cfg.run_dir.clone();
            let ws_root = cfg.run_dir.parent().unwrap().join("ws");
            let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Pass);
            assert_eq!(state.failure_kind, None);
            assert_eq!(
                state.executions.len(),
                2,
                "autofix must not add an Execution row"
            );
            assert!(!ws_root.join("outside.txt").exists());
            assert_eq!(
                fs::read_to_string(ws_root.join("allowed.rs")).unwrap(),
                "worker\n"
            );
            let autofix_log = fs::read_dir(run_dir.join("logs"))
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with("-autofix.log"))
                })
                .expect("autofix log");
            let log_text = fs::read_to_string(autofix_log).unwrap();
            assert!(log_text.contains("fora do escopo"), "{log_text}");
            assert!(log_text.contains("revertidas"), "{log_text}");
        }

        // 3. A clean autofix updates current_tree, keeps formatted content, does not add an
        //    Execution row, and prefixes a failed gate.log.
        {
            let tmp = TempDir::new().unwrap();
            let ws = AutofixTestWorkspace::new(tmp.path().join("ws"));
            let wf =
                parse_workflow(&wf_raw(r#"autofix = "custom-fix""#, 1), &base_defaults()).unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("allowed.rs"), "fn a(){}\n").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                fs::write(req.workspace.join("allowed.rs"), "fn a() {}\n").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                fs::write(req.log_path, "boom\n").unwrap();
                StageResult {
                    outcome: StageOutcome::NonZeroExit(1),
                    ..StageResult::default()
                }
            });
            let mut cfg = make_config(&tmp, wf);
            cfg.allowed_files = vec!["allowed.rs".to_string()];
            let run_dir = cfg.run_dir.clone();
            let ws_root = cfg.run_dir.parent().unwrap().join("ws");
            let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_ne!(state.failure_kind, Some(FailureKind::ScopeViolation));
            assert_eq!(
                state.executions.len(),
                2,
                "autofix must not add an Execution row"
            );
            assert_eq!(
                fs::read_to_string(ws_root.join("allowed.rs")).unwrap(),
                "fn a() {}\n"
            );
            let gate_log = fs::read_to_string(run_dir.join("gate.log")).unwrap();
            assert!(
                gate_log
                    .starts_with("[tchelvis: autofix formatou 1 arquivo(s) antes dos checks]\n"),
                "{gate_log}"
            );
            assert!(gate_log.contains("boom"), "{gate_log}");
        }
    }
    fn lazy_critic_defaults() -> RoleDefaults {
        let mut defaults: RoleDefaults = BTreeMap::new();
        for role in ["worker", "reviewer", "critic"] {
            defaults.insert(
                role.to_string(),
                RoleDefault {
                    provider: Provider::Claude,
                    model: None,
                    fallback: Vec::new(),
                    escalate: Vec::new(),
                    ladder: Vec::new(),
                },
            );
        }
        defaults
    }

    fn lazy_critic_workflow(max_cycles: u32, when: &str) -> Workflow {
        let raw = format!(
            r#"
name = "worker-reviewer-critic"
description = "test"
max_cycles = {max_cycles}
stage_timeout_secs = 60
stall_secs = 30
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md", "review.md", "critic.md"]
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
reads = ["input.md", "current.diff"]
writes = "review.md"
diff_only = true
verdict_gate = true
on_pass = "critic"
on_retry = "implement"
on_escalate = "critic"

[[stages]]
id = "critic"
role = "critic"
reads = ["input.md", "current.diff", "review.md"]
writes = "critic.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"

[stages.when]
{when}
"#
        );
        parse_workflow(&raw, &lazy_critic_defaults()).unwrap()
    }

    fn review_response(text: &str) -> StageResult {
        StageResult {
            outcome: StageOutcome::Ok,
            response_text: Some(text.to_string()),
            ..StageResult::default()
        }
    }

    #[test]
    fn lazy_critic_skips_clean_small_diff_and_preserves_review_summary() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws")).with_diff_stats(DiffStats {
            added_lines: 10,
            deleted_lines: 2,
            non_noisy_files: 1,
            touched_paths: vec!["src/lib.rs".to_string()],
        });
        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("lib.rs"), "pub fn a() {}\n").unwrap();
            StageResult::default()
        });
        runner.push(|_| review_response("Resumo do reviewer\nCONFIDENCE: HIGH\nVERDICT: PASS\n"));
        let wf = lazy_critic_workflow(
            3,
            "on_low_confidence = true\non_truncated_diff = true\nmin_diff_lines = 400\nmin_diff_files = 10\npaths = []",
        );
        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(state.summary, "Resumo do reviewer");
        assert_eq!(state.executions.len(), 3);
        let skipped = &state.executions[2];
        assert_eq!(skipped.stage_id, "critic");
        assert_eq!(skipped.outcome, "SKIPPED");
        assert_eq!(skipped.provider, None);
        assert_eq!(skipped.model, None);
        assert_eq!(skipped.verdict, None);
        assert_eq!(skipped.error, None);
        assert_eq!(skipped.usage, Usage::default());
    }

    #[test]
    fn lazy_critic_triggers_on_low_confidence_sensitive_path_size_and_on_escalate() {
        let small = DiffStats {
            added_lines: 10,
            deleted_lines: 0,
            non_noisy_files: 1,
            touched_paths: vec!["src/lib.rs".to_string()],
        };
        let cases = [
            (
                "low_confidence",
                "on_low_confidence = true",
                small.clone(),
                "Review tardio\nCONFIDENCE: LOW\nVERDICT: PASS\n",
                Vec::new(),
            ),
            (
                "sensitive_path_rename",
                "paths = [\"config/**\"]",
                DiffStats {
                    added_lines: 0,
                    deleted_lines: 0,
                    non_noisy_files: 2,
                    touched_paths: vec!["sensitive/a.rs".to_string(), "other/b.rs".to_string()],
                },
                "Review normal\nCONFIDENCE: HIGH\nVERDICT: PASS\n",
                vec!["sensitive/**".to_string()],
            ),
            (
                "min_diff_lines",
                "min_diff_lines = 5",
                DiffStats {
                    added_lines: 3,
                    deleted_lines: 3,
                    non_noisy_files: 1,
                    touched_paths: vec!["src/lib.rs".to_string()],
                },
                "Review normal\nCONFIDENCE: HIGH\nVERDICT: PASS\n",
                Vec::new(),
            ),
            (
                "min_diff_files",
                "min_diff_files = 2",
                DiffStats {
                    added_lines: 0,
                    deleted_lines: 0,
                    non_noisy_files: 3,
                    touched_paths: vec![
                        "src/a.rs".to_string(),
                        "src/b.rs".to_string(),
                        "src/c.rs".to_string(),
                    ],
                },
                "Review normal\nCONFIDENCE: HIGH\nVERDICT: PASS\n",
                Vec::new(),
            ),
        ];

        for (name, when, stats, review_text, sensitive) in cases {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws")).with_diff_stats(stats);
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("lib.rs"), "pub fn a() {}\n").unwrap();
                StageResult::default()
            });
            runner.push(move |_| review_response(review_text));
            runner.push(|req| {
                assert_eq!(req.stage.id, "critic");
                write_out(req.workspace, "critic.md", "Auditoria ok\nVERDICT: PASS\n");
                StageResult::default()
            });
            let mut cfg = make_config(&tmp, lazy_critic_workflow(3, when));
            cfg.critic_sensitive_paths = sensitive;
            let state = Engine::new(cfg, ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Pass, "{name}: {:?}", state.reason);
            let critic = state
                .executions
                .iter()
                .find(|exec| exec.stage_id == "critic")
                .unwrap_or_else(|| panic!("{name}: critic did not run"));
            assert_eq!(critic.outcome, "PASS", "{name}: {critic:?}");
        }

        // Truncated diff-only review triggers the conditional stage even with high confidence.
        {
            let tmp = TempDir::new().unwrap();
            let big_diff = "diff body line\n".repeat(20_000);
            let ws = DiffOnlyWorkspace::new(tmp.path().join("ws"), big_diff);
            let mut runner = ScriptedRunner::new();
            runner.push(|_| StageResult::default());
            runner.push(|_| review_response("Review truncado\nCONFIDENCE: HIGH\nVERDICT: PASS\n"));
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "Auditoria ok\nVERDICT: PASS\n");
                StageResult::default()
            });
            let wf = lazy_critic_workflow(3, "on_truncated_diff = true");
            let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
            let critic = state
                .executions
                .iter()
                .find(|exec| exec.stage_id == "critic")
                .expect("critic did not run on truncated diff");
            assert_eq!(critic.outcome, "PASS");
        }

        // ESCALATE from review routes to critic and forces it even when `when` would not match.
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws")).with_diff_stats(small);
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("lib.rs"), "pub fn a() {}\n").unwrap();
                StageResult::default()
            });
            runner.push(|_| review_response("Preciso de auditoria\nVERDICT: ESCALATE\n"));
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "Auditoria ok\nVERDICT: PASS\n");
                StageResult::default()
            });
            let wf = lazy_critic_workflow(3, "min_diff_lines = 400");
            let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
            assert_eq!(state.executions.len(), 3);
            assert_eq!(state.executions[1].outcome, "ESCALATE");
            assert_eq!(
                state.executions[1].verdict,
                Some(crate::loops::verdict::Verdict::Escalate)
            );
            assert_eq!(state.executions[2].stage_id, "critic");
            assert_eq!(state.executions[2].outcome, "PASS");
        }
    }

    #[test]
    fn lazy_critic_sticky_reruns_on_cycle2_after_critic_retry_and_across_resume() {
        let small = DiffStats {
            added_lines: 10,
            deleted_lines: 0,
            non_noisy_files: 1,
            touched_paths: vec!["src/lib.rs".to_string()],
        };
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws")).with_diff_stats(small.clone());
        let mut runner = ScriptedRunner::new();
        runner.push(|req| {
            fs::write(req.workspace.join("lib.rs"), "v1\n").unwrap();
            StageResult::default()
        });
        runner.push(|_| review_response("Review c1\nCONFIDENCE: LOW\nVERDICT: PASS\n"));
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "Objeção\nVERDICT: RETRY\n");
            StageResult::default()
        });
        runner.push(|req| {
            fs::write(req.workspace.join("lib.rs"), "v2\n").unwrap();
            StageResult::default()
        });
        runner.push(|_| review_response("Review c2\nCONFIDENCE: HIGH\nVERDICT: PASS\n"));
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "Resolvido\nVERDICT: PASS\n");
            StageResult::default()
        });
        let wf = lazy_critic_workflow(3, "on_low_confidence = true\nmin_diff_lines = 400");
        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        assert_eq!(state.current_cycle, 2);
        let critic_cycle2 = state
            .executions
            .iter()
            .find(|exec| exec.stage_id == "critic" && exec.cycle == 2)
            .expect("critic must rerun on cycle 2");
        assert_eq!(critic_cycle2.outcome, "PASS");

        // Resuming with sticky_stages keeps the conditional stage forced.
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws")).with_diff_stats(small.clone());
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                write_out(
                    req.workspace,
                    "critic.md",
                    "Resumo retomado\nVERDICT: PASS\n",
                );
                StageResult::default()
            });
            let wf = lazy_critic_workflow(3, "min_diff_lines = 400");
            let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new())
                .with_resume(
                    2,
                    Some("critic".to_string()),
                    "parent-run".to_string(),
                    None,
                )
                .with_resume_continuity(vec!["critic".to_string()], false)
                .run();
            assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
            assert_eq!(state.executions.len(), 1);
            assert_eq!(state.executions[0].stage_id, "critic");
            assert_eq!(state.executions[0].outcome, "PASS");
        }

        // `force_start_stage` forces a conditional start stage even without sticky/triggers.
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws")).with_diff_stats(small);
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "Forçado\nVERDICT: PASS\n");
                StageResult::default()
            });
            let wf = lazy_critic_workflow(3, "min_diff_lines = 400");
            let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new())
                .with_resume(
                    2,
                    Some("critic".to_string()),
                    "parent-run".to_string(),
                    None,
                )
                .with_resume_continuity(Vec::new(), true)
                .run();
            assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
            assert_eq!(state.executions.len(), 1);
            assert_eq!(state.executions[0].stage_id, "critic");
            assert_eq!(state.executions[0].outcome, "PASS");
        }
    }

    #[test]
    fn no_progress_triggers_after_retry_when_worker_makes_no_edits() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let mut runner = ScriptedRunner::new();

        // Cycle 1: worker edits file, reviewer rejects with RETRY.
        runner.push(|req| {
            fs::write(req.workspace.join("a.rs"), "v1").unwrap();
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "review.md", "ok");
            StageResult::default()
        });
        runner.push(|req| {
            write_out(req.workspace, "critic.md", "fix it\nVERDICT: RETRY\n");
            StageResult::default()
        });
        // Cycle 2: worker makes NO edits -> must escalate with FailureKind::NoProgress.
        runner.push(|_| StageResult::default());

        let state = Engine::new(
            make_config(&tmp, wrc_workflow(3)),
            ws,
            runner,
            FakeClock::new(),
        )
        .run();
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::NoProgress));
        assert_eq!(state.executions.last().unwrap().outcome, "NO_PROGRESS");
        assert!(!state.rejected_trees.is_empty());
    }

    #[test]
    fn no_progress_triggers_on_tree_oscillation_and_across_resume() {
        // Case A: A -> B -> A oscillation within a single run.
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let mut runner = ScriptedRunner::new();

            // Cycle 1: state A -> RETRY
            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "state-A").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "review.md", "r1");
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "bad A\nVERDICT: RETRY\n");
                StageResult::default()
            });
            // Cycle 2: state B -> RETRY
            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "state-B").unwrap();
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "review.md", "r2");
                StageResult::default()
            });
            runner.push(|req| {
                write_out(req.workspace, "critic.md", "bad B\nVERDICT: RETRY\n");
                StageResult::default()
            });
            // Cycle 3: reverts to state A -> oscillation NO_PROGRESS!
            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "state-A").unwrap();
                StageResult::default()
            });

            let state = Engine::new(
                make_config(&tmp, wrc_workflow(4)),
                ws,
                runner,
                FakeClock::new(),
            )
            .run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(FailureKind::NoProgress));
            assert_eq!(state.executions.last().unwrap().outcome, "NO_PROGRESS");
            assert!(
                state.reason.as_deref().unwrap_or("").contains("rejeitada"),
                "{:?}",
                state.reason
            );
            assert_eq!(state.rejected_trees.len(), 2);

            // Case B: resumed run inherits rejected_trees and catches revert to state A.
            let tmp2 = TempDir::new().unwrap();
            let ws2_dir = tmp2.path().join("ws");
            fs::create_dir_all(&ws2_dir).unwrap();
            fs::write(ws2_dir.join("a.rs"), "state-B").unwrap();
            let ws2 = FakeWorkspace::new(ws2_dir);
            let mut runner2 = ScriptedRunner::new();
            runner2.push(|req| {
                fs::write(req.workspace.join("a.rs"), "state-A").unwrap();
                StageResult::default()
            });

            let resumed = Engine::new(
                make_config(&tmp2, wrc_workflow(5)),
                ws2,
                runner2,
                FakeClock::new(),
            )
            .with_resume(
                3,
                Some("implement".to_string()),
                "parent-run".to_string(),
                None,
            )
            .with_resume_guardrails(state.rejected_trees.clone(), true)
            .run();
            assert_eq!(resumed.status, RunStatus::Escalate);
            assert_eq!(resumed.failure_kind, Some(FailureKind::NoProgress));
            assert_eq!(resumed.executions.last().unwrap().outcome, "NO_PROGRESS");
        }
    }

    #[test]
    fn cycle_diff_delivers_only_current_cycle_changes_to_tools_stage() {
        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "cycle-diff-test"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
edits = true
reads = ["input.md"]
next = "review"

[[stages]]
id = "review"
role = "reviewer"
reads = ["input.md", "current.diff", "cycle.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let captured_cycle_diffs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut runner = ScriptedRunner::new();

        // Cycle 1: worker writes v1 -> review reads cycle.diff (base..v1) and returns RETRY.
        runner.push(|req| {
            fs::write(req.workspace.join("f.rs"), "v1").unwrap();
            StageResult::default()
        });
        let c1 = Arc::clone(&captured_cycle_diffs);
        runner.push(move |req| {
            let content = fs::read_to_string(
                req.workspace
                    .join(EXCHANGE_DIR)
                    .join(IN_DIR)
                    .join("cycle.diff"),
            )
            .expect("cycle.diff should be present in cycle 1");
            c1.lock().unwrap().push(content);
            write_out(req.workspace, "review.md", "try again\nVERDICT: RETRY\n");
            StageResult::default()
        });

        // Cycle 2: worker writes v2 -> review reads cycle.diff (v1..v2) and returns PASS.
        runner.push(|req| {
            fs::write(req.workspace.join("f.rs"), "v2").unwrap();
            StageResult::default()
        });
        let c2 = Arc::clone(&captured_cycle_diffs);
        runner.push(move |req| {
            let content = fs::read_to_string(
                req.workspace
                    .join(EXCHANGE_DIR)
                    .join(IN_DIR)
                    .join("cycle.diff"),
            )
            .expect("cycle.diff should be present in cycle 2");
            c2.lock().unwrap().push(content);
            write_out(req.workspace, "review.md", "looks good\nVERDICT: PASS\n");
            StageResult::default()
        });

        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert_eq!(state.status, RunStatus::Pass, "{:?}", state.reason);
        let diffs = captured_cycle_diffs.lock().unwrap();
        assert_eq!(diffs.len(), 2);
        // Cycle 1 diff starts from base (empty tree) to v1.
        assert!(diffs[0].contains("f.rs=v1"), "cycle 1 diff: {}", diffs[0]);
        // Cycle 2 diff starts from v1 to v2 (not base).
        assert!(
            diffs[1].contains("f.rs=v1;..") && diffs[1].contains("f.rs=v2"),
            "cycle 2 diff should be v1..v2, got: {}",
            diffs[1]
        );
    }

    #[test]
    fn budget_pre_stage_and_post_stage_oneshot_escalate_with_budget_exceeded() {
        // Case A: stage-level max_tokens exceeded post-stage in one-shot mode.
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "stage-budget"
max_cycles = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
edits = true
max_tokens = 100
next = "gate"

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "implement"
"#,
                &base_defaults(),
            )
            .unwrap();
            let mut runner = ScriptedRunner::new();
            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "v1").unwrap();
                StageResult {
                    outcome: StageOutcome::Ok,
                    usage: Usage {
                        turns: Some(1),
                        input_tokens: Some(80),
                        output_tokens: Some(30),
                        cache_read_tokens: Some(10_000),
                        cost_usd: Some(0.01),
                    },
                    ..StageResult::default()
                }
            });
            let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(FailureKind::BudgetExceeded));
            assert_eq!(state.executions.last().unwrap().outcome, "BUDGET_EXCEEDED");
        }

        // Case B: workflow-level max_turns exhausted pre-stage before second stage dispatches.
        {
            let tmp = TempDir::new().unwrap();
            let ws = FakeWorkspace::new(tmp.path().join("ws"));
            let wf = parse_workflow(
                r#"
name = "wf-pre-stage-budget"
max_cycles = 2
max_turns = 2
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
                &base_defaults(),
            )
            .unwrap();
            let mut runner = ScriptedRunner::new();
            // Stage 1 uses exactly 2 turns (equals workflow max_turns=2 -> passes post-stage,
            // then pre-stage before stage 2 cuts without dispatching review!).
            runner.push(|req| {
                fs::write(req.workspace.join("a.rs"), "v1").unwrap();
                StageResult {
                    outcome: StageOutcome::Ok,
                    usage: Usage {
                        turns: Some(2),
                        input_tokens: Some(50),
                        output_tokens: Some(20),
                        cache_read_tokens: None,
                        cost_usd: Some(0.05),
                    },
                    ..StageResult::default()
                }
            });
            let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
            assert_eq!(state.status, RunStatus::Escalate);
            assert_eq!(state.failure_kind, Some(FailureKind::BudgetExceeded));
            assert_eq!(
                state.executions.len(),
                1,
                "review stage must not have been dispatched"
            );
        }
    }

    #[test]
    fn budget_interactive_mid_turn_cuts_session_and_escalates() {
        struct BudgetExceedingSession {
            cancelled: Arc<AtomicBool>,
            events: std::collections::VecDeque<InteractiveEvent>,
            usage: Usage,
        }

        impl InteractiveIo for BudgetExceedingSession {
            fn send_message(&mut self, _message: &str) -> Result<()> {
                Ok(())
            }
            fn poll_event(&mut self, _timeout: Duration) -> Result<InteractivePoll> {
                match self.events.pop_front() {
                    Some(ev) => {
                        if let InteractiveEvent::UsageUpdated(ref u) = ev {
                            self.usage = u.clone();
                        }
                        Ok(InteractivePoll::Event(ev))
                    }
                    None => Ok(InteractivePoll::Timeout),
                }
            }
            fn child_pid(&self) -> Option<i32> {
                None
            }
            fn has_active_turn(&self) -> bool {
                true
            }
            fn shutdown(&mut self) -> Result<()> {
                Ok(())
            }
            fn cancel(&mut self) -> Result<()> {
                self.cancelled.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn stream_state(&self) -> crate::loops::adapters::StreamState {
                Default::default()
            }
            fn tool_view(&self) -> crate::loops::adapters::ToolView {
                crate::loops::adapters::ToolView::NoneOpen
            }
            fn usage(&self) -> Usage {
                self.usage.clone()
            }
            fn finish(&self) -> crate::loops::adapters::AdapterResult {
                Default::default()
            }
            fn finish_interrupted(&self) -> crate::loops::adapters::StreamState {
                Default::default()
            }
        }

        struct FakeBudgetLauncher {
            cancelled: Arc<AtomicBool>,
        }

        impl InteractiveLauncher for FakeBudgetLauncher {
            fn launch(
                &mut self,
                _provider: Provider,
                _model: Option<&str>,
                _sandboxed: &SandboxedCommand,
            ) -> Result<Box<dyn InteractiveIo>> {
                let mut events = std::collections::VecDeque::new();
                events.push_back(InteractiveEvent::UsageUpdated(Usage {
                    turns: Some(1),
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cache_read_tokens: None,
                    cost_usd: Some(0.10),
                }));
                events.push_back(InteractiveEvent::UsageUpdated(Usage {
                    turns: Some(2),
                    input_tokens: Some(200),
                    output_tokens: Some(100),
                    cache_read_tokens: None,
                    cost_usd: Some(0.60),
                }));
                Ok(Box::new(BudgetExceedingSession {
                    cancelled: Arc::clone(&self.cancelled),
                    events,
                    usage: Usage::default(),
                }))
            }
        }

        let tmp = TempDir::new().unwrap();
        let ws = FakeWorkspace::new(tmp.path().join("ws"));
        let wf = parse_workflow(
            r#"
name = "interactive-budget"
max_cycles = 1
max_cost_usd = 0.50
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "gate"

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "implement"
"#,
            &base_defaults(),
        )
        .unwrap();

        let cancelled = Arc::new(AtomicBool::new(false));
        let sb = PassthroughSandbox {
            bin_dir: tmp.path().to_path_buf(),
        };
        let clock = FakeClock::new();
        let runner = ProcessStageRunner::new(&sb, &clock)
            .with_execution_mode(ExecutionMode::Interactive)
            .with_interactive_launcher(Box::new(FakeBudgetLauncher {
                cancelled: Arc::clone(&cancelled),
            }));

        let state = Engine::new(make_config(&tmp, wf), ws, runner, FakeClock::new()).run();
        assert!(
            cancelled.load(Ordering::SeqCst),
            "session.cancel() must be called mid-turn"
        );
        assert_eq!(state.status, RunStatus::Escalate);
        assert_eq!(state.failure_kind, Some(FailureKind::BudgetExceeded));
        assert_eq!(state.executions.last().unwrap().outcome, "BUDGET_EXCEEDED");
    }
}
