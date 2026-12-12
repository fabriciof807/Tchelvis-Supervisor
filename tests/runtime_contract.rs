use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tchelvis::runtime::command::CommandRuntime;
use tchelvis::runtime::fake::FakeRuntime;
use tchelvis::runtime::profiles::{load_profile, RuntimeProfile};
use tchelvis::runtime::{Multiplexer, SpawnRequest};

async fn run_contract_suite(mux: &dyn Multiplexer, workdir: &Path) {
    let info = mux.probe().await.expect("probe should succeed");
    assert!(!info.backend.is_empty(), "backend name should be non-empty");

    let spawned = mux
        .spawn(SpawnRequest {
            cwd: workdir.to_path_buf(),
            argv: vec!["cat".to_string()],
            name: Some("contract-pane".to_string()),
            ..Default::default()
        })
        .await
        .expect("spawn should succeed");
    assert!(
        !spawned.id.is_empty(),
        "spawned pane id should be non-empty"
    );

    let panes = mux.list().await.expect("list should succeed");
    assert!(
        panes.iter().any(|p| p.id == spawned.id),
        "list should contain spawned pane {}",
        spawned.id
    );

    let fetched = mux.get(&spawned.id).await.expect("get should succeed");
    assert_eq!(fetched.id, spawned.id);

    mux.send_text(&spawned.id, "hello-contract")
        .await
        .expect("send_text should succeed");

    let tail = mux
        .read_tail(&spawned.id, 50)
        .await
        .expect("read_tail should succeed");
    if mux.backend_name() != "fake" {
        assert!(
            tail.contains("hello-contract") || !tail.is_empty(),
            "read_tail should return pane output (got: {tail:?})"
        );
    }

    mux.close(&spawned.id).await.expect("close should succeed");

    let panes_after = mux.list().await.expect("list after close should succeed");
    let still_live = panes_after
        .iter()
        .any(|p| p.id == spawned.id && !p.is_finished());
    assert!(
        !still_live,
        "closed pane {} should not remain live in list",
        spawned.id
    );

    let missing_id = "%999999-nonexistent";
    let get_missing = mux.get(missing_id).await;
    assert!(
        matches!(get_missing, Err(ref e) if e.is_not_found()),
        "get on nonexistent id should return NotFound, got: {get_missing:?}"
    );

    if mux.backend_name() != "fake" {
        let close_missing = mux.close(missing_id).await;
        assert!(
            matches!(close_missing, Err(ref e) if e.is_not_found()),
            "close on nonexistent id should return NotFound, got: {close_missing:?}"
        );
    }
}

#[tokio::test]
async fn contract_fake_runtime() {
    let tmp = tempfile::tempdir().unwrap();
    let mux = FakeRuntime::new();
    run_contract_suite(&mux, tmp.path()).await;
}

#[tokio::test]
async fn contract_command_runtime_fake_mux() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("mux-state");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();

    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-mux.sh");
    let profile_toml = r#"
name = "fake-mux"
experimental = false
timeout_ms = 5000
not_found_patterns = ["pane not found"]
server_down_patterns = ["server down"]

[probe]
steps = [{ cmd = ["probe"], parse = "none" }]

[list]
steps = [{ cmd = ["list"], parse = "json", items = "", fields = { id = "/id", name = "/name", cwd = "/cwd" } }]

[read]
steps = [{ cmd = ["read", "{id}", "{lines}"], parse = "none" }]

[send]
steps = [{ cmd = ["send", "{id}"], stdin = "{text}", parse = "none" }]

[spawn]
id_from = "stdout-trim"
steps = [{ cmd = ["spawn", "--name", "{name}", "--cwd", "{cwd}", "--", "{argv...}"], parse = "none" }]

[close]
steps = [{ cmd = ["close", "{id}"], parse = "none" }]
"#;
    let profile: RuntimeProfile = toml::from_str(profile_toml).expect("parse fake-mux profile");
    let mux = CommandRuntime::new(profile)
        .expect("create CommandRuntime")
        .with_prefix(vec![
            fixture.to_string_lossy().into_owned(),
            "--state-dir".to_string(),
            state_dir.to_string_lossy().into_owned(),
        ]);

    run_contract_suite(&mux, &workdir).await;
}

struct TmuxServerGuard {
    socket: String,
}

impl Drop for TmuxServerGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .status();
    }
}

#[tokio::test]
async fn contract_tmux_real_server() {
    let has_tmux = Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_tmux {
        eprintln!("not run: tmux binary not found");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let tmux_tmp = tmp.path().join("tmux-tmp");
    std::fs::create_dir_all(&tmux_tmp).unwrap();
    std::fs::set_permissions(&tmux_tmp, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Ensure tmux uses a 0700 socket directory inside the sandbox.
    unsafe {
        std::env::set_var("TMUX_TMPDIR", &tmux_tmp);
    }
    let socket = format!("tchelvis-test-{}", std::process::id());
    let _guard = TmuxServerGuard {
        socket: socket.clone(),
    };

    let init_status = Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            "init",
            "-c",
            &tmp.path().to_string_lossy(),
        ])
        .status()
        .expect("start isolated tmux server");
    assert!(init_status.success(), "tmux new-session init failed");

    let profile = load_profile("tmux", None).expect("load builtin tmux profile");
    let mux = CommandRuntime::new(profile)
        .expect("create tmux CommandRuntime")
        .with_prefix(vec!["tmux".to_string(), "-L".to_string(), socket]);

    run_contract_suite(&mux, tmp.path()).await;
}

#[tokio::test]
async fn contract_tern_profile_fake_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("tern-state");
    let workdir = tmp.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();

    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tern.sh");
    let profile = load_profile("tern", None).expect("load builtin tern profile");
    let mux = CommandRuntime::new(profile)
        .expect("create tern CommandRuntime")
        .with_prefix(vec![
            fixture.to_string_lossy().into_owned(),
            "--state-dir".to_string(),
            state_dir.to_string_lossy().into_owned(),
        ]);

    run_contract_suite(&mux, &workdir).await;
}
