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
        if std::env::var_os("HC_TERMINAL_ID").is_some() {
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
