use crate::loops::state::RunStatus;
use crate::loops::workflow::is_valid_slug;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PIPELINE_STATE_SCHEMA_VERSION: u32 = 1;
pub const MAX_PIPELINE_NAME_LEN: usize = 48;
pub const MAX_PIPELINE_RUN_ID_LEN: usize = 64;

/// Failure policy for `ERROR` or `ESCALATE` outcomes on a pipeline step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    #[default]
    Pause,
    Continue,
    Abort,
}

/// Task input for a pipeline step: inline prompt or repository-relative input file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepInput {
    Prompt(String),
    InputFile(PathBuf),
}

/// Validated definition of a single step inside `.loops/workflows/<name>.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineStep {
    pub id: String,
    pub loop_name: String,
    pub input: StepInput,
    pub on_escalate: FailurePolicy,
    pub on_error: FailurePolicy,
}

/// Validated pipeline definition loaded from `.loops/workflows/<name>.toml`.
///
/// Pipelines are in development and hidden from the TUI for now; parsing and
/// validation are kept so the work can resume (see `GLOSSARY.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineDefinition {
    pub name: String,
    pub description: Option<String>,
    pub steps: Vec<PipelineStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPipelineDefinition {
    name: String,
    #[serde(default)]
    description: Option<String>,
    steps: Vec<RawPipelineStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPipelineStep {
    id: String,
    #[serde(rename = "loop")]
    loop_name: String,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    input_file: Option<PathBuf>,
    #[serde(default)]
    on_escalate: FailurePolicy,
    #[serde(default)]
    on_error: FailurePolicy,
}

/// Parses and validates a `.loops/workflows/<name>.toml` document.
pub fn parse_pipeline_toml(raw: &str) -> Result<PipelineDefinition> {
    let parsed: RawPipelineDefinition =
        toml::from_str(raw).context("falha ao interpretar TOML de pipeline")?;
    validate_raw_pipeline(parsed)
}

/// Loads and validates `<repo_root>/.loops/workflows/<name>.toml`.
pub fn load_pipeline_definition(repo_root: &Path, name: &str) -> Result<PipelineDefinition> {
    if !is_valid_slug(name, MAX_PIPELINE_NAME_LEN) {
        bail!("nome de pipeline inválido: '{name}'");
    }
    let path = repo_root
        .join(".loops")
        .join("workflows")
        .join(format!("{name}.toml"));
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("falha ao ler pipeline '{}'", path.display()))?;
    parse_pipeline_toml(&raw)
}

fn validate_raw_pipeline(raw: RawPipelineDefinition) -> Result<PipelineDefinition> {
    if !is_valid_slug(&raw.name, MAX_PIPELINE_NAME_LEN) {
        bail!(
            "nome de pipeline inválido '{}': use [a-z0-9-], sem '-' inicial, até {} chars",
            raw.name,
            MAX_PIPELINE_NAME_LEN
        );
    }
    if raw.steps.is_empty() {
        bail!("pipeline '{}' deve definir ao menos um [[steps]]", raw.name);
    }

    let mut seen_ids = HashSet::with_capacity(raw.steps.len());
    let mut steps = Vec::with_capacity(raw.steps.len());

    for (idx, step) in raw.steps.into_iter().enumerate() {
        if !is_valid_slug(&step.id, MAX_PIPELINE_NAME_LEN) {
            bail!(
                "step[{}] possui id inválido '{}': use [a-z0-9-], sem '-' inicial, até {} chars",
                idx,
                step.id,
                MAX_PIPELINE_NAME_LEN
            );
        }
        if !seen_ids.insert(step.id.clone()) {
            bail!("id de step duplicado no pipeline: '{}'", step.id);
        }
        if !is_valid_slug(&step.loop_name, MAX_PIPELINE_NAME_LEN) {
            bail!(
                "step '{}' possui nome de loop inválido '{}'",
                step.id,
                step.loop_name
            );
        }

        let input = match (step.prompt, step.input_file) {
            (Some(_), Some(_)) => {
                bail!(
                    "step '{}' não pode definir 'prompt' e 'input_file' simultaneamente",
                    step.id
                );
            }
            (None, None) => {
                bail!(
                    "step '{}' deve definir exatamente um entre 'prompt' e 'input_file'",
                    step.id
                );
            }
            (Some(prompt), None) => {
                if prompt.trim().is_empty() {
                    bail!("step '{}' possui 'prompt' vazio", step.id);
                }
                StepInput::Prompt(prompt)
            }
            (None, Some(path)) => {
                validate_relative_input_file(&step.id, &path)?;
                StepInput::InputFile(path)
            }
        };

        steps.push(PipelineStep {
            id: step.id,
            loop_name: step.loop_name,
            input,
            on_escalate: step.on_escalate,
            on_error: step.on_error,
        });
    }

    Ok(PipelineDefinition {
        name: raw.name,
        description: raw.description,
        steps,
    })
}

fn validate_relative_input_file(step_id: &str, path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        bail!("step '{}' possui 'input_file' inválido", step_id);
    }
    if path.is_absolute() {
        bail!(
            "step '{}': 'input_file' não pode ser caminho absoluto ('{}')",
            step_id,
            path.display()
        );
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "step '{}': 'input_file' não pode conter '..' nem raiz ('{}')",
                    step_id,
                    path.display()
                );
            }
        }
    }
    if !has_normal {
        bail!(
            "step '{}': 'input_file' inválido ('{}')",
            step_id,
            path.display()
        );
    }
    Ok(())
}

/// Overall execution status of a persisted workflow run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WorkflowRunStatus {
    Running,
    Paused,
    Completed,
    Aborted,
    Cancelled,
}

/// Persisted outcome status of an individual pipeline step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum StepOutcomeStatus {
    Pending,
    Running,
    Pass,
    Error,
    Escalate,
    Cancelled,
    Skipped,
}

/// Per-step execution record stored inside `WorkflowRunState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRunRecord {
    pub step_index: usize,
    pub step_id: String,
    pub loop_name: String,
    pub loop_run_id: Option<String>,
    pub status: StepOutcomeStatus,
    pub committed_sha: Option<String>,
    pub prompt_override: Option<String>,
    pub reason: Option<String>,
}

/// Persistent state for a workflow run at `.loops/workflow-runs/<pipeline-run-id>/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRunState {
    pub schema_version: u32,
    pub pipeline_run_id: String,
    pub workflow_name: String,
    pub status: WorkflowRunStatus,
    pub branch: String,
    pub base_commit: String,
    pub current_head_commit: String,
    pub current_step_index: usize,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub steps: Vec<StepRunRecord>,
    /// Loop run id of the step currently executing (persisted before `run_step` blocks).
    #[serde(default)]
    pub active_loop_run_id: Option<String>,
    /// PID of the process driving this run while `Running`.
    #[serde(default)]
    pub runner_pid: Option<u32>,
}

/// Pure orphan check: a `Running` run whose runner pid is absent or not alive is interrupted.
pub fn is_run_interrupted(state: &WorkflowRunState, pid_alive: impl Fn(u32) -> bool) -> bool {
    state.status == WorkflowRunStatus::Running && !state.runner_pid.is_some_and(pid_alive)
}

/// Real pid liveness check (`kill(pid, 0)`).
pub fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks existence/permission.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Atomically writes `state.json` inside `run_dir` (`state.json.tmp` -> `sync_all` -> `rename`).
pub fn save_pipeline_state(run_dir: &Path, state: &WorkflowRunState) -> Result<()> {
    let tmp_path = run_dir.join("state.json.tmp");
    let final_path = run_dir.join("state.json");
    let json = serde_json::to_vec_pretty(state).context("falha ao serializar state.json")?;

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .with_context(|| format!("falha ao abrir {}", tmp_path.display()))?;
        file.write_all(&json)?;
        file.sync_all()?;
    }

    fs::rename(&tmp_path, &final_path).with_context(|| {
        format!(
            "falha ao renomear {} para {}",
            tmp_path.display(),
            final_path.display()
        )
    })?;

    if let Ok(dir_handle) = fs::File::open(run_dir) {
        let _ = dir_handle.sync_all();
    }

    Ok(())
}

/// Loads and validates `state.json` from `run_dir`.
pub fn load_pipeline_state(run_dir: &Path) -> Result<WorkflowRunState> {
    let final_path = run_dir.join("state.json");
    let bytes =
        fs::read(&final_path).with_context(|| format!("falha ao ler {}", final_path.display()))?;
    let state: WorkflowRunState = serde_json::from_slice(&bytes)
        .with_context(|| format!("falha ao desserializar {}", final_path.display()))?;
    if state.schema_version != PIPELINE_STATE_SCHEMA_VERSION {
        bail!(
            "schema_version incompatível em {}: esperado {}, obtido {}",
            final_path.display(),
            PIPELINE_STATE_SCHEMA_VERSION,
            state.schema_version
        );
    }
    Ok(state)
}

fn ensure_dir_no_symlink(root: &Path, segments: &[&str]) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for seg in segments {
        cur = cur.join(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("'{}' é um link simbólico e foi recusado", cur.display());
                }
                if !meta.file_type().is_dir() {
                    bail!("'{}' já existe e não é um diretório", cur.display());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur)
                    .with_context(|| format!("falha ao criar diretório {}", cur.display()))?;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("falha ao verificar {}", cur.display()));
            }
        }
    }
    Ok(cur)
}

fn write_if_absent_nofollow(path: &Path, content: &str, mode: u32) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("'{}' é um link simbólico e foi recusado", path.display());
            }
            return Ok(false);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("falha ao verificar {}", path.display()));
        }
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("falha ao criar {}", path.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(true)
}

pub(crate) fn ensure_pipeline_run_dir(repo_root: &Path, pipeline_run_id: &str) -> Result<PathBuf> {
    if !is_valid_slug(pipeline_run_id, MAX_PIPELINE_RUN_ID_LEN) {
        bail!("pipeline_run_id inválido: '{pipeline_run_id}'");
    }
    ensure_dir_no_symlink(repo_root, &[".loops"])?;
    let runs_dir = ensure_dir_no_symlink(repo_root, &[".loops", "workflow-runs"])?;
    write_if_absent_nofollow(&runs_dir.join(".gitignore"), "*\n", 0o644)?;
    ensure_dir_no_symlink(repo_root, &[".loops", "workflow-runs", pipeline_run_id])
}

/// Request passed to `PipelineLoopExecutor` for executing a single pipeline step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineStepRequest {
    pub pipeline_run_id: String,
    pub step_index: usize,
    pub step_id: String,
    pub loop_name: String,
    pub input: StepInput,
    pub base_commit: String,
    pub base_tree: String,
    /// Loop run id generated by the runner; the executor must use it for the loop run.
    pub loop_run_id: String,
}

/// Result returned by `PipelineLoopExecutor` after running a loop for one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineStepResult {
    pub loop_run_id: String,
    pub status: RunStatus,
    pub final_tree: Option<String>,
    pub reason: Option<String>,
}

/// Abstraction over loop execution for a pipeline step.
pub trait PipelineLoopExecutor {
    fn run_step(&mut self, req: &PipelineStepRequest) -> Result<PipelineStepResult>;
}

/// Abstraction over repository Git operations needed by `PipelineRunner`.
pub trait PipelineGitOps {
    fn head_commit(&self) -> Result<String>;
    fn commit_tree(&self, commit_sha: &str) -> Result<String>;
    fn create_branch(&mut self, branch: &str, base_commit: &str) -> Result<()>;
    fn commit_step_tree(
        &mut self,
        branch: &str,
        parent_commit: &str,
        tree: &str,
        message: &str,
    ) -> Result<String>;
}

/// Real Git implementation using `git -c core.hooksPath=/dev/null -c core.fsmonitor=false`,
/// `commit-tree`, and `update-ref` without mutating the user's current branch or pushing.
pub struct GitPipelineOps {
    repo_root: PathBuf,
}

impl GitPipelineOps {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
        }
    }

    fn base_git_cmd(&self) -> Command {
        let mut cmd = Command::new("git");
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            let keep = matches!(
                name.as_ref(),
                "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM"
            ) || name.starts_with("GIT_AUTHOR_")
                || name.starts_with("GIT_COMMITTER_");
            if name.starts_with("GIT_") && !keep {
                cmd.env_remove(name.as_ref());
            }
        }
        cmd.arg("-C")
            .arg(&self.repo_root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "submodule.recurse=false",
            ]);
        cmd
    }

    fn run_checked(&self, mut cmd: Command, context_msg: &str) -> Result<Output> {
        let out = cmd
            .output()
            .with_context(|| format!("falha ao executar git ({context_msg})"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("{context_msg}: {stderr}");
        }
        Ok(out)
    }

    fn git_config_get(&self, key: &str) -> Option<String> {
        let mut cmd = self.base_git_cmd();
        cmd.args(["config", "--get", key]);
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if val.is_empty() {
            None
        } else {
            Some(val)
        }
    }
}

fn validate_object_id(oid: &str, label: &str) -> Result<()> {
    let len = oid.len();
    if (len != 40 && len != 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{label} inválido: {oid:?}");
    }
    Ok(())
}

impl PipelineGitOps for GitPipelineOps {
    fn head_commit(&self) -> Result<String> {
        let mut cmd = self.base_git_cmd();
        cmd.args(["rev-parse", "--verify", "HEAD^{commit}"]);
        let out = self.run_checked(cmd, "falha ao resolver HEAD")?;
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        validate_object_id(&sha, "HEAD commit")?;
        Ok(sha)
    }

    fn commit_tree(&self, commit_sha: &str) -> Result<String> {
        validate_object_id(commit_sha, "commit_sha")?;
        let mut cmd = self.base_git_cmd();
        cmd.args(["rev-parse", "--verify", &format!("{commit_sha}^{{tree}}")]);
        let out = self.run_checked(cmd, "falha ao resolver tree do commit")?;
        let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
        validate_object_id(&tree, "commit tree")?;
        Ok(tree)
    }

    fn create_branch(&mut self, branch: &str, base_commit: &str) -> Result<()> {
        validate_object_id(base_commit, "base_commit")?;
        let full_ref = format!("refs/heads/{branch}");
        let mut check_ref = self.base_git_cmd();
        check_ref.args(["show-ref", "--verify", "--quiet", &full_ref]);
        let status = check_ref
            .status()
            .context("falha ao verificar branch do workflow")?;
        if status.success() {
            bail!("a branch '{branch}' já existe no repositório");
        }

        let zero_oid = "0".repeat(base_commit.len());
        let mut update_cmd = self.base_git_cmd();
        update_cmd.args(["update-ref", &full_ref, base_commit, &zero_oid]);
        self.run_checked(update_cmd, &format!("falha ao criar branch '{branch}'"))?;
        Ok(())
    }

    fn commit_step_tree(
        &mut self,
        branch: &str,
        parent_commit: &str,
        tree: &str,
        message: &str,
    ) -> Result<String> {
        validate_object_id(parent_commit, "parent_commit")?;
        validate_object_id(tree, "step tree")?;

        let mut commit_cmd = self.base_git_cmd();
        if self.git_config_get("user.name").is_none()
            && std::env::var_os("GIT_AUTHOR_NAME").is_none()
        {
            commit_cmd.env("GIT_AUTHOR_NAME", "tchelvis");
            commit_cmd.env("GIT_COMMITTER_NAME", "tchelvis");
        }
        if self.git_config_get("user.email").is_none()
            && std::env::var_os("GIT_AUTHOR_EMAIL").is_none()
        {
            commit_cmd.env("GIT_AUTHOR_EMAIL", "tchelvis@localhost");
            commit_cmd.env("GIT_COMMITTER_EMAIL", "tchelvis@localhost");
        }
        commit_cmd.args(["commit-tree", tree, "-p", parent_commit, "-m", message]);
        let commit_out = self.run_checked(commit_cmd, "falha ao criar commit do step")?;
        let new_commit = String::from_utf8_lossy(&commit_out.stdout)
            .trim()
            .to_string();
        validate_object_id(&new_commit, "new_commit")?;

        let full_ref = format!("refs/heads/{branch}");
        let mut update_cmd = self.base_git_cmd();
        update_cmd.args(["update-ref", &full_ref, &new_commit, parent_commit]);
        self.run_checked(
            update_cmd,
            &format!("falha ao atualizar referência '{branch}'"),
        )?;
        Ok(new_commit)
    }
}

/// Deterministic orchestrator for multi-step workflows.
pub struct PipelineRunner<'a, G: PipelineGitOps, E: PipelineLoopExecutor> {
    repo_root: &'a Path,
    git: &'a mut G,
    executor: &'a mut E,
}

impl<'a, G: PipelineGitOps, E: PipelineLoopExecutor> PipelineRunner<'a, G, E> {
    pub fn new(repo_root: &'a Path, git: &'a mut G, executor: &'a mut E) -> Self {
        Self {
            repo_root,
            git,
            executor,
        }
    }

    /// Starts a new workflow run from step 0 and executes until completion, pause, abort, or cancel.
    pub fn start(
        &mut self,
        definition: &PipelineDefinition,
        pipeline_run_id: &str,
    ) -> Result<WorkflowRunState> {
        let run_dir = ensure_pipeline_run_dir(self.repo_root, pipeline_run_id)?;
        let base_commit = self.git.head_commit()?;
        let base_tree = self.git.commit_tree(&base_commit)?;
        let branch = format!("workflow/{}-{}", definition.name, pipeline_run_id);
        self.git.create_branch(&branch, &base_commit)?;

        let steps = definition
            .steps
            .iter()
            .enumerate()
            .map(|(step_index, step)| StepRunRecord {
                step_index,
                step_id: step.id.clone(),
                loop_name: step.loop_name.clone(),
                loop_run_id: None,
                status: StepOutcomeStatus::Pending,
                committed_sha: None,
                prompt_override: None,
                reason: None,
            })
            .collect();

        let mut state = WorkflowRunState {
            schema_version: PIPELINE_STATE_SCHEMA_VERSION,
            pipeline_run_id: pipeline_run_id.to_string(),
            workflow_name: definition.name.clone(),
            status: WorkflowRunStatus::Running,
            branch,
            base_commit: base_commit.clone(),
            current_head_commit: base_commit,
            current_step_index: 0,
            started_at_ms: now_ms(),
            finished_at_ms: None,
            steps,
            active_loop_run_id: None,
            runner_pid: Some(std::process::id()),
        };
        save_pipeline_state(&run_dir, &state)?;

        self.run_from_current_step(&run_dir, definition, &mut state, base_tree)?;
        Ok(state)
    }

    /// Resumes a `Paused` workflow run by re-executing the current step (optionally with a new prompt).
    pub fn resume_step(
        &mut self,
        definition: &PipelineDefinition,
        pipeline_run_id: &str,
        prompt_override: Option<String>,
    ) -> Result<WorkflowRunState> {
        let run_dir = self.existing_run_dir(pipeline_run_id)?;
        let mut state = load_pipeline_state(&run_dir)?;
        self.ensure_paused_on_definition(&state, definition)?;

        if let Some(prompt) = prompt_override {
            if prompt.trim().is_empty() {
                bail!("prompt_override não pode ser vazio");
            }
            state.steps[state.current_step_index].prompt_override = Some(prompt);
        }

        state.status = WorkflowRunStatus::Running;
        state.runner_pid = Some(std::process::id());
        save_pipeline_state(&run_dir, &state)?;

        let base_tree = self.git.commit_tree(&state.current_head_commit)?;
        self.run_from_current_step(&run_dir, definition, &mut state, base_tree)?;
        Ok(state)
    }

    /// Skips the paused current step (marking it `Skipped` with no commit) and resumes from N+1.
    pub fn skip_step(
        &mut self,
        definition: &PipelineDefinition,
        pipeline_run_id: &str,
    ) -> Result<WorkflowRunState> {
        let run_dir = self.existing_run_dir(pipeline_run_id)?;
        let mut state = load_pipeline_state(&run_dir)?;
        self.ensure_paused_on_definition(&state, definition)?;

        let idx = state.current_step_index;
        state.steps[idx].status = StepOutcomeStatus::Skipped;
        state.current_step_index += 1;

        if state.current_step_index >= definition.steps.len() {
            state.status = WorkflowRunStatus::Completed;
            state.finished_at_ms = Some(now_ms());
            save_pipeline_state(&run_dir, &state)?;
            return Ok(state);
        }

        state.status = WorkflowRunStatus::Running;
        state.runner_pid = Some(std::process::id());
        save_pipeline_state(&run_dir, &state)?;

        let base_tree = self.git.commit_tree(&state.current_head_commit)?;
        self.run_from_current_step(&run_dir, definition, &mut state, base_tree)?;
        Ok(state)
    }

    /// Aborts a `Paused` or interrupted (orphaned `Running`) workflow run.
    pub fn abort_run(&mut self, pipeline_run_id: &str) -> Result<WorkflowRunState> {
        let run_dir = self.existing_run_dir(pipeline_run_id)?;
        let mut state = load_pipeline_state(&run_dir)?;
        self.abort_loaded(&run_dir, &mut state, process_alive)?;
        Ok(state)
    }

    fn abort_loaded(
        &self,
        run_dir: &Path,
        state: &mut WorkflowRunState,
        alive: impl Fn(u32) -> bool,
    ) -> Result<()> {
        let pipeline_run_id = &state.pipeline_run_id;
        if state.status != WorkflowRunStatus::Paused && !is_run_interrupted(state, alive) {
            bail!(
                "execução '{}' não está pausada (status atual: {:?})",
                pipeline_run_id,
                state.status
            );
        }
        state.status = WorkflowRunStatus::Aborted;
        state.finished_at_ms = Some(now_ms());
        state.active_loop_run_id = None;
        state.runner_pid = None;
        save_pipeline_state(run_dir, state)
    }

    fn existing_run_dir(&self, pipeline_run_id: &str) -> Result<PathBuf> {
        if !is_valid_slug(pipeline_run_id, MAX_PIPELINE_RUN_ID_LEN) {
            bail!("pipeline_run_id inválido: '{pipeline_run_id}'");
        }
        Ok(self
            .repo_root
            .join(".loops")
            .join("workflow-runs")
            .join(pipeline_run_id))
    }

    fn ensure_paused_on_definition(
        &self,
        state: &WorkflowRunState,
        definition: &PipelineDefinition,
    ) -> Result<()> {
        if state.status != WorkflowRunStatus::Paused {
            bail!(
                "execução '{}' não está pausada (status atual: {:?})",
                state.pipeline_run_id,
                state.status
            );
        }
        if state.workflow_name != definition.name {
            bail!(
                "workflow '{}' não corresponde ao estado persistido '{}'",
                definition.name,
                state.workflow_name
            );
        }
        if state.current_step_index >= definition.steps.len() {
            bail!(
                "índice de step {} fora dos limites do workflow '{}' ({} steps)",
                state.current_step_index,
                definition.name,
                definition.steps.len()
            );
        }
        Ok(())
    }

    fn run_from_current_step(
        &mut self,
        run_dir: &Path,
        definition: &PipelineDefinition,
        state: &mut WorkflowRunState,
        mut active_base_tree: String,
    ) -> Result<()> {
        let total = definition.steps.len();

        while state.current_step_index < total {
            let idx = state.current_step_index;
            let step = &definition.steps[idx];

            let loop_run_id = format!("{}-s{}-{}", state.pipeline_run_id, idx, now_ms());
            state.steps[idx].status = StepOutcomeStatus::Running;
            state.steps[idx].loop_run_id = Some(loop_run_id.clone());
            state.active_loop_run_id = Some(loop_run_id.clone());
            state.runner_pid = Some(std::process::id());
            save_pipeline_state(run_dir, state)?;

            let input = match &state.steps[idx].prompt_override {
                Some(override_prompt) => StepInput::Prompt(override_prompt.clone()),
                None => step.input.clone(),
            };

            let req = PipelineStepRequest {
                pipeline_run_id: state.pipeline_run_id.clone(),
                step_index: idx,
                step_id: step.id.clone(),
                loop_name: step.loop_name.clone(),
                input,
                base_commit: state.current_head_commit.clone(),
                base_tree: active_base_tree.clone(),
                loop_run_id,
            };

            let result = self.executor.run_step(&req)?;
            state.steps[idx].loop_run_id = Some(result.loop_run_id);
            state.active_loop_run_id = None;
            state.steps[idx].reason = result.reason;

            match result.status {
                RunStatus::Pass => {
                    let cur_tree = result
                        .final_tree
                        .as_deref()
                        .unwrap_or(active_base_tree.as_str());
                    if cur_tree != active_base_tree {
                        let commit_msg = format!(
                            "workflow({}): step {}/{} ({}) [PASS]",
                            state.workflow_name,
                            idx + 1,
                            total,
                            step.loop_name
                        );
                        let new_sha = self.git.commit_step_tree(
                            &state.branch,
                            &state.current_head_commit,
                            cur_tree,
                            &commit_msg,
                        )?;
                        state.current_head_commit = new_sha.clone();
                        state.steps[idx].committed_sha = Some(new_sha);
                        active_base_tree = cur_tree.to_string();
                    }
                    state.steps[idx].status = StepOutcomeStatus::Pass;
                    state.current_step_index += 1;
                    save_pipeline_state(run_dir, state)?;
                }
                RunStatus::Error | RunStatus::Escalate | RunStatus::Paused => {
                    let (outcome_status, policy) =
                        if matches!(result.status, RunStatus::Error | RunStatus::Paused) {
                            (StepOutcomeStatus::Error, step.on_error)
                        } else {
                            (StepOutcomeStatus::Escalate, step.on_escalate)
                        };
                    state.steps[idx].status = outcome_status;
                    match policy {
                        FailurePolicy::Pause => {
                            state.status = WorkflowRunStatus::Paused;
                            save_pipeline_state(run_dir, state)?;
                            return Ok(());
                        }
                        FailurePolicy::Continue => {
                            // Failed step's tree is discarded: next step starts from HEAD.
                            active_base_tree = self.git.commit_tree(&state.current_head_commit)?;
                            state.current_step_index += 1;
                            save_pipeline_state(run_dir, state)?;
                        }
                        FailurePolicy::Abort => {
                            state.status = WorkflowRunStatus::Aborted;
                            state.finished_at_ms = Some(now_ms());
                            save_pipeline_state(run_dir, state)?;
                            return Ok(());
                        }
                    }
                }
                RunStatus::Cancelled | RunStatus::Running => {
                    state.steps[idx].status = StepOutcomeStatus::Cancelled;
                    state.status = WorkflowRunStatus::Cancelled;
                    state.finished_at_ms = Some(now_ms());
                    save_pipeline_state(run_dir, state)?;
                    return Ok(());
                }
            }
        }

        state.status = WorkflowRunStatus::Completed;
        state.finished_at_ms = Some(now_ms());
        save_pipeline_state(run_dir, state)?;
        Ok(())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use tempfile::TempDir;

    struct FakePipelineGitOps {
        head: String,
        commit_trees: HashMap<String, String>,
        branches: HashMap<String, String>,
        commits: Vec<(String, String, String, String)>,
        next_commit_seq: usize,
    }

    impl FakePipelineGitOps {
        fn new(head_commit: &str, head_tree: &str) -> Self {
            let mut commit_trees = HashMap::new();
            commit_trees.insert(head_commit.to_string(), head_tree.to_string());
            Self {
                head: head_commit.to_string(),
                commit_trees,
                branches: HashMap::new(),
                commits: Vec::new(),
                next_commit_seq: 1,
            }
        }
    }

    impl PipelineGitOps for FakePipelineGitOps {
        fn head_commit(&self) -> Result<String> {
            Ok(self.head.clone())
        }

        fn commit_tree(&self, commit_sha: &str) -> Result<String> {
            self.commit_trees
                .get(commit_sha)
                .cloned()
                .with_context(|| format!("commit desconhecido: {commit_sha}"))
        }

        fn create_branch(&mut self, branch: &str, base_commit: &str) -> Result<()> {
            if self.branches.contains_key(branch) {
                bail!("branch já existe: {branch}");
            }
            self.branches
                .insert(branch.to_string(), base_commit.to_string());
            Ok(())
        }

        fn commit_step_tree(
            &mut self,
            branch: &str,
            parent_commit: &str,
            tree: &str,
            message: &str,
        ) -> Result<String> {
            let new_sha = format!("commit-{:034}", self.next_commit_seq);
            self.next_commit_seq += 1;
            self.commit_trees.insert(new_sha.clone(), tree.to_string());
            self.branches.insert(branch.to_string(), new_sha.clone());
            self.commits.push((
                branch.to_string(),
                parent_commit.to_string(),
                tree.to_string(),
                message.to_string(),
            ));
            Ok(new_sha)
        }
    }

    struct FakeLoopExecutor {
        outcomes: VecDeque<PipelineStepResult>,
        requests: Vec<PipelineStepRequest>,
    }

    impl FakeLoopExecutor {
        fn new(outcomes: impl Into<VecDeque<PipelineStepResult>>) -> Self {
            Self {
                outcomes: outcomes.into(),
                requests: Vec::new(),
            }
        }
    }

    impl PipelineLoopExecutor for FakeLoopExecutor {
        fn run_step(&mut self, req: &PipelineStepRequest) -> Result<PipelineStepResult> {
            self.requests.push(req.clone());
            self.outcomes
                .pop_front()
                .context("sem mais resultados mockados no FakeLoopExecutor")
        }
    }

    struct StateProbeExecutor {
        run_dir: PathBuf,
        seen: Option<WorkflowRunState>,
    }

    impl PipelineLoopExecutor for StateProbeExecutor {
        fn run_step(&mut self, req: &PipelineStepRequest) -> Result<PipelineStepResult> {
            if self.seen.is_none() {
                self.seen = Some(load_pipeline_state(&self.run_dir)?);
            }
            Ok(PipelineStepResult {
                loop_run_id: req.loop_run_id.clone(),
                status: RunStatus::Pass,
                final_tree: None,
                reason: None,
            })
        }
    }

    #[test]
    fn active_loop_run_id_is_on_disk_while_step_blocks() {
        let dir = TempDir::new().unwrap();
        let def = parse_pipeline_toml(sample_toml_two_steps()).unwrap();
        let mut git = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec = StateProbeExecutor {
            run_dir: dir.path().join(".loops/workflow-runs/run-probe"),
            seen: None,
        };
        let st = PipelineRunner::new(dir.path(), &mut git, &mut exec)
            .start(&def, "run-probe")
            .unwrap();
        let seen = exec.seen.unwrap();
        assert!(seen.active_loop_run_id.is_some());
        assert_eq!(seen.runner_pid, Some(std::process::id()));
        assert_eq!(seen.steps[0].loop_run_id, seen.active_loop_run_id);
        assert_eq!(st.active_loop_run_id, None);
    }

    #[test]
    fn legacy_state_without_new_fields_loads() {
        let dir = TempDir::new().unwrap();
        let def = parse_pipeline_toml(sample_toml_two_steps()).unwrap();
        let mut git = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec = FakeLoopExecutor::new(vec![]);
        let _ = PipelineRunner::new(dir.path(), &mut git, &mut exec).start(&def, "run-legacy");
        let run_dir = dir.path().join(".loops/workflow-runs/run-legacy");
        let mut v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(run_dir.join("state.json")).unwrap()).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("active_loop_run_id");
        o.remove("runner_pid");
        fs::write(run_dir.join("state.json"), v.to_string()).unwrap();
        let st = load_pipeline_state(&run_dir).unwrap();
        assert_eq!(st.active_loop_run_id, None);
        assert_eq!(st.runner_pid, None);
    }

    #[test]
    fn dead_pid_is_interrupted_and_abortable() {
        let dir = TempDir::new().unwrap();
        let def = parse_pipeline_toml(sample_toml_two_steps()).unwrap();
        let mut git = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec = FakeLoopExecutor::new(vec![]);
        let _ = PipelineRunner::new(dir.path(), &mut git, &mut exec).start(&def, "run-orphan");
        let run_dir = dir.path().join(".loops/workflow-runs/run-orphan");
        let mut st = load_pipeline_state(&run_dir).unwrap();
        st.status = WorkflowRunStatus::Running;
        st.runner_pid = Some(4_000_000);
        assert!(is_run_interrupted(&st, |_| false));
        assert!(!is_run_interrupted(&st, |_| true));
        let runner = PipelineRunner::new(dir.path(), &mut git, &mut exec);
        assert!(runner
            .abort_loaded(&run_dir, &mut st.clone(), |_| true)
            .is_err());
        runner.abort_loaded(&run_dir, &mut st, |_| false).unwrap();
        assert_eq!(st.status, WorkflowRunStatus::Aborted);
    }

    fn sample_toml_two_steps() -> &'static str {
        r#"
name = "feature-completa"
description = "Fluxo completo"

[[steps]]
id = "spec"
loop = "spec-and-plan"
prompt = "Gerar plano"

[[steps]]
id = "impl"
loop = "fast-worker-reviewer"
input_file = ".work/specs/feature.md"
"#
    }

    #[test]
    fn toml_schema_rejects_unknown_fields_and_invalid_inputs() {
        let valid = parse_pipeline_toml(sample_toml_two_steps()).unwrap();
        assert_eq!(valid.name, "feature-completa");
        assert_eq!(valid.steps.len(), 2);
        assert_eq!(valid.steps[0].on_escalate, FailurePolicy::Pause);
        assert_eq!(valid.steps[0].on_error, FailurePolicy::Pause);
        assert_eq!(
            valid.steps[0].input,
            StepInput::Prompt("Gerar plano".to_string())
        );
        assert_eq!(
            valid.steps[1].input,
            StepInput::InputFile(PathBuf::from(".work/specs/feature.md"))
        );

        let with_on_pass = r#"
name = "bad"
[[steps]]
id = "s1"
loop = "fast"
prompt = "ok"
on_pass = "continue"
"#;
        assert!(parse_pipeline_toml(with_on_pass).is_err());

        let with_on_cancelled = r#"
name = "bad"
[[steps]]
id = "s1"
loop = "fast"
prompt = "ok"
on_cancelled = "pause"
"#;
        assert!(parse_pipeline_toml(with_on_cancelled).is_err());

        let with_both_inputs = r#"
name = "bad"
[[steps]]
id = "s1"
loop = "fast"
prompt = "ok"
input_file = "a.md"
"#;
        assert!(parse_pipeline_toml(with_both_inputs).is_err());

        let with_parent_dir = r#"
name = "bad"
[[steps]]
id = "s1"
loop = "fast"
input_file = "../secret.md"
"#;
        assert!(parse_pipeline_toml(with_parent_dir).is_err());

        let with_abs_path = r#"
name = "bad"
[[steps]]
id = "s1"
loop = "fast"
input_file = "/etc/passwd"
"#;
        assert!(parse_pipeline_toml(with_abs_path).is_err());
    }

    #[test]
    fn pass_sequence_commits_only_when_tree_changes_and_isolates_next_step() {
        let dir = TempDir::new().unwrap();
        let def = parse_pipeline_toml(sample_toml_two_steps()).unwrap();
        let mut git = FakePipelineGitOps::new("base-commit-000", "tree-0");
        let mut exec = FakeLoopExecutor::new(vec![
            PipelineStepResult {
                loop_run_id: "loop-1".into(),
                status: RunStatus::Pass,
                final_tree: Some("tree-1".into()),
                reason: None,
            },
            PipelineStepResult {
                loop_run_id: "loop-2".into(),
                status: RunStatus::Pass,
                final_tree: Some("tree-1".into()), // clean working tree -> no-op
                reason: None,
            },
        ]);

        let state = PipelineRunner::new(dir.path(), &mut git, &mut exec)
            .start(&def, "run-001")
            .unwrap();

        assert_eq!(state.status, WorkflowRunStatus::Completed);
        assert_eq!(state.branch, "workflow/feature-completa-run-001");
        assert_eq!(git.commits.len(), 1);
        assert_eq!(
            git.commits[0].3,
            "workflow(feature-completa): step 1/2 (spec-and-plan) [PASS]"
        );
        assert!(state.steps[0].committed_sha.is_some());
        assert_eq!(state.steps[1].committed_sha, None);

        // Step 2 started from step 1's committed SHA and tree-1
        assert_eq!(exec.requests[0].base_commit, "base-commit-000");
        assert_eq!(exec.requests[0].base_tree, "tree-0");
        assert_eq!(
            exec.requests[1].base_commit,
            state.steps[0].committed_sha.clone().unwrap()
        );
        assert_eq!(exec.requests[1].base_tree, "tree-1");

        let gitignore =
            fs::read_to_string(dir.path().join(".loops/workflow-runs/.gitignore")).unwrap();
        assert_eq!(gitignore, "*\n");
        let loaded = load_pipeline_state(&dir.path().join(".loops/workflow-runs/run-001")).unwrap();
        assert_eq!(loaded, state);
    }

    #[test]
    fn error_and_escalate_respect_pause_continue_and_abort() {
        let dir = TempDir::new().unwrap();

        // 1. Default policy = pause
        let def_pause = parse_pipeline_toml(sample_toml_two_steps()).unwrap();
        let mut git = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec = FakeLoopExecutor::new(vec![PipelineStepResult {
            loop_run_id: "loop-err".into(),
            status: RunStatus::Error,
            final_tree: Some("dirty-tree".into()),
            reason: Some("gate failed".into()),
        }]);
        let st_pause = PipelineRunner::new(dir.path(), &mut git, &mut exec)
            .start(&def_pause, "run-pause")
            .unwrap();
        assert_eq!(st_pause.status, WorkflowRunStatus::Paused);
        assert_eq!(st_pause.current_step_index, 0);
        assert_eq!(st_pause.steps[0].status, StepOutcomeStatus::Error);
        assert!(git.commits.is_empty());

        // 2. Continue policy advances without commit and discards dirty tree for step 2
        let def_continue = parse_pipeline_toml(
            r#"
name = "cont-flow"
[[steps]]
id = "s1"
loop = "l1"
prompt = "step 1"
on_escalate = "continue"
[[steps]]
id = "s2"
loop = "l2"
prompt = "step 2"
"#,
        )
        .unwrap();
        let mut git2 = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec2 = FakeLoopExecutor::new(vec![
            PipelineStepResult {
                loop_run_id: "l1-run".into(),
                status: RunStatus::Escalate,
                final_tree: Some("tree-dirty".into()),
                reason: Some("needs review".into()),
            },
            PipelineStepResult {
                loop_run_id: "l2-run".into(),
                status: RunStatus::Pass,
                final_tree: Some("tree-fixed".into()),
                reason: None,
            },
        ]);
        let st_cont = PipelineRunner::new(dir.path(), &mut git2, &mut exec2)
            .start(&def_continue, "run-cont")
            .unwrap();
        assert_eq!(st_cont.status, WorkflowRunStatus::Completed);
        assert_eq!(st_cont.steps[0].status, StepOutcomeStatus::Escalate);
        assert_eq!(st_cont.steps[0].committed_sha, None);
        assert_eq!(exec2.requests[1].base_commit, "base-0");
        assert_eq!(exec2.requests[1].base_tree, "tree-0");
        assert_eq!(git2.commits.len(), 1);

        // 3. Abort policy stops immediately without commit
        let def_abort = parse_pipeline_toml(
            r#"
name = "abort-flow"
[[steps]]
id = "s1"
loop = "l1"
prompt = "step 1"
on_error = "abort"
[[steps]]
id = "s2"
loop = "l2"
prompt = "step 2"
"#,
        )
        .unwrap();
        let mut git3 = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec3 = FakeLoopExecutor::new(vec![PipelineStepResult {
            loop_run_id: "l1-run".into(),
            status: RunStatus::Error,
            final_tree: Some("tree-dirty".into()),
            reason: Some("fatal".into()),
        }]);
        let st_abort = PipelineRunner::new(dir.path(), &mut git3, &mut exec3)
            .start(&def_abort, "run-abort")
            .unwrap();
        assert_eq!(st_abort.status, WorkflowRunStatus::Aborted);
        assert!(st_abort.finished_at_ms.is_some());
        assert_eq!(exec3.requests.len(), 1);
        assert!(git3.commits.is_empty());
    }

    #[test]
    fn cancelled_stops_immediately_without_commit() {
        let dir = TempDir::new().unwrap();
        let def = parse_pipeline_toml(
            r#"
name = "cancel-flow"
[[steps]]
id = "s1"
loop = "l1"
prompt = "step 1"
on_error = "continue"
on_escalate = "continue"
[[steps]]
id = "s2"
loop = "l2"
prompt = "step 2"
"#,
        )
        .unwrap();
        let mut git = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec = FakeLoopExecutor::new(vec![PipelineStepResult {
            loop_run_id: "l1-run".into(),
            status: RunStatus::Cancelled,
            final_tree: Some("tree-dirty".into()),
            reason: Some("user cancelled".into()),
        }]);
        let state = PipelineRunner::new(dir.path(), &mut git, &mut exec)
            .start(&def, "run-cancel")
            .unwrap();

        assert_eq!(state.status, WorkflowRunStatus::Cancelled);
        assert_eq!(state.steps[0].status, StepOutcomeStatus::Cancelled);
        assert_eq!(state.steps[1].status, StepOutcomeStatus::Pending);
        assert!(git.commits.is_empty());
        assert_eq!(exec.requests.len(), 1);
    }

    #[test]
    fn paused_run_supports_resume_with_override_skip_and_abort() {
        let dir = TempDir::new().unwrap();
        let def = parse_pipeline_toml(sample_toml_two_steps()).unwrap();

        // Start and pause at step 0
        let mut git = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec = FakeLoopExecutor::new(vec![PipelineStepResult {
            loop_run_id: "r1".into(),
            status: RunStatus::Escalate,
            final_tree: None,
            reason: None,
        }]);
        let st = PipelineRunner::new(dir.path(), &mut git, &mut exec)
            .start(&def, "run-resumable")
            .unwrap();
        assert_eq!(st.status, WorkflowRunStatus::Paused);

        // Resume step 0 with prompt_override -> passes -> step 1 pauses
        let mut exec_resume = FakeLoopExecutor::new(vec![
            PipelineStepResult {
                loop_run_id: "r2".into(),
                status: RunStatus::Pass,
                final_tree: Some("tree-1".into()),
                reason: None,
            },
            PipelineStepResult {
                loop_run_id: "r3".into(),
                status: RunStatus::Error,
                final_tree: None,
                reason: None,
            },
        ]);
        let st2 = PipelineRunner::new(dir.path(), &mut git, &mut exec_resume)
            .resume_step(&def, "run-resumable", Some("Novo prompt".into()))
            .unwrap();
        assert_eq!(
            exec_resume.requests[0].input,
            StepInput::Prompt("Novo prompt".into())
        );
        assert_eq!(st2.status, WorkflowRunStatus::Paused);
        assert_eq!(st2.current_step_index, 1);

        // Skip step 1 -> completes workflow without committing step 1
        let mut exec_skip = FakeLoopExecutor::new(vec![]);
        let st3 = PipelineRunner::new(dir.path(), &mut git, &mut exec_skip)
            .skip_step(&def, "run-resumable")
            .unwrap();
        assert_eq!(st3.status, WorkflowRunStatus::Completed);
        assert_eq!(st3.steps[1].status, StepOutcomeStatus::Skipped);
        assert_eq!(st3.steps[1].committed_sha, None);

        // Separate paused run -> abort_run
        let mut git_abort = FakePipelineGitOps::new("base-0", "tree-0");
        let mut exec_abort = FakeLoopExecutor::new(vec![PipelineStepResult {
            loop_run_id: "ra".into(),
            status: RunStatus::Error,
            final_tree: None,
            reason: None,
        }]);
        PipelineRunner::new(dir.path(), &mut git_abort, &mut exec_abort)
            .start(&def, "run-abortable")
            .unwrap();
        let st_aborted = PipelineRunner::new(dir.path(), &mut git_abort, &mut exec_abort)
            .abort_run("run-abortable")
            .unwrap();
        assert_eq!(st_aborted.status, WorkflowRunStatus::Aborted);
        assert!(st_aborted.finished_at_ms.is_some());
    }

    #[test]
    fn git_pipeline_ops_creates_branch_and_commits_without_touching_head() {
        let dir = TempDir::new().unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.name", "Tester"]);
        run_git(&["config", "user.email", "tester@example.com"]);
        fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        run_git(&["add", "README.md"]);
        run_git(&["commit", "-m", "initial"]);

        let initial_head = run_git(&["rev-parse", "HEAD"]);
        let mut ops = GitPipelineOps::new(dir.path());
        assert_eq!(ops.head_commit().unwrap(), initial_head);

        let base_tree = ops.commit_tree(&initial_head).unwrap();
        ops.create_branch("workflow/demo-r1", &initial_head)
            .unwrap();

        let new_commit = ops
            .commit_step_tree(
                "workflow/demo-r1",
                &initial_head,
                &base_tree,
                "workflow(demo): step 1/1 (fast) [PASS]",
            )
            .unwrap();

        // User's HEAD and active branch remain untouched
        assert_eq!(run_git(&["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert_eq!(run_git(&["rev-parse", "HEAD"]), initial_head);
        assert_eq!(run_git(&["rev-parse", "workflow/demo-r1"]), new_commit);
    }
}
