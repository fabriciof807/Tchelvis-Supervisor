pub mod assets;
pub mod dto;
pub mod routes;
pub mod state;

use crate::config::{CockpitConfig, CockpitPaths};
use crate::git::resolve_git_workspace;
use crate::web::dto::ApiError;
use crate::web::state::{build_workspace_state, WebAppState};
use anyhow::{Context, Result};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

pub fn build_router(state: Arc<WebAppState>) -> Router {
    Router::new()
        .route("/api/state", get(get_state_handler))
        .route(
            "/api/tickets/sync",
            post(routes::tickets::sync_tickets_handler),
        )
        .route("/api/tickets", post(routes::tickets::create_ticket_handler))
        .route(
            "/api/tickets/{*id}",
            patch(routes::tickets::update_ticket_handler)
                .delete(routes::tickets::delete_ticket_handler),
        )
        .route("/api/loops/run", post(routes::loops::run_loop_handler))
        .route(
            "/api/runs/{run_id}/stop",
            post(routes::loops::stop_run_handler),
        )
        .route("/api/loops", post(routes::loops::create_loop_handler))
        .route("/api/loops/{name}", put(routes::loops::update_loop_handler))
        .route(
            "/api/workflows",
            post(routes::workflows::create_workflow_handler),
        )
        .route(
            "/api/workflows/{name}",
            put(routes::workflows::update_workflow_handler),
        )
        .route(
            "/api/workflows/{name}/run",
            post(routes::workflows::run_workflow_handler),
        )
        .route(
            "/api/workflows/{name}/control",
            post(routes::workflows::control_workflow_handler),
        )
        .route(
            "/api/blocks/roles/{name}",
            put(routes::blocks::update_role_handler),
        )
        .route(
            "/api/blocks/gates/{name}",
            put(routes::blocks::update_gate_handler),
        )
        .route("/api/assistant/chat", post(routes::assistant::chat_handler))
        .route(
            "/api/assistant/apply",
            post(routes::assistant::apply_handler),
        )
        .route(
            "/api/assistant/discard",
            post(routes::assistant::discard_handler),
        )
        .route(
            "/api/assistant/clear",
            post(routes::assistant::clear_handler),
        )
        .fallback(assets::static_handler)
        .layer(middleware::from_fn_with_state(state.clone(), origin_guard))
        .with_state(state)
}

async fn get_state_handler(State(state): State<Arc<WebAppState>>) -> Response {
    let state_clone = state.clone();
    match tokio::task::spawn_blocking(move || build_workspace_state(&state_clone)).await {
        Ok(Ok(dto)) => (StatusCode::OK, Json(dto)).into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: err.to_string(),
            }),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("state builder task panicked: {err}"),
            }),
        )
            .into_response(),
    }
}

async fn origin_guard(State(state): State<Arc<WebAppState>>, req: Request, next: Next) -> Response {
    if req.method() != Method::GET && req.uri().path().starts_with("/api") {
        if let Some(origin_val) = req.headers().get(axum::http::header::ORIGIN) {
            let allowed = origin_val
                .to_str()
                .ok()
                .and_then(extract_origin_host)
                .is_some_and(|host| is_allowed_origin_host(&host, &state.allowed_host));
            if !allowed {
                return (
                    StatusCode::FORBIDDEN,
                    Json(ApiError {
                        error: "Cross-origin request forbidden".to_string(),
                    }),
                )
                    .into_response();
            }
        }
    }
    next.run(req).await
}

fn extract_origin_host(origin: &str) -> Option<String> {
    let trimmed = origin.trim();
    let after_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))?;
    let authority = after_scheme.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    if authority.starts_with('[') {
        let end = authority.find(']')?;
        return Some(authority[..=end].to_ascii_lowercase());
    }
    let host = authority.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn is_allowed_origin_host(host: &str, allowed_host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
        || host.eq_ignore_ascii_case(allowed_host)
}

pub async fn run_web_server(
    cfg: CockpitConfig,
    paths: CockpitPaths,
    host: String,
    port: u16,
    no_open: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().context("failed resolving current directory")?;
    let git_info = resolve_git_workspace(&cwd.to_string_lossy());
    let repo_root = git_info.repo_root.map(PathBuf::from).unwrap_or(cwd);
    let db_path = paths.orch_db_file();
    let state = Arc::new(WebAppState::new(
        repo_root,
        db_path,
        paths,
        cfg,
        host.clone(),
    ));

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("failed binding web server to {addr}"))?;

    let url = format!("http://{host}:{port}");
    println!("Tchelvis Web UI listening at {url}");

    if !no_open {
        spawn_browser_best_effort(&url);
    }

    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("web server error")?;

    Ok(())
}

fn spawn_browser_best_effort(url: &str) {
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Err(err) = cmd.spawn() {
        tracing::warn!("failed launching default browser for {url}: {err}");
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orch::store::OrchStore;
    use serde_json::Value;
    use std::net::SocketAddr;
    use std::path::Path;
    use tempfile::TempDir;

    fn test_state(tmp: &TempDir) -> Arc<WebAppState> {
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let db_path = tmp.path().join("orch.db");
        let _store = OrchStore::open(&db_path).unwrap();
        let paths = CockpitPaths::resolve_from_env(tmp.path()).unwrap();
        let cfg = CockpitConfig::default();
        Arc::new(WebAppState::new(
            repo_root,
            db_path,
            paths,
            cfg,
            "127.0.0.1".to_string(),
        ))
    }

    async fn spawn_test_server(state: Arc<WebAppState>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });
        addr
    }

    #[tokio::test]
    async fn get_api_state_returns_200_with_expected_keys() {
        let tmp = TempDir::new().unwrap();
        let addr = spawn_test_server(test_state(&tmp)).await;

        let json: Value = tokio::task::spawn_blocking(move || {
            let resp = ureq::get(&format!("http://{addr}/api/state"))
                .call()
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.into_json::<Value>().unwrap()
        })
        .await
        .unwrap();

        for key in [
            "repo_name",
            "repo_root",
            "git_branch",
            "projects",
            "tickets",
            "loop_runs",
            "loops",
            "workflows",
            "roles",
            "gate_templates",
            "assistant_messages",
            "pending_actions",
            "assistant_provider",
        ] {
            assert!(json.get(key).is_some(), "missing key {key} in {json}");
        }
    }

    #[tokio::test]
    async fn spa_routes_return_html_or_503_if_missing() {
        let tmp = TempDir::new().unwrap();
        let addr = spawn_test_server(test_state(&tmp)).await;
        let has_index = assets::WebAssets::get("index.html").is_some();

        tokio::task::spawn_blocking(move || {
            for uri in ["/", "/some/spa/route"] {
                let url = format!("http://{addr}{uri}");
                if has_index {
                    let resp = ureq::get(&url).call().unwrap();
                    assert_eq!(resp.status(), 200, "uri {uri}");
                    let ct = resp.header("Content-Type").unwrap_or("");
                    assert!(ct.contains("text/html"), "unexpected content-type: {ct}");
                } else {
                    let err = ureq::get(&url).call().unwrap_err();
                    match err {
                        ureq::Error::Status(code, _) => assert_eq!(code, 503, "uri {uri}"),
                        other => panic!("unexpected error: {other}"),
                    }
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cross_origin_post_to_api_is_forbidden() {
        let tmp = TempDir::new().unwrap();
        let addr = spawn_test_server(test_state(&tmp)).await;

        tokio::task::spawn_blocking(move || {
            let err = ureq::post(&format!("http://{addr}/api/anything"))
                .set("Origin", "http://evil.example")
                .call()
                .unwrap_err();
            match err {
                ureq::Error::Status(code, _) => assert_eq!(code, 403),
                other => panic!("unexpected error: {other}"),
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn same_origin_post_to_api_passes_origin_guard() {
        let tmp = TempDir::new().unwrap();
        let addr = spawn_test_server(test_state(&tmp)).await;

        tokio::task::spawn_blocking(move || {
            let res = ureq::post(&format!("http://{addr}/api/anything"))
                .set("Origin", "http://localhost:3000")
                .call();
            match res {
                Ok(resp) => assert_ne!(resp.status(), 403),
                Err(ureq::Error::Status(code, _)) => assert_ne!(code, 403),
                Err(other) => panic!("unexpected error: {other}"),
            }
        })
        .await
        .unwrap();
    }

    #[derive(Debug, Default)]
    struct FakeSpawner {
        calls: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>>,
    }

    impl FakeSpawner {
        fn recorded(&self) -> Vec<(PathBuf, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl crate::tui::launch::Spawner for FakeSpawner {
        fn spawn(&self, cwd: &Path, args: &[String]) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push((cwd.to_path_buf(), args.to_vec()));
            Ok(())
        }
    }

    fn test_state_with_spawner(tmp: &TempDir) -> (Arc<WebAppState>, Arc<FakeSpawner>) {
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let db_path = tmp.path().join("orch.db");
        let _store = OrchStore::open(&db_path).unwrap();
        let paths = CockpitPaths::resolve_from_env(tmp.path()).unwrap();
        let cfg = CockpitConfig::default();
        let spawner = Arc::new(FakeSpawner::default());
        let mut st = WebAppState::new(repo_root, db_path, paths, cfg, "127.0.0.1".to_string());
        st.spawner = spawner.clone();
        (Arc::new(st), spawner)
    }

    fn post_json(url: &str, body: &Value) -> (u16, Value) {
        match ureq::post(url).send_json(body.clone()) {
            Ok(resp) => (resp.status(), resp.into_json::<Value>().unwrap()),
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_json::<Value>().unwrap()),
            Err(other) => panic!("unexpected ureq error: {other}"),
        }
    }

    fn patch_json(url: &str, body: &Value) -> (u16, Value) {
        match ureq::request("PATCH", url).send_json(body.clone()) {
            Ok(resp) => (resp.status(), resp.into_json::<Value>().unwrap()),
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_json::<Value>().unwrap()),
            Err(other) => panic!("unexpected ureq error: {other}"),
        }
    }

    fn put_json(url: &str, body: &Value) -> (u16, Value) {
        match ureq::put(url).send_json(body.clone()) {
            Ok(resp) => (resp.status(), resp.into_json::<Value>().unwrap()),
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_json::<Value>().unwrap()),
            Err(other) => panic!("unexpected ureq error: {other}"),
        }
    }

    fn delete_req(url: &str) -> (u16, Value) {
        match ureq::delete(url).call() {
            Ok(resp) => (resp.status(), resp.into_json::<Value>().unwrap()),
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_json::<Value>().unwrap()),
            Err(other) => panic!("unexpected ureq error: {other}"),
        }
    }

    #[tokio::test]
    async fn post_tickets_sync_indexes_repo_markdown_tickets() {
        let tmp = TempDir::new().unwrap();
        let (state, _) = test_state_with_spawner(&tmp);
        let ticket_dir = state.repo_root.join(".loops/tickets/ux");
        std::fs::create_dir_all(&ticket_dir).unwrap();
        std::fs::write(
            ticket_dir.join("01-primitivas.md"),
            "---\nid: \"01-primitivas\"\ntitle: \"Primitivas UI\"\nstatus: ready\nblocked_by: []\nfiles: []\nworkflow: implement-gate-review\ngate_cmds: []\npriority: medium\n---\n\n## Goal\nBuild primitives\n",
        )
        .unwrap();

        let addr = spawn_test_server(state).await;
        let (status, json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/tickets/sync"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();

        assert_eq!(status, 200);
        let tickets = json["state"]["tickets"].as_array().unwrap();
        assert_eq!(tickets.len(), 1);
        assert_eq!(tickets[0]["id"], "ux/01-primitivas");
    }

    #[tokio::test]
    async fn post_tickets_creates_repo_and_general_tickets_and_validates_blocked_by() {
        let tmp = TempDir::new().unwrap();
        let (state, _) = test_state_with_spawner(&tmp);
        let addr = spawn_test_server(state.clone()).await;

        let (s1, j1) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/tickets"),
                &serde_json::json!({
                    "title": "Repo ticket",
                    "feature": "core",
                    "workflow": "implement-gate-review",
                    "blocked_by": [],
                    "briefing_md": "Do work",
                    "is_general": false
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(s1, 200);
        let repo_ticket_id = j1["ticket"]["id"].as_str().unwrap().to_string();
        let src_path = j1["ticket"]["source_path"].as_str().unwrap().to_string();
        assert!(std::path::Path::new(&src_path).is_file());
        assert!(!j1["ticket"]["repo_root"].as_str().unwrap().is_empty());

        let (s2, j2) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/tickets"),
                &serde_json::json!({
                    "title": "General ticket",
                    "feature": "misc",
                    "workflow": "",
                    "blocked_by": [repo_ticket_id],
                    "briefing_md": "",
                    "is_general": true
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(s2, 200);
        assert!(j2["ticket"]["source_path"].is_null());
        assert_eq!(j2["ticket"]["repo_root"], "");

        let (s3, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/tickets"),
                &serde_json::json!({
                    "title": "Bad dep",
                    "feature": "core",
                    "workflow": "",
                    "blocked_by": ["nonexistent/ticket"],
                    "briefing_md": "",
                    "is_general": false
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(s3, 400);

        let (s4, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/tickets"),
                &serde_json::json!({
                    "title": "   ",
                    "feature": "core",
                    "workflow": "",
                    "blocked_by": [],
                    "briefing_md": "",
                    "is_general": false
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(s4, 400);
    }

    #[tokio::test]
    async fn patch_ticket_with_slash_id_updates_db_and_markdown_and_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        let (state, _) = test_state_with_spawner(&tmp);
        let ticket_dir = state.repo_root.join(".loops/tickets/ux");
        std::fs::create_dir_all(&ticket_dir).unwrap();
        let md_path = ticket_dir.join("01-primitivas.md");
        std::fs::write(
            &md_path,
            "---\nid: \"01-primitivas\"\ntitle: \"Old Title\"\nstatus: ready\nblocked_by: []\nfiles: []\nworkflow: implement-gate-review\ngate_cmds: []\npriority: medium\n---\n\n## Goal\nOld body\n",
        )
        .unwrap();

        let addr = spawn_test_server(state).await;
        let (sync_status, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/tickets/sync"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(sync_status, 200);

        let (patch_status, patch_json_resp) = tokio::task::spawn_blocking(move || {
            patch_json(
                &format!("http://{addr}/api/tickets/ux/01-primitivas"),
                &serde_json::json!({
                    "title": "New Title",
                    "status": "done",
                    "priority": "high",
                    "briefing_md": "## Goal\nUpdated body",
                    "summary_md": "All done"
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(patch_status, 200);
        assert_eq!(patch_json_resp["ticket"]["title"], "New Title");
        assert_eq!(patch_json_resp["ticket"]["status"], "done");
        assert_eq!(patch_json_resp["ticket"]["summary_md"], "All done");

        let updated_md = std::fs::read_to_string(&md_path).unwrap();
        assert!(updated_md.contains("New Title"));
        assert!(updated_md.contains("status: done"));
        assert!(updated_md.contains("Updated body"));

        let (trav_status, _) = tokio::task::spawn_blocking(move || {
            patch_json(
                &format!("http://{addr}/api/tickets/ux/..%2Fsecret"),
                &serde_json::json!({ "title": "Nope" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(trav_status, 400);
    }

    #[tokio::test]
    async fn delete_ticket_handles_inside_outside_and_running_conflict() {
        let tmp = TempDir::new().unwrap();
        let (state, _) = test_state_with_spawner(&tmp);
        let store = OrchStore::open(&state.db_path).unwrap();

        // 1. Ticket inside .loops/tickets/ -> file should be removed
        let inside_dir = state.repo_root.join(".loops/tickets/core");
        std::fs::create_dir_all(&inside_dir).unwrap();
        let inside_file = inside_dir.join("01-del.md");
        std::fs::write(
            &inside_file,
            "---\nid: \"01-del\"\ntitle: \"Del\"\nstatus: ready\n---\n",
        )
        .unwrap();
        store
            .create_ticket(&crate::tickets::TicketRecord {
                id: "core/01-del".to_string(),
                repo_root: state.repo_root.to_string_lossy().to_string(),
                feature: "core".to_string(),
                title: "Del".to_string(),
                status: crate::tickets::TicketStatus::Ready,
                blocked_by: vec![],
                files: vec![],
                workflow: None,
                gate_cmds: vec![],
                domain: vec![],
                priority: "medium".to_string(),
                source_path: Some(inside_file.to_string_lossy().to_string()),
                content_hash: None,
                briefing_md: String::new(),
                active_loop_run_id: None,
                last_cycle: None,
                last_stage: None,
                last_verdict: None,
                summary_md: None,
                worktree_path: None,
                created_at_ms: 1,
                updated_at_ms: 1,
            })
            .unwrap();

        // 2. Ticket with source_path outside .loops/tickets/ -> file must be preserved
        let outside_file = tmp.path().join("outside.md");
        std::fs::write(&outside_file, "keep me").unwrap();
        store
            .create_ticket(&crate::tickets::TicketRecord {
                id: "core/02-keep".to_string(),
                repo_root: state.repo_root.to_string_lossy().to_string(),
                feature: "core".to_string(),
                title: "Keep".to_string(),
                status: crate::tickets::TicketStatus::Ready,
                blocked_by: vec![],
                files: vec![],
                workflow: None,
                gate_cmds: vec![],
                domain: vec![],
                priority: "medium".to_string(),
                source_path: Some(outside_file.to_string_lossy().to_string()),
                content_hash: None,
                briefing_md: String::new(),
                active_loop_run_id: None,
                last_cycle: None,
                last_stage: None,
                last_verdict: None,
                summary_md: None,
                worktree_path: None,
                created_at_ms: 2,
                updated_at_ms: 2,
            })
            .unwrap();

        // 3. Ticket with RUNNING active loop -> 409 Conflict
        store
            .register_loop(&crate::orch::store::LoopRunRecord {
                run_id: "run-active-1".to_string(),
                dir: tmp
                    .path()
                    .join("run-active-1")
                    .to_string_lossy()
                    .to_string(),
                workflow: "implement-gate-review".to_string(),
                status: "RUNNING".to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "pending".to_string(),
                created_at_ms: 3,
                updated_at_ms: 3,
            })
            .unwrap();
        store
            .create_ticket(&crate::tickets::TicketRecord {
                id: "core/03-running".to_string(),
                repo_root: state.repo_root.to_string_lossy().to_string(),
                feature: "core".to_string(),
                title: "Running".to_string(),
                status: crate::tickets::TicketStatus::Running,
                blocked_by: vec![],
                files: vec![],
                workflow: None,
                gate_cmds: vec![],
                domain: vec![],
                priority: "medium".to_string(),
                source_path: None,
                content_hash: None,
                briefing_md: String::new(),
                active_loop_run_id: Some("run-active-1".to_string()),
                last_cycle: None,
                last_stage: None,
                last_verdict: None,
                summary_md: None,
                worktree_path: None,
                created_at_ms: 3,
                updated_at_ms: 3,
            })
            .unwrap();

        let addr = spawn_test_server(state).await;

        let (d1, _) = tokio::task::spawn_blocking(move || {
            delete_req(&format!("http://{addr}/api/tickets/core/01-del"))
        })
        .await
        .unwrap();
        assert_eq!(d1, 200);
        assert!(!inside_file.exists());

        let (d2, _) = tokio::task::spawn_blocking(move || {
            delete_req(&format!("http://{addr}/api/tickets/core/02-keep"))
        })
        .await
        .unwrap();
        assert_eq!(d2, 200);
        assert!(outside_file.is_file());

        let (d3, _) = tokio::task::spawn_blocking(move || {
            delete_req(&format!("http://{addr}/api/tickets/core/03-running"))
        })
        .await
        .unwrap();
        assert_eq!(d3, 409);
    }

    #[tokio::test]
    async fn loops_crud_run_and_stop_routes_work() {
        let tmp = TempDir::new().unwrap();
        let (state, spawner) = test_state_with_spawner(&tmp);
        let store = OrchStore::open(&state.db_path).unwrap();
        store
            .create_ticket(&crate::tickets::TicketRecord {
                id: "ux/01-launch".to_string(),
                repo_root: state.repo_root.to_string_lossy().to_string(),
                feature: "ux".to_string(),
                title: "Launch me".to_string(),
                status: crate::tickets::TicketStatus::Ready,
                blocked_by: vec![],
                files: vec![],
                workflow: Some("my-loop".to_string()),
                gate_cmds: vec![],
                domain: vec![],
                priority: "medium".to_string(),
                source_path: None,
                content_hash: None,
                briefing_md: String::new(),
                active_loop_run_id: None,
                last_cycle: None,
                last_stage: None,
                last_verdict: None,
                summary_md: None,
                worktree_path: None,
                created_at_ms: 1,
                updated_at_ms: 1,
            })
            .unwrap();

        let addr = spawn_test_server(state.clone()).await;

        // 1. Create loop
        let (c1, c1_json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/loops"),
                &serde_json::json!({ "name": "my-loop", "description": "Initial loop" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c1, 200, "POST /api/loops failed: {c1_json}");

        // Duplicate -> 409
        let (c_dup, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/loops"),
                &serde_json::json!({ "name": "my-loop", "description": "Dup" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c_dup, 409);

        // 2. Update loop with LLM + Gate stage (including run_all -> collect_all)
        let (u1, u1_json) = tokio::task::spawn_blocking(move || {
            put_json(
                &format!("http://{addr}/api/loops/my-loop"),
                &serde_json::json!({
                    "description": "Updated loop",
                    "max_cycles": 4,
                    "stage_timeout_secs": 900,
                    "stall_secs": 300,
                    "tool_stall_secs": 600,
                    "max_duration_secs": 3600,
                    "stages": [
                        {
                            "id": "implement",
                            "is_gate": false,
                            "role": "worker",
                            "checks": [],
                            "gate_mode": "fail_fast",
                            "expect_fail": false,
                            "reads": ["input.md"],
                            "edits": true,
                            "verdict_gate": false,
                            "next": "gate"
                        },
                        {
                            "id": "gate",
                            "is_gate": true,
                            "role": "",
                            "checks": ["cargo test"],
                            "gate_mode": "run_all",
                            "expect_fail": false,
                            "reads": [],
                            "edits": false,
                            "verdict_gate": false,
                            "on_pass": "done",
                            "on_fail": "implement"
                        }
                    ]
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(u1, 200, "PUT /api/loops/my-loop failed: {u1_json}");

        let toml_path = state.repo_root.join(".loops/loops/my-loop.toml");
        let raw_toml = std::fs::read_to_string(&toml_path).unwrap();
        let parsed = crate::loops::workflow::parse_workflow_unresolved(&raw_toml).unwrap();
        assert_eq!(parsed.max_cycles, 4);
        assert_eq!(parsed.stages.len(), 2);
        assert_eq!(
            parsed.stages[1].gate_mode,
            crate::loops::workflow::GateMode::CollectAll
        );
        let loops_arr = u1_json["state"]["loops"].as_array().unwrap();
        let my_loop = loops_arr.iter().find(|l| l["name"] == "my-loop").unwrap();
        assert_eq!(my_loop["validation"]["reachable_stages"], 2);

        // 3. Run loop with ticket_id
        let (r1, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/loops/run"),
                &serde_json::json!({ "ticket_id": "ux/01-launch" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(r1, 200);

        // 4. Run loop with prompt
        let (r2, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/loops/run"),
                &serde_json::json!({ "loop_name": "my-loop", "prompt": "Build it" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(r2, 200);

        // 5. Stop run
        let (st1, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/runs/run-123_abc/stop"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(st1, 200);

        // Invalid run_id -> 400
        let (st_bad, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/runs/bad..id/stop"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(st_bad, 400);

        let calls = spawner.recorded();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0].1,
            vec!["loop", "run", "my-loop", "--ticket", "ux/01-launch"]
        );
        assert_eq!(calls[1].1, vec!["loop", "run", "my-loop", "Build it"]);
        assert_eq!(calls[2].1, vec!["loop", "stop", "run-123_abc"]);
    }

    #[tokio::test]
    async fn workflows_crud_run_and_control_routes_work() {
        use crate::loops::pipeline::{
            parse_pipeline_toml, save_pipeline_state, StepInput, WorkflowRunState,
            WorkflowRunStatus, PIPELINE_STATE_SCHEMA_VERSION,
        };

        let tmp = TempDir::new().unwrap();
        let (state, spawner) = test_state_with_spawner(&tmp);
        let addr = spawn_test_server(state.clone()).await;

        // Invalid name -> 400
        let (c_bad, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows"),
                &serde_json::json!({ "name": "../bad", "description": "nope" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c_bad, 400);

        // 1. POST /api/workflows -> 200
        let (c1, c1_json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows"),
                &serde_json::json!({ "name": "ship-feature", "description": "Starter workflow" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c1, 200, "POST /api/workflows failed: {c1_json}");

        let wf_path = state.repo_root.join(".loops/workflows/ship-feature.toml");
        let starter_toml = std::fs::read_to_string(&wf_path).unwrap();
        let parsed_starter = parse_pipeline_toml(&starter_toml).unwrap();
        assert_eq!(parsed_starter.name, "ship-feature");
        assert_eq!(parsed_starter.steps.len(), 1);

        // Duplicate POST -> 409
        let (c_dup, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows"),
                &serde_json::json!({ "name": "ship-feature", "description": "dup" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c_dup, 409);

        // 2. PUT /api/workflows/{name} -> 200
        let (u1, u1_json) = tokio::task::spawn_blocking(move || {
            put_json(
                &format!("http://{addr}/api/workflows/ship-feature"),
                &serde_json::json!({
                    "description": "Updated workflow",
                    "steps": [
                        {
                            "id": "plan",
                            "loop_name": "planner",
                            "input_kind": "prompt",
                            "prompt": "Plan the work",
                            "input_file": "",
                            "on_escalate": "pause",
                            "on_error": "abort"
                        },
                        {
                            "id": "build",
                            "loop_name": "worker",
                            "input_kind": "input_file",
                            "prompt": "",
                            "input_file": "docs/spec.md",
                            "on_escalate": "continue",
                            "on_error": "pause"
                        }
                    ]
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(u1, 200, "PUT /api/workflows/ship-feature failed: {u1_json}");

        let updated_toml = std::fs::read_to_string(&wf_path).unwrap();
        let parsed_updated = parse_pipeline_toml(&updated_toml).unwrap();
        assert_eq!(
            parsed_updated.description.as_deref(),
            Some("Updated workflow")
        );
        assert_eq!(parsed_updated.steps.len(), 2);
        assert_eq!(parsed_updated.steps[0].loop_name, "planner");
        assert_eq!(
            parsed_updated.steps[1].input,
            StepInput::InputFile(PathBuf::from("docs/spec.md"))
        );

        // 3. POST /api/workflows/{name}/run (missing -> 404, existing -> 200)
        let (r_missing, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows/does-not-exist/run"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(r_missing, 404);

        let (r_ok, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows/ship-feature/run"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(r_ok, 200);

        // 4. POST /api/workflows/{name}/control (no run -> 404)
        let (ctrl_missing, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows/ship-feature/control"),
                &serde_json::json!({ "action": "stop" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(ctrl_missing, 404);

        // Seed a WorkflowRunState in .loops/workflow-runs/wf-run-1/state.json
        let run_dir = state.repo_root.join(".loops/workflow-runs/wf-run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        save_pipeline_state(
            &run_dir,
            &WorkflowRunState {
                schema_version: PIPELINE_STATE_SCHEMA_VERSION,
                pipeline_run_id: "wf-run-1".to_string(),
                workflow_name: "ship-feature".to_string(),
                status: WorkflowRunStatus::Paused,
                branch: "main".to_string(),
                base_commit: "abc".to_string(),
                current_head_commit: "abc".to_string(),
                current_step_index: 0,
                started_at_ms: 1000,
                finished_at_ms: None,
                steps: Vec::new(),
                active_loop_run_id: None,
                runner_pid: None,
            },
        )
        .unwrap();

        // Invalid action -> 400
        let (ctrl_bad, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows/ship-feature/control"),
                &serde_json::json!({ "action": "explode" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(ctrl_bad, 400);

        // Resume with prompt -> 200
        let (ctrl_resume, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows/ship-feature/control"),
                &serde_json::json!({ "action": "resume", "prompt": "Retry step" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(ctrl_resume, 200);

        // Stop -> 200
        let (ctrl_stop, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/workflows/ship-feature/control"),
                &serde_json::json!({ "action": "stop" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(ctrl_stop, 200);

        let calls = spawner.recorded();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0].1,
            vec!["workflow", "run", "ship-feature", "--background"]
        );
        assert_eq!(
            calls[1].1,
            vec!["workflow", "resume", "wf-run-1", "--prompt", "Retry step"]
        );
        assert_eq!(calls[2].1, vec!["workflow", "stop", "wf-run-1"]);
    }

    #[tokio::test]
    async fn blocks_roles_and_gates_routes_work() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(&tmp);
        let addr = spawn_test_server(state.clone()).await;

        // Invalid role slug -> 400
        let (r_bad, _) = tokio::task::spawn_blocking(move || {
            put_json(
                &format!("http://{addr}/api/blocks/roles/bad..role"),
                &serde_json::json!({ "content": "hi" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(r_bad, 400);

        // Valid role -> 200
        let (r_ok, r_json) = tokio::task::spawn_blocking(move || {
            put_json(
                &format!("http://{addr}/api/blocks/roles/reviewer"),
                &serde_json::json!({ "content": "# Reviewer\nVERDICT: PASS\n" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(r_ok, 200, "PUT /api/blocks/roles/reviewer failed: {r_json}");
        let role_path = state.repo_root.join(".loops/roles/reviewer.md");
        assert_eq!(
            std::fs::read_to_string(&role_path).unwrap(),
            "# Reviewer\nVERDICT: PASS\n"
        );
        let roles = r_json["state"]["roles"].as_array().unwrap();
        let reviewer = roles.iter().find(|r| r["name"] == "reviewer").unwrap();
        assert_eq!(reviewer["origin"], "project");
        assert_eq!(reviewer["has_verdict_marker"], true);

        // Gate with empty checks -> 400
        let (g_bad, _) = tokio::task::spawn_blocking(move || {
            put_json(
                &format!("http://{addr}/api/blocks/gates/rust-ci"),
                &serde_json::json!({ "description": "CI", "checks": [] }),
            )
        })
        .await
        .unwrap();
        assert_eq!(g_bad, 400);

        // Valid gate -> 200
        let (g_ok, g_json) = tokio::task::spawn_blocking(move || {
            put_json(
                &format!("http://{addr}/api/blocks/gates/rust-ci"),
                &serde_json::json!({
                    "description": "Rust CI checks",
                    "checks": ["cargo fmt --check", "cargo test --quiet"],
                    "gate_mode": "run_all",
                    "writes": "ci.md",
                    "timeout_secs": 300
                }),
            )
        })
        .await
        .unwrap();
        assert_eq!(g_ok, 200, "PUT /api/blocks/gates/rust-ci failed: {g_json}");
        let gate_path = state.repo_root.join(".loops/gates/rust-ci.toml");
        let raw_gate = std::fs::read_to_string(&gate_path).unwrap();
        let parsed_gate = crate::loops::workflow::parse_gate_template(&raw_gate).unwrap();
        assert_eq!(
            parsed_gate.gate_mode,
            crate::loops::workflow::GateMode::CollectAll
        );
        assert_eq!(parsed_gate.checks.len(), 2);

        let gates = g_json["state"]["gate_templates"].as_array().unwrap();
        let ci_gate = gates.iter().find(|g| g["name"] == "rust-ci").unwrap();
        assert_eq!(ci_gate["gate_mode"], "run_all");
        assert_eq!(ci_gate["origin"], "project");
    }

    struct FakeLlmClient {
        reply: String,
    }

    impl crate::assistant::client::LlmClient for FakeLlmClient {
        fn complete(&self, _messages: &[crate::assistant::client::ChatMessage]) -> Result<String> {
            Ok(self.reply.clone())
        }
    }

    #[tokio::test]
    async fn assistant_chat_apply_discard_and_clear_routes_work() {
        let tmp = TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();
        let db_path = tmp.path().join("orch.db");
        let _store = OrchStore::open(&db_path).unwrap();
        let paths = CockpitPaths::resolve_from_env(tmp.path()).unwrap();
        let cfg = CockpitConfig::default();

        let fake_reply = concat!(
            "I will create a ticket for that.\n",
            "```tchelvis-actions\n",
            "[{\"action\":\"create_ticket\",\"id\":\"auth/01\",\"feature\":\"auth\",\"title\":\"Add login\"}]\n",
            "```"
        )
        .to_string();

        let mut st = WebAppState::new(repo_root, db_path, paths, cfg, "127.0.0.1".to_string());
        st.llm_factory = Arc::new(move |_cfg, _key| {
            Box::new(FakeLlmClient {
                reply: fake_reply.clone(),
            })
        });
        let state = Arc::new(st);
        let addr = spawn_test_server(state.clone()).await;

        // Empty prompt -> 400
        let (c_bad, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/chat"),
                &serde_json::json!({ "prompt": "   " }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c_bad, 400);

        // Chat proposing create_ticket -> 200 with pending_actions
        let (c1, c1_json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/chat"),
                &serde_json::json!({ "prompt": "Create an auth ticket" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c1, 200, "POST /api/assistant/chat failed: {c1_json}");
        assert!(c1_json["message"].is_null());
        assert_eq!(
            c1_json["state"]["pending_actions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            c1_json["state"]["assistant_messages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Apply pending actions -> 200, ticket persisted, pending_actions cleared
        let (a1, a1_json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/apply"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(a1, 200, "POST /api/assistant/apply failed: {a1_json}");
        assert_eq!(
            a1_json["state"]["pending_actions"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let tickets = a1_json["state"]["tickets"].as_array().unwrap();
        assert!(tickets.iter().any(|t| t["id"] == "auth/01"));

        // Apply when nothing is pending -> 400
        let (a_empty, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/apply"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(a_empty, 400);

        // Chat again -> discard -> pending_actions cleared
        let (c2, _) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/chat"),
                &serde_json::json!({ "prompt": "/plan Build something" }),
            )
        })
        .await
        .unwrap();
        assert_eq!(c2, 200);

        let (d1, d1_json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/discard"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(d1, 200, "POST /api/assistant/discard failed: {d1_json}");
        assert_eq!(
            d1_json["state"]["pending_actions"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // Clear history -> assistant_messages empty
        let (clr, clr_json) = tokio::task::spawn_blocking(move || {
            post_json(
                &format!("http://{addr}/api/assistant/clear"),
                &serde_json::json!({}),
            )
        })
        .await
        .unwrap();
        assert_eq!(clr, 200, "POST /api/assistant/clear failed: {clr_json}");
        assert_eq!(
            clr_json["state"]["assistant_messages"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }
}
