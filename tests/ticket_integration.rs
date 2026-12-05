use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn tchelvis_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tchelvis")
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.com"]);
    fs::write(dir.join("README.md"), "# test\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-m", "init"]);
}

fn cmd_in(repo: &Path, home: &Path) -> Command {
    let mut c = Command::new(tchelvis_bin());
    c.current_dir(repo)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"));
    fs::create_dir_all(home.join("runtime")).unwrap();
    c
}

#[test]
fn ticket_sync_canonical_and_legacy_with_dag_resolution() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    fs::create_dir_all(repo.join(".loops/tickets/ui")).unwrap();
    fs::create_dir_all(repo.join("tickets")).unwrap();

    fs::write(
        repo.join(".loops/tickets/ui/01-header.md"),
        "---\nid: \"01\"\ntitle: Header\nstatus: ready\nblocked_by: []\ngate_cmds: [\"echo gate-ok\"]\n---\n## Goal\nHeader\n",
    )
    .unwrap();
    fs::write(
        repo.join(".loops/tickets/ui/02-body.md"),
        "---\nid: \"02\"\ntitle: Body\nstatus: ready\nblocked_by: [\"01\"]\n---\n## Goal\nBody\n",
    )
    .unwrap();
    fs::write(
        repo.join("tickets/T-010.md"),
        "---\nid: T-010\ntitle: Legacy task\nstatus: open\ndepends_on: [ui/02]\n---\nLegacy\n",
    )
    .unwrap();

    let out = cmd_in(&repo, &home)
        .args(["ticket", "sync", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sync failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["created"], 3);
    assert_eq!(rep["warnings"].as_array().unwrap().len(), 0);

    let show_02 = cmd_in(&repo, &home)
        .args(["ticket", "show", "ui/02", "--json"])
        .output()
        .unwrap();
    assert!(show_02.status.success());
    let t02: Value = serde_json::from_slice(&show_02.stdout).unwrap();
    assert_eq!(t02["blocked_by"], serde_json::json!(["ui/01"]));

    let show_legacy = cmd_in(&repo, &home)
        .args(["ticket", "show", "T-010", "--json"])
        .output()
        .unwrap();
    assert!(show_legacy.status.success());
    let tl: Value = serde_json::from_slice(&show_legacy.stdout).unwrap();
    assert_eq!(tl["status"], "ready");
    assert_eq!(tl["blocked_by"], serde_json::json!(["ui/02"]));
}

#[test]
fn ticket_create_materialize_and_update_writes_frontmatter() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let create = cmd_in(&repo, &home)
        .args([
            "ticket",
            "create",
            "--title",
            "Add health endpoint",
            "--id",
            "01",
            "--feature",
            "api",
            "--gate-cmd",
            "echo health",
            "--materialize",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        create.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&create.stderr)
    );
    let created: Value = serde_json::from_slice(&create.stdout).unwrap();
    let src_path = PathBuf::from(created["source_path"].as_str().unwrap());
    assert!(
        src_path.is_file(),
        "expected materialized file at {}",
        src_path.display()
    );

    let upd = cmd_in(&repo, &home)
        .args(["ticket", "update", "api/01", "--status", "done", "--json"])
        .output()
        .unwrap();
    assert!(upd.status.success());

    let md = fs::read_to_string(&src_path).unwrap();
    assert!(
        md.contains("status: done"),
        "frontmatter not updated:\n{md}"
    );
}

#[test]
fn ticket_list_triggers_one_time_daily_tasks_migration() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let state_dir = home.join(".local/state/tchelvis");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    fs::write(
        state_dir.join("daily_tasks.json"),
        r#"{"version":1,"next_id":3,"tasks":[{"id":"t-1","title":"Review PR","project":"infra","priority":"high","done":false,"created_at":10},{"id":"t-2","title":"Old done","done":true,"created_at":5,"completed_at":9}]}"#,
    )
    .unwrap();

    let list1 = cmd_in(&repo, &home)
        .args(["ticket", "list", "--all-repos", "--json"])
        .output()
        .unwrap();
    assert!(list1.status.success());
    let arr1: Vec<Value> = serde_json::from_slice(&list1.stdout).unwrap();
    assert!(arr1.iter().any(|t| t["id"] == "legacy/t-1"));
    assert!(arr1
        .iter()
        .any(|t| t["id"] == "legacy/t-2" && t["status"] == "done"));

    let del = cmd_in(&repo, &home)
        .args(["ticket", "delete", "legacy/t-1"])
        .output()
        .unwrap();
    assert!(del.status.success());

    let list2 = cmd_in(&repo, &home)
        .args(["ticket", "list", "--all-repos", "--json"])
        .output()
        .unwrap();
    assert!(list2.status.success());
    let arr2: Vec<Value> = serde_json::from_slice(&list2.stdout).unwrap();
    assert!(
        !arr2.iter().any(|t| t["id"] == "legacy/t-1"),
        "legacy/t-1 should not be re-migrated after deletion"
    );
}

#[test]
fn loop_run_with_ticket_injects_gate_cmds_and_updates_orch_db() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(home.join(".config/tchelvis")).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    // Fake claude binary that handles auth status, --version, and stage runs
    let fake_claude = bin_dir.join("claude");
    fs::write(
        &fake_claude,
        "#!/bin/sh\n\
         if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then\n\
           echo '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           echo 'claude 1.0.0'\n\
           exit 0\n\
         fi\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"OK\"}'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        home.join(".config/tchelvis/loops.toml"),
        "auto_approve_in_sandbox = true\nallow_unsandboxed = true\n\n[sandbox]\nkind = \"none\"\n\n[preflight]\nmode = \"free\"\n\n[defaults.worker]\nprovider = \"claude\"\nmodel = \"haiku\"\n",
    )
    .unwrap();

    fs::create_dir_all(repo.join(".loops/workflows")).unwrap();
    fs::create_dir_all(repo.join(".loops/tickets/api")).unwrap();
    fs::write(
        repo.join(".loops/workflows/gate-ticket.toml"),
        "name = \"gate-ticket\"\nmax_cycles = 1\n\n[[stages]]\nid = \"implement\"\nrole = \"worker\"\nedits = true\nnext = \"gate\"\n\n[[stages]]\nid = \"gate\"\ncommand = \"true\"\nwrites = \"gate.log\"\non_pass = \"done\"\non_fail = \"implement\"\n",
    )
    .unwrap();
    fs::write(
        repo.join(".loops/tickets/api/01-gate.md"),
        "---\nid: \"01\"\ntitle: Gate injection test\nstatus: ready\nblocked_by: []\nworkflow: gate-ticket\ngate_cmds: [\"echo GATE_INJECTED_OK\"]\n---\n## Goal\nVerify gate injection.\n",
    )
    .unwrap();

    let sync_out = cmd_in(&repo, &home)
        .args(["ticket", "sync"])
        .output()
        .unwrap();
    assert!(sync_out.status.success());

    let confirm_out = cmd_in(&repo, &home)
        .args(["loop", "models", "confirm", "gate-ticket"])
        .output()
        .unwrap();
    assert!(confirm_out.status.success());

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{orig_path}", bin_dir.display());
    let run_out = cmd_in(&repo, &home)
        .env("PATH", new_path)
        .args(["loop", "run", "gate-ticket", "--ticket", "api/01"])
        .output()
        .unwrap();
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "loop run failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );

    let show = cmd_in(&repo, &home)
        .args(["ticket", "show", "api/01", "--json"])
        .output()
        .unwrap();
    assert!(show.status.success());
    let t: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(t["status"], "needs_decision");
    assert_eq!(t["last_verdict"], "PASS");
    let run_id = t["active_loop_run_id"].as_str().unwrap();

    // Verify injected gate command actually executed and logged GATE_INJECTED_OK
    let run_dir = repo.join(".loops/runs").join(run_id);
    let gate_log_path = find_file_named(&run_dir, "gate.log")
        .unwrap_or_else(|| panic!("expected gate.log under {}", run_dir.display()));
    let gate_log = fs::read_to_string(&gate_log_path).unwrap();
    assert!(
        gate_log.contains("GATE_INJECTED_OK"),
        "expected injected gate command output in {}:\n{gate_log}",
        gate_log_path.display()
    );

    // Verify frontmatter status + run_id were written back on macro transition
    let md = fs::read_to_string(repo.join(".loops/tickets/api/01-gate.md")).unwrap();
    assert!(md.contains("status: needs_decision"), "md:\n{md}");
    assert!(md.contains(&format!("run_id: {run_id}")), "md:\n{md}");
}

fn find_file_named(dir: &Path, target: &str) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_file_named(&p, target) {
                return Some(found);
            }
        } else if p.file_name().and_then(|n| n.to_str()) == Some(target) {
            return Some(p);
        }
    }
    None
}
