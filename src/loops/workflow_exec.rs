//! Real `PipelineLoopExecutor`: runs one workflow step as a blocking loop run.

use crate::loops::pipeline::{
    ensure_pipeline_run_dir, PipelineLoopExecutor, PipelineStepRequest, PipelineStepResult,
    StepInput,
};
use crate::loops::state::{load_state, RunState, RunStatus};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Everything needed to launch the loop for one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopInvocation {
    pub repo_root: PathBuf,
    pub loop_name: String,
    pub input_file: PathBuf,
    pub base_commit: String,
    pub run_id: String,
}

/// Injectable boundary: how the loop is launched and how git trees are resolved.
pub trait LoopBackend {
    /// Runs the loop to completion. Returns diagnostic text (e.g. stderr tail) used
    /// when the loop leaves no readable state. A non-zero exit is not an error here:
    /// the `RunState` is the source of truth.
    fn run_loop(&mut self, inv: &LoopInvocation) -> Result<String>;
    /// Tree id of the tip of `branch`.
    fn branch_tree(&self, repo_root: &Path, branch: &str) -> Result<String>;
}

/// Backend that spawns `tchelvis loop run ...` as a subprocess.
pub struct SubprocessLoopBackend;

impl LoopBackend for SubprocessLoopBackend {
    fn run_loop(&mut self, inv: &LoopInvocation) -> Result<String> {
        let exe = std::env::current_exe().context("falha ao localizar o executável atual")?;
        let out = Command::new(exe)
            .current_dir(&inv.repo_root)
            .args(["loop", "run", &inv.loop_name, "--input-file"])
            .arg(&inv.input_file)
            .args(["--from-ref", &inv.base_commit])
            .args(["--run-id", &inv.run_id, "--commit-on-pass"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("falha ao executar 'loop run'")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(5).collect();
        Ok(tail.into_iter().rev().collect::<Vec<_>>().join("\n"))
    }

    fn branch_tree(&self, repo_root: &Path, branch: &str) -> Result<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("refs/heads/{branch}^{{tree}}"))
            .output()
            .context("falha ao executar git rev-parse")?;
        if !out.status.success() {
            bail!(
                "não foi possível resolver a árvore da branch '{branch}': {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if (tree.len() != 40 && tree.len() != 64) || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("árvore inválida para a branch '{branch}': {tree:?}");
        }
        Ok(tree)
    }
}

pub struct LoopEngineExecutor<B: LoopBackend> {
    repo_root: PathBuf,
    backend: B,
}

impl LoopEngineExecutor<SubprocessLoopBackend> {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self::with_backend(repo_root, SubprocessLoopBackend)
    }
}

impl<B: LoopBackend> LoopEngineExecutor<B> {
    pub fn with_backend(repo_root: impl Into<PathBuf>, backend: B) -> Self {
        Self {
            repo_root: repo_root.into(),
            backend,
        }
    }

    /// Writes the step input to `.loops/workflow-runs/<id>/step-<n>-input.md`.
    fn write_input(&self, req: &PipelineStepRequest) -> Result<PathBuf> {
        let text = match &req.input {
            StepInput::Prompt(p) => p.clone(),
            StepInput::InputFile(rel) => {
                let path = self.repo_root.join(rel);
                if fs::symlink_metadata(&path)
                    .with_context(|| format!("falha ao verificar {}", path.display()))?
                    .file_type()
                    .is_symlink()
                {
                    bail!("'{}' é um link simbólico e foi recusado", path.display());
                }
                fs::read_to_string(&path)
                    .with_context(|| format!("falha ao ler {}", path.display()))?
            }
        };
        let dir = ensure_pipeline_run_dir(&self.repo_root, &req.pipeline_run_id)?;
        let target = dir.join(format!("step-{}-input.md", req.step_index));
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                bail!("'{}' é um link simbólico e foi recusado", target.display());
            }
        }
        fs::write(&target, text)
            .with_context(|| format!("falha ao gravar {}", target.display()))?;
        Ok(target)
    }

    fn result(
        run_id: &str,
        status: RunStatus,
        reason: Option<String>,
        final_tree: Option<String>,
    ) -> PipelineStepResult {
        PipelineStepResult {
            loop_run_id: run_id.to_string(),
            status,
            final_tree,
            reason,
        }
    }

    fn error(run_id: &str, reason: String) -> PipelineStepResult {
        Self::result(run_id, RunStatus::Error, Some(reason), None)
    }

    fn final_tree(&self, req: &PipelineStepRequest, state: &RunState) -> Result<Option<String>> {
        match &state.branch {
            Some(branch) => {
                let tree = self.backend.branch_tree(&self.repo_root, branch)?;
                Ok((tree != req.base_tree).then_some(tree))
            }
            None if state.files.is_empty() => Ok(None),
            None => bail!("o loop terminou em PASS com mudanças, mas sem branch publicada"),
        }
    }
}

impl<B: LoopBackend> PipelineLoopExecutor for LoopEngineExecutor<B> {
    fn run_step(&mut self, req: &PipelineStepRequest) -> Result<PipelineStepResult> {
        let run_id = req.loop_run_id.as_str();
        let input_file = self.write_input(req)?;
        let inv = LoopInvocation {
            repo_root: self.repo_root.clone(),
            loop_name: req.loop_name.clone(),
            input_file,
            base_commit: req.base_commit.clone(),
            run_id: run_id.to_string(),
        };
        let diagnostic = self.backend.run_loop(&inv)?;
        let run_dir = self.repo_root.join(".loops/runs").join(run_id);
        let state = match load_state(&run_dir) {
            Ok(s) => s,
            Err(e) => {
                let detail = if diagnostic.trim().is_empty() {
                    format!("{e:#}")
                } else {
                    diagnostic.trim().to_string()
                };
                return Ok(Self::error(
                    run_id,
                    format!(
                        "o loop '{}' não gerou estado legível: {detail}",
                        req.loop_name
                    ),
                ));
            }
        };
        Ok(match state.status {
            RunStatus::Pass => match self.final_tree(req, &state) {
                Ok(tree) => Self::result(run_id, RunStatus::Pass, state.reason, tree),
                Err(e) => Self::error(run_id, format!("árvore final indeterminada: {e:#}")),
            },
            RunStatus::Running => Self::error(
                run_id,
                "o loop terminou sem estado final (ainda RUNNING)".to_string(),
            ),
            other => Self::result(run_id, other, state.reason, None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::state::save_state;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo() -> (tempfile::TempDir, String, String) {
        let td = tempfile::tempdir().unwrap();
        git(td.path(), &["init", "-q"]);
        fs::write(td.path().join("a.txt"), "a").unwrap();
        git(td.path(), &["add", "a.txt"]);
        git(td.path(), &["commit", "-q", "-m", "init"]);
        let commit = git(td.path(), &["rev-parse", "HEAD"]);
        let tree = git(td.path(), &["rev-parse", "HEAD^{tree}"]);
        (td, commit, tree)
    }

    fn sample_state(run_id: &str, status: RunStatus) -> RunState {
        let raw = format!(
            r#"{{"schema_version":1,"run_id":"{run_id}","workflow":"wf","status":"{}","sandbox":"none","current_cycle":1,"max_cycles":1,"heartbeat_at_ms":0,"last_activity_at_ms":0,"started_at_ms":0}}"#,
            status.as_str()
        );
        crate::loops::state::parse_state(&raw).unwrap()
    }

    /// Fake loop: writes a state.json and optionally a branch with a new file.
    struct FakeBackend {
        status: Option<RunStatus>,
        reason: Option<&'static str>,
        change: bool,
        seen: Vec<LoopInvocation>,
    }

    impl FakeBackend {
        fn new(status: Option<RunStatus>, change: bool) -> Self {
            Self {
                status,
                reason: None,
                change,
                seen: Vec::new(),
            }
        }
    }

    impl LoopBackend for FakeBackend {
        fn run_loop(&mut self, inv: &LoopInvocation) -> Result<String> {
            self.seen.push(inv.clone());
            let Some(status) = self.status else {
                return Ok("modelos não confirmados".into());
            };
            let mut st = sample_state(&inv.run_id, status);
            st.reason = self.reason.map(str::to_string);
            let r = &inv.repo_root;
            let branch = format!("loop/wf-{}", inv.run_id);
            if status == RunStatus::Pass || self.change {
                git(r, &["branch", &branch, &inv.base_commit]);
                if self.change {
                    git(r, &["checkout", "-q", &branch]);
                    fs::write(r.join("b.txt"), "b").unwrap();
                    git(r, &["add", "b.txt"]);
                    git(r, &["commit", "-q", "-m", "step"]);
                    git(r, &["checkout", "-q", "-"]);
                    st.files = vec!["b.txt".into()];
                }
                st.branch = Some(branch);
            }
            let dir = r.join(".loops/runs").join(&inv.run_id);
            fs::create_dir_all(&dir).unwrap();
            save_state(&dir, &st).unwrap();
            Ok(String::new())
        }

        fn branch_tree(&self, repo_root: &Path, branch: &str) -> Result<String> {
            SubprocessLoopBackend.branch_tree(repo_root, branch)
        }
    }

    fn request(commit: &str, tree: &str) -> PipelineStepRequest {
        PipelineStepRequest {
            pipeline_run_id: "pr1".into(),
            step_index: 2,
            step_id: "s".into(),
            loop_name: "wf".into(),
            input: StepInput::Prompt("faça algo".into()),
            base_commit: commit.into(),
            base_tree: tree.into(),
            loop_run_id: "pr1-s2-1".into(),
        }
    }

    fn run(
        status: Option<RunStatus>,
        change: bool,
        reason: Option<&'static str>,
    ) -> (PipelineStepResult, String, tempfile::TempDir) {
        let (td, commit, tree) = init_repo();
        let mut backend = FakeBackend::new(status, change);
        backend.reason = reason;
        let mut ex = LoopEngineExecutor::with_backend(td.path(), backend);
        let res = ex.run_step(&request(&commit, &tree)).unwrap();
        (res, tree, td)
    }

    #[test]
    fn pass_with_tree_change() {
        let (res, base_tree, td) = run(Some(RunStatus::Pass), true, None);
        assert_eq!(res.status, RunStatus::Pass);
        assert_eq!(res.loop_run_id, "pr1-s2-1");
        let tip = git(td.path(), &["rev-parse", "loop/wf-pr1-s2-1^{tree}"]);
        assert_eq!(res.final_tree, Some(tip.clone()));
        assert_ne!(tip, base_tree);
    }

    #[test]
    fn pass_without_tree_change() {
        let (res, _, _td) = run(Some(RunStatus::Pass), false, None);
        assert_eq!(res.status, RunStatus::Pass);
        assert_eq!(res.final_tree, None);
    }

    #[test]
    fn error_escalate_cancelled_map_without_tree() {
        for st in [RunStatus::Error, RunStatus::Escalate, RunStatus::Cancelled] {
            let (res, _, _td) = run(Some(st), true, Some("motivo"));
            assert_eq!(res.status, st);
            assert_eq!(res.reason.as_deref(), Some("motivo"));
            assert_eq!(res.final_tree, None);
        }
    }

    #[test]
    fn missing_state_is_error_with_reason() {
        let (res, _, _td) = run(None, false, None);
        assert_eq!(res.status, RunStatus::Error);
        assert!(res.reason.unwrap().contains("modelos não confirmados"));
        assert_eq!(res.final_tree, None);
    }

    #[test]
    fn pass_with_unresolvable_branch_is_error() {
        struct Broken(FakeBackend);
        impl LoopBackend for Broken {
            fn run_loop(&mut self, inv: &LoopInvocation) -> Result<String> {
                self.0.run_loop(inv)
            }
            fn branch_tree(&self, _: &Path, _: &str) -> Result<String> {
                bail!("boom")
            }
        }
        let (td, commit, tree) = init_repo();
        let mut ex = LoopEngineExecutor::with_backend(
            td.path(),
            Broken(FakeBackend::new(Some(RunStatus::Pass), true)),
        );
        let res = ex.run_step(&request(&commit, &tree)).unwrap();
        assert_eq!(res.status, RunStatus::Error);
        assert!(res.reason.unwrap().contains("boom"));
        assert_eq!(res.final_tree, None);
    }

    #[test]
    fn input_written_to_expected_path_and_passed_to_loop() {
        let (td, commit, tree) = init_repo();
        let mut ex = LoopEngineExecutor::with_backend(
            td.path(),
            FakeBackend::new(Some(RunStatus::Pass), false),
        );
        ex.run_step(&request(&commit, &tree)).unwrap();
        let expected = td.path().join(".loops/workflow-runs/pr1/step-2-input.md");
        assert_eq!(fs::read_to_string(&expected).unwrap(), "faça algo");
        let inv = &ex.backend.seen[0];
        assert_eq!(inv.input_file, expected);
        assert_eq!(inv.base_commit, commit);
        assert_eq!(inv.run_id, "pr1-s2-1");
    }

    #[test]
    fn input_file_variant_is_copied() {
        let (td, commit, tree) = init_repo();
        fs::write(td.path().join("task.md"), "do it").unwrap();
        let mut req = request(&commit, &tree);
        req.input = StepInput::InputFile(PathBuf::from("task.md"));
        let mut ex = LoopEngineExecutor::with_backend(
            td.path(),
            FakeBackend::new(Some(RunStatus::Pass), false),
        );
        ex.run_step(&req).unwrap();
        let p = td.path().join(".loops/workflow-runs/pr1/step-2-input.md");
        assert_eq!(fs::read_to_string(p).unwrap(), "do it");
    }
}
