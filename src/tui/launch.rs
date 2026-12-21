//! Injectable boundary for launching `tchelvis <args>` from the TUI.
//!
//! Mirrors the Board's `[l]` mechanism: `--detach` when running inside a
//! `HC_TERMINAL_ID` terminal, otherwise a background process with null stdin/stdout
//! and non-blocking piped stderr capture so early child failures surface in the TUI.

use crate::assistant::text::strip_ansi_and_control;
use crate::logging::redact_secrets;
use anyhow::Result;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const MAX_STDERR_BYTES: u64 = 4096;
const MAX_FAILURE_CHARS: usize = 160;

pub trait Spawner: std::fmt::Debug + Send + Sync {
    /// Spawns `tchelvis <args>` with `cwd` as working directory.
    fn spawn(&self, cwd: &Path, args: &[String]) -> Result<()>;

    /// Drains any recorded early-exit failure messages from backgrounded child processes.
    fn drain_failures(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Real spawner: re-executes the current binary and captures early child failures
/// asynchronously without blocking the Ratatui render loop.
#[derive(Debug, Default)]
pub struct ProcessSpawner {
    failures: Arc<Mutex<Vec<String>>>,
}

impl ProcessSpawner {
    fn spawn_command(&self, mut cmd: Command) -> Result<()> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let stderr = child.stderr.take();
        let failures = Arc::clone(&self.failures);
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut err_pipe) = stderr {
                let _ = err_pipe
                    .by_ref()
                    .take(MAX_STDERR_BYTES)
                    .read_to_end(&mut buf);
                // Drain remaining bytes so a noisy child never blocks on a full pipe.
                let _ = io::copy(&mut err_pipe, &mut io::sink());
            }
            if let Ok(status) = child.wait() {
                if !status.success() {
                    let msg = summarize_failure(&buf, status.code());
                    let mut guard = failures.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(msg);
                }
            }
        });
        Ok(())
    }
}

fn summarize_failure(stderr_bytes: &[u8], exit_code: Option<i32>) -> String {
    let raw = String::from_utf8_lossy(stderr_bytes);
    let last_line = raw.lines().rev().find_map(|line| {
        let cleaned = redact_secrets(&strip_ansi_and_control(line));
        let trimmed = cleaned.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    });
    match last_line {
        Some(line) => truncate_chars(&line, MAX_FAILURE_CHARS),
        None => match exit_code {
            Some(code) => format!("exit code {code}"),
            None => "terminated by signal".to_string(),
        },
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

impl Spawner for ProcessSpawner {
    fn spawn(&self, cwd: &Path, args: &[String]) -> Result<()> {
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.current_dir(cwd).args(args);
        // `workflow` runs detach themselves (`--background`); it has no `--detach` flag.
        if std::env::var_os("HC_TERMINAL_ID").is_some()
            && args.first().map(String::as_str) != Some("workflow")
        {
            cmd.arg("--detach");
        }
        self.spawn_command(cmd)
    }

    fn drain_failures(&self) -> Vec<String> {
        let mut guard = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }
}

/// Args for running a loop bound to a ticket.
pub fn run_ticket_args(loop_name: &str, ticket_id: &str) -> Vec<String> {
    vec![
        "loop".into(),
        "run".into(),
        loop_name.into(),
        "--ticket".into(),
        ticket_id.into(),
    ]
}

/// Args for running a loop with an inline prompt.
pub fn run_prompt_args(loop_name: &str, prompt: &str) -> Vec<String> {
    vec!["loop".into(), "run".into(), loop_name.into(), prompt.into()]
}

/// Args for running a loop with an input file.
pub fn run_input_file_args(loop_name: &str, path: &str) -> Vec<String> {
    vec![
        "loop".into(),
        "run".into(),
        loop_name.into(),
        "--input-file".into(),
        path.into(),
    ]
}

/// Args for starting a workflow run in the background.
pub fn workflow_run_args(name: &str) -> Vec<String> {
    vec![
        "workflow".into(),
        "run".into(),
        name.into(),
        "--background".into(),
    ]
}

/// Args for resuming a paused workflow run, optionally replacing the step prompt.
pub fn workflow_resume_args(run_id: &str, prompt: Option<&str>) -> Vec<String> {
    let mut args = vec!["workflow".into(), "resume".into(), run_id.into()];
    if let Some(p) = prompt.filter(|p| !p.trim().is_empty()) {
        args.push("--prompt".into());
        args.push(p.into());
    }
    args
}

/// Args for `workflow skip|abort|stop <run-id>`.
pub fn workflow_control_args(verb: &str, run_id: &str) -> Vec<String> {
    vec!["workflow".into(), verb.into(), run_id.into()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn run_ticket_args_has_exact_shape() {
        assert_eq!(
            run_ticket_args("worker-reviewer", "feat/01"),
            vec!["loop", "run", "worker-reviewer", "--ticket", "feat/01"]
        );
    }

    #[test]
    fn process_spawner_captures_stderr_and_exit_code_fallback_asynchronously() {
        let spawner = ProcessSpawner::default();

        // Failing child with ANSI stderr -> sanitized last non-empty line.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '\\033[31mfirst line\\nreal error\\033[0m\\n\\n' >&2; exit 2",
        ]);
        spawner.spawn_command(cmd).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut drained = Vec::new();
        while Instant::now() < deadline && drained.is_empty() {
            drained = spawner.drain_failures();
            if drained.is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(drained, vec!["real error".to_string()]);
        assert!(spawner.drain_failures().is_empty());

        // Failing child with empty stderr -> falls back to exit code.
        let mut cmd2 = Command::new("/bin/sh");
        cmd2.args(["-c", "exit 7"]);
        spawner.spawn_command(cmd2).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut drained2 = Vec::new();
        while Instant::now() < deadline && drained2.is_empty() {
            drained2 = spawner.drain_failures();
            if drained2.is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(drained2, vec!["exit code 7".to_string()]);
    }
}
