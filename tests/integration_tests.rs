use std::fs;
use tchelvis::config::{CockpitConfig, CockpitPaths};
use tchelvis::daemon::{collect_once, query_socket_once, DaemonLock};
use tchelvis::doctor::run_doctor;
use tchelvis::herdr::{parse_hc_event_line, FleetTracker, HerdrClient};
use tchelvis::logging::redact_secrets;
use tchelvis::model::{
    sanitize_terminal_text, AttentionState, BlockedKind, CockpitSnapshot, FleetSummaryProjection,
    InspectResponse, IpcOp, IpcRequest, MAX_DOC_SNAPSHOT_BYTES,
};
use tchelvis::setup::{run_setup, run_uninstall, verify_installation, SetupOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

#[test]
fn test_integration_hc_events_and_hysteresis_rollup() {
    let mut tracker = FleetTracker::new();
    let snap_line = r#"{"channel":null,"seq":10,"terminals":[{"address":"t1","name":"main-agent","state":"live","reported":true,"status":{"state":"working"},"turn":3,"cwd":"/workspace","foreground":{"argv":["claude"],"cwd":"/workspace","name":"claude","pid":42}},{"address":"t2","name":"sub-agent","parent":"t1","state":"live","reported":true,"status":{"state":"blocked","kind":"auth","msg":"Login needed"},"status_ms":500,"turn":1,"cwd":"/workspace"}]}"#;
    let item = parse_hc_event_line(snap_line).unwrap();
    assert!(tracker.apply_stream_item(item, 1_000));

    let blocked_map = tracker.blocked_children_map(1_000);
    assert_eq!(blocked_map.get("t1"), Some(&vec!["t2".to_string()]));
    assert_eq!(
        tracker.effective_attention("t2", 1_000),
        AttentionState::Blocked {
            kind: BlockedKind::Auth,
            message: Some("Login needed".into()),
            since_ms: 500,
        }
    );

    // Clear t2 to working at 1200ms -> held until 2700ms unless turn increments
    let clear_ev = parse_hc_event_line(
        r#"{"jsonrpc":"2.0","method":"event","params":{"data":{"state":"working"},"seq":11,"terminal":"t2","type":"status"}}"#,
    )
    .unwrap();
    tracker.apply_stream_item(clear_ev, 1_200);
    assert!(matches!(
        tracker.effective_attention("t2", 2_000),
        AttentionState::Blocked { .. }
    ));

    // Turn increment immediately clears held Blocked state
    let turn_ev = parse_hc_event_line(
        r#"{"jsonrpc":"2.0","method":"event","params":{"data":{"turn":2},"seq":12,"terminal":"t2","type":"turn"}}"#,
    )
    .unwrap();
    tracker.apply_stream_item(turn_ev, 2_100);
    assert!(matches!(
        tracker.effective_attention("t2", 2_100),
        AttentionState::Working { .. }
    ));
}

#[tokio::test]
async fn test_integration_uds_ipc_and_setup_doctor_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let paths = CockpitPaths {
        home_dir: home.to_path_buf(),
        config_dir: home.join(".config/tchelvis"),
        data_dir: home.join(".local/share/tchelvis"),
        state_dir: home.join(".local/state/tchelvis"),
        runtime_dir: home.join(".local/state/tchelvis/run"),
    };
    paths.ensure_dirs().unwrap();

    // Seed user config files
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    fs::create_dir_all(home.join(".pi/agent")).unwrap();
    fs::create_dir_all(home.join(".config/herdr-app")).unwrap();

    let orig_claude = "{\n  \"model\": \"sonnet\"\n}\n";
    let orig_herdr = "{\n  \"default_layout\": \"default\"\n}\n";
    let orig_shared = "{\n  \"layout\": \"main\"\n}\n";
    fs::write(home.join(".claude/settings.json"), orig_claude).unwrap();
    fs::write(home.join(".config/herdr-app/settings.json"), orig_herdr).unwrap();
    fs::write(home.join(".config/herdr-app/shared.json"), orig_shared).unwrap();

    // Setup with --systemd (and verify legacy herdr-app mods are cleaned up)
    let opts = SetupOptions {
        systemd: true,
        ..Default::default()
    };
    let setup_rep = run_setup(&paths, &opts).unwrap();
    assert!(setup_rep.verified_ok);
    assert!(home.join(".config/opencode/plugins/tchelvis.js").exists());
    assert!(home.join(".pi/agent/extensions/tchelvis.js").exists());
    assert!(home.join(".config/systemd/user/tchelvis.service").exists());
    assert!(verify_installation(&paths).unwrap().verified_ok);

    // Run doctor and generate redacted bundle
    let cfg = CockpitConfig::default();
    let bundle_path = home.join("diag-bundle.json");
    let doc_rep = run_doctor(&cfg, &paths, Some(&bundle_path)).await.unwrap();
    assert!(bundle_path.exists());
    assert!(doc_rep
        .checks
        .iter()
        .any(|c| c.name == "hooks" && c.status == "ok"));
    assert!(doc_rep
        .checks
        .iter()
        .any(|c| c.name == "orch_db" && c.status == "ok"));

    // Uninstall and verify exact rollback
    run_uninstall(&paths, false, false, None).unwrap();
    assert_eq!(
        fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        orig_claude
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/herdr-app/settings.json")).unwrap(),
        orig_herdr
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/herdr-app/shared.json")).unwrap(),
        orig_shared
    );
    assert!(!home.join(".config/opencode/plugins/tchelvis.js").exists());
    assert!(!home.join(".pi/agent/extensions/tchelvis.js").exists());

    // Test Unix socket IPC server/client and DaemonLock
    let lock = DaemonLock::try_acquire(&paths.lock_file()).unwrap();
    assert!(lock.is_some());

    let sock_path = paths.socket_file();
    let listener = UnixListener::bind(&sock_path).unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let (rh, mut wh) = stream.into_split();
            let mut reader = BufReader::new(rh);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(req.op, IpcOp::Status);
            let snap = CockpitSnapshot::default();
            let out = serde_json::to_string(&snap).unwrap() + "\n";
            let _ = wh.write_all(out.as_bytes()).await;
        }
    });

    let snap_resp: CockpitSnapshot = query_socket_once(
        &sock_path,
        &IpcRequest {
            op: IpcOp::Status,
            terminal: None,
            include_all: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(snap_resp.schema_version, 1);

    let proj = FleetSummaryProjection::from_snapshot(&snap_resp);
    assert!(serde_json::to_vec(&proj).unwrap().len() <= MAX_DOC_SNAPSHOT_BYTES);

    // Verify collect_once works against current environment or fallback
    let herdr = HerdrClient::default();
    let live_snap = collect_once(&cfg, &paths, &herdr, false, false)
        .await
        .unwrap();
    assert_eq!(live_snap.schema_version, 1);

    // Verify redaction and sanitization
    assert!(!redact_secrets("Bearer ghp_1234567890abcdef123456").contains("ghp_"));
    assert_eq!(
        sanitize_terminal_text("Hello \x1b]7501;state=blocked\x07World"),
        "Hello World"
    );
    let _ = std::mem::size_of::<InspectResponse>();
}

fn write_fixture_if_changed(path: &std::path::Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    if let Ok(existing) = fs::read_to_string(path) {
        if existing == content {
            return;
        }
    }
    fs::write(path, content).unwrap();
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn test_agent_classification_fixture_and_no_hardcoded_home_ubuntu() {
    use tchelvis::agents::{KNOWN_AGENTS, PLAIN_SHELLS, SUPERVISOR_PROGRAMS};

    let fixture = serde_json::json!({
        "known_agents": KNOWN_AGENTS,
        "plain_shells": PLAIN_SHELLS,
        "supervisor_programs": SUPERVISOR_PROGRAMS,
    });
    let fixtures_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    write_fixture_if_changed(
        &fixtures_dir.join("agent_classification.json"),
        &(serde_json::to_string_pretty(&fixture).unwrap() + "\n"),
    );

    let _ = HerdrClient::default().hc_bin();

    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut rs_files = Vec::new();
    collect_rs_files(&src_dir, &mut rs_files);
    assert!(!rs_files.is_empty());

    let mut violations = Vec::new();
    for path in rs_files {
        let content = fs::read_to_string(&path).unwrap();
        let non_test = content.split("\n#[cfg(test)]").next().unwrap_or(&content);
        for (idx, line) in non_test.lines().enumerate() {
            if line.contains("/home/ubuntu") {
                violations.push(format!("{}:{}: {}", path.display(), idx + 1, line.trim()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Hardcoded /home/ubuntu found in src/ outside tests:\n{}",
        violations.join("\n")
    );
}

