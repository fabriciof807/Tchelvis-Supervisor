//! Injectable boundary for launching `tchelvis <args>` from the TUI.
//!
//! Mirrors the Board's `[l]` mechanism: `--detach` when running inside a
//! `HC_TERMINAL_ID` terminal, otherwise a background process with null stdio.

use anyhow::Result;
use std::path::Path;
use std::process::{Command, Stdio};

pub trait Spawner: std::fmt::Debug + Send + Sync {
    /// Spawns `tchelvis <args>` with `cwd` as working directory.
    fn spawn(&self, cwd: &Path, args: &[String]) -> Result<()>;
}

/// Real spawner: re-executes the current binary.
#[derive(Debug, Default)]
pub struct ProcessSpawner;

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
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()?;
        Ok(())
    }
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
