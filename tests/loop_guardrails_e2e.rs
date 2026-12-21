//! End-to-end integration tests for loop guardrails:
//! - `NO_PROGRESS` anti-stagnation (including oscillation across `loop resume`)
//! - `BudgetExceeded` (`max_turns`, `max_tokens`, `max_cost_usd`, CLI overrides)
//! - `cycle.diff` incremental diff artifact delivered to tool-enabled stages

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tchelvis::loops::artifacts::{EXCHANGE_DIR, IN_DIR, OUT_DIR};
use tchelvis::loops::engine::{
    Engine, EngineConfig, StageOutcome, StageRequest, StageResult, StageRunner,
};
use tchelvis::loops::process::SystemClock;
use tchelvis::loops::state::{FailureKind, RunStatus, Usage};
use tchelvis::loops::workflow::{parse_workflow, RoleDefaults};
use tchelvis::loops::workspace::GitWorkspace;
use tempfile::TempDir;

type ScriptedStep = Box<dyn FnOnce(StageRequest<'_>) -> StageResult + Send>;

struct ScriptedRunner {
    steps: std::collections::VecDeque<ScriptedStep>,
}

impl ScriptedRunner {
    fn new() -> Self {
        Self {
            steps: std::collections::VecDeque::new(),
        }
    }

    fn push<F>(&mut self, f: F)
    where
        F: FnOnce(StageRequest<'_>) -> StageResult + Send + 'static,
    {
        self.steps.push_back(Box::new(f));
    }
}

impl StageRunner for ScriptedRunner {
    fn run(&mut self, req: StageRequest<'_>) -> StageResult {
        let step = self
            .steps
            .pop_front()
            .expect("scripted runner ran out of steps");
        step(req)
    }
}

fn init_git_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test User"]);
    fs::write(repo.join("README.md"), "# test\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
}

fn make_engine_config(
    run_dir: &Path,
    workflow: tchelvis::loops::workflow::Workflow,
    branch: &str,
) -> EngineConfig {
    let mut roles = BTreeMap::new();
    roles.insert("worker".to_string(), "You are a worker.".to_string());
    roles.insert("reviewer".to_string(), "You are a reviewer.".to_string());
    EngineConfig {
        run_id: "20261219-120000-e2e0".to_string(),
        workflow,
        roles,
        run_dir: run_dir.to_path_buf(),
        usage_dir: None,
        input_prompt: "Implement feature".to_string(),
        sandbox_kind: "none".to_string(),
        sandbox_exposures: Vec::new(),
        branch: branch.to_string(),
        base_commit: None,
        caller: None,
        cancel: Arc::new(AtomicBool::new(false)),
        allowed_files: Vec::new(),
        scope_ignore: Vec::new(),
        domain_skills: BTreeMap::new(),
        critic_sensitive_paths: Vec::new(),
        warn_stall_secs: 0,
        routing_notices: Vec::new(),
    }
}

fn write_out(ws: &Path, name: &str, content: &str) {
    let dir = ws.join(EXCHANGE_DIR).join(OUT_DIR);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), content).unwrap();
}

#[test]
fn e2e_git_workspace_cycle_diff_and_no_progress_across_resume() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);

    let wf = parse_workflow(
        r#"
name = "guardrails-e2e"
max_cycles = 3
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
reads = ["input.md"]
next = "review"

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
reads = ["input.md", "current.diff", "cycle.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
        &RoleDefaults::new(),
    )
    .unwrap();

    let run1_dir = tmp.path().join("run1");
    let ws1 = GitWorkspace::create(&repo, &run1_dir, "loop/guardrails-run1", false).unwrap();

    let captured_cycle_diffs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut runner1 = ScriptedRunner::new();

    // Cycle 1: worker creates src/a.rs -> review reads cycle.diff (sees src/a.rs) -> RETRY
    runner1.push(|req| {
        fs::create_dir_all(req.workspace.join("src")).unwrap();
        fs::write(req.workspace.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        StageResult::default()
    });
    let d1 = Arc::clone(&captured_cycle_diffs);
    runner1.push(move |req| {
        let diff = fs::read_to_string(
            req.workspace
                .join(EXCHANGE_DIR)
                .join(IN_DIR)
                .join("cycle.diff"),
        )
        .unwrap();
        d1.lock().unwrap().push(diff);
        write_out(req.workspace, "review.md", "add b\nVERDICT: RETRY\n");
        StageResult::default()
    });

    // Cycle 2: worker adds src/b.rs + noisy Cargo.lock -> review reads cycle.diff (sees ONLY src/b.rs + stat for Cargo.lock) -> RETRY
    runner1.push(|req| {
        fs::write(req.workspace.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        fs::write(req.workspace.join("Cargo.lock"), "# lock noise\n").unwrap();
        StageResult::default()
    });
    let d2 = Arc::clone(&captured_cycle_diffs);
    runner1.push(move |req| {
        let diff = fs::read_to_string(
            req.workspace
                .join(EXCHANGE_DIR)
                .join(IN_DIR)
                .join("cycle.diff"),
        )
        .unwrap();
        d2.lock().unwrap().push(diff);
        write_out(req.workspace, "review.md", "still wrong\nVERDICT: RETRY\n");
        StageResult::default()
    });

    // Cycle 3: worker makes NO changes -> NO_PROGRESS!
    runner1.push(|_| StageResult::default());

    let state1 = Engine::new(
        make_engine_config(&run1_dir, wf.clone(), "loop/guardrails-run1"),
        ws1,
        runner1,
        SystemClock::new(),
    )
    .run();

    assert_eq!(state1.status, RunStatus::Escalate);
    assert_eq!(state1.failure_kind, Some(FailureKind::NoProgress));
    assert_eq!(state1.executions.last().unwrap().outcome, "NO_PROGRESS");
    assert_eq!(state1.rejected_trees.len(), 2);

    let diffs = captured_cycle_diffs.lock().unwrap();
    assert_eq!(diffs.len(), 2);
    assert!(diffs[0].contains("src/a.rs"), "cycle 1 diff: {}", diffs[0]);
    assert!(diffs[1].contains("src/b.rs"), "cycle 2 diff: {}", diffs[1]);
    assert!(
        !diffs[1].contains("src/a.rs"),
        "cycle 2 diff must not include cycle 1 changes: {}",
        diffs[1]
    );
    assert!(
        diffs[1].contains("Cargo.lock") && !diffs[1].contains("# lock noise"),
        "cycle 2 diff must summarize noisy Cargo.lock: {}",
        diffs[1]
    );

    // Resumed run inheriting rejected_trees catches revert back to Cycle 1 tree.
    let run2_dir = tmp.path().join("run2");
    let ws2 = GitWorkspace::create(&repo, &run2_dir, "loop/guardrails-run2", false).unwrap();
    let mut runner2 = ScriptedRunner::new();
    runner2.push(|req| {
        fs::create_dir_all(req.workspace.join("src")).unwrap();
        fs::write(req.workspace.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        StageResult::default()
    });
    let state2 = Engine::new(
        make_engine_config(&run2_dir, wf, "loop/guardrails-run2"),
        ws2,
        runner2,
        SystemClock::new(),
    )
    .with_resume(
        3,
        Some("implement".to_string()),
        state1.run_id.clone(),
        state1.branch.clone(),
    )
    .with_resume_guardrails(state1.rejected_trees.clone(), true)
    .run();

    assert_eq!(state2.status, RunStatus::Escalate);
    assert_eq!(state2.failure_kind, Some(FailureKind::NoProgress));
    assert_eq!(state2.executions.last().unwrap().outcome, "NO_PROGRESS");
}

#[test]
fn e2e_budget_exceeded_escalates_with_persisted_state() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);

    let wf = parse_workflow(
        r#"
name = "budget-e2e"
max_cycles = 2
max_cost_usd = 0.25
stage_timeout_secs = 60
stall_secs = 15
max_duration_secs = 300

[[stages]]
id = "implement"
role = "worker"
provider = "claude"
edits = true
next = "review"

[[stages]]
id = "review"
role = "reviewer"
provider = "claude"
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
        &RoleDefaults::new(),
    )
    .unwrap();

    let run_dir = tmp.path().join("run-budget");
    let ws = GitWorkspace::create(&repo, &run_dir, "loop/budget-e2e", false).unwrap();
    let mut runner = ScriptedRunner::new();
    runner.push(|req| {
        fs::write(req.workspace.join("lib.rs"), "pub fn x() {}\n").unwrap();
        StageResult {
            outcome: StageOutcome::Ok,
            usage: Usage {
                turns: Some(3),
                input_tokens: Some(1_000),
                output_tokens: Some(500),
                cache_read_tokens: Some(20_000),
                cost_usd: Some(0.40),
            },
            ..StageResult::default()
        }
    });

    let state = Engine::new(
        make_engine_config(&run_dir, wf, "loop/budget-e2e"),
        ws,
        runner,
        SystemClock::new(),
    )
    .run();

    assert_eq!(state.status, RunStatus::Escalate);
    assert_eq!(state.failure_kind, Some(FailureKind::BudgetExceeded));
    assert_eq!(state.executions.last().unwrap().outcome, "BUDGET_EXCEEDED");

    let persisted = tchelvis::loops::state::load_state(&run_dir).unwrap();
    assert_eq!(persisted.status, RunStatus::Escalate);
    assert_eq!(persisted.failure_kind, Some(FailureKind::BudgetExceeded));
}
