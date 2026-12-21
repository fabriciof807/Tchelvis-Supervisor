//! Bidirectional structured drivers (no PTY) for loop providers.
//!
//! Each provider speaks a line-delimited JSON protocol over `stdin`/`stdout`:
//! `claude`/`agy` use `stream-json`, `pi` uses `--mode rpc` and `opencode` uses
//! `acp` (JSON-RPC 2.0). This module keeps the same telemetry contract as the
//! one-shot `adapters::EventParser` (`Usage`, `StreamState`, `ToolView`) while
//! allowing messages to be injected mid-turn (e.g. a remaining-time warning).

use crate::loops::adapters::{
    sanitize_error_text, AdapterResult, EventParser, StreamState, ToolView,
};
use crate::loops::state::Usage;
use crate::loops::workflow::{Provider, Stage, Workflow};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const ACP_CLIENT_NAME: &str = "tchelvis";
const ACP_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Bounded window to drain the CLI's remaining output and reap it after a turn.
const SESSION_DRAIN_GRACE: Duration = Duration::from_secs(2);
const COST_EPSILON: f64 = 1e-9;

/// Effective consumption limits applied to one LLM stage execution (mid-turn in `--interactive`
/// and post-stage in one-shot).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageBudgetLimits {
    pub max_turns: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_cost_usd: Option<f64>,
}

/// Counts billable tokens (`input_tokens + output_tokens`), intentionally excluding raw
/// `cache_read_tokens`.
pub fn usage_tokens(usage: &Usage) -> u64 {
    usage
        .input_tokens
        .unwrap_or(0)
        .saturating_add(usage.output_tokens.unwrap_or(0))
}

impl StageBudgetLimits {
    pub fn is_empty(&self) -> bool {
        self.max_turns.is_none() && self.max_tokens.is_none() && self.max_cost_usd.is_none()
    }

    pub fn from_workflow(workflow: &Workflow) -> Self {
        Self {
            max_turns: workflow.max_turns,
            max_tokens: workflow.max_tokens,
            max_cost_usd: workflow.max_cost_usd,
        }
    }

    pub fn from_stage(stage: &Stage) -> Self {
        Self {
            max_turns: stage.max_turns,
            max_tokens: stage.max_tokens,
            max_cost_usd: stage.max_cost_usd,
        }
    }

    /// Computes the tighter ceiling for one stage: `min(stage.max_*, remaining workflow budget)`.
    pub fn remaining_for_stage(workflow: &Workflow, stage: &Stage, accumulated: &Usage) -> Self {
        let wf_rem_turns = workflow
            .max_turns
            .map(|w| w.saturating_sub(accumulated.turns.unwrap_or(0)));
        let wf_rem_tokens = workflow
            .max_tokens
            .map(|w| w.saturating_sub(usage_tokens(accumulated)));
        let wf_rem_cost = workflow
            .max_cost_usd
            .map(|w| (w - accumulated.cost_usd.unwrap_or(0.0)).max(0.0));

        let min_u64 = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        let min_f64 = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };

        Self {
            max_turns: min_u64(stage.max_turns, wf_rem_turns),
            max_tokens: min_u64(stage.max_tokens, wf_rem_tokens),
            max_cost_usd: min_f64(stage.max_cost_usd, wf_rem_cost),
        }
    }

    /// Pre-stage workflow check: returns a reason when accumulated usage already reached (`>=`)
    /// any workflow-level ceiling.
    pub fn exhausted_pre_stage_reason(&self, accumulated: &Usage) -> Option<String> {
        if let Some(max_turns) = self.max_turns {
            let turns = accumulated.turns.unwrap_or(0);
            if turns >= max_turns {
                return Some(format!(
                    "limite de turnos do workflow atingido ({turns}/{max_turns})"
                ));
            }
        }
        if let Some(max_tokens) = self.max_tokens {
            let tokens = usage_tokens(accumulated);
            if tokens >= max_tokens {
                return Some(format!(
                    "limite de tokens do workflow atingido ({tokens}/{max_tokens})"
                ));
            }
        }
        if let Some(max_cost) = self.max_cost_usd {
            if let Some(cost) = accumulated.cost_usd {
                if cost + COST_EPSILON >= max_cost {
                    return Some(format!(
                        "limite de custo do workflow atingido (${cost:.4}/${max_cost:.4})"
                    ));
                }
            }
        }
        None
    }

    /// Mid-turn / post-stage check: returns a reason when `usage` strictly exceeds (`>`) any
    /// configured limit.
    pub fn exceeded_reason(&self, usage: &Usage) -> Option<String> {
        if let Some(max_turns) = self.max_turns {
            let turns = usage.turns.unwrap_or(0);
            if turns > max_turns {
                return Some(format!("limite de turnos excedido ({turns} > {max_turns})"));
            }
        }
        if let Some(max_tokens) = self.max_tokens {
            let tokens = usage_tokens(usage);
            if tokens > max_tokens {
                return Some(format!(
                    "limite de tokens excedido ({tokens} > {max_tokens})"
                ));
            }
        }
        if let Some(max_cost) = self.max_cost_usd {
            if let Some(cost) = usage.cost_usd {
                if cost > max_cost + COST_EPSILON {
                    return Some(format!(
                        "limite de custo excedido (${cost:.4} > ${max_cost:.4})"
                    ));
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractiveProtocol {
    StreamJson,
    Rpc,
    Acp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InteractiveEvent {
    SessionReady { session_id: Option<String> },
    ToolStarted { id: String, name: String },
    ToolFinished { id: String, name: String },
    Activity { event: String },
    UsageUpdated(Usage),
    TurnComplete { usage: Usage, error: Option<String> },
}

/// Outcome of a bounded read from an interactive session.
#[derive(Debug, Clone, PartialEq)]
pub enum InteractivePoll {
    Event(InteractiveEvent),
    Timeout,
    Eof,
}

/// The slice of [`InteractiveSession`] the engine needs to drive a stage.
///
/// It is a trait so tests can inject a deterministic bidirectional adapter
/// without spawning a provider CLI.
pub trait InteractiveIo: Send {
    fn send_message(&mut self, message: &str) -> Result<()>;
    /// Waits at most `timeout` and never blocks the caller past it when the
    /// session has a piped reader (see [`InteractiveSession::spawn`]).
    fn poll_event(&mut self, timeout: Duration) -> Result<InteractivePoll>;
    fn usage(&self) -> Usage;
    fn tool_view(&self) -> ToolView;
    fn stream_state(&self) -> StreamState;
    fn finish(&self) -> AdapterResult;
    fn finish_interrupted(&self) -> StreamState;
    fn cancel(&mut self) -> Result<()>;
    /// Whether a prompt was sent and its turn has not settled yet (including prompts
    /// still queued behind a handshake).
    fn has_active_turn(&self) -> bool;
    /// Closes the child's stdin, drains the rest of its output and reaps it, so a
    /// long-lived CLI exits cleanly once its turn is done.
    fn shutdown(&mut self) -> Result<()>;
    /// Root PID of the sandbox process, when this session spawned one.
    fn child_pid(&self) -> Option<i32> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcpHandshake {
    NotStarted,
    InitSent,
    SessionRequested,
    ModelRequested,
    Ready,
}

#[derive(Debug)]
struct AcpState {
    handshake: AcpHandshake,
    session_id: Option<String>,
    turns: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cost_usd: Option<f64>,
    active_prompt_id: Option<u64>,
    /// Steering messages awaiting their JSON-RPC response (to fall back to a
    /// regular prompt when the server does not support `_session/steering`).
    steering: HashMap<u64, String>,
}

impl Default for AcpState {
    fn default() -> Self {
        Self {
            handshake: AcpHandshake::NotStarted,
            session_id: None,
            turns: 0,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cost_usd: None,
            active_prompt_id: None,
            steering: HashMap::new(),
        }
    }
}

enum InputSource {
    Blocking(Box<dyn BufRead + Send>),
    Channel(Receiver<String>),
}

pub struct InteractiveSession {
    provider: Provider,
    protocol: InteractiveProtocol,
    model: Option<String>,
    workspace: PathBuf,
    input: InputSource,
    writer: Option<Box<dyn Write + Send>>,
    child: Option<Child>,
    parser: Option<EventParser>,
    open_tools: Vec<(String, String)>,
    pending_events: VecDeque<InteractiveEvent>,
    pending_prompts: VecDeque<String>,
    accumulated_usage: Usage,
    last_turn_error: Option<String>,
    last_response_text: Option<String>,
    last_event: Option<String>,
    next_id: u64,
    in_turn: bool,
    settled_turns: u32,
    cancelled: bool,
    eof_reached: bool,
    exit_status: Option<ExitStatus>,
    acp: AcpState,
}

fn merge_opt_u64(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (None, None) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
    }
}

fn merge_opt_f64(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (None, None) => None,
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (Some(a), Some(b)) => {
            let sum = a + b;
            sum.is_finite().then_some(sum)
        }
    }
}

fn merge_usage(accumulated: &Usage, turn: &Usage) -> Usage {
    Usage {
        turns: merge_opt_u64(accumulated.turns, turn.turns),
        input_tokens: merge_opt_u64(accumulated.input_tokens, turn.input_tokens),
        output_tokens: merge_opt_u64(accumulated.output_tokens, turn.output_tokens),
        cache_read_tokens: merge_opt_u64(accumulated.cache_read_tokens, turn.cache_read_tokens),
        cost_usd: merge_opt_f64(accumulated.cost_usd, turn.cost_usd),
    }
}

fn json_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn json_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(|v| v.as_u64())
}

fn json_f64(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite())
}

fn error_message(value: &Value) -> String {
    value
        .get("message")
        .and_then(|v| v.as_str())
        .or_else(|| value.as_str())
        .unwrap_or("erro JSON-RPC")
        .to_string()
}

impl InteractiveSession {
    pub fn protocol_for(provider: Provider) -> InteractiveProtocol {
        match provider {
            Provider::Claude | Provider::Agy => InteractiveProtocol::StreamJson,
            Provider::Pi => InteractiveProtocol::Rpc,
            Provider::Opencode => InteractiveProtocol::Acp,
        }
    }

    /// Exact argv for a long-lived structured session (never allocates a PTY).
    pub fn command(provider: Provider, model: Option<&str>) -> Result<Vec<OsString>> {
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let argv: Vec<OsString> = match provider {
            Provider::Claude => {
                let mut argv: Vec<OsString> = [
                    "claude",
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--no-session-persistence",
                    "--strict-mcp-config",
                    "--setting-sources",
                    "project",
                    "--permission-mode",
                    "bypassPermissions",
                ]
                .into_iter()
                .map(OsString::from)
                .collect();
                if let Some(m) = model {
                    argv.push(OsString::from("--model"));
                    argv.push(OsString::from(m));
                }
                argv
            }
            Provider::Agy => {
                // `agy` parses `-p`/`--print` as a string flag; combining it with
                // `--input-format stream-json` makes the CLI reject the argv.
                let mut argv: Vec<OsString> = [
                    "agy",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--print-timeout",
                    "0",
                    "--dangerously-skip-permissions",
                ]
                .into_iter()
                .map(OsString::from)
                .collect();
                if let Some(m) = model {
                    argv.push(OsString::from("--model"));
                    argv.push(OsString::from(m));
                }
                argv
            }
            Provider::Pi => {
                let Some(m) = model else {
                    bail!("'pi' exige modelo no formato provedor/id");
                };
                // No `-p`: it would force one-shot execution instead of keeping
                // the RPC loop alive on stdin/stdout.
                [
                    "pi",
                    "--mode",
                    "rpc",
                    "--no-session",
                    "--offline",
                    "--no-approve",
                    "--no-extensions",
                    "--no-skills",
                    "--no-mcp",
                    "--no-prompt-templates",
                    "--no-themes",
                    "--model",
                    m,
                ]
                .into_iter()
                .map(OsString::from)
                .collect()
            }
            Provider::Opencode => {
                // `opencode acp` takes model/cwd over the JSON-RPC handshake.
                ["opencode", "acp"]
                    .into_iter()
                    .map(OsString::from)
                    .collect()
            }
        };
        Ok(argv)
    }

    pub fn new_with_io(
        provider: Provider,
        model: Option<&str>,
        workspace: &Path,
        reader: Box<dyn BufRead + Send>,
        writer: Box<dyn Write + Send>,
    ) -> Result<Self> {
        Self::new_with_input(
            provider,
            model,
            workspace,
            InputSource::Blocking(reader),
            writer,
        )
    }

    fn new_with_channel(
        provider: Provider,
        model: Option<&str>,
        workspace: &Path,
        reader: Receiver<String>,
        writer: Box<dyn Write + Send>,
    ) -> Result<Self> {
        Self::new_with_input(
            provider,
            model,
            workspace,
            InputSource::Channel(reader),
            writer,
        )
    }

    fn new_with_input(
        provider: Provider,
        model: Option<&str>,
        workspace: &Path,
        input: InputSource,
        writer: Box<dyn Write + Send>,
    ) -> Result<Self> {
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        if provider == Provider::Pi && model.is_none() {
            bail!("'pi' exige modelo no formato provedor/id");
        }
        let protocol = Self::protocol_for(provider);
        let mut session = Self {
            provider,
            protocol,
            model: model.map(str::to_string),
            workspace: workspace.to_path_buf(),
            input,
            writer: Some(writer),
            child: None,
            parser: match provider {
                Provider::Claude | Provider::Agy => Some(EventParser::new(provider)),
                Provider::Pi => Some(EventParser::new_pi_rpc()),
                Provider::Opencode => None,
            },
            open_tools: Vec::new(),
            pending_events: VecDeque::new(),
            pending_prompts: VecDeque::new(),
            accumulated_usage: Usage::default(),
            last_turn_error: None,
            last_response_text: None,
            last_event: None,
            next_id: 1,
            in_turn: false,
            settled_turns: 0,
            cancelled: false,
            eof_reached: false,
            exit_status: None,
            acp: AcpState::default(),
        };
        if protocol == InteractiveProtocol::Acp {
            session.next_id = 4;
            session.start_acp()?;
        }
        Ok(session)
    }

    /// Spawns the provider CLI with piped stdio (still no PTY) and wraps it.
    pub fn spawn(
        argv: &[OsString],
        env: &[(OsString, OsString)],
        cwd: &Path,
        provider: Provider,
        model: Option<&str>,
    ) -> Result<Self> {
        let (program, args) = argv.split_first().context("argv interativo vazio")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            // The sandbox supplies a sanitized environment; inheriting the host one would
            // leak secrets and provider credentials into the child.
            .env_clear()
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // `stderr` is never drained by the driver; null avoids a full pipe
            // blocking the child.
            .stderr(Stdio::null());
        let mut child = command
            .spawn()
            .with_context(|| format!("falha ao iniciar '{}'", program.to_string_lossy()))?;
        let stdout = child
            .stdout
            .take()
            .context("stdout do processo interativo indisponível")?;
        let stdin = child
            .stdin
            .take()
            .context("stdin do processo interativo indisponível")?;
        // A dedicated reader keeps `poll_event` bounded by the caller's timeout:
        // the engine can emit a time warning even while the CLI is silent.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("interactive-reader".to_string())
            .spawn(move || {
                for line in std::io::BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            })
            .context("falha ao iniciar leitor do stream interativo")?;
        let mut session = Self::new_with_channel(provider, model, cwd, receiver, Box::new(stdin))?;
        session.child = Some(child);
        Ok(session)
    }

    pub fn send_message(&mut self, message: &str) -> Result<()> {
        if self.cancelled {
            bail!("sessão interativa já encerrada");
        }
        if self.provider == Provider::Agy && message.contains('\0') {
            bail!("mensagem para 'agy' contém byte nulo");
        }
        self.last_turn_error = None;
        match self.protocol {
            InteractiveProtocol::StreamJson => match self.provider {
                Provider::Claude => {
                    self.send_frame(&json!({
                        "type": "user",
                        "message": {"role": "user", "content": message},
                    }))?;
                    self.in_turn = true;
                    Ok(())
                }
                Provider::Agy => {
                    self.send_frame(&json!({
                        "event": "user",
                        "message": {"role": "user", "content": message},
                    }))?;
                    self.in_turn = true;
                    Ok(())
                }
                _ => unreachable!("stream-json only covers claude and agy"),
            },
            InteractiveProtocol::Rpc => {
                let id = self.next_request_id();
                let kind = if self.in_turn { "steer" } else { "prompt" };
                let frame = json!({
                    "id": format!("req-{id}"),
                    "type": kind,
                    "message": message,
                });
                self.send_frame(&frame)?;
                self.in_turn = true;
                Ok(())
            }
            InteractiveProtocol::Acp => {
                if self.acp.handshake != AcpHandshake::Ready {
                    self.pending_prompts.push_back(message.to_string());
                    return Ok(());
                }
                self.dispatch_acp_message(message)
            }
        }
    }

    pub fn next_event(&mut self) -> Result<Option<InteractiveEvent>> {
        loop {
            if let Some(event) = self.pending_events.pop_front() {
                return Ok(Some(event));
            }
            if self.eof_reached {
                return Ok(None);
            }
            let Some(line) = self.read_next_line()? else {
                self.eof_reached = true;
                return Ok(None);
            };
            self.ingest_line(&line)?;
        }
    }

    /// Reads the next event without waiting longer than `timeout`.
    ///
    /// Sessions created by [`InteractiveSession::spawn`] use a reader thread and
    /// honor the timeout; in-memory sessions created by
    /// [`InteractiveSession::new_with_io`] decode their scripted lines eagerly.
    pub fn poll_event(&mut self, timeout: Duration) -> Result<InteractivePoll> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(InteractivePoll::Event(event));
        }
        if self.eof_reached {
            return Ok(InteractivePoll::Eof);
        }
        if matches!(&self.input, InputSource::Blocking(_)) {
            return match self.next_event()? {
                Some(event) => Ok(InteractivePoll::Event(event)),
                None => Ok(InteractivePoll::Eof),
            };
        }

        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(InteractivePoll::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let received = match &mut self.input {
                InputSource::Channel(receiver) => receiver.recv_timeout(remaining),
                InputSource::Blocking(_) => unreachable!("checked above"),
            };
            match received {
                Ok(line) => {
                    self.ingest_line(&line)?;
                    if let Some(event) = self.pending_events.pop_front() {
                        return Ok(InteractivePoll::Event(event));
                    }
                }
                Err(RecvTimeoutError::Timeout) => return Ok(InteractivePoll::Timeout),
                Err(RecvTimeoutError::Disconnected) => {
                    self.eof_reached = true;
                    return Ok(InteractivePoll::Eof);
                }
            }
        }
    }

    fn read_next_line(&mut self) -> Result<Option<String>> {
        match &mut self.input {
            InputSource::Blocking(reader) => {
                let mut line = String::new();
                let read = reader
                    .read_line(&mut line)
                    .context("falha ao ler o stream interativo")?;
                Ok((read != 0).then_some(line))
            }
            InputSource::Channel(receiver) => Ok(receiver.recv().ok()),
        }
    }

    pub fn child_pid(&self) -> Option<i32> {
        self.child.as_ref().map(|child| child.id() as i32)
    }

    /// Whether a prompt was sent and its turn has not settled yet.
    pub fn has_active_turn(&self) -> bool {
        self.in_turn || !self.pending_prompts.is_empty()
    }

    /// Closes the child's stdin (EOF), drains the remaining output until EOF and
    /// reaps the child, recording its exit status for [`InteractiveSession::finish`].
    pub fn shutdown(&mut self) -> Result<()> {
        if self.cancelled {
            return Ok(());
        }
        self.close_input();
        let deadline = Instant::now() + SESSION_DRAIN_GRACE;
        loop {
            if self.eof_reached {
                break;
            }
            match self.poll_event(Duration::from_millis(20)) {
                Ok(InteractivePoll::Eof) => {
                    self.eof_reached = true;
                    break;
                }
                Ok(InteractivePoll::Timeout) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                }
                Ok(InteractivePoll::Event(_)) => {}
                Err(_) => break,
            }
        }
        self.reap_child(deadline);
        Ok(())
    }

    fn close_input(&mut self) {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            // Dropping the writer closes the child's stdin (EOF).
        }
    }

    fn reap_child(&mut self, deadline: Instant) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.exit_status = Some(status);
                    return;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        if let Ok(status) = child.wait() {
                            self.exit_status = Some(status);
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return,
            }
        }
    }

    fn exit_error(&self) -> Option<String> {
        let status = self.exit_status.as_ref()?;
        if status.success() {
            return None;
        }
        Some(match status.code() {
            Some(code) => format!("processo interativo retornou código de saída {code}"),
            None => "processo interativo encerrado por sinal".to_string(),
        })
    }

    pub fn cancel(&mut self) -> Result<()> {
        if self.cancelled {
            return Ok(());
        }
        self.cancelled = true;
        let send_res = match self.protocol {
            InteractiveProtocol::StreamJson => {
                if self.provider == Provider::Claude && self.writer.is_some() {
                    let id = self.next_request_id();
                    self.send_frame(&json!({
                        "type": "control_request",
                        "request_id": format!("req-{id}"),
                        "request": {"subtype": "interrupt"},
                    }))
                } else {
                    // `agy` already ends cleanly on stdin EOF.
                    Ok(())
                }
            }
            InteractiveProtocol::Rpc => {
                if self.writer.is_some() {
                    let id = self.next_request_id();
                    self.send_frame(&json!({
                        "id": format!("req-{id}"),
                        "type": "abort",
                    }))
                } else {
                    Ok(())
                }
            }
            InteractiveProtocol::Acp => {
                if self.writer.is_some() {
                    if let Some(sid) = self.acp.session_id.clone() {
                        self.send_frame(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/cancel",
                            "params": {"sessionId": sid},
                        }))
                    } else {
                        Ok(())
                    }
                } else {
                    Ok(())
                }
            }
        };
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            // Dropping the writer closes the child's stdin (EOF).
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Err(err) = send_res {
            let is_broken_pipe = err
                .chain()
                .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                .any(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe);
            if !is_broken_pipe {
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn stream_state(&self) -> StreamState {
        StreamState {
            last_event: self.last_event.clone(),
            running_tools: Some(
                self.open_tools
                    .iter()
                    .map(|(_, name)| name.clone())
                    .collect(),
            ),
            usage: self.usage(),
            error: self.current_error(),
        }
    }

    pub fn tool_view(&self) -> ToolView {
        if self.open_tools.is_empty() {
            ToolView::NoneOpen
        } else {
            ToolView::Open(
                self.open_tools
                    .iter()
                    .map(|(_, name)| name.clone())
                    .collect(),
            )
        }
    }

    pub fn usage(&self) -> Usage {
        merge_usage(&self.accumulated_usage, &self.current_turn_usage())
    }

    pub fn finish(&self) -> AdapterResult {
        let usage = self.usage();
        let error = if self.cancelled {
            None
        } else if self.in_turn {
            Some(match self.provider {
                Provider::Claude => "claude terminou sem evento 'result'".to_string(),
                Provider::Agy => "agy terminou sem evento 'result'".to_string(),
                Provider::Pi => "pi terminou sem evento 'agent_end'".to_string(),
                Provider::Opencode => {
                    "opencode acp terminou sem resposta de 'session/prompt'".to_string()
                }
            })
        } else if let Some(error) = self.current_error() {
            Some(error)
        } else if !self.pending_prompts.is_empty() {
            Some(match self.provider {
                Provider::Claude => "claude terminou com prompt pendente".to_string(),
                Provider::Agy => "agy terminou com prompt pendente".to_string(),
                Provider::Pi => "pi terminou com prompt pendente".to_string(),
                Provider::Opencode => {
                    "opencode acp terminou antes de concluir o handshake".to_string()
                }
            })
        } else if self.settled_turns == 0 {
            Some(match self.provider {
                Provider::Claude => "claude terminou sem concluir o turno".to_string(),
                Provider::Agy => "agy terminou sem concluir o turno".to_string(),
                Provider::Pi => "pi terminou sem concluir o turno".to_string(),
                Provider::Opencode => "opencode acp terminou sem concluir o turno".to_string(),
            })
        } else {
            self.exit_error()
        };
        AdapterResult {
            usage,
            error,
            response_text: self.last_response_text.clone(),
        }
    }

    pub fn finish_interrupted(&self) -> StreamState {
        self.stream_state()
    }

    fn current_turn_usage(&self) -> Usage {
        if self.protocol == InteractiveProtocol::Acp {
            return Usage {
                turns: (self.acp.turns > 0).then_some(self.acp.turns),
                input_tokens: self.acp.input_tokens,
                output_tokens: self.acp.output_tokens,
                cache_read_tokens: self.acp.cache_read_tokens,
                cost_usd: self.acp.cost_usd,
            };
        }
        self.parser
            .as_ref()
            .map(|parser| parser.snapshot_state().usage)
            .unwrap_or_default()
    }

    fn current_error(&self) -> Option<String> {
        if let Some(error) = &self.last_turn_error {
            return Some(error.clone());
        }
        self.parser
            .as_ref()
            .and_then(|parser| parser.snapshot_state().error)
    }

    fn next_request_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn send_frame(&mut self, value: &Value) -> Result<()> {
        let Some(writer) = self.writer.as_mut() else {
            bail!("sessão interativa encerrada: stdin indisponível");
        };
        let mut line = serde_json::to_string(value).context("falha ao serializar frame JSON")?;
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .context("falha ao escrever no stream interativo")?;
        writer
            .flush()
            .context("falha ao descarregar o stream interativo")?;
        Ok(())
    }

    fn ingest_line(&mut self, line: &str) -> Result<()> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            // Banners and other non-JSON chatter are ignored, like the one-shot parser.
            return Ok(());
        };
        match self.protocol {
            InteractiveProtocol::StreamJson | InteractiveProtocol::Rpc => {
                self.handle_structured_line(trimmed, &value)
            }
            InteractiveProtocol::Acp => self.handle_acp_line(&value),
        }
    }

    fn new_parser(&self) -> EventParser {
        match self.provider {
            Provider::Pi => EventParser::new_pi_rpc(),
            other => EventParser::new(other),
        }
    }

    fn handle_structured_line(&mut self, line: &str, value: &Value) -> Result<()> {
        if let Some(event) = self.provider_session_event(value) {
            self.pending_events
                .push_back(InteractiveEvent::SessionReady { session_id: event });
        }
        if self.provider == Provider::Pi
            && value.get("type").and_then(|v| v.as_str()) == Some("extension_ui_request")
        {
            if let Some(id) = value.get("id").cloned() {
                if self.writer.is_some() {
                    // Headless runs must never block waiting for a human dialog.
                    self.send_frame(&json!({
                        "type": "extension_ui_response",
                        "id": id,
                        "cancelled": true,
                    }))?;
                }
            }
        }
        self.track_tool_events(value);
        if let Some(parser) = self.parser.as_mut() {
            parser.line(line);
        }
        let last_event = self
            .parser
            .as_ref()
            .and_then(|parser| parser.snapshot_state().last_event);
        if let Some(event) = last_event {
            if self.last_event.as_deref() != Some(event.as_str()) {
                self.last_event = Some(event.clone());
                self.pending_events
                    .push_back(InteractiveEvent::Activity { event });
            }
        }
        let settled = self
            .parser
            .as_ref()
            .map(|parser| parser.is_turn_settled())
            .unwrap_or(false);
        if self.in_turn && settled {
            self.finish_parser_turn();
        }
        Ok(())
    }

    fn finish_parser_turn(&mut self) {
        let Some(parser) = self.parser.take() else {
            return;
        };
        let result = parser.finish();
        let usage = merge_usage(&self.accumulated_usage, &result.usage);
        self.accumulated_usage = usage.clone();
        self.in_turn = false;
        self.settled_turns = self.settled_turns.saturating_add(1);
        self.last_turn_error = result.error.clone();
        self.last_response_text = result.response_text;
        self.pending_events
            .push_back(InteractiveEvent::UsageUpdated(usage.clone()));
        self.pending_events
            .push_back(InteractiveEvent::TurnComplete {
                usage,
                error: result.error,
            });
        self.open_tools.clear();
        self.parser = Some(self.new_parser());
    }

    fn provider_session_event(&self, value: &Value) -> Option<Option<String>> {
        match self.provider {
            Provider::Claude => (value.get("type").and_then(|v| v.as_str()) == Some("system")
                && value.get("subtype").and_then(|v| v.as_str()) == Some("init"))
            .then(|| json_str(value, "session_id").map(str::to_string)),
            Provider::Agy => {
                (value.get("event").and_then(|v| v.as_str()) == Some("init")).then(|| {
                    json_str(value, "conversation_id")
                        .or_else(|| value.pointer("/init/session_id").and_then(|v| v.as_str()))
                        .map(str::to_string)
                })
            }
            _ => None,
        }
    }

    fn track_tool_events(&mut self, value: &Value) {
        match self.provider {
            Provider::Claude => {
                let kind = value.get("type").and_then(|v| v.as_str());
                let Some(blocks) = value
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                else {
                    return;
                };
                match kind {
                    Some("assistant") => {
                        for block in blocks {
                            if block.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
                                continue;
                            }
                            if let (Some(id), Some(name)) = (
                                json_str(block, "id"),
                                json_str(block, "name").or_else(|| json_str(block, "tool_name")),
                            ) {
                                self.open_tool(id, name);
                            }
                        }
                    }
                    Some("user") => {
                        for block in blocks {
                            if block.get("type").and_then(|v| v.as_str()) != Some("tool_result") {
                                continue;
                            }
                            if let Some(id) = json_str(block, "tool_use_id") {
                                self.close_tool(id);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Provider::Agy => {
                if value.get("event").and_then(|v| v.as_str()) != Some("step_update") {
                    return;
                }
                let Some(step) = value.get("step_update") else {
                    return;
                };
                if step.get("step_type").and_then(|v| v.as_str()) != Some("tool") {
                    return;
                }
                let Some(key) = step.get("step_index").and_then(|index| {
                    index
                        .as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| index.as_str().map(str::to_string))
                }) else {
                    return;
                };
                if step.get("state").and_then(|v| v.as_str()) == Some("ACTIVE") {
                    if let Some(name) = json_str(step, "tool_name") {
                        self.open_tool(&key, name);
                    }
                } else {
                    self.close_tool(&key);
                }
            }
            Provider::Pi => {
                let Some(id) = json_str(value, "toolCallId") else {
                    return;
                };
                match value.get("type").and_then(|v| v.as_str()) {
                    Some("tool_execution_start") => {
                        if let Some(name) = json_str(value, "toolName") {
                            self.open_tool(id, name);
                        }
                    }
                    Some("tool_execution_end") => self.close_tool(id),
                    _ => {}
                }
            }
            Provider::Opencode => {}
        }
    }

    fn open_tool(&mut self, id: &str, name: &str) {
        if id.is_empty() || name.is_empty() {
            return;
        }
        if self.open_tools.iter().any(|(open, _)| open == id) {
            return;
        }
        self.open_tools.push((id.to_string(), name.to_string()));
        self.pending_events
            .push_back(InteractiveEvent::ToolStarted {
                id: id.to_string(),
                name: name.to_string(),
            });
    }

    fn close_tool(&mut self, id: &str) {
        if id.is_empty() {
            return;
        }
        if let Some(pos) = self.open_tools.iter().position(|(open, _)| open == id) {
            let (_, name) = self.open_tools.remove(pos);
            self.pending_events
                .push_back(InteractiveEvent::ToolFinished {
                    id: id.to_string(),
                    name,
                });
        }
    }

    fn start_acp(&mut self) -> Result<()> {
        self.send_frame(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": ACP_CLIENT_NAME,
                    "version": ACP_CLIENT_VERSION,
                },
            },
        }))?;
        self.acp.handshake = AcpHandshake::InitSent;
        Ok(())
    }

    fn handle_acp_line(&mut self, value: &Value) -> Result<()> {
        if let Some(method) = value.get("method").and_then(|v| v.as_str()) {
            match method {
                "session/update" => self.handle_acp_update(value),
                "session/request_permission" => self.answer_acp_permission(value)?,
                _ => {}
            }
            return Ok(());
        }
        let Some(id) = value.get("id").and_then(|v| v.as_u64()) else {
            return Ok(());
        };
        if self.acp.active_prompt_id == Some(id) {
            self.finish_acp_turn(value);
            self.dispatch_pending_acp_prompts()?;
            return Ok(());
        }
        if let Some(message) = self.acp.steering.remove(&id) {
            let prompt_required =
                value.pointer("/result/outcome").and_then(|v| v.as_str()) == Some("promptRequired");
            let method_missing = value
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|c| c.as_i64())
                == Some(-32601);
            if prompt_required || method_missing {
                self.pending_prompts.push_back(message);
                if !self.in_turn {
                    self.dispatch_pending_acp_prompts()?;
                }
            }
            return Ok(());
        }
        match self.acp.handshake {
            AcpHandshake::InitSent if id == 1 => {
                if let Some(error) = value.get("error") {
                    self.last_turn_error = Some(sanitize_error_text(&error_message(error)));
                    return Ok(());
                }
                self.send_frame(&json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": {
                        "cwd": self.workspace.to_string_lossy(),
                        "mcpServers": [],
                    },
                }))?;
                self.acp.handshake = AcpHandshake::SessionRequested;
            }
            AcpHandshake::SessionRequested if id == 2 => {
                if let Some(error) = value.get("error") {
                    self.last_turn_error = Some(sanitize_error_text(&error_message(error)));
                    return Ok(());
                }
                let Some(session_id) = value
                    .pointer("/result/sessionId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                else {
                    self.last_turn_error =
                        Some(sanitize_error_text("opencode acp não retornou sessionId"));
                    return Ok(());
                };
                self.acp.session_id = Some(session_id.to_string());
                if let Some(model) = self.model.clone() {
                    self.send_frame(&json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "session/set_config_option",
                        "params": {
                            "sessionId": session_id,
                            "configId": "model",
                            "value": model,
                        },
                    }))?;
                    self.acp.handshake = AcpHandshake::ModelRequested;
                } else {
                    self.acp_ready()?;
                }
            }
            AcpHandshake::ModelRequested if id == 3 => {
                if let Some(error) = value.get("error") {
                    self.last_turn_error = Some(sanitize_error_text(&error_message(error)));
                    return Ok(());
                }
                self.acp_ready()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn acp_ready(&mut self) -> Result<()> {
        self.acp.handshake = AcpHandshake::Ready;
        self.pending_events
            .push_back(InteractiveEvent::SessionReady {
                session_id: self.acp.session_id.clone(),
            });
        self.dispatch_pending_acp_prompts()
    }

    fn dispatch_pending_acp_prompts(&mut self) -> Result<()> {
        while let Some(message) = self.pending_prompts.pop_front() {
            self.dispatch_acp_message(&message)?;
        }
        Ok(())
    }

    fn dispatch_acp_message(&mut self, message: &str) -> Result<()> {
        let Some(session_id) = self.acp.session_id.clone() else {
            self.pending_prompts.push_back(message.to_string());
            return Ok(());
        };
        let id = self.next_request_id();
        let frame = if self.in_turn {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "_session/steering",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{"type": "text", "text": message}],
                },
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{"type": "text", "text": message}],
                },
            })
        };
        self.send_frame(&frame)?;
        if self.in_turn {
            self.acp.steering.insert(id, message.to_string());
        } else {
            self.acp.active_prompt_id = Some(id);
            self.in_turn = true;
        }
        Ok(())
    }

    fn acp_tool_id(update: &Value) -> Option<String> {
        ["toolCallId", "tool_call_id", "id"]
            .into_iter()
            .find_map(|key| json_str(update, key))
            .map(str::to_string)
    }

    fn acp_tool_name(update: &Value) -> String {
        ["name", "title", "kind"]
            .into_iter()
            .find_map(|key| json_str(update, key))
            .unwrap_or("tool")
            .to_string()
    }

    fn handle_acp_update(&mut self, value: &Value) {
        let Some(update) = value.pointer("/params/update") else {
            return;
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        match kind {
            "tool_call" => {
                if let Some(id) = Self::acp_tool_id(update) {
                    let status = update
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pending");
                    if matches!(status, "completed" | "failed" | "cancelled") {
                        self.close_tool(&id);
                    } else {
                        let name = Self::acp_tool_name(update);
                        self.open_tool(&id, &name);
                    }
                }
            }
            "tool_call_update" => {
                if let Some(id) = Self::acp_tool_id(update) {
                    let status = update
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if matches!(status, "completed" | "failed" | "cancelled") {
                        self.close_tool(&id);
                    } else if matches!(status, "in_progress" | "pending") {
                        let name = Self::acp_tool_name(update);
                        self.open_tool(&id, &name);
                    }
                }
            }
            "usage_update" => {
                if let Some(amount) = update
                    .pointer("/cost/amount")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite())
                {
                    self.acp.cost_usd = Some(amount);
                }
            }
            "agent_message_chunk" | "agent_thought_chunk" | "plan" | "plan_update" => {}
            _ => {}
        }
        let event = format!("session/update {kind}");
        self.last_event = Some(event.clone());
        self.pending_events
            .push_back(InteractiveEvent::Activity { event });
    }

    fn answer_acp_permission(&mut self, value: &Value) -> Result<()> {
        let Some(request_id) = value.get("id").cloned() else {
            return Ok(());
        };
        let options = value
            .pointer("/params/options")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let find_kind = |kind: &str| -> Option<String> {
            options.iter().find_map(|option| {
                (option.get("kind").and_then(|v| v.as_str()) == Some(kind))
                    .then(|| json_str(option, "optionId").map(str::to_string))
                    .flatten()
            })
        };
        let option_id = find_kind("allow_always")
            .or_else(|| find_kind("allow_once"))
            .or_else(|| find_kind("once"))
            .or_else(|| {
                options
                    .iter()
                    .find_map(|o| json_str(o, "optionId").map(str::to_string))
            });
        let Some(option_id) = option_id else {
            return Ok(());
        };
        self.send_frame(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "outcome": {"outcome": "selected", "optionId": option_id},
            },
        }))
    }

    fn finish_acp_turn(&mut self, value: &Value) {
        self.in_turn = false;
        self.acp.active_prompt_id = None;
        self.settled_turns = self.settled_turns.saturating_add(1);
        let mut error = value
            .get("error")
            .map(|err| sanitize_error_text(&error_message(err)));
        if let Some(result) = value.get("result") {
            self.acp.turns = self.acp.turns.saturating_add(1);
            if let Some(usage) = result.get("usage") {
                if let Some(v) = json_u64(usage, "inputTokens") {
                    self.acp.input_tokens =
                        Some(self.acp.input_tokens.unwrap_or(0).saturating_add(v));
                }
                if let Some(v) = json_u64(usage, "outputTokens") {
                    self.acp.output_tokens =
                        Some(self.acp.output_tokens.unwrap_or(0).saturating_add(v));
                }
                if let Some(v) = json_u64(usage, "cachedReadTokens") {
                    self.acp.cache_read_tokens =
                        Some(self.acp.cache_read_tokens.unwrap_or(0).saturating_add(v));
                }
                if self.acp.cost_usd.is_none() {
                    self.acp.cost_usd = json_f64(usage, "costUsd").or_else(|| {
                        usage
                            .pointer("/cost/amount")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                    });
                }
            }
            let stop_error = match result.get("stopReason").and_then(|v| v.as_str()) {
                None | Some("end_turn") => None,
                Some("cancelled") if self.cancelled => None,
                Some("cancelled") => Some("opencode acp cancelou o turno".to_string()),
                Some("max_tokens") => {
                    Some("opencode acp atingiu o limite máximo de tokens".to_string())
                }
                Some("refusal") => Some("opencode acp recusou a resposta".to_string()),
                Some(other) => Some(format!("opencode acp encerrou com stopReason {other}")),
            };
            if stop_error.is_some() {
                error = stop_error;
            }
        }
        let usage = self.usage();
        self.last_turn_error = error.clone();
        self.pending_events
            .push_back(InteractiveEvent::UsageUpdated(usage.clone()));
        self.pending_events
            .push_back(InteractiveEvent::TurnComplete { usage, error });
    }
}

impl InteractiveIo for InteractiveSession {
    fn send_message(&mut self, message: &str) -> Result<()> {
        InteractiveSession::send_message(self, message)
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<InteractivePoll> {
        InteractiveSession::poll_event(self, timeout)
    }

    fn usage(&self) -> Usage {
        InteractiveSession::usage(self)
    }

    fn tool_view(&self) -> ToolView {
        InteractiveSession::tool_view(self)
    }

    fn stream_state(&self) -> StreamState {
        InteractiveSession::stream_state(self)
    }

    fn finish(&self) -> AdapterResult {
        InteractiveSession::finish(self)
    }

    fn finish_interrupted(&self) -> StreamState {
        InteractiveSession::finish_interrupted(self)
    }

    fn cancel(&mut self) -> Result<()> {
        InteractiveSession::cancel(self)
    }

    fn has_active_turn(&self) -> bool {
        InteractiveSession::has_active_turn(self)
    }

    fn shutdown(&mut self) -> Result<()> {
        InteractiveSession::shutdown(self)
    }

    fn child_pid(&self) -> Option<i32> {
        InteractiveSession::child_pid(self)
    }
}

pub fn interactive_support_probe_argv(provider: Provider) -> Vec<OsString> {
    let argv: &[&str] = match provider {
        Provider::Claude => &["claude", "--help"],
        Provider::Agy => &["agy", "--help"],
        Provider::Pi => &["pi", "--help"],
        Provider::Opencode => &["opencode", "acp", "--help"],
    };
    argv.iter().map(OsString::from).collect()
}

pub fn parse_interactive_support(provider: Provider, help_output: &str) -> Result<()> {
    let missing = |flag: &str| -> Result<()> {
        bail!(
            "'{}' não expõe '{}' (necessário para o modo interativo)",
            provider.as_str(),
            flag
        )
    };
    match provider {
        Provider::Claude | Provider::Agy => {
            if !help_output.contains("--input-format") {
                return missing("--input-format");
            }
            if !help_output.contains("stream-json") {
                return missing("stream-json");
            }
            Ok(())
        }
        Provider::Pi => {
            if !help_output.contains("--mode") {
                return missing("--mode");
            }
            if !help_output.contains("rpc") {
                return missing("rpc");
            }
            Ok(())
        }
        Provider::Opencode => {
            if help_output.trim().is_empty() || !help_output.contains("acp") {
                return missing("acp");
            }
            Ok(())
        }
    }
}

pub fn check_interactive_support(provider: Provider) -> Result<()> {
    let argv = interactive_support_probe_argv(provider);
    let (program, args) = argv.split_first().context("argv de sonda vazio")?;
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| {
            format!(
                "falha ao executar '{}' para validar suporte interativo",
                program.to_string_lossy()
            )
        })?;
    if !output.status.success() {
        bail!(
            "'{}' retornou status {} ao validar suporte interativo",
            provider.as_str(),
            output.status
        );
    }
    let mut help = String::from_utf8_lossy(&output.stdout).into_owned();
    help.push('\n');
    help.push_str(&String::from_utf8_lossy(&output.stderr));
    parse_interactive_support(provider, &help)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn session(
        provider: Provider,
        model: Option<&str>,
    ) -> (InteractiveSession, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer: Box<dyn Write + Send> = Box::new(SharedWriter(buffer.clone()));
        let reader: Box<dyn BufRead + Send> = Box::new(Cursor::new(Vec::<u8>::new()));
        let session =
            InteractiveSession::new_with_io(provider, model, Path::new("/work"), reader, writer)
                .unwrap();
        (session, buffer)
    }

    fn frames(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<Value> {
        let raw = buffer.lock().unwrap().clone();
        let text = String::from_utf8(raw).unwrap();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn take_frame(buffer: &Arc<Mutex<Vec<u8>>>) -> Value {
        let mut guard = buffer.lock().unwrap();
        let text = String::from_utf8(guard.clone()).unwrap();
        let mut parts = text.splitn(2, '\n');
        let first = parts.next().unwrap_or_default().trim().to_string();
        let rest = parts.next().unwrap_or_default().to_string();
        *guard = rest.into_bytes();
        assert!(!first.is_empty(), "nenhum frame escrito");
        serde_json::from_str(&first).unwrap()
    }

    fn clear(buffer: &Arc<Mutex<Vec<u8>>>) {
        buffer.lock().unwrap().clear();
    }

    fn ingest(session: &mut InteractiveSession, line: &str) {
        session.ingest_line(line).unwrap();
    }

    fn events(session: &mut InteractiveSession) -> Vec<InteractiveEvent> {
        session.pending_events.drain(..).collect()
    }

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn interactive_argv_is_exact_for_all_providers() {
        assert_eq!(
            InteractiveSession::command(Provider::Claude, None).unwrap(),
            os_vec(&[
                "claude",
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
                "--strict-mcp-config",
                "--setting-sources",
                "project",
                "--permission-mode",
                "bypassPermissions",
            ])
        );
        assert_eq!(
            InteractiveSession::command(Provider::Claude, Some("claude-haiku-5-5")).unwrap(),
            os_vec(&[
                "claude",
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
                "--strict-mcp-config",
                "--setting-sources",
                "project",
                "--permission-mode",
                "bypassPermissions",
                "--model",
                "claude-haiku-5-5",
            ])
        );
        assert_eq!(
            InteractiveSession::command(Provider::Agy, None).unwrap(),
            os_vec(&[
                "agy",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--print-timeout",
                "0",
                "--dangerously-skip-permissions",
            ])
        );
        assert_eq!(
            InteractiveSession::command(Provider::Agy, Some("gemini-4-hydrogen")).unwrap(),
            os_vec(&[
                "agy",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--print-timeout",
                "0",
                "--dangerously-skip-permissions",
                "--model",
                "gemini-4-hydrogen",
            ])
        );
        assert_eq!(
            InteractiveSession::command(Provider::Pi, Some("opencode-go/glm-5.3:high")).unwrap(),
            os_vec(&[
                "pi",
                "--mode",
                "rpc",
                "--no-session",
                "--offline",
                "--no-approve",
                "--no-extensions",
                "--no-skills",
                "--no-mcp",
                "--no-prompt-templates",
                "--no-themes",
                "--model",
                "opencode-go/glm-5.3:high",
            ])
        );
        assert!(InteractiveSession::command(Provider::Pi, None).is_err());
        assert!(InteractiveSession::command(Provider::Pi, Some("   ")).is_err());
        assert_eq!(
            InteractiveSession::command(Provider::Opencode, Some("zai/glm-5.3")).unwrap(),
            os_vec(&["opencode", "acp"])
        );
        assert_eq!(
            InteractiveSession::protocol_for(Provider::Claude),
            InteractiveProtocol::StreamJson
        );
        assert_eq!(
            InteractiveSession::protocol_for(Provider::Agy),
            InteractiveProtocol::StreamJson
        );
        assert_eq!(
            InteractiveSession::protocol_for(Provider::Pi),
            InteractiveProtocol::Rpc
        );
        assert_eq!(
            InteractiveSession::protocol_for(Provider::Opencode),
            InteractiveProtocol::Acp
        );
    }

    #[test]
    fn claude_stream_json_roundtrip_tools_usage_and_cancel() {
        let (mut s, buffer) = session(Provider::Claude, None);
        s.send_message("primeiro prompt").unwrap();
        assert_eq!(
            take_frame(&buffer),
            json!({
                "type": "user",
                "message": {"role": "user", "content": "primeiro prompt"},
            })
        );
        clear(&buffer);

        ingest(
            &mut s,
            r#"{"type":"system","subtype":"init","session_id":"sess-1"}"#,
        );
        let ready = events(&mut s);
        assert!(ready.iter().any(|event| matches!(
            event,
            InteractiveEvent::SessionReady { session_id: Some(id) } if id == "sess-1"
        )));

        ingest(
            &mut s,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool-1","name":"Read","input":{}}]}}"#,
        );
        assert_eq!(s.tool_view(), ToolView::Open(vec!["Read".to_string()]));
        assert_eq!(
            s.stream_state().running_tools,
            Some(vec!["Read".to_string()])
        );

        ingest(
            &mut s,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool-1","content":"ok"}]}}"#,
        );
        assert_eq!(s.tool_view(), ToolView::NoneOpen);

        ingest(
            &mut s,
            r#"{"type":"result","num_turns":2,"total_cost_usd":0.0010269,"is_error":false,"usage":{"input_tokens":4,"output_tokens":129,"cache_read_input_tokens":7000}}"#,
        );
        let events = events(&mut s);
        let usage = Usage {
            turns: Some(2),
            input_tokens: Some(4),
            output_tokens: Some(129),
            cache_read_tokens: Some(7000),
            cost_usd: Some(0.0010269),
        };
        assert!(events
            .iter()
            .any(|event| matches!(event, InteractiveEvent::UsageUpdated(u) if *u == usage)));
        assert!(events.iter().any(|event| matches!(
            event,
            InteractiveEvent::TurnComplete { usage: u, error: None } if *u == usage
        )));
        assert_eq!(s.usage(), usage);
        assert!(s.finish().error.is_none());

        s.send_message("Aviso: restam 120s antes do timeout")
            .unwrap();
        assert_eq!(
            take_frame(&buffer),
            json!({
                "type": "user",
                "message": {"role": "user", "content": "Aviso: restam 120s antes do timeout"},
            })
        );
        clear(&buffer);

        s.cancel().unwrap();
        let cancel = take_frame(&buffer);
        assert_eq!(
            cancel.get("type").and_then(|v| v.as_str()),
            Some("control_request")
        );
        assert!(cancel.get("request_id").and_then(|v| v.as_str()).is_some());
        assert_eq!(
            cancel.pointer("/request/subtype").and_then(|v| v.as_str()),
            Some("interrupt")
        );
        assert!(s.writer.is_none());
        assert!(s.send_message("depois do cancel").is_err());
    }

    #[test]
    fn agy_stream_json_roundtrip_tools_usage_and_cancel() {
        let (mut s, buffer) = session(Provider::Agy, None);
        s.send_message("primeiro prompt").unwrap();
        clear(&buffer);

        ingest(
            &mut s,
            r#"{"event":"init","conversation_id":"conv-1","init":{"model":"gemini"}}"#,
        );
        let ready = events(&mut s);
        assert!(ready.iter().any(|event| matches!(
            event,
            InteractiveEvent::SessionReady { session_id: Some(id) } if id == "conv-1"
        )));

        ingest(
            &mut s,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file"}}"#,
        );
        assert_eq!(s.tool_view(), ToolView::Open(vec!["read_file".to_string()]));
        assert_eq!(
            s.stream_state().running_tools,
            Some(vec!["read_file".to_string()])
        );

        ingest(
            &mut s,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file"}}"#,
        );
        assert_eq!(s.tool_view(), ToolView::NoneOpen);

        ingest(
            &mut s,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response"}}"#,
        );
        assert_eq!(s.usage().turns, Some(1));

        ingest(
            &mut s,
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":16537,"output_tokens":296,"cache_read_tokens":12092}}}"#,
        );
        let usage = Usage {
            turns: Some(1),
            input_tokens: Some(16537),
            output_tokens: Some(296),
            cache_read_tokens: Some(12092),
            cost_usd: None,
        };
        let events = events(&mut s);
        assert!(events.iter().any(|event| matches!(
            event,
            InteractiveEvent::TurnComplete { usage: u, error: None } if *u == usage
        )));
        assert_eq!(s.usage(), usage);

        s.send_message("Aviso: restam 120s antes do timeout")
            .unwrap();
        assert_eq!(
            take_frame(&buffer),
            json!({
                "event": "user",
                "message": {"role": "user", "content": "Aviso: restam 120s antes do timeout"},
            })
        );
        clear(&buffer);
        assert!(s.send_message("byte nulo \0 inválido").is_err());
        assert!(frames(&buffer).is_empty());

        s.cancel().unwrap();
        assert!(frames(&buffer).is_empty(), "agy cancela via EOF, sem frame");
        assert!(s.writer.is_none());
        assert!(s.cancel().is_ok());
    }

    #[test]
    fn pi_rpc_roundtrip_steer_tools_usage_and_cancel() {
        let (mut s, buffer) = session(Provider::Pi, Some("opencode-go/glm-5.3:high"));
        s.send_message("primeiro prompt").unwrap();
        let prompt = take_frame(&buffer);
        assert_eq!(prompt.get("type").and_then(|v| v.as_str()), Some("prompt"));
        assert_eq!(
            prompt.get("message").and_then(|v| v.as_str()),
            Some("primeiro prompt")
        );
        assert!(prompt
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap()
            .starts_with("req-"));
        clear(&buffer);

        ingest(&mut s, r#"{"type":"agent_start"}"#);
        ingest(
            &mut s,
            r#"{"type":"tool_execution_start","toolCallId":"call-1","toolName":"bash"}"#,
        );
        assert_eq!(s.tool_view(), ToolView::Open(vec!["bash".to_string()]));

        s.send_message("Aviso: restam 120s antes do timeout")
            .unwrap();
        let steer = take_frame(&buffer);
        assert_eq!(steer.get("type").and_then(|v| v.as_str()), Some("steer"));
        assert_eq!(
            steer.get("message").and_then(|v| v.as_str()),
            Some("Aviso: restam 120s antes do timeout")
        );

        ingest(
            &mut s,
            r#"{"type":"tool_execution_end","toolCallId":"call-1","toolName":"bash"}"#,
        );
        assert_eq!(s.tool_view(), ToolView::NoneOpen);

        ingest(
            &mut s,
            r#"{"type":"message_end","message":{"role":"assistant","usage":{"input":10,"output":5,"cacheRead":2,"cost":{"total":0.25}},"stopReason":"stop"}}"#,
        );
        assert_eq!(s.usage().input_tokens, Some(10));

        ingest(
            &mut s,
            r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop"}}"#,
        );
        ingest(&mut s, r#"{"type":"agent_end","willRetry":true}"#);
        let events_after_retry = events(&mut s);
        assert!(
            !events_after_retry
                .iter()
                .any(|event| matches!(event, InteractiveEvent::TurnComplete { .. })),
            "agent_end com willRetry=true não conclui o turno"
        );

        ingest(
            &mut s,
            r#"{"type":"message_end","message":{"role":"assistant","usage":{"input":4,"output":3,"cacheRead":1,"cost":{"total":0.5}},"stopReason":"stop"}}"#,
        );
        ingest(&mut s, r#"{"type":"agent_end","willRetry":false}"#);
        let usage = Usage {
            turns: Some(1),
            input_tokens: Some(14),
            output_tokens: Some(8),
            cache_read_tokens: Some(3),
            cost_usd: Some(0.75),
        };
        let events = events(&mut s);
        assert!(events.iter().any(|event| matches!(
            event,
            InteractiveEvent::TurnComplete { usage: u, error: None } if *u == usage
        )));
        assert_eq!(s.usage(), usage);

        clear(&buffer);
        ingest(
            &mut s,
            r#"{"type":"extension_ui_request","id":"ui-1","method":"confirm","title":"ok?"}"#,
        );
        let response = take_frame(&buffer);
        assert_eq!(
            response.get("type").and_then(|v| v.as_str()),
            Some("extension_ui_response")
        );
        assert_eq!(response.get("id").and_then(|v| v.as_str()), Some("ui-1"));
        assert_eq!(
            response.get("cancelled").and_then(|v| v.as_bool()),
            Some(true)
        );

        clear(&buffer);
        s.cancel().unwrap();
        let abort = take_frame(&buffer);
        assert_eq!(abort.get("type").and_then(|v| v.as_str()), Some("abort"));
        assert!(s.writer.is_none());
    }

    #[test]
    fn pi_rpc_missing_usage_field_stays_null() {
        let (mut s, _buffer) = session(Provider::Pi, Some("opencode-go/glm-5.3:high"));
        s.send_message("prompt").unwrap();
        ingest(&mut s, r#"{"type":"agent_start"}"#);
        ingest(
            &mut s,
            r#"{"type":"message_end","message":{"role":"assistant","usage":{"input":10,"output":5,"cost":{"total":0.01}},"stopReason":"stop"}}"#,
        );
        ingest(
            &mut s,
            r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop"}}"#,
        );
        ingest(&mut s, r#"{"type":"agent_end","willRetry":false}"#);
        let usage = s.usage();
        assert_eq!(usage.turns, Some(1));
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cost_usd, Some(0.01));
    }

    #[test]
    fn opencode_acp_roundtrip_handshake_steer_tools_usage_and_cancel() {
        let (mut s, buffer) = session(Provider::Opencode, Some("zai/glm-5.3"));

        let init = take_frame(&buffer);
        assert_eq!(
            init.get("method").and_then(|v| v.as_str()),
            Some("initialize")
        );
        assert_eq!(init.get("id").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(
            init.pointer("/params/clientInfo/name")
                .and_then(|v| v.as_str()),
            Some("tchelvis")
        );

        // Prompt before the handshake finishes is queued, not lost.
        s.send_message("primeiro prompt").unwrap();
        assert!(frames(&buffer).is_empty());

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
        );
        let new_session = take_frame(&buffer);
        assert_eq!(
            new_session.get("method").and_then(|v| v.as_str()),
            Some("session/new")
        );
        assert_eq!(
            new_session.pointer("/params/cwd").and_then(|v| v.as_str()),
            Some("/work")
        );

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sid-1"}}"#,
        );
        let config = take_frame(&buffer);
        assert_eq!(
            config.get("method").and_then(|v| v.as_str()),
            Some("session/set_config_option")
        );
        assert_eq!(
            config.pointer("/params/configId").and_then(|v| v.as_str()),
            Some("model")
        );
        assert_eq!(
            config.pointer("/params/value").and_then(|v| v.as_str()),
            Some("zai/glm-5.3")
        );

        ingest(&mut s, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
        let ready = events(&mut s);
        assert!(ready.iter().any(|event| matches!(
            event,
            InteractiveEvent::SessionReady { session_id: Some(id) } if id == "sid-1"
        )));
        let prompt = take_frame(&buffer);
        assert_eq!(
            prompt.get("method").and_then(|v| v.as_str()),
            Some("session/prompt")
        );
        assert_eq!(
            prompt.pointer("/params/sessionId").and_then(|v| v.as_str()),
            Some("sid-1")
        );
        assert_eq!(
            prompt
                .pointer("/params/prompt/0/text")
                .and_then(|v| v.as_str()),
            Some("primeiro prompt")
        );
        let prompt_id = prompt.get("id").and_then(|v| v.as_u64()).unwrap();
        clear(&buffer);

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"tool_call","toolCallId":"call-1","name":"read","status":"pending"}}}"#,
        );
        assert_eq!(s.tool_view(), ToolView::Open(vec!["read".to_string()]));
        assert_eq!(
            s.stream_state().running_tools,
            Some(vec!["read".to_string()])
        );

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"}}}"#,
        );
        assert_eq!(s.tool_view(), ToolView::NoneOpen);

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"usage_update","cost":{"amount":0.05}}}}"#,
        );
        assert_eq!(s.usage().cost_usd, Some(0.05));

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{"sessionId":"sid-1","options":[{"optionId":"opt-1","kind":"allow_once"},{"optionId":"opt-2","kind":"reject_once"}]}}"#,
        );
        let permission = take_frame(&buffer);
        assert_eq!(permission.get("id").and_then(|v| v.as_u64()), Some(99));
        assert_eq!(
            permission
                .pointer("/result/outcome/outcome")
                .and_then(|v| v.as_str()),
            Some("selected")
        );
        assert_eq!(
            permission
                .pointer("/result/outcome/optionId")
                .and_then(|v| v.as_str()),
            Some("opt-1")
        );

        s.send_message("Aviso: restam 120s antes do timeout")
            .unwrap();
        let steering = take_frame(&buffer);
        assert_eq!(
            steering.get("method").and_then(|v| v.as_str()),
            Some("_session/steering")
        );
        assert_eq!(
            steering
                .pointer("/params/prompt/0/text")
                .and_then(|v| v.as_str()),
            Some("Aviso: restam 120s antes do timeout")
        );

        ingest(
            &mut s,
            &format!(
                r#"{{"jsonrpc":"2.0","id":{prompt_id},"result":{{"stopReason":"end_turn","usage":{{"inputTokens":100,"outputTokens":20,"cachedReadTokens":5}}}}}}"#
            ),
        );
        let usage = Usage {
            turns: Some(1),
            input_tokens: Some(100),
            output_tokens: Some(20),
            cache_read_tokens: Some(5),
            cost_usd: Some(0.05),
        };
        let events = events(&mut s);
        assert!(events.iter().any(|event| matches!(
            event,
            InteractiveEvent::TurnComplete { usage: u, error: None } if *u == usage
        )));
        assert_eq!(s.usage(), usage);
        assert!(!s.in_turn);

        clear(&buffer);
        s.cancel().unwrap();
        let cancel = take_frame(&buffer);
        assert_eq!(
            cancel.get("method").and_then(|v| v.as_str()),
            Some("session/cancel")
        );
        assert_eq!(
            cancel.pointer("/params/sessionId").and_then(|v| v.as_str()),
            Some("sid-1")
        );
        assert!(cancel.get("id").is_none());
        assert!(s.writer.is_none());
        assert!(s.cancel().is_ok());
    }

    #[test]
    fn support_probe_validation_and_edge_cases() {
        assert_eq!(
            interactive_support_probe_argv(Provider::Claude),
            os_vec(&["claude", "--help"])
        );
        assert_eq!(
            interactive_support_probe_argv(Provider::Agy),
            os_vec(&["agy", "--help"])
        );
        assert_eq!(
            interactive_support_probe_argv(Provider::Pi),
            os_vec(&["pi", "--help"])
        );
        assert_eq!(
            interactive_support_probe_argv(Provider::Opencode),
            os_vec(&["opencode", "acp", "--help"])
        );

        let claude_help = "--input-format <fmt>   possible values: stream-json, text";
        assert!(parse_interactive_support(Provider::Claude, claude_help).is_ok());
        assert!(parse_interactive_support(Provider::Claude, "no such flag").is_err());
        assert!(parse_interactive_support(Provider::Claude, "--input-format text only").is_err());
        assert!(parse_interactive_support(Provider::Agy, claude_help).is_ok());
        assert!(parse_interactive_support(Provider::Agy, "--output-format text").is_err());
        assert!(parse_interactive_support(
            Provider::Pi,
            "--mode <mode>   possible values: json, rpc"
        )
        .is_ok());
        assert!(parse_interactive_support(Provider::Pi, "--mode json").is_err());
        assert!(parse_interactive_support(Provider::Opencode, "opencode acp server").is_ok());
        assert!(parse_interactive_support(Provider::Opencode, "   ").is_err());

        // EOF before the closing event keeps partial telemetry and reports it.
        let (mut s, _buffer) = session(Provider::Claude, None);
        s.send_message("prompt").unwrap();
        ingest(
            &mut s,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool-1","name":"Read"}]}}"#,
        );
        let interrupted = s.finish_interrupted();
        assert_eq!(interrupted.running_tools, Some(vec!["Read".to_string()]));
        let finished = s.finish();
        assert_eq!(
            finished.error.as_deref(),
            Some("claude terminou sem evento 'result'")
        );

        // Garbage lines are ignored and do not corrupt the stream.
        ingest(&mut s, "");
        ingest(&mut s, "not a json line");
        assert_eq!(s.tool_view(), ToolView::Open(vec!["Read".to_string()]));

        s.cancel().unwrap();
        assert!(s.finish().error.is_none());
        assert!(s.cancel().is_ok());
    }

    #[test]
    fn has_active_turn_tracks_pending_and_settled_prompts() {
        let (mut s, buffer) = session(Provider::Opencode, None);
        assert!(!s.has_active_turn());

        // Queued behind the handshake: still an active turn.
        s.send_message("primeiro prompt").unwrap();
        assert!(s.has_active_turn());

        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
        );
        ingest(
            &mut s,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sid-1"}}"#,
        );
        assert!(s.has_active_turn(), "the dispatched prompt is in flight");

        let prompt_id = frames(&buffer)
            .iter()
            .find_map(|frame| {
                (frame.get("method").and_then(|v| v.as_str()) == Some("session/prompt"))
                    .then(|| frame.get("id").and_then(|v| v.as_u64()))
                    .flatten()
            })
            .expect("session/prompt frame");
        ingest(
            &mut s,
            &format!(
                r#"{{"jsonrpc":"2.0","id":{prompt_id},"result":{{"stopReason":"end_turn"}}}}"#
            ),
        );
        assert!(!s.has_active_turn());
        assert!(s.finish().error.is_none());
    }

    #[test]
    fn finish_rejects_a_session_that_died_before_its_turn() {
        let (mut s, _buffer) = session(Provider::Opencode, None);
        s.send_message("prompt").unwrap();
        let error = s.finish().error.expect("premature death must be an error");
        assert!(error.contains("handshake"), "{error}");

        let (mut s, _buffer) = session(Provider::Claude, None);
        s.in_turn = true;
        let error = s
            .finish()
            .error
            .expect("missing settled event must be an error");
        assert!(error.contains("result"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn spawn_shutdown_closes_stdin_and_reaps_the_child() {
        use std::io::Write as _;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let script_path = dir.path().join("fake-claude.sh");
        {
            let mut script = std::fs::File::create(&script_path).unwrap();
            script
                .write_all(
                    b"#!/bin/sh\nread -r line\nprintf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\"}'\nprintf '%s\\n' '{\"type\":\"result\",\"num_turns\":1,\"is_error\":false}'\nwhile read -r line; do :; done\n",
                )
                .unwrap();
        }
        let argv = vec![OsString::from("/bin/sh"), script_path.into_os_string()];
        let mut session =
            InteractiveSession::spawn(&argv, &[], dir.path(), Provider::Claude, None).unwrap();
        session.send_message("prompt").unwrap();

        let mut saw_turn_complete = false;
        for _ in 0..100 {
            match session.poll_event(Duration::from_millis(50)).unwrap() {
                InteractivePoll::Event(InteractiveEvent::TurnComplete { error, .. }) => {
                    assert!(error.is_none(), "{error:?}");
                    saw_turn_complete = true;
                    break;
                }
                InteractivePoll::Event(_) => {}
                InteractivePoll::Timeout => {}
                InteractivePoll::Eof => break,
            }
        }
        assert!(saw_turn_complete, "the fake CLI never completed its turn");
        assert!(!session.has_active_turn());

        // Closing stdin lets the fake CLI leave its read loop; `shutdown` must reap it and
        // record a clean exit instead of leaving it behind.
        session.shutdown().unwrap();
        assert_eq!(
            session.exit_status.and_then(|status| status.code()),
            Some(0)
        );
        assert!(session.finish().error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn finish_validates_the_child_exit_status() {
        use std::os::unix::process::ExitStatusExt;

        let (mut s, _buffer) = session(Provider::Claude, None);
        s.send_message("prompt").unwrap();
        ingest(
            &mut s,
            r#"{"type":"result","num_turns":1,"is_error":false}"#,
        );
        assert!(s.finish().error.is_none());

        s.exit_status = Some(ExitStatus::from_raw(1 << 8));
        let error = s
            .finish()
            .error
            .expect("a nonzero child exit must be an error");
        assert!(error.contains("código de saída 1"), "{error}");

        s.exit_status = Some(ExitStatus::from_raw(0));
        assert!(s.finish().error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cancel_still_kills_and_reaps_child_when_send_frame_hits_broken_pipe() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec <&-; sleep 60"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        let stdin = child.stdin.take().expect("piped stdin");
        // Give the child a moment to close fd 0 so writes return BrokenPipe.
        std::thread::sleep(Duration::from_millis(80));

        let (mut s, _buf) = session(Provider::Claude, None);
        s.writer = Some(Box::new(stdin));
        s.child = Some(child);

        s.cancel()
            .expect("cancel should tolerate BrokenPipe and still clean up");
        assert!(s.writer.is_none());
        assert!(s.child.is_none());
        // Child must be reaped (no live process and no zombie left behind).
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        assert!(!alive, "child pid {pid} leaked after cancel");
    }

    #[test]
    fn stage_budget_limits_checks_turns_tokens_excluding_cache_and_cost_usd() {
        let limits = StageBudgetLimits {
            max_turns: Some(3),
            max_tokens: Some(1_000),
            max_cost_usd: Some(0.50),
        };
        // Cache read tokens must NOT count toward max_tokens.
        let ok = Usage {
            turns: Some(3),
            input_tokens: Some(600),
            output_tokens: Some(400),
            cache_read_tokens: Some(50_000),
            cost_usd: Some(0.50),
        };
        assert_eq!(limits.exceeded_reason(&ok), None);
        assert!(limits.exhausted_pre_stage_reason(&ok).is_some());

        let over_turns = Usage {
            turns: Some(4),
            ..ok.clone()
        };
        assert!(limits
            .exceeded_reason(&over_turns)
            .unwrap()
            .contains("turnos"));

        let over_tokens = Usage {
            input_tokens: Some(601),
            ..ok.clone()
        };
        assert!(limits
            .exceeded_reason(&over_tokens)
            .unwrap()
            .contains("tokens"));

        let over_cost = Usage {
            cost_usd: Some(0.51),
            ..ok.clone()
        };
        assert!(limits
            .exceeded_reason(&over_cost)
            .unwrap()
            .contains("custo"));

        // Missing cost_usd (e.g. agy) does not trigger max_cost_usd.
        let no_cost = Usage {
            turns: Some(1),
            input_tokens: Some(10),
            output_tokens: Some(10),
            cache_read_tokens: None,
            cost_usd: None,
        };
        assert_eq!(limits.exceeded_reason(&no_cost), None);
        assert_eq!(limits.exhausted_pre_stage_reason(&no_cost), None);
    }
}
