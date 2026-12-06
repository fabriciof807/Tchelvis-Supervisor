//! `tchelvis workflow`: list, run, status, resume, skip, abort and stop workflow runs.

use crate::loops::pipeline::{
    ensure_pipeline_run_dir, is_run_interrupted, load_pipeline_definition, load_pipeline_state,
    process_alive, GitPipelineOps, PipelineLoopExecutor, PipelineRunner, WorkflowRunState,
    WorkflowRunStatus, MAX_PIPELINE_RUN_ID_LEN,
};
use crate::loops::workflow::is_valid_slug;
use crate::loops::workflow_exec::LoopEngineExecutor;
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Message shown when `run` meets a loop file inside `.loops/workflows/`.
pub const OLD_LAYOUT_MESSAGE: &str =
    "old .loops layout detected; see docs/migrations/2026-12-loops-layout.md";

#[derive(Debug, Subcommand)]
pub enum WorkflowCommands {
    /// List workflow definitions and their latest runs
    List,
    /// Start a workflow run and print its run id
    Run {
        /// Workflow name (file `.loops/workflows/<name>.toml`)
        name: String,
        /// Use this run id instead of a generated one
        #[arg(long)]
        run_id: Option<String>,
        /// Run in a new session; stdout/stderr go to `.loops/workflow-runs/<id>/runner.log`
        #[arg(long)]
        background: bool,
    },
    /// Show the state of a workflow run
    Status {
        /// Workflow run id
        run_id: String,
        /// Output the state as JSON
        #[arg(long)]
        json: bool,
    },
    /// Resume a paused workflow run at its current step
    Resume {
        /// Workflow run id
        run_id: String,
        /// Replace the step prompt with this text
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        /// Replace the step prompt with the contents of this file
        #[arg(long)]
        prompt_file: Option<PathBuf>,
    },
    /// Skip the current step of a paused workflow run and continue
    Skip {
        /// Workflow run id
        run_id: String,
    },
    /// Abort a paused or interrupted workflow run
    Abort {
        /// Workflow run id
        run_id: String,
    },
    /// Stop the loop of the active step (the workflow becomes Cancelled)
    Stop {
        /// Workflow run id
        run_id: String,
    },
}

/// Side effects the command layer delegates, so tests can fake them.
pub struct Hooks<'a> {
    /// Stops a loop run by id (real: `tchelvis loop stop <id>`).
    pub stop_loop: &'a dyn Fn(&str) -> Result<()>,
    /// Starts `tchelvis workflow run <name> --run-id <id>` detached with its log file.
    pub spawn_background: &'a dyn Fn(&Path, &str, &str) -> Result<()>,
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn runs_dir(repo: &Path) -> PathBuf {
    repo.join(".loops").join("workflow-runs")
}

fn run_dir_checked(repo: &Path, run_id: &str) -> Result<PathBuf> {
    if !is_valid_slug(run_id, MAX_PIPELINE_RUN_ID_LEN) {
        bail!("invalid run id: '{run_id}'");
    }
    Ok(runs_dir(repo).join(run_id))
}

fn load_run(repo: &Path, run_id: &str) -> Result<WorkflowRunState> {
    let dir = run_dir_checked(repo, run_id)?;
    if !dir.join("state.json").is_file() {
        bail!("workflow run '{run_id}' not found");
    }
    load_pipeline_state(&dir)
}

fn status_label(state: &WorkflowRunState) -> String {
    if is_run_interrupted(state, process_alive) {
        "interrupted".to_string()
    } else {
        format!("{:?}", state.status).to_lowercase()
    }
}

fn all_runs(repo: &Path) -> Vec<WorkflowRunState> {
    let mut runs: Vec<WorkflowRunState> = fs::read_dir(runs_dir(repo))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| load_pipeline_state(&e.path()).ok())
        .collect();
    runs.sort_by(|a, b| {
        (a.started_at_ms, &a.pipeline_run_id).cmp(&(b.started_at_ms, &b.pipeline_run_id))
    });
    runs
}

/// One workflow per repo: refuses while a `Running` run still has a live runner.
fn ensure_no_running(repo: &Path) -> Result<()> {
    for state in all_runs(repo) {
        if state.status == WorkflowRunStatus::Running && !is_run_interrupted(&state, process_alive)
        {
            bail!("a workflow is already running: {}", state.pipeline_run_id);
        }
    }
    Ok(())
}

fn is_loop_file(raw: &str) -> bool {
    let has = |tag: &str| raw.lines().any(|l| l.trim() == tag);
    has("[[stages]]") && !has("[[steps]]")
}

fn workflow_file(repo: &Path, name: &str) -> PathBuf {
    repo.join(".loops")
        .join("workflows")
        .join(format!("{name}.toml"))
}

fn generated_run_id(name: &str) -> String {
    let id = format!("{name}-{}", now_ms());
    id.chars().take(MAX_PIPELINE_RUN_ID_LEN).collect()
}

fn list(repo: &Path, out: &mut dyn Write) -> Result<()> {
    let runs = all_runs(repo);
    let dir = repo.join(".loops").join("workflows");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension().and_then(|x| x.to_str()) == Some("toml"))
                .then(|| p.file_stem().map(|s| s.to_string_lossy().to_string()))
                .flatten()
        })
        .collect();
    names.sort();
    if names.is_empty() {
        writeln!(out, "No workflows found in .loops/workflows/")?;
        return Ok(());
    }
    for name in names {
        let raw = fs::read_to_string(workflow_file(repo, &name)).unwrap_or_default();
        if is_loop_file(&raw) {
            writeln!(out, "{name}\tlegacy loop file")?;
            continue;
        }
        let latest = runs.iter().rev().find(|r| r.workflow_name == name);
        match latest {
            Some(r) => writeln!(
                out,
                "{name}\tlatest run: {} ({})",
                r.pipeline_run_id,
                status_label(r)
            )?,
            None => writeln!(out, "{name}\tno runs")?,
        }
    }
    Ok(())
}

fn print_state(state: &WorkflowRunState, json: bool, out: &mut dyn Write) -> Result<()> {
    if json {
        let mut value = serde_json::to_value(state)?;
        value["interrupted"] = is_run_interrupted(state, process_alive).into();
        value["display_status"] = status_label(state).into();
        writeln!(out, "{}", serde_json::to_string_pretty(&value)?)?;
        return Ok(());
    }
    writeln!(out, "run: {}", state.pipeline_run_id)?;
    writeln!(out, "workflow: {}", state.workflow_name)?;
    writeln!(out, "status: {}", status_label(state))?;
    writeln!(out, "branch: {}", state.branch)?;
    writeln!(
        out,
        "step: {}/{}",
        state.current_step_index + 1,
        state.steps.len()
    )?;
    for s in &state.steps {
        let loop_run = s.loop_run_id.as_deref().unwrap_or("-");
        let reason = s.reason.as_deref().unwrap_or("");
        writeln!(
            out,
            "  [{}] {} ({}) {:?} loop_run={loop_run} {reason}",
            s.step_index, s.step_id, s.loop_name, s.status
        )?;
    }
    Ok(())
}

fn finish(state: &WorkflowRunState, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "{}: {}", state.pipeline_run_id, status_label(state))?;
    Ok(())
}

/// Executes one parsed command against `repo`, writing user-facing output to `out`.
pub fn run_command<E: PipelineLoopExecutor>(
    repo: &Path,
    cmd: WorkflowCommands,
    exec: &mut E,
    hooks: &Hooks<'_>,
    out: &mut dyn Write,
) -> Result<()> {
    match cmd {
        WorkflowCommands::List => list(repo, out),
        WorkflowCommands::Status { run_id, json } => {
            print_state(&load_run(repo, &run_id)?, json, out)
        }
        WorkflowCommands::Run {
            name,
            run_id,
            background,
        } => {
            let path = workflow_file(repo, &name);
            if let Ok(raw) = fs::read_to_string(&path) {
                if is_loop_file(&raw) {
                    bail!("{OLD_LAYOUT_MESSAGE}");
                }
            }
            let definition = load_pipeline_definition(repo, &name)?;
            let run_id = run_id.unwrap_or_else(|| generated_run_id(&name));
            let dir = run_dir_checked(repo, &run_id)?;
            if dir.join("state.json").exists() {
                bail!("workflow run '{run_id}' already exists");
            }
            ensure_no_running(repo)?;
            writeln!(out, "{run_id}")?;
            if background {
                ensure_pipeline_run_dir(repo, &run_id)?;
                return (hooks.spawn_background)(repo, &name, &run_id);
            }
            let mut git = GitPipelineOps::new(repo);
            let state = PipelineRunner::new(repo, &mut git, exec).start(&definition, &run_id)?;
            finish(&state, out)
        }
        WorkflowCommands::Resume {
            run_id,
            prompt,
            prompt_file,
        } => {
            let prompt = match prompt_file {
                Some(p) => Some(
                    fs::read_to_string(&p)
                        .with_context(|| format!("failed to read {}", p.display()))?,
                ),
                None => prompt,
            };
            let state = load_run(repo, &run_id)?;
            let definition = load_pipeline_definition(repo, &state.workflow_name)?;
            ensure_no_running(repo)?;
            let mut git = GitPipelineOps::new(repo);
            let state = PipelineRunner::new(repo, &mut git, exec).resume_step(
                &definition,
                &run_id,
                prompt,
            )?;
            finish(&state, out)
        }
        WorkflowCommands::Skip { run_id } => {
            let state = load_run(repo, &run_id)?;
            let definition = load_pipeline_definition(repo, &state.workflow_name)?;
            ensure_no_running(repo)?;
            let mut git = GitPipelineOps::new(repo);
            let state =
                PipelineRunner::new(repo, &mut git, exec).skip_step(&definition, &run_id)?;
            finish(&state, out)
        }
        WorkflowCommands::Abort { run_id } => {
            load_run(repo, &run_id)?;
            let mut git = GitPipelineOps::new(repo);
            let state = PipelineRunner::new(repo, &mut git, exec).abort_run(&run_id)?;
            finish(&state, out)
        }
        WorkflowCommands::Stop { run_id } => {
            let state = load_run(repo, &run_id)?;
            let loop_id = match (&state.status, &state.active_loop_run_id) {
                (WorkflowRunStatus::Running, Some(id)) => id.clone(),
                _ => bail!("workflow run '{run_id}' has no active loop to stop"),
            };
            (hooks.stop_loop)(&loop_id)?;
            writeln!(out, "stop requested for loop {loop_id}")?;
            Ok(())
        }
    }
}

fn git_toplevel() -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to run git rev-parse")?;
    if !out.status.success() {
        bail!("not inside a git repository");
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn real_stop(loop_id: &str) -> Result<()> {
    let exe = std::env::current_exe().context("failed to locate the current executable")?;
    let status = Command::new(exe)
        .args(["loop", "stop", loop_id])
        .status()
        .context("failed to run 'loop stop'")?;
    if !status.success() {
        bail!("'tchelvis loop stop {loop_id}' exited with {status}");
    }
    Ok(())
}

fn real_spawn(repo: &Path, name: &str, run_id: &str) -> Result<()> {
    let exe = std::env::current_exe().context("failed to locate the current executable")?;
    let log_path = runs_dir(repo).join(run_id).join("runner.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    let err = log.try_clone()?;
    let mut cmd = Command::new(exe);
    cmd.current_dir(repo)
        .args(["workflow", "run", name, "--run-id", run_id])
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err);
    // SAFETY: only async-signal-safe `setsid` runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("failed to start background runner")?;
    Ok(())
}

/// Entry point used by `main`; returns the process exit code.
pub fn execute_workflow_command(cmd: WorkflowCommands) -> i32 {
    let result = (|| -> Result<()> {
        let repo = git_toplevel()?;
        let mut exec = LoopEngineExecutor::new(&repo);
        let hooks = Hooks {
            stop_loop: &real_stop,
            spawn_background: &real_spawn,
        };
        let mut stdout = std::io::stdout();
        run_command(&repo, cmd, &mut exec, &hooks, &mut stdout)
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {}", anyhow!("{e:#}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::pipeline::{
        save_pipeline_state, PipelineStepRequest, PipelineStepResult, StepOutcomeStatus,
    };
    use crate::loops::state::RunStatus;
    use std::cell::RefCell;
    use tempfile::TempDir;

    struct FakeExec {
        status: RunStatus,
        calls: usize,
    }

    impl PipelineLoopExecutor for FakeExec {
        fn run_step(&mut self, req: &PipelineStepRequest) -> Result<PipelineStepResult> {
            self.calls += 1;
            Ok(PipelineStepResult {
                loop_run_id: req.loop_run_id.clone(),
                status: self.status,
                final_tree: None,
                reason: Some("fake".into()),
            })
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    }

    fn repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        git(dir.path(), &["init", "-q"]);
        let wf = dir.path().join(".loops/workflows");
        fs::create_dir_all(&wf).unwrap();
        fs::write(
            wf.join("two.toml"),
            "name = \"two\"\n[[steps]]\nid = \"a\"\nloop = \"fast\"\nprompt = \"do a\"\n[[steps]]\nid = \"b\"\nloop = \"fast\"\nprompt = \"do b\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("f.txt"), "x").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    fn exec_cmd(
        repo: &Path,
        cmd: WorkflowCommands,
        status: RunStatus,
    ) -> (Result<()>, String, usize) {
        let mut exec = FakeExec { status, calls: 0 };
        let stopped = RefCell::new(Vec::new());
        let stop = |id: &str| -> Result<()> {
            stopped.borrow_mut().push(id.to_string());
            Ok(())
        };
        let spawn = |_: &Path, _: &str, _: &str| -> Result<()> { Ok(()) };
        let hooks = Hooks {
            stop_loop: &stop,
            spawn_background: &spawn,
        };
        let mut out = Vec::new();
        let res = run_command(repo, cmd, &mut exec, &hooks, &mut out);
        let mut text = String::from_utf8(out).unwrap();
        text.push_str(&stopped.borrow().join(","));
        (res, text, exec.calls)
    }

    fn run(name: &str, id: &str) -> WorkflowCommands {
        WorkflowCommands::Run {
            name: name.into(),
            run_id: Some(id.into()),
            background: false,
        }
    }

    #[test]
    fn run_status_json_and_list() {
        let dir = repo();
        let (res, out, calls) = exec_cmd(dir.path(), run("two", "r1"), RunStatus::Pass);
        res.unwrap();
        assert_eq!(calls, 2);
        assert!(out.contains("r1: completed"), "{out}");

        let (res, out, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Status {
                run_id: "r1".into(),
                json: true,
            },
            RunStatus::Pass,
        );
        res.unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["status"], "COMPLETED");
        assert_eq!(v["interrupted"], false);

        let (res, out, _) = exec_cmd(dir.path(), WorkflowCommands::List, RunStatus::Pass);
        res.unwrap();
        assert!(out.contains("two\tlatest run: r1 (completed)"), "{out}");
    }

    #[test]
    fn pause_resume_skip_abort() {
        let dir = repo();
        let (res, out, _) = exec_cmd(dir.path(), run("two", "r2"), RunStatus::Error);
        res.unwrap();
        assert!(out.contains("r2: paused"), "{out}");

        let (res, out, calls) = exec_cmd(
            dir.path(),
            WorkflowCommands::Resume {
                run_id: "r2".into(),
                prompt: Some("new".into()),
                prompt_file: None,
            },
            RunStatus::Pass,
        );
        res.unwrap();
        assert_eq!(calls, 2, "{out}");

        let (res, _, _) = exec_cmd(dir.path(), run("two", "r3"), RunStatus::Error);
        res.unwrap();
        let (res, out, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Skip {
                run_id: "r3".into(),
            },
            RunStatus::Pass,
        );
        res.unwrap();
        assert!(out.contains("r3: completed"), "{out}");

        let (res, _, _) = exec_cmd(dir.path(), run("two", "r4"), RunStatus::Error);
        res.unwrap();
        let (res, out, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Abort {
                run_id: "r4".into(),
            },
            RunStatus::Pass,
        );
        res.unwrap();
        assert!(out.contains("r4: aborted"), "{out}");
    }

    fn running_state(dir: &Path, id: &str, pid: Option<u32>, active: Option<&str>) {
        let (res, _, _) = exec_cmd(dir, run("two", id), RunStatus::Error);
        res.unwrap();
        let run_dir = runs_dir(dir).join(id);
        let mut s = load_pipeline_state(&run_dir).unwrap();
        s.status = WorkflowRunStatus::Running;
        s.steps[0].status = StepOutcomeStatus::Running;
        s.runner_pid = pid;
        s.active_loop_run_id = active.map(str::to_string);
        save_pipeline_state(&run_dir, &s).unwrap();
    }

    #[test]
    fn concurrent_run_refused_but_interrupted_does_not_block() {
        let dir = repo();
        running_state(dir.path(), "live", Some(std::process::id()), Some("loop-1"));
        let (res, _, _) = exec_cmd(dir.path(), run("two", "r5"), RunStatus::Pass);
        assert_eq!(
            res.unwrap_err().to_string(),
            "a workflow is already running: live"
        );

        let dir = repo();
        running_state(dir.path(), "dead", Some(u32::MAX - 1), None);
        let (res, _, _) = exec_cmd(dir.path(), run("two", "r6"), RunStatus::Pass);
        res.unwrap();
        let (res, out, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Status {
                run_id: "dead".into(),
                json: false,
            },
            RunStatus::Pass,
        );
        res.unwrap();
        assert!(out.contains("status: interrupted"), "{out}");
        let (res, out, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Abort {
                run_id: "dead".into(),
            },
            RunStatus::Pass,
        );
        res.unwrap();
        assert!(out.contains("dead: aborted"), "{out}");
    }

    #[test]
    fn stop_targets_active_loop() {
        let dir = repo();
        running_state(dir.path(), "live", Some(std::process::id()), Some("loop-9"));
        let (res, out, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Stop {
                run_id: "live".into(),
            },
            RunStatus::Pass,
        );
        res.unwrap();
        assert!(out.ends_with("loop-9"), "{out}");

        let (res, _, _) = exec_cmd(
            dir.path(),
            WorkflowCommands::Stop {
                run_id: "nope".into(),
            },
            RunStatus::Pass,
        );
        assert!(res.is_err());
    }

    #[test]
    fn cancelled_step_marks_workflow_cancelled() {
        let dir = repo();
        let (res, out, _) = exec_cmd(dir.path(), run("two", "r7"), RunStatus::Cancelled);
        res.unwrap();
        assert!(out.contains("r7: cancelled"), "{out}");
    }

    #[test]
    fn run_refuses_legacy_loop_file() {
        let dir = repo();
        fs::write(
            dir.path().join(".loops/workflows/old.toml"),
            "name = \"old\"\n[[stages]]\nid = \"s\"\n",
        )
        .unwrap();
        let (res, _, calls) = exec_cmd(dir.path(), run("old", "r8"), RunStatus::Pass);
        assert_eq!(res.unwrap_err().to_string(), OLD_LAYOUT_MESSAGE);
        assert_eq!(calls, 0);
    }

    #[test]
    fn background_run_prints_id_and_spawns() {
        let dir = repo();
        let spawned = RefCell::new(Vec::new());
        let stop = |_: &str| -> Result<()> { Ok(()) };
        let spawn = |_: &Path, n: &str, id: &str| -> Result<()> {
            spawned.borrow_mut().push(format!("{n}/{id}"));
            Ok(())
        };
        let hooks = Hooks {
            stop_loop: &stop,
            spawn_background: &spawn,
        };
        let mut exec = FakeExec {
            status: RunStatus::Pass,
            calls: 0,
        };
        let mut out = Vec::new();
        run_command(
            dir.path(),
            WorkflowCommands::Run {
                name: "two".into(),
                run_id: Some("bg1".into()),
                background: true,
            },
            &mut exec,
            &hooks,
            &mut out,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "bg1\n");
        assert_eq!(*spawned.borrow(), vec!["two/bg1".to_string()]);
        assert_eq!(exec.calls, 0);
        assert!(runs_dir(dir.path()).join("bg1").is_dir());
    }

    #[test]
    fn help_lists_seven_subcommands() {
        use clap::CommandFactory;
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: WorkflowCommands,
        }
        let cmd = Wrapper::command();
        let names: Vec<_> = cmd
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        assert_eq!(
            names,
            ["list", "run", "status", "resume", "skip", "abort", "stop"]
        );
    }
}
