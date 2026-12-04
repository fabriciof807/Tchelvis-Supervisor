mod common;

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tchelvis::loops::state::load_state;
use tempfile::TempDir;

struct LoopHarness {
    _tmp: TempDir,
    home: PathBuf,
    config_dir: PathBuf,
    _data_dir: PathBuf,
    _state_dir: PathBuf,
    runtime_dir: PathBuf,
    bin_dir: PathBuf,
    trace_dir: PathBuf,
    repo: PathBuf,
}

impl LoopHarness {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let root = tmp.path();
        let home = root.join("home");
        let config_dir = home.join(".config/tchelvis");
        let data_dir = home.join(".local/share/tchelvis");
        let state_dir = home.join(".local/state/tchelvis");
        let runtime_dir = state_dir.join("run");
        let bin_dir = root.join("bin");
        let trace_dir = root.join("trace");
        let repo = root.join("repo");

        for dir in [
            &home,
            &config_dir,
            &data_dir,
            &state_dir,
            &runtime_dir,
            &bin_dir,
            &trace_dir,
            &repo,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let h = Self {
            _tmp: tmp,
            home,
            config_dir,
            _data_dir: data_dir,
            _state_dir: state_dir,
            runtime_dir,
            bin_dir,
            trace_dir,
            repo,
        };
        h.init_git_repo();
        h.install_fake_clis();
        h.write_unsandboxed_config();
        h.write_accounts();
        h
    }

    fn tchelvis_bin() -> &'static str {
        env!("CARGO_BIN_EXE_tchelvis")
    }

    fn path_with_fake_bins(&self) -> String {
        let base = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        format!("{}:{base}", self.bin_dir.display())
    }

    fn git(&self, args: &[&str]) -> Output {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn git_stdout(&self, args: &[&str]) -> String {
        String::from_utf8_lossy(&self.git(args).stdout)
            .trim()
            .to_string()
    }

    fn init_git_repo(&self) {
        self.git(&["init", "-b", "main"]);
        self.git(&["config", "user.name", "Test User"]);
        self.git(&["config", "user.email", "test@example.com"]);
        fs::create_dir_all(self.repo.join("src")).unwrap();
        fs::create_dir_all(self.repo.join(".loops/workflows")).unwrap();
        fs::write(self.repo.join("README.md"), "# Test Repo\n").unwrap();
        fs::write(
            self.repo.join("src/lib.rs"),
            "pub fn value() -> i32 {\n    1\n}\n",
        )
        .unwrap();
        fs::write(self.repo.join(".gitignore"), "target/\n.loops/\n").unwrap();
        // Commit the two-stage workflow so `git checkout` / `--from-ref` / `--strict` all have it cleanly.
        fs::write(
            self.repo.join(".loops/workflows/two-stage.toml"),
            "name = \"two-stage\"\n\
             description = \"implement and review\"\n\
             max_cycles = 3\n\
             \n\
             [[stages]]\n\
             id = \"implement\"\n\
             role = \"worker\"\n\
             reads = [\"input.md\", \"review.md\"]\n\
             edits = true\n\
             next = \"review\"\n\
             \n\
             [[stages]]\n\
             id = \"review\"\n\
             role = \"reviewer\"\n\
             reads = [\"input.md\", \"current.diff\"]\n\
             writes = \"review.md\"\n\
             verdict_gate = true\n\
             on_pass = \"done\"\n\
             on_retry = \"implement\"\n",
        )
        .unwrap();
        self.git(&["add", "-f", ".loops/workflows/two-stage.toml"]);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", "initial commit"]);
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(Self::tchelvis_bin());
        cmd.current_dir(&self.repo)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("PATH", self.path_with_fake_bins())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TCHELVIS_TEST_CONTAINER", "1")
            .env("TCHELVIS_TEST_NO_DAEMON", "1")
            .env("LOOP_TEST_TRACE_DIR", &self.trace_dir)
            .env_remove("HC_TERMINAL_ID")
            .env_remove("OPENCODE_API_KEY")
            .env_remove("SHELL");
        cmd
    }

    fn write_unsandboxed_config(&self) {
        let body = "max_concurrent = 2\n\
             auto_approve_in_sandbox = true\n\
             allow_unsandboxed = true\n\
             agy_warning = false\n\
             env_pass = [\"LOOP_TEST_TRACE_DIR\", \"LOOP_TEST_STEP_FILE\", \"LOOP_TEST_STEP_CONTENT\", \"LOOP_TEST_GATE_VERDICT\", \"LOOP_TEST_CLAUDE_FAIL\", \"LOOP_TEST_AGY_FAIL\"]\n\
             \n\
             [sandbox]\n\
             kind = \"none\"\n\
             \n\
             [defaults.worker]\n\
             provider = \"claude\"\n\
             model = \"sonnet\"\n\
             \n\
             [defaults.reviewer]\n\
             provider = \"agy\"\n\
             model = \"gemini-test\"\n";
        fs::create_dir_all(&self.config_dir).unwrap();
        let path = self.config_dir.join("loops.toml");
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn write_accounts(&self) {
        let claude_cred = self.home.join(".claude/.credentials.json");
        fs::create_dir_all(claude_cred.parent().unwrap()).unwrap();
        fs::write(&claude_cred, "{\"token\":\"dummy-claude-token\"}\n").unwrap();

        let agy_cred = self
            .home
            .join(".gemini/antigravity-cli/antigravity-oauth-token");
        fs::create_dir_all(agy_cred.parent().unwrap()).unwrap();
        fs::write(&agy_cred, "dummy-agy-token\n").unwrap();
    }

    fn install_fake_clis(&self) {
        let claude_script = r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time

argv = sys.argv[1:]
if argv[:2] == ["auth", "status"]:
    cred = pathlib.Path(os.environ.get("HOME", "")) / ".claude" / ".credentials.json"
    logged_in = cred.is_file() and cred.stat().st_size > 0
    if logged_in:
        print(json.dumps({
            "loggedIn": True,
            "authMethod": "claude.ai",
            "apiProvider": "firstParty",
            "email": "fake-user@example.com",
            "orgId": "org-test",
            "orgName": "TestOrg",
            "loginExpiresAt": "2026-12-09T01:02:03.456Z",
        }))
    else:
        print(json.dumps({"loggedIn": False, "authMethod": "none"}))
    sys.exit(0)
if argv and argv[0] == "auth":
    sys.exit(0)

prompt = sys.stdin.read()
cwd = pathlib.Path.cwd()

def snapshot_dir(d):
    res = {}
    if d.is_dir():
        for p in sorted(d.iterdir()):
            if p.is_file():
                res[p.name] = p.read_text(errors="replace")
    return res

if prompt.strip() == "Reply with exactly: OK":
    print(json.dumps({
        "type": "result",
        "is_error": False,
        "num_turns": 1,
        "total_cost_usd": 0.0005,
        "usage": {"input_tokens": 10, "output_tokens": 2, "cache_read_input_tokens": 0},
        "result": "OK",
    }))
    sys.exit(0)

trace_dir = os.environ.get("LOOP_TEST_TRACE_DIR")
if trace_dir and pathlib.Path(trace_dir).is_dir():
    workspace_files = sorted(
        str(p.relative_to(cwd))
        for p in cwd.rglob("*")
        if p.is_file() and ".git" not in p.parts and ".tchelvis-loop" not in p.parts
    )
    rec = {
        "cli": "claude",
        "argv": argv,
        "cwd": str(cwd),
        "prompt": prompt,
        "in_files": snapshot_dir(cwd / ".tchelvis-loop" / "in"),
        "workspace_files": workspace_files,
    }
    p = pathlib.Path(trace_dir) / f"{time.time_ns()}-claude-{os.getpid()}.json"
    p.write_text(json.dumps(rec))

if os.environ.get("LOOP_TEST_CLAUDE_FAIL") == "1":
    print(json.dumps({"type": "result", "is_error": True, "result": "claude stage failed"}))
    sys.exit(1)

writes_name = None
for line in prompt.splitlines():
    if ".tchelvis-loop/out/" in line:
        idx = line.find(".tchelvis-loop/out/") + len(".tchelvis-loop/out/")
        rest = line[idx:].strip()
        token = rest.split()[0].rstrip(".,;:)`'\"")
        if token and "/" not in token:
            writes_name = token

if writes_name is None:
    step_file = os.environ.get("LOOP_TEST_STEP_FILE", "agent_work.txt")
    step_content = os.environ.get("LOOP_TEST_STEP_CONTENT", "implemented\n")
    target = cwd / step_file
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(step_content)
else:
    verdict = os.environ.get("LOOP_TEST_GATE_VERDICT", "PASS")
    out_path = cwd / ".tchelvis-loop" / "out" / writes_name
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(f"Notes\n\nReview completed\nVERDICT: {verdict}\n")

print(json.dumps({
    "type": "result",
    "is_error": False,
    "num_turns": 2,
    "total_cost_usd": 0.01,
    "usage": {"input_tokens": 100, "output_tokens": 40, "cache_read_input_tokens": 20},
    "result": "done",
}))
"#;
        common::write_executable(self.bin_dir.join("claude"), claude_script);

        let agy_script = r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time

argv = sys.argv[1:]
if argv[:1] == ["models"]:
    tok = pathlib.Path(os.environ.get("HOME", "")) / ".gemini" / "antigravity-cli" / "antigravity-oauth-token"
    if tok.is_file() and tok.stat().st_size > 0:
        print("gemini-test\tGemini Test")
    sys.exit(0)

prompt = ""
if "-p" in argv:
    idx = argv.index("-p")
    if idx + 1 < len(argv):
        prompt = argv[idx + 1]

if prompt.strip() == "Reply with exactly: OK":
    print(json.dumps({"event": "step_update", "step_update": {"step_type": "agent_response", "state": "DONE"}}))
    print(json.dumps({
        "event": "result",
        "result": {
            "status": "SUCCESS",
            "usage": {"input_tokens": 5, "output_tokens": 1, "cache_read_tokens": 0}
        }
    }))
    sys.exit(0)

cwd = pathlib.Path.cwd()

def snapshot_dir(d):
    res = {}
    if d.is_dir():
        for p in sorted(d.iterdir()):
            if p.is_file():
                res[p.name] = p.read_text(errors="replace")
    return res

trace_dir = os.environ.get("LOOP_TEST_TRACE_DIR")
if trace_dir and pathlib.Path(trace_dir).is_dir():
    workspace_files = sorted(
        str(p.relative_to(cwd))
        for p in cwd.rglob("*")
        if p.is_file() and ".git" not in p.parts and ".tchelvis-loop" not in p.parts
    )
    rec = {
        "cli": "agy",
        "argv": argv,
        "cwd": str(cwd),
        "prompt": prompt,
        "in_files": snapshot_dir(cwd / ".tchelvis-loop" / "in"),
        "workspace_files": workspace_files,
    }
    p = pathlib.Path(trace_dir) / f"{time.time_ns()}-agy-{os.getpid()}.json"
    p.write_text(json.dumps(rec))

if os.environ.get("LOOP_TEST_AGY_FAIL") == "1":
    print(json.dumps({"event": "result", "result": {"status": "ERROR", "error": "agy stage failed"}}))
    sys.exit(1)

writes_name = None
for line in prompt.splitlines():
    if ".tchelvis-loop/out/" in line:
        idx = line.find(".tchelvis-loop/out/") + len(".tchelvis-loop/out/")
        rest = line[idx:].strip()
        token = rest.split()[0].rstrip(".,;:)`'\"")
        if token and "/" not in token:
            writes_name = token

if writes_name is not None:
    verdict = os.environ.get("LOOP_TEST_GATE_VERDICT", "PASS")
    out_path = cwd / ".tchelvis-loop" / "out" / writes_name
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(f"Notes\n\nAgy review feedback\nVERDICT: {verdict}\n")

print(json.dumps({"event": "step_update", "step_update": {"step_type": "agent_response", "state": "DONE"}}))
print(json.dumps({
    "event": "result",
    "result": {
        "status": "SUCCESS",
        "usage": {"input_tokens": 50, "output_tokens": 20, "cache_read_tokens": 5}
    }
}))
"#;
        common::write_executable(self.bin_dir.join("agy"), agy_script);
    }

    fn clear_traces(&self) {
        if let Ok(entries) = fs::read_dir(&self.trace_dir) {
            for e in entries.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    fn read_traces(&self) -> Vec<Value> {
        let mut files: Vec<_> = fs::read_dir(&self.trace_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|p| {
                let raw = fs::read_to_string(&p).unwrap();
                serde_json::from_str(&raw).unwrap()
            })
            .collect()
    }
}

fn extract_run_id(stdout: &[u8]) -> String {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .find_map(|line| line.strip_prefix("RUN_ID: "))
        .unwrap_or_else(|| panic!("missing RUN_ID line in stdout:\n{text}"))
        .trim()
        .to_string()
}

fn in_files_map(trace: &Value) -> BTreeMap<String, String> {
    trace["in_files"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect()
}

fn workspace_files_vec(trace: &Value) -> Vec<String> {
    trace["workspace_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn run_from_ref_branch_commit_dirty_strict_and_invalid() {
    let h = LoopHarness::new();

    // Create branch `feature/base` with a new commit not on `main`.
    h.git(&["checkout", "-b", "feature/base"]);
    fs::write(h.repo.join("feature_base.txt"), "from feature base\n").unwrap();
    h.git(&["add", "feature_base.txt"]);
    h.git(&["commit", "-m", "add feature_base.txt"]);
    let feature_sha = h.git_stdout(&["rev-parse", "HEAD"]);

    // Switch back to `main` where `feature_base.txt` does not exist.
    h.git(&["checkout", "main"]);
    assert!(!h.repo.join("feature_base.txt").exists());

    // 1. --from-ref with branch name
    h.clear_traces();
    let out_branch = h
        .cmd()
        .args([
            "loop",
            "run",
            "two-stage",
            "--from-ref",
            "feature/base",
            "task from branch",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out_branch.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_branch.stdout),
        String::from_utf8_lossy(&out_branch.stderr)
    );
    let run_branch_id = extract_run_id(&out_branch.stdout);
    let branch_name = format!("loop/two-stage-{run_branch_id}");
    assert_eq!(
        h.git_stdout(&["show", &format!("{branch_name}:feature_base.txt")]),
        "from feature base"
    );
    let traces = h.read_traces();
    assert!(!traces.is_empty());
    assert!(workspace_files_vec(&traces[0]).contains(&"feature_base.txt".to_string()));

    // 2. --from-ref with commit SHA
    let out_sha = h
        .cmd()
        .args([
            "loop",
            "run",
            "two-stage",
            "--from-ref",
            &feature_sha,
            "task from sha",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out_sha.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_sha.stderr)
    );
    let run_sha_id = extract_run_id(&out_sha.stdout);
    let sha_branch = format!("loop/two-stage-{run_sha_id}");
    assert_eq!(
        h.git_stdout(&["show", &format!("{sha_branch}:feature_base.txt")]),
        "from feature base"
    );

    // 3. Dirty working tree: without --strict succeeds, with --strict fails.
    fs::write(h.repo.join("README.md"), "# Dirty Repo\n").unwrap();
    let out_dirty = h
        .cmd()
        .args([
            "loop",
            "run",
            "two-stage",
            "--from-ref",
            "feature/base",
            "dirty allowed",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out_dirty.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_dirty.stderr)
    );

    let out_strict = h
        .cmd()
        .args([
            "loop",
            "run",
            "two-stage",
            "--from-ref",
            "feature/base",
            "--strict",
            "dirty rejected",
        ])
        .output()
        .unwrap();
    assert!(
        !out_strict.status.success(),
        "expected --strict on dirty repo to fail"
    );

    // Clean dirty state, then test invalid refs.
    h.git(&["checkout", "--", "README.md"]);

    let out_nonexistent = h
        .cmd()
        .args([
            "loop",
            "run",
            "two-stage",
            "--from-ref",
            "nonexistent-ref",
            "bad ref",
        ])
        .output()
        .unwrap();
    assert!(!out_nonexistent.status.success());

    let out_dash = h
        .cmd()
        .args(["loop", "run", "two-stage", "--from-ref=-bad", "dash ref"])
        .output()
        .unwrap();
    assert!(!out_dash.status.success());
}

#[test]
fn resume_after_escalate_preserves_commits_artifacts_note_and_use_override() {
    let h = LoopHarness::new();

    // Cycle 1: implement writes step1.txt, review returns RETRY -> ESCALATE (exit 3).
    let run1 = h
        .cmd()
        .env("LOOP_TEST_STEP_FILE", "step1.txt")
        .env("LOOP_TEST_STEP_CONTENT", "from step 1\n")
        .env("LOOP_TEST_GATE_VERDICT", "RETRY")
        .args([
            "loop",
            "run",
            "two-stage",
            "--max-cycles",
            "1",
            "initial task",
        ])
        .output()
        .unwrap();
    assert_eq!(
        run1.status.code(),
        Some(3),
        "expected ESCALATE (3), got {:?}\nstdout={}\nstderr={}",
        run1.status.code(),
        String::from_utf8_lossy(&run1.stdout),
        String::from_utf8_lossy(&run1.stderr)
    );
    let parent_id = extract_run_id(&run1.stdout);
    let parent_state =
        load_state(&h.repo.join(".loops/runs").join(&parent_id)).expect("load parent state");
    assert_eq!(
        parent_state.branch.as_deref(),
        Some(format!("loop/two-stage-{parent_id}").as_str())
    );

    // Resume with --extra-cycles 2, --note, and --use review=claude:haiku.
    h.clear_traces();
    let run2 = h
        .cmd()
        .env("LOOP_TEST_STEP_FILE", "step2.txt")
        .env("LOOP_TEST_STEP_CONTENT", "from step 2\n")
        .env("LOOP_TEST_GATE_VERDICT", "PASS")
        .args([
            "loop",
            "resume",
            &parent_id,
            "--extra-cycles",
            "2",
            "--note",
            "address review feedback",
            "--use",
            "review=claude:haiku",
        ])
        .output()
        .unwrap();
    assert_eq!(
        run2.status.code(),
        Some(0),
        "expected PASS (0), got {:?}\nstdout={}\nstderr={}",
        run2.status.code(),
        String::from_utf8_lossy(&run2.stdout),
        String::from_utf8_lossy(&run2.stderr)
    );
    let new_id = extract_run_id(&run2.stdout);

    // Inspect fake CLI traces for resumed run.
    let traces = h.read_traces();
    assert_eq!(
        traces.len(),
        2,
        "expected implement + review traces: {traces:?}"
    );

    // Stage 1: implement
    let impl_trace = &traces[0];
    let impl_ws = workspace_files_vec(impl_trace);
    assert!(
        impl_ws.contains(&"step1.txt".to_string()),
        "step1.txt missing from resumed workspace: {impl_ws:?}"
    );
    let impl_in = in_files_map(impl_trace);
    assert!(
        impl_in.contains_key("review.md"),
        "review.md missing from .tchelvis-loop/in/: {:?}",
        impl_in.keys()
    );
    let resume_md = impl_in
        .get("resume.md")
        .expect("resume.md missing from .tchelvis-loop/in/");
    assert!(
        resume_md.contains(&parent_id),
        "resume.md missing parent_id:\n{resume_md}"
    );
    assert!(
        resume_md.contains("address review feedback"),
        "resume.md missing user note:\n{resume_md}"
    );
    if let Some(reason) = &parent_state.reason {
        assert!(
            resume_md.contains(reason),
            "resume.md missing escalation reason {reason:?}:\n{resume_md}"
        );
    }

    // Stage 2: review (overridden to claude:haiku)
    let review_trace = &traces[1];
    assert_eq!(review_trace["cli"].as_str(), Some("claude"));
    let review_argv: Vec<&str> = review_trace["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        review_argv.windows(2).any(|w| w == ["--model", "haiku"]),
        "expected --model haiku in review argv: {review_argv:?}"
    );

    // Verify state.json of resumed run.
    let new_state =
        load_state(&h.repo.join(".loops/runs").join(&new_id)).expect("load resumed state");
    assert_eq!(new_state.resumed_from.as_deref(), Some(parent_id.as_str()));
    assert_eq!(new_state.current_cycle, 2);
    assert_eq!(new_state.max_cycles, 3);

    // Verify published branch has both step1.txt and step2.txt.
    let new_branch = format!("loop/two-stage-{new_id}");
    assert_eq!(
        h.git_stdout(&["show", &format!("{new_branch}:step1.txt")]),
        "from step 1"
    );
    assert_eq!(
        h.git_stdout(&["show", &format!("{new_branch}:step2.txt")]),
        "from step 2"
    );

    // Verify `tchelvis loop result <new_id> --json` contains `resumed_from`.
    let result_out = h
        .cmd()
        .args(["loop", "result", &new_id, "--json"])
        .output()
        .unwrap();
    assert_eq!(result_out.status.code(), Some(0));
    let result_json: Value = serde_json::from_slice(&result_out.stdout).unwrap();
    assert_eq!(
        result_json["resumed_from"].as_str(),
        Some(parent_id.as_str())
    );
}

#[test]
fn resume_after_error_from_stage_note_file_and_pass_rejection() {
    let h = LoopHarness::new();

    // Stage 1 (implement) succeeds, stage 2 (review / agy) fails -> ERROR (exit 1).
    let err_run = h
        .cmd()
        .env("LOOP_TEST_STEP_FILE", "step1.txt")
        .env("LOOP_TEST_AGY_FAIL", "1")
        .args(["loop", "run", "two-stage", "error run"])
        .output()
        .unwrap();
    assert_eq!(
        err_run.status.code(),
        Some(1),
        "expected ERROR (1), stderr={}",
        String::from_utf8_lossy(&err_run.stderr)
    );
    let err_id = extract_run_id(&err_run.stdout);

    // 1. Resume without --from-stage: should auto-detect stage 2 (review) in cycle 1 (implement does NOT re-run).
    h.clear_traces();
    let resumed_auto = h
        .cmd()
        .env("LOOP_TEST_GATE_VERDICT", "PASS")
        .args(["loop", "resume", &err_id])
        .output()
        .unwrap();
    assert_eq!(
        resumed_auto.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&resumed_auto.stderr)
    );
    let auto_id = extract_run_id(&resumed_auto.stdout);
    let auto_traces = h.read_traces();
    assert_eq!(
        auto_traces.len(),
        1,
        "only review stage should run on auto-resume: {auto_traces:?}"
    );
    assert_eq!(auto_traces[0]["cli"].as_str(), Some("agy"));
    let auto_state =
        load_state(&h.repo.join(".loops/runs").join(&auto_id)).expect("load auto_state");
    assert_eq!(auto_state.current_cycle, 1);

    // 2. Resume with --from-stage implement --note-file <path>.
    let note_file = h.home.join("resume_note.txt");
    fs::write(&note_file, "custom note from file\n").unwrap();
    h.clear_traces();
    let resumed_from_stage = h
        .cmd()
        .env("LOOP_TEST_STEP_FILE", "step2.txt")
        .env("LOOP_TEST_GATE_VERDICT", "PASS")
        .args([
            "loop",
            "resume",
            &err_id,
            "--from-stage",
            "implement",
            "--note-file",
            note_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        resumed_from_stage.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&resumed_from_stage.stderr)
    );
    let passed_id = extract_run_id(&resumed_from_stage.stdout);
    let stage_traces = h.read_traces();
    assert_eq!(stage_traces.len(), 2);
    assert_eq!(stage_traces[0]["cli"].as_str(), Some("claude"));
    let impl_in = in_files_map(&stage_traces[0]);
    let resume_md = impl_in.get("resume.md").expect("resume.md expected");
    assert!(
        resume_md.contains("custom note from file"),
        "resume.md missing note-file content:\n{resume_md}"
    );

    // 3. Symlinked --note-file is rejected.
    let note_symlink = h.home.join("resume_note_link.txt");
    symlink(&note_file, &note_symlink).unwrap();
    let bad_symlink = h
        .cmd()
        .args([
            "loop",
            "resume",
            &err_id,
            "--note-file",
            note_symlink.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !bad_symlink.status.success(),
        "symlinked --note-file must be rejected"
    );

    // 4. Attempting to resume a PASS run fails with non-zero exit code.
    let resume_pass = h
        .cmd()
        .args(["loop", "resume", &passed_id])
        .output()
        .unwrap();
    assert!(
        !resume_pass.status.success(),
        "resuming a PASS run must fail"
    );
}

#[test]
fn inspect_json_and_logs_json_structure_and_stage_filtering() {
    let h = LoopHarness::new();

    // Run workflow ending in ESCALATE with review.md, c1-review.md, and both stage logs.
    let esc_run = h
        .cmd()
        .env("LOOP_TEST_GATE_VERDICT", "RETRY")
        .args([
            "loop",
            "run",
            "two-stage",
            "--max-cycles",
            "1",
            "inspect test",
        ])
        .output()
        .unwrap();
    assert_eq!(esc_run.status.code(), Some(3));
    let esc_id = extract_run_id(&esc_run.stdout);

    // 1. `tchelvis loop inspect <id> --json` on ESCALATE run.
    let inspect_out = h
        .cmd()
        .args(["loop", "inspect", &esc_id, "--json"])
        .output()
        .unwrap();
    assert_eq!(
        inspect_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect: Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    assert_eq!(inspect["run_id"].as_str(), Some(esc_id.as_str()));
    assert_eq!(inspect["status"].as_str(), Some("ESCALATE"));
    assert_eq!(inspect["resumable"].as_bool(), Some(true));

    let report_path = inspect["report_path"]
        .as_str()
        .expect("report_path should be Some");
    assert!(Path::new(report_path).is_file());

    let artifacts = inspect["artifacts"].as_array().unwrap();
    for expected in ["review.md", "c1-review.md"] {
        let entry = artifacts
            .iter()
            .find(|a| a["name"].as_str() == Some(expected))
            .unwrap_or_else(|| panic!("missing artifact {expected} in {artifacts:?}"));
        assert!(entry["bytes"].as_u64().unwrap() > 0);
        assert!(Path::new(entry["path"].as_str().unwrap()).is_file());
    }

    let logs = inspect["logs"].as_array().unwrap();
    let impl_log = logs
        .iter()
        .find(|l| l["name"].as_str() == Some("c1-01-implement.log"))
        .expect("missing c1-01-implement.log");
    assert_eq!(impl_log["stage_id"].as_str(), Some("implement"));
    assert_eq!(impl_log["cycle"].as_u64(), Some(1));

    let review_log = logs
        .iter()
        .find(|l| l["name"].as_str() == Some("c1-02-review.log"))
        .expect("missing c1-02-review.log");
    assert_eq!(review_log["stage_id"].as_str(), Some("review"));
    assert_eq!(review_log["cycle"].as_u64(), Some(1));

    // 2. `tchelvis loop logs <id> --stage review --json`
    let logs_json_out = h
        .cmd()
        .args(["loop", "logs", &esc_id, "--stage", "review", "--json"])
        .output()
        .unwrap();
    assert_eq!(logs_json_out.status.code(), Some(0));
    let logs_json: Value = serde_json::from_slice(&logs_json_out.stdout).unwrap();
    assert_eq!(logs_json["stage_filter"].as_str(), Some("review"));
    let filtered_logs = logs_json["logs"].as_array().unwrap();
    assert_eq!(filtered_logs.len(), 1);
    assert_eq!(filtered_logs[0]["stage_id"].as_str(), Some("review"));
    assert!(
        !logs_json["artifacts"].as_array().unwrap().is_empty(),
        "expected artifacts in logs --json"
    );

    // 3. `tchelvis loop logs <id>` (plain text)
    let logs_plain_out = h.cmd().args(["loop", "logs", &esc_id]).output().unwrap();
    assert_eq!(logs_plain_out.status.code(), Some(0));
    let logs_plain = String::from_utf8_lossy(&logs_plain_out.stdout);
    assert!(
        logs_plain.contains("=== c1-"),
        "expected plain-text === c1- header:\n{logs_plain}"
    );

    // 4. `tchelvis loop inspect <id> --json` on PASS run -> resumable == false.
    let pass_run = h
        .cmd()
        .env("LOOP_TEST_GATE_VERDICT", "PASS")
        .args(["loop", "run", "two-stage", "pass test"])
        .output()
        .unwrap();
    assert_eq!(pass_run.status.code(), Some(0));
    let pass_id = extract_run_id(&pass_run.stdout);
    let pass_inspect_out = h
        .cmd()
        .args(["loop", "inspect", &pass_id, "--json"])
        .output()
        .unwrap();
    assert_eq!(pass_inspect_out.status.code(), Some(0));
    let pass_inspect: Value = serde_json::from_slice(&pass_inspect_out.stdout).unwrap();
    assert_eq!(pass_inspect["status"].as_str(), Some("PASS"));
    assert_eq!(pass_inspect["resumable"].as_bool(), Some(false));
}
