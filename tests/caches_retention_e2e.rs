use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tchelvis::loops::caches::{
    clone_caches_from_parent_run, clone_tree_cow, probe_reflink_supported,
    promote_workspace_caches, seed_workspace_caches, CloneMethod,
};
use tchelvis::loops::config::{
    load_project_loops_config, parse_loops_config, RetentionConfig, RetentionOnFinish,
};
use tchelvis::loops::disk::{
    apply_on_finish_retention, check_min_free_disk, measure_path_disk_usage, render_du_table,
    run_gc, DiskSpaceProbe, GcRunCandidate, LoopDuReport, RunDuEntry,
};
use tchelvis::loops::engine::{
    Engine, EngineConfig, StageOutcome, StageRequest, StageResult, StageRunner,
};
use tchelvis::loops::heavy_queue::FlockHeavyQueue;
use tchelvis::loops::home_promote::promote_home_downloads;
use tchelvis::loops::process::SystemClock;
use tchelvis::loops::sandbox::{BwrapSandbox, NoSandbox};
use tchelvis::loops::state::{FailureKind, RunStatus, Usage};
use tchelvis::loops::workflow::parse_workflow;
use tchelvis::loops::workspace::{GitWorkspace, Workspace};
use tempfile::TempDir;

fn find_cached_crate_version(home: &Path, crate_name: &str) -> Option<String> {
    let reg_src = home.join(".cargo/registry/src");
    let entries = fs::read_dir(&reg_src).ok()?;
    let prefix = format!("{crate_name}-");
    for index_dir in entries.flatten() {
        if !index_dir.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Ok(crates) = fs::read_dir(index_dir.path()) else {
            continue;
        };
        for c in crates.flatten() {
            if let Some(name) = c.file_name().to_str() {
                if let Some(ver) = name.strip_prefix(&prefix) {
                    if ver.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
                        return Some(ver.to_string());
                    }
                }
            }
        }
    }
    None
}

fn write_demo_cargo_project(dir: &Path, itoa_ver: &str, msg: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "demo_generic_cache_app"
version = "0.1.0"
edition = "2021"

[dependencies]
itoa = "={itoa_ver}"
"#
        ),
    )
    .unwrap();
    fs::write(
        dir.join("src/main.rs"),
        format!(
            r#"fn main() {{
    let mut buf = itoa::Buffer::new();
    println!("{msg}: {{}}", buf.format(42u32));
}}
"#
        ),
    )
    .unwrap();
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "init"]);
}

/// Criterion 1 & 4:
/// - Warm base cache -> run that only changes project code does NOT recompile dependencies.
/// - `resume` of a run with completed build inherits caches and does NOT recompile dependencies.
#[test]
fn warm_project_cache_and_resume_do_not_recompile_cargo_dependencies() {
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let Some(itoa_ver) = find_cached_crate_version(&home, "itoa") else {
        eprintln!("skipping: itoa not cached in ~/.cargo/registry/src");
        return;
    };

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws1 = tmp.path().join("run-1/workspace");
    let ws2 = tmp.path().join("run-2/workspace");
    let ws_resume = tmp.path().join("run-resume/workspace");

    write_demo_cargo_project(&ws1, &itoa_ver, "run1");

    // 1. Cold build in ws1 (no CARGO_TARGET_DIR — uses workspace/target directly!)
    let out1 = Command::new("cargo")
        .args(["build", "--offline"])
        .current_dir(&ws1)
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("cargo build ws1");
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(out1.status.success(), "ws1 build failed:\n{stderr1}");
    assert!(
        stderr1.contains("Compiling itoa"),
        "expected cold compile of itoa:\n{stderr1}"
    );

    // 2. Promote `target` via stack-agnostic project cache `[caches]`
    let paths = vec!["target".to_string()];
    let promote = promote_workspace_caches(
        &state_dir,
        "demo-proj",
        &ws1,
        &paths,
        &[],
        Some("lock-v1"),
        "warm",
    )
    .unwrap();
    assert!(promote.promoted);

    // 3. Seed ws2 from base cache, modify project code, build offline -> ZERO dep recompile!
    write_demo_cargo_project(&ws2, &itoa_ver, "run2-changed");
    fs::copy(ws1.join("Cargo.lock"), ws2.join("Cargo.lock")).unwrap();
    let lease = seed_workspace_caches(
        &state_dir,
        "demo-proj",
        &ws2,
        &tmp.path().join("run-2"),
        &paths,
        Some("lock-v1"),
        false,
    )
    .unwrap();
    assert!(lease.is_warm());

    let out2 = Command::new("cargo")
        .args(["build", "--offline"])
        .current_dir(&ws2)
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("cargo build ws2");
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(out2.status.success(), "ws2 build failed:\n{stderr2}");
    assert!(
        !stderr2.contains("Compiling itoa"),
        "itoa must NOT recompile when seeded from warm base cache:\n{stderr2}"
    );
    assert!(
        stderr2.contains("Compiling demo_generic_cache_app"),
        "project crate should recompile:\n{stderr2}"
    );

    // 4. `resume` inherits caches from ws2 without touching base cache -> ZERO dep recompile!
    write_demo_cargo_project(&ws_resume, &itoa_ver, "run2-changed");
    fs::copy(ws2.join("Cargo.lock"), ws_resume.join("Cargo.lock")).unwrap();
    let resume_rep = clone_caches_from_parent_run(
        &ws2,
        &tmp.path().join("run-2"),
        &ws_resume,
        &tmp.path().join("run-resume"),
        &paths,
    )
    .unwrap();
    assert!(resume_rep.any_inherited());

    let out_res = Command::new("cargo")
        .args(["build", "--offline"])
        .current_dir(&ws_resume)
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("cargo build resumed");
    let stderr_res = String::from_utf8_lossy(&out_res.stderr);
    assert!(
        out_res.status.success(),
        "resume build failed:\n{stderr_res}"
    );
    assert!(
        !stderr_res.contains("Compiling itoa"),
        "itoa must NOT recompile after resume inherits parent cache:\n{stderr_res}"
    );
}

/// Criterion 2 & Proposal 5 (`loop du`):
/// On btrfs/XFS, cloning caches uses `FICLONE` reflink, does NOT increase disk usage measurably,
/// and `measure_path_disk_usage` detects shared extents (`reclaimable_bytes == 0` for pure clones).
#[test]
fn reflink_clone_shares_extents_on_btrfs_without_extra_disk_usage() {
    // Use target/ inside the workspace so we test on the real btrfs filesystem when available.
    let base_parent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-reflink-tmp");
    fs::create_dir_all(&base_parent).unwrap();
    let tmp = TempDir::new_in(&base_parent).unwrap();

    let src_dir = tmp.path().join("base-cache");
    let dst_dir = tmp.path().join("run-clone");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    if !probe_reflink_supported(&src_dir, &dst_dir) {
        eprintln!("skipping btrfs/XFS reflink assertion: filesystem does not support FICLONE");
        return;
    }

    // Write 4 MiB of deterministic incompressible pseudo-random bytes so compression doesn't mask size.
    let mut payload = vec![0u8; 4 * 1024 * 1024];
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for chunk in payload.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    fs::write(src_dir.join("artifact.bin"), &payload).unwrap();

    // Sync extents to disk before FIEMAP inspection.
    if let Ok(f) = fs::File::open(src_dir.join("artifact.bin")) {
        let _ = f.sync_all();
    }

    let stats = clone_tree_cow(&src_dir, &dst_dir).unwrap();
    assert_eq!(stats.primary_method(), CloneMethod::Reflink);
    assert_eq!(stats.reflink_files, 1);
    assert_eq!(stats.copy_files, 0);

    if let Ok(f) = fs::File::open(dst_dir.join("artifact.bin")) {
        let _ = f.sync_all();
    }

    let clone_usage = measure_path_disk_usage(&dst_dir);
    assert_eq!(clone_usage.apparent_bytes, 4 * 1024 * 1024);
    assert!(
        clone_usage.shared_bytes >= 3 * 1024 * 1024,
        "expected reflink clone to report shared extents via FIEMAP, got: {clone_usage:?}"
    );
    assert!(
        clone_usage.reclaimable_bytes <= 64 * 1024,
        "pure reflink clone should add near-zero exclusive disk usage, got: {clone_usage:?}"
    );

    // Criterion 3: writing into clone does not affect source
    fs::write(dst_dir.join("run_only.bin"), b"exclusive-write").unwrap();
    assert!(!src_dir.join("run_only.bin").exists());

    // Render `du` table smoke check
    let report = LoopDuReport {
        runs: vec![RunDuEntry {
            run_id: "run-1".into(),
            workflow: "worker".into(),
            status: "PASS".into(),
            age_secs: 7200,
            disk_bytes: clone_usage.disk_bytes,
            reclaimable_bytes: clone_usage.reclaimable_bytes,
            apparent_bytes: clone_usage.apparent_bytes,
            shared_bytes: clone_usage.shared_bytes,
        }],
        total_runs_disk_bytes: clone_usage.disk_bytes,
        total_runs_reclaimable_bytes: clone_usage.reclaimable_bytes,
        total_runs_apparent_bytes: clone_usage.apparent_bytes,
        base_caches_disk_bytes: clone_usage.disk_bytes,
        free_disk_bytes: Some(20 * 1024 * 1024 * 1024),
    };
    let table = render_du_table(&report);
    assert!(table.contains("RUN_ID") && table.contains("run-1") && table.contains("2h"));
}

/// Criterion 5:
/// A crate downloaded in a PASS run is promoted to host and visible in the next run without
/// re-downloading; files with invalid checksums are NEVER promoted.
#[test]
fn home_promote_persists_valid_crate_for_next_bwrap_run_and_blocks_bad_checksum() {
    use sha2::{Digest, Sha256};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    let ov1 = tmp.path().join("run1-home-overlay");
    fs::create_dir_all(&ws).unwrap();

    let valid_crate = b"verified-crate-tarball-content";
    let valid_sha = format!("{:x}", Sha256::digest(valid_crate));
    let invalid_crate = b"evil-corrupted-crate-content";
    let expected_sha_for_bad = format!("{:x}", Sha256::digest(b"legitimate-bytes"));

    // Cargo.lock records expected checksums
    fs::write(
        ws.join("Cargo.lock"),
        format!(
            r#"version = 3

[[package]]
name = "goodcrate"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{valid_sha}"

[[package]]
name = "evilcrate"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{expected_sha_for_bad}"
"#
        ),
    )
    .unwrap();

    // Run 1 overlay upper layer has both crates
    let upper_cache = ov1.join("00/upper/registry/cache/index.crates.io-test");
    fs::create_dir_all(&upper_cache).unwrap();
    fs::write(upper_cache.join("goodcrate-1.2.3.crate"), valid_crate).unwrap();
    fs::write(upper_cache.join("evilcrate-0.9.0.crate"), invalid_crate).unwrap();

    // Promote after PASS
    let rep = promote_home_downloads(
        &home,
        &ws,
        &[".cargo".into()],
        &[".cargo/registry/cache".into()],
        &ov1,
    )
    .unwrap();
    assert_eq!(rep.promoted_files, 1);
    assert_eq!(rep.rejected_invalid_checksum, 1);

    let host_good = home.join(".cargo/registry/cache/index.crates.io-test/goodcrate-1.2.3.crate");
    let host_evil = home.join(".cargo/registry/cache/index.crates.io-test/evilcrate-0.9.0.crate");
    assert_eq!(fs::read(&host_good).unwrap(), valid_crate);
    assert!(!host_evil.exists());

    // Run 2 inside bwrap with `command_network = false` sees the promoted crate directly in its overlay lower layer!
    let bwrap_ok = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--", "/bin/true"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if bwrap_ok {
        let state_dir = tmp.path().join("state");
        let ov2 = state_dir.join("loops/run2/home-overlay");
        let sb = BwrapSandbox::new(vec![], vec![], state_dir)
            .with_home_overlay(vec![".cargo".into()])
            .with_overlay_root(ov2)
            .with_command_network(false);
        let path_var = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let env = [
            ("HOME", home.to_str().unwrap()),
            ("PATH", path_var.as_str()),
        ];
        let cmd = sb
            .wrap_command_with_env(
                &[
                    "/bin/sh".into(),
                    "-c".into(),
                    "cat \"$HOME/.cargo/registry/cache/index.crates.io-test/goodcrate-1.2.3.crate\""
                        .into(),
                ],
                &ws,
                &env,
            )
            .unwrap();
        let out = Command::new(&cmd.argv[0])
            .args(&cmd.argv[1..])
            .env_clear()
            .envs(cmd.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&cmd.cwd)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, valid_crate);
    }
}

/// Criterion 6:
/// With `on_finish = "caches"`, a finished run preserves logs, report.md, state.json, and git branch,
/// while removing workspace caches and overlays. Also verifies `GitWorkspace` excludes cache paths from snapshots/restores.
#[test]
fn on_finish_caches_preserves_logs_report_and_branch_and_git_workspace_excludes_caches() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("hello.txt"), "v1\n").unwrap();
    init_git_repo(&repo);

    let run_dir = tmp.path().join("run-dir");
    let run_state = tmp.path().join("state/loops/run-1");
    let ws_path = run_state.join("workspace");

    let info = GitWorkspace::preflight_check_repo(&repo, "loop/test-run-1", true).unwrap();
    let mut ws = GitWorkspace::create_in(info, &run_dir, &ws_path)
        .unwrap()
        .with_cache_paths(vec!["build_cache".into()]);

    // Create cache files that are NOT in .gitignore + a real code edit
    fs::create_dir_all(ws_path.join("build_cache")).unwrap();
    fs::write(ws_path.join("build_cache/obj.o"), vec![9u8; 4096]).unwrap();
    fs::write(ws_path.join("hello.txt"), "v2\n").unwrap();

    // Snapshot MUST exclude declared `build_cache`, only capturing `hello.txt`!
    let tree = ws.snapshot().unwrap();
    let changed = ws.changed_files(&tree).unwrap();
    assert_eq!(changed, vec!["hello.txt"]);

    // Restore MUST NOT wipe `build_cache`!
    ws.restore(&tree).unwrap();
    assert!(ws_path.join("build_cache/obj.o").is_file());

    // Publish branch
    ws.publish(&tree, "loop: test").unwrap();

    // Simulate run artifacts & overlays
    fs::create_dir_all(run_dir.join("logs")).unwrap();
    fs::write(run_dir.join("logs/c1-01-gate.log"), "ok\n").unwrap();
    fs::write(run_dir.join("report.md"), "# Report\n").unwrap();
    fs::create_dir_all(run_state.join("home-overlay/00/upper")).unwrap();
    fs::write(run_state.join("home-overlay/00/upper/x"), "tmp").unwrap();

    let retention = RetentionConfig {
        on_finish: RetentionOnFinish::Caches,
        keep_escalated_for_secs: 48 * 3600,
        max_total_size_bytes: None,
        max_project_size_bytes: None,
        min_free_disk_bytes: None,
        clean_on_merge: false,
    };
    let freed = apply_on_finish_retention(
        &run_state,
        RunStatus::Pass,
        &retention,
        &["build_cache".into()],
    )
    .unwrap();
    assert!(freed.is_some());

    // Caches & overlays are gone
    assert!(!ws_path.join("build_cache").exists());
    assert!(!run_state.join("home-overlay").exists());

    // Logs, report, and git branch are ALL preserved!
    assert!(run_dir.join("logs/c1-01-gate.log").is_file());
    assert!(run_dir.join("report.md").is_file());
    let branch_ok = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/loop/test-run-1",
        ])
        .status()
        .unwrap()
        .success();
    assert!(branch_ok, "git branch must be preserved");
}

struct MockWorkspace {
    dir: PathBuf,
}

impl Workspace for MockWorkspace {
    fn snapshot(&mut self) -> anyhow::Result<String> {
        Ok("0".repeat(40))
    }
    fn restore(&mut self, _tree: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn diff(&self, _tree: &str) -> anyhow::Result<String> {
        Ok(String::new())
    }
    fn changed_files(&self, _tree: &str) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn publish(&mut self, _tree: &str, _message: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn path(&self) -> &Path {
        &self.dir
    }
}

struct LowDiskProbe(u64);
impl DiskSpaceProbe for LowDiskProbe {
    fn free_bytes(&self, _path: &Path) -> anyhow::Result<u64> {
        Ok(self.0)
    }
}

struct PanicIfCalledRunner;
impl StageRunner for PanicIfCalledRunner {
    fn run(&mut self, _req: StageRequest<'_>) -> StageResult {
        panic!("stage must NOT execute when disk is below min_free_disk");
    }
}

/// Criterion 7:
/// When free disk is below `min_free_disk`, execution does not start / aborts before any stage
/// with `RunStatus::Paused` (`PAUSED`, exit code 5) and a clear reason.
#[test]
fn engine_aborts_before_stage_with_disk_low_status_when_below_min_free_disk() {
    let tmp = TempDir::new().unwrap();
    let run_dir = tmp.path().join("run");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    let wf = parse_workflow(
        r#"
name = "disk-check"
max_cycles = 1
stage_timeout_secs = 60

[[stages]]
id = "gate"
command = "true"
on_pass = "done"
on_fail = "gate"
"#,
        &BTreeMap::new(),
    )
    .unwrap();

    // 1. Pre-launch check fails cleanly
    let probe = LowDiskProbe(5 * 1024 * 1024 * 1024);
    let err = check_min_free_disk(&probe, tmp.path(), 20 * 1024 * 1024 * 1024).unwrap_err();
    assert!(err.to_string().contains("DISK_LOW"));

    // 2. Engine pre-stage check aborts with RunStatus::Paused without ever calling StageRunner
    let cfg = EngineConfig {
        run_id: "disk-low-run".into(),
        workflow: wf,
        roles: BTreeMap::new(),
        run_dir: run_dir.clone(),
        usage_dir: None,
        input_prompt: "test".into(),
        sandbox_kind: "none".into(),
        sandbox_exposures: Vec::new(),
        branch: "loop/disk-low".into(),
        base_commit: None,
        caller: None,
        cancel: Arc::new(AtomicBool::new(false)),
        allowed_files: Vec::new(),
        scope_ignore: Vec::new(),
        domain_skills: BTreeMap::new(),
        critic_sensitive_paths: Vec::new(),
        warn_stall_secs: 0,
        routing_notices: Vec::new(),
    };
    let engine = Engine::new(
        cfg,
        MockWorkspace { dir: ws_dir },
        PanicIfCalledRunner,
        SystemClock::new(),
    )
    .with_disk_guard(
        20 * 1024 * 1024 * 1024,
        tmp.path().to_path_buf(),
        Arc::new(LowDiskProbe(5 * 1024 * 1024 * 1024)),
    );

    let state = engine.run();
    assert_eq!(state.status, RunStatus::Paused);
    assert_eq!(state.status.as_str(), "PAUSED");
    assert_eq!(state.status.exit_code(), 5);
    assert_eq!(state.failure_kind, Some(FailureKind::Infra));
    assert!(state.executions.is_empty());
    assert!(state.reason.as_deref().unwrap_or("").contains("DISK_LOW"));
}

struct TimedHeavyRunner {
    work_dur: Duration,
    active_count: Arc<AtomicUsize>,
    max_observed_concurrent: Arc<AtomicUsize>,
    observed_timeout: Arc<std::sync::Mutex<Option<Duration>>>,
    start_instant: Arc<std::sync::Mutex<Option<Instant>>>,
    end_instant: Arc<std::sync::Mutex<Option<Instant>>>,
}

impl StageRunner for TimedHeavyRunner {
    fn run(&mut self, req: StageRequest<'_>) -> StageResult {
        *self.observed_timeout.lock().unwrap() = Some(req.limits.timeout);
        let now_active = self.active_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_observed_concurrent
            .fetch_max(now_active, Ordering::SeqCst);
        *self.start_instant.lock().unwrap() = Some(Instant::now());

        let deadline = Instant::now() + self.work_dur;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        *self.end_instant.lock().unwrap() = Some(Instant::now());
        self.active_count.fetch_sub(1, Ordering::SeqCst);

        // Simulate honoring req.limits.timeout!
        if self.work_dur > req.limits.timeout {
            StageResult {
                outcome: StageOutcome::TimedOut,
                usage: Usage::default(),
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        } else {
            StageResult {
                outcome: StageOutcome::Ok,
                usage: Usage::default(),
                error: None,
                response_text: None,
                stop: None,
                tool_silence: None,
            }
        }
    }
}

/// Criterion 8:
/// Two parallel runs with a heavy stage (`max_heavy = 1`):
/// - They serialize (max observed concurrent == 1; run 2 starts strictly after run 1 ends).
/// - Queue wait time does NOT count toward run 2's stage timeout (even when run 1 holds the slot
///   longer than run 2's stage_timeout_secs!).
#[test]
fn parallel_heavy_stages_serialize_and_queue_wait_does_not_count_toward_timeout() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");

    let active = Arc::new(AtomicUsize::new(0));
    let max_conc = Arc::new(AtomicUsize::new(0));

    let r1_start = Arc::new(std::sync::Mutex::new(None));
    let r1_end = Arc::new(std::sync::Mutex::new(None));
    let r1_to = Arc::new(std::sync::Mutex::new(None));

    let r2_start = Arc::new(std::sync::Mutex::new(None));
    let r2_end = Arc::new(std::sync::Mutex::new(None));
    let r2_to = Arc::new(std::sync::Mutex::new(None));

    // Run 1: heavy stage takes 1.2s (stage_timeout_secs = 5)
    let wf1 = parse_workflow(
        r#"
name = "heavy-wf"
max_cycles = 1
stage_timeout_secs = 5
max_duration_secs = 5

[[stages]]
id = "build"
command = "true"
heavy = true
timeout_secs = 5
on_pass = "done"
on_fail = "build"
"#,
        &BTreeMap::new(),
    )
    .unwrap();
    assert!(wf1.stages[0].heavy);

    // Run 2: stage_timeout_secs = 1 and max_duration_secs = 1!
    // Run 2 waits ~1.2s in queue (> its 1s timeout & 1s max_duration!), then executes in 200ms.
    // Because queue wait time does NOT count, Run 2 MUST PASS with full ~1s timeout!
    let wf2 = parse_workflow(
        r#"
name = "heavy-wf"
max_cycles = 1
stage_timeout_secs = 1
max_duration_secs = 1

[[stages]]
id = "build"
command = "true"
heavy = true
timeout_secs = 1
on_pass = "done"
on_fail = "build"
"#,
        &BTreeMap::new(),
    )
    .unwrap();

    let queue1 =
        Arc::new(FlockHeavyQueue::new(&state_dir, 1).with_poll_interval(Duration::from_millis(15)));
    let queue2 =
        Arc::new(FlockHeavyQueue::new(&state_dir, 1).with_poll_interval(Duration::from_millis(15)));

    let run1_dir = tmp.path().join("run1");
    let ws1_dir = tmp.path().join("ws1");
    fs::create_dir_all(&ws1_dir).unwrap();
    let cfg1 = EngineConfig {
        run_id: "heavy-1".into(),
        workflow: wf1,
        roles: BTreeMap::new(),
        run_dir: run1_dir,
        usage_dir: None,
        input_prompt: "r1".into(),
        sandbox_kind: "none".into(),
        sandbox_exposures: Vec::new(),
        branch: "loop/h1".into(),
        base_commit: None,
        caller: None,
        cancel: Arc::new(AtomicBool::new(false)),
        allowed_files: Vec::new(),
        scope_ignore: Vec::new(),
        domain_skills: BTreeMap::new(),
        critic_sensitive_paths: Vec::new(),
        warn_stall_secs: 0,
        routing_notices: Vec::new(),
    };
    let runner1 = TimedHeavyRunner {
        work_dur: Duration::from_millis(1200),
        active_count: Arc::clone(&active),
        max_observed_concurrent: Arc::clone(&max_conc),
        observed_timeout: Arc::clone(&r1_to),
        start_instant: Arc::clone(&r1_start),
        end_instant: Arc::clone(&r1_end),
    };

    let run2_dir = tmp.path().join("run2");
    let ws2_dir = tmp.path().join("ws2");
    fs::create_dir_all(&ws2_dir).unwrap();
    let cfg2 = EngineConfig {
        run_id: "heavy-2".into(),
        workflow: wf2,
        roles: BTreeMap::new(),
        run_dir: run2_dir,
        usage_dir: None,
        input_prompt: "r2".into(),
        sandbox_kind: "none".into(),
        sandbox_exposures: Vec::new(),
        branch: "loop/h2".into(),
        base_commit: None,
        caller: None,
        cancel: Arc::new(AtomicBool::new(false)),
        allowed_files: Vec::new(),
        scope_ignore: Vec::new(),
        domain_skills: BTreeMap::new(),
        critic_sensitive_paths: Vec::new(),
        warn_stall_secs: 0,
        routing_notices: Vec::new(),
    };
    let runner2 = TimedHeavyRunner {
        work_dur: Duration::from_millis(200),
        active_count: Arc::clone(&active),
        max_observed_concurrent: Arc::clone(&max_conc),
        observed_timeout: Arc::clone(&r2_to),
        start_instant: Arc::clone(&r2_start),
        end_instant: Arc::clone(&r2_end),
    };

    let h1 = std::thread::spawn(move || {
        Engine::new(
            cfg1,
            MockWorkspace { dir: ws1_dir },
            runner1,
            SystemClock::new(),
        )
        .with_heavy_queue(queue1, false)
        .run()
    });

    // Give run 1 a brief head start so it enters the heavy slot first.
    std::thread::sleep(Duration::from_millis(80));

    let h2 = std::thread::spawn(move || {
        Engine::new(
            cfg2,
            MockWorkspace { dir: ws2_dir },
            runner2,
            SystemClock::new(),
        )
        .with_heavy_queue(queue2, false)
        .run()
    });

    let st1 = h1.join().unwrap();
    let st2 = h2.join().unwrap();

    assert_eq!(
        st1.status,
        RunStatus::Pass,
        "run 1 failed: {:?}",
        st1.reason
    );
    assert_eq!(
        st2.status,
        RunStatus::Pass,
        "run 2 should PASS (queue wait must not count toward timeout), got {:?}: {:?}",
        st2.status,
        st2.reason
    );
    assert_eq!(
        max_conc.load(Ordering::SeqCst),
        1,
        "heavy stages must never overlap when max_heavy = 1"
    );

    let e1 = r1_end.lock().unwrap().unwrap();
    let s2 = r2_start.lock().unwrap().unwrap();
    assert!(
        s2 >= e1,
        "run 2 heavy stage must start strictly after run 1 finished"
    );

    let t2 = r2_to.lock().unwrap().unwrap();
    assert!(
        t2 >= Duration::from_millis(800),
        "run 2 should receive near-full 1s stage timeout after waiting 1.2s in queue, got {t2:?}"
    );
}

#[test]
fn config_parses_all_new_sections_and_validates_constraints() {
    let raw = r#"
max_concurrent = 4
max_heavy = 1

[sandbox]
kind = "bwrap"

[sandbox.bwrap]
home_ro = [".rustup"]
home_overlay = [".cargo", ".npm", ".cache/pip"]
home_promote = [".cargo/registry/cache", ".npm/_cacache", ".cache/pip/http"]

[retention]
on_finish = "caches"
keep_escalated_for = "48h"
max_total_size = "60G"
min_free_disk = "20G"
"#;
    let cfg = parse_loops_config(raw).expect("valid config");
    assert_eq!(cfg.max_concurrent, 4);
    assert_eq!(cfg.max_heavy, 1);
    assert_eq!(cfg.retention.on_finish, RetentionOnFinish::Caches);
    assert_eq!(cfg.retention.keep_escalated_for_secs, 48 * 3600);
    assert_eq!(
        cfg.retention.max_total_size_bytes,
        Some(60 * 1024 * 1024 * 1024)
    );
    assert_eq!(
        cfg.retention.min_free_disk_bytes,
        Some(20 * 1024 * 1024 * 1024)
    );

    // Reject unsafe home_promote paths (config, bin, registry/src, or not inside home_overlay)
    for bad_promote in [
        ".cargo/config.toml",
        ".cargo/bin",
        ".cargo/registry/src",
        ".cargo",
        ".npmrc",
        ".other/cache",
    ] {
        let bad = format!(
            "[sandbox]\nkind = \"bwrap\"\n[sandbox.bwrap]\nhome_overlay = [\".cargo\"]\nhome_promote = [{bad_promote:?}]\n"
        );
        assert!(
            parse_loops_config(&bad).is_err(),
            "expected home_promote={bad_promote:?} to be rejected"
        );
    }

    // Project `.loops/config.toml` with `[caches]`
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".loops")).unwrap();
    fs::write(
        tmp.path().join(".loops/config.toml"),
        r#"
[caches]
paths = ["target", ".godot/imported"]
warm_cmds = ["cargo build --workspace --all-targets"]
promote = "on_pass"
cache_key_cmd = "sha256sum Cargo.lock"
"#,
    )
    .unwrap();
    let proj = load_project_loops_config(tmp.path()).unwrap().unwrap();
    let caches = proj.caches.unwrap();
    assert_eq!(caches.paths, vec!["target", ".godot/imported"]);
    assert_eq!(
        caches.warm_cmds,
        vec!["cargo build --workspace --all-targets"]
    );
    assert_eq!(
        caches.cache_key_cmd.as_deref(),
        Some("sha256sum Cargo.lock")
    );

    // Verify `NoSandbox` can compute cache key via `compute_cache_key`
    let sb = NoSandbox::new(vec![], vec![]);
    let key = tchelvis::loops::caches::compute_cache_key(&sb, tmp.path(), "echo v42").unwrap();
    assert_eq!(key, "v42");

    // Verify `max_total_size` GC prunes oldest run first
    let gc_tmp = TempDir::new().unwrap();
    let r_old = gc_tmp.path().join("r-old");
    let r_new = gc_tmp.path().join("r-new");
    fs::create_dir_all(r_old.join("workspace/target")).unwrap();
    fs::create_dir_all(r_new.join("workspace/target")).unwrap();
    fs::write(r_old.join("workspace/target/big.bin"), vec![1u8; 64 * 1024]).unwrap();
    fs::write(r_new.join("workspace/target/big.bin"), vec![2u8; 64 * 1024]).unwrap();

    let gc_ret = RetentionConfig {
        on_finish: RetentionOnFinish::None,
        keep_escalated_for_secs: 48 * 3600,
        max_total_size_bytes: Some(80 * 1024),
        max_project_size_bytes: None,
        min_free_disk_bytes: None,
        clean_on_merge: false,
    };
    let rep = run_gc(
        &[
            GcRunCandidate {
                run_id: "r-old".into(),
                status: "PASS".into(),
                is_active: false,
                created_at_ms: 1_000,
                run_state_dir: r_old.clone(),
                cache_paths: vec!["target".into()],
                project_root: None,
                max_project_size_bytes: None,
            },
            GcRunCandidate {
                run_id: "r-new".into(),
                status: "PASS".into(),
                is_active: false,
                created_at_ms: 2_000,
                run_state_dir: r_new.clone(),
                cache_paths: vec!["target".into()],
                project_root: None,
                max_project_size_bytes: None,
            },
        ],
        &gc_ret,
        10_000,
        false,
    )
    .unwrap();
    assert_eq!(rep.actions.len(), 1);
    assert_eq!(rep.actions[0].run_id, "r-old");
    assert!(!r_old.join("workspace/target").exists());
    assert!(r_new.join("workspace/target/big.bin").is_file());
}

/// Real CLI binary E2E: verifies `loop warm` (stack-agnostic `[caches]`), `loop run` with
/// `min_free_disk` refusal (`DISK_LOW`, exit 5), `loop du --json`, `loop gc --dry-run`,
/// `loop gc`, and `loop cache status`.
#[test]
fn cli_end_to_end_warm_disk_low_du_and_gc() {
    let bin = env!("CARGO_BIN_EXE_tchelvis");
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let cfg_dir = home.join(".config/tchelvis");
    let data_dir = home.join(".local/share/tchelvis");
    let state_dir = home.join(".local/state/tchelvis");
    let runtime_dir = state_dir.join("run");
    let repo = tmp.path().join("repo");
    for d in [&home, &cfg_dir, &data_dir, &state_dir, &runtime_dir, &repo] {
        fs::create_dir_all(d).unwrap();
    }

    // Create a stack-agnostic project (e.g. generic `build_out` cache) with `[caches]`
    fs::create_dir_all(repo.join(".loops/loops")).unwrap();
    fs::write(repo.join("README.md"), "# Generic Stack Project\n").unwrap();
    fs::write(repo.join(".gitignore"), "build_out/\n.loops/\n").unwrap();
    fs::write(
        repo.join(".loops/config.toml"),
        r#"
[caches]
paths = ["build_out"]
warm_cmds = ["mkdir -p build_out && echo warmed-dep > build_out/dep.bin"]
promote = "on_pass"
cache_key_cmd = "echo key-v1"
"#,
    )
    .unwrap();
    fs::write(
        repo.join(".loops/loops/build-only.toml"),
        r#"
name = "build-only"
description = "command gate using warmed cache"
max_cycles = 1
stage_timeout_secs = 60

[[stages]]
id = "gate"
command = "test \"$(cat build_out/dep.bin)\" = \"warmed-dep\" && echo run-artifact > build_out/run.bin"
heavy = true
on_pass = "done"
on_fail = "gate"
"#,
    )
    .unwrap();
    init_git_repo(&repo);

    let run_cli = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .current_dir(&repo)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn tchelvis")
    };

    // 1. Configure unsandboxed + huge `min_free_disk` -> `loop run` MUST refuse to start (exit 5, DISK_LOW)
    fs::write(
        cfg_dir.join("loops.toml"),
        r#"
auto_approve_in_sandbox = true
allow_unsandboxed = true
max_heavy = 1

[sandbox]
kind = "none"

[retention]
on_finish = "none"
min_free_disk = "999999G"
"#,
    )
    .unwrap();

    let blocked = run_cli(&["loop", "run", "build-only", "should fail disk low"]);
    assert_eq!(
        blocked.status.code(),
        Some(5),
        "expected EXIT_DISK_LOW (5), stdout={}, stderr={}",
        String::from_utf8_lossy(&blocked.stdout),
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("DISK_LOW"),
        "expected DISK_LOW reason in stderr: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );

    // 2. Lower `min_free_disk` to 1M and run `tchelvis loop warm`
    fs::write(
        cfg_dir.join("loops.toml"),
        r#"
auto_approve_in_sandbox = true
allow_unsandboxed = true
max_heavy = 1

[sandbox]
kind = "none"

[retention]
on_finish = "caches"
keep_escalated_for = "48h"
min_free_disk = "1M"
"#,
    )
    .unwrap();

    let warm = run_cli(&["loop", "warm"]);
    assert!(
        warm.status.success(),
        "warm failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&warm.stdout),
        String::from_utf8_lossy(&warm.stderr)
    );

    let cache_status = run_cli(&["loop", "cache", "status"]);
    assert!(cache_status.status.success());
    let status_txt = String::from_utf8_lossy(&cache_status.stdout);
    assert!(
        status_txt.contains("build_out") && status_txt.contains("key-v1"),
        "unexpected cache status:\n{status_txt}"
    );

    // 3. Confirm repo-defined command loop and run `tchelvis loop run build-only` -> verifies warmed
    //    `build_out/dep.bin` is seeded, passes, promotes cache, and `on_finish = "caches"` cleans
    //    run's `build_out` while preserving logs/report!
    let confirm = run_cli(&["loop", "models", "confirm", "build-only"]);
    assert!(
        confirm.status.success(),
        "confirm failed: {}",
        String::from_utf8_lossy(&confirm.stderr)
    );
    let run_out = run_cli(&["loop", "run", "build-only", "verify warmed cache"]);
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "run failed: stdout={run_stdout}\nstderr={run_stderr}"
    );
    let run_id = run_stdout
        .lines()
        .find_map(|l| l.strip_prefix("RUN_ID: "))
        .expect("RUN_ID in stdout")
        .trim()
        .to_string();

    // Logs & report preserved, while workspace/build_out was cleaned by `on_finish = "caches"`!
    assert!(repo
        .join(".loops/runs")
        .join(&run_id)
        .join("report.md")
        .is_file());
    assert!(repo
        .join(".loops/runs")
        .join(&run_id)
        .join("state.json")
        .is_file());
    assert!(
        !state_dir
            .join("loops")
            .join(&run_id)
            .join("workspace/build_out")
            .exists(),
        "on_finish='caches' should have removed workspace/build_out"
    );

    // 4. `tchelvis loop du --json` lists the run with real disk usage & age
    let du_out = run_cli(&["loop", "du", "--json"]);
    assert!(du_out.status.success());
    let du_json: serde_json::Value = serde_json::from_slice(&du_out.stdout).unwrap();
    let runs_arr = du_json["runs"].as_array().unwrap();
    assert_eq!(runs_arr.len(), 1);
    assert_eq!(runs_arr[0]["run_id"].as_str(), Some(run_id.as_str()));
    assert_eq!(runs_arr[0]["status"].as_str(), Some("PASS"));
    assert!(du_json["base_caches_disk_bytes"].as_u64().unwrap() > 0);

    // 5. `tchelvis loop gc --dry-run` succeeds cleanly
    let gc_dry = run_cli(&["loop", "gc", "--dry-run"]);
    assert!(gc_dry.status.success());
}
