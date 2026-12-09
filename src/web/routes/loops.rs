use crate::loops::workflow::{
    is_valid_slug, parse_workflow_unresolved, GateMode, UnresolvedWorkflow, PRESET_WORKFLOWS,
};
use crate::orch::store::OrchStore;
use crate::tui::launch::run_prompt_args;
use crate::web::dto::{StageDefDto, WorkspaceStateDto};
use crate::web::routes::{
    atomic_write, run_blocking, validate_run_id, validate_ticket_id, RouteError,
};
use crate::web::state::{build_workspace_state, WebAppState};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct MessageStateResponse {
    message: String,
    state: WorkspaceStateDto,
}

#[derive(Debug, Deserialize)]
pub struct RunLoopRequest {
    pub loop_name: Option<String>,
    pub ticket_id: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateLoopRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateLoopRequest {
    pub description: Option<String>,
    pub max_cycles: Option<u32>,
    pub stage_timeout_secs: Option<u64>,
    pub stall_secs: Option<u64>,
    pub tool_stall_secs: Option<u64>,
    pub max_duration_secs: Option<u64>,
    pub stages: Option<Vec<StageDefDto>>,
}

fn toml_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

fn normalize_gate_mode_for_toml(raw: &str) -> Result<&'static str, RouteError> {
    match raw.trim() {
        "" | "fail_fast" => Ok("fail_fast"),
        "run_all" | "collect_all" => Ok("collect_all"),
        other => Err(RouteError::bad_request(format!(
            "Invalid gate_mode: {other:?}"
        ))),
    }
}

fn load_existing_unresolved_loop(
    repo_root: &Path,
    config_dir: &Path,
    name: &str,
) -> Option<UnresolvedWorkflow> {
    let project_path = repo_root
        .join(".loops")
        .join("loops")
        .join(format!("{name}.toml"));
    if let Ok(raw) = fs::read_to_string(&project_path) {
        if let Ok(wf) = parse_workflow_unresolved(&raw) {
            return Some(wf);
        }
    }

    let global_path = config_dir.join("loops").join(format!("{name}.toml"));
    if let Ok(raw) = fs::read_to_string(&global_path) {
        if let Ok(wf) = parse_workflow_unresolved(&raw) {
            return Some(wf);
        }
    }

    for (preset_name, raw) in PRESET_WORKFLOWS {
        if *preset_name == name {
            if let Ok(wf) = parse_workflow_unresolved(raw) {
                return Some(wf);
            }
        }
    }

    None
}

fn stage_dto_from_unresolved(s: crate::loops::workflow::UnresolvedStage) -> StageDefDto {
    let is_gate = s.is_command();
    let gate_mode = match s.gate_mode {
        GateMode::FailFast => "fail_fast",
        GateMode::CollectAll => "run_all",
    };
    StageDefDto {
        id: s.id,
        is_gate,
        role: s.role,
        provider: s.provider.map(|p| p.as_str().to_string()),
        model: s.model,
        command: s.command,
        checks: s.checks,
        gate_mode: gate_mode.to_string(),
        expect_fail: s.expect_fail,
        timeout_secs: s.timeout_secs,
        reads: s.reads,
        writes: s.writes,
        edits: s.edits,
        verdict_gate: s.verdict_gate,
        next: s.next,
        on_pass: s.on_pass,
        on_retry: s.on_retry,
        on_fail: s.on_fail,
    }
}

struct LoopTomlInput {
    name: String,
    description: String,
    max_cycles: u32,
    stage_timeout_secs: u64,
    stall_secs: u64,
    tool_stall_secs: u64,
    max_duration_secs: u64,
    stages: Vec<StageDefDto>,
}

fn serialize_loop_to_toml(input: &LoopTomlInput) -> Result<String, RouteError> {
    let mut out = String::new();
    out.push_str(&format!("name = {}\n", toml_quote(&input.name)));
    if !input.description.trim().is_empty() {
        out.push_str(&format!(
            "description = {}\n",
            toml_quote(&input.description)
        ));
    }
    out.push_str(&format!("max_cycles = {}\n", input.max_cycles));
    out.push_str(&format!(
        "stage_timeout_secs = {}\n",
        input.stage_timeout_secs
    ));
    out.push_str(&format!("stall_secs = {}\n", input.stall_secs));
    out.push_str(&format!("tool_stall_secs = {}\n", input.tool_stall_secs));
    out.push_str(&format!(
        "max_duration_secs = {}\n",
        input.max_duration_secs
    ));

    for st in &input.stages {
        out.push_str("\n[[stages]]\n");
        out.push_str(&format!("id = {}\n", toml_quote(&st.id)));
        let is_gate = st.is_gate
            || st
                .command
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
            || !st.checks.is_empty();

        if is_gate {
            if st.checks.len() == 1
                && st.command.is_some()
                && st.checks[0] == st.command.as_deref().unwrap_or("")
            {
                out.push_str(&format!("command = {}\n", toml_quote(&st.checks[0])));
            } else if st.checks.is_empty() {
                if let Some(cmd) = st.command.as_deref().filter(|c| !c.trim().is_empty()) {
                    out.push_str(&format!("command = {}\n", toml_quote(cmd)));
                } else {
                    out.push_str("checks = []\n");
                }
            } else {
                let checks_toml = st
                    .checks
                    .iter()
                    .map(|c| toml_quote(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!("checks = [{checks_toml}]\n"));
            }

            let gate_mode = normalize_gate_mode_for_toml(&st.gate_mode)?;
            out.push_str(&format!("gate_mode = {}\n", toml_quote(gate_mode)));
            if st.expect_fail {
                out.push_str("expect_fail = true\n");
            }
            if let Some(secs) = st.timeout_secs {
                out.push_str(&format!("timeout_secs = {secs}\n"));
            }
            if let Some(w) = &st.writes {
                if !w.trim().is_empty() {
                    out.push_str(&format!("writes = {}\n", toml_quote(w)));
                }
            }
            if st.edits {
                out.push_str("edits = true\n");
            }
            if let Some(p) = &st.on_pass {
                if !p.trim().is_empty() {
                    out.push_str(&format!("on_pass = {}\n", toml_quote(p)));
                }
            }
            if let Some(f) = &st.on_fail {
                if !f.trim().is_empty() {
                    out.push_str(&format!("on_fail = {}\n", toml_quote(f)));
                }
            }
        } else {
            out.push_str(&format!("role = {}\n", toml_quote(&st.role)));
            if let Some(prov) = &st.provider {
                if !prov.trim().is_empty() {
                    out.push_str(&format!("provider = {}\n", toml_quote(prov)));
                }
            }
            if let Some(m) = &st.model {
                if !m.trim().is_empty() {
                    out.push_str(&format!("model = {}\n", toml_quote(m)));
                }
            }
            let reads_toml = st
                .reads
                .iter()
                .map(|r| toml_quote(r))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("reads = [{reads_toml}]\n"));
            if let Some(w) = &st.writes {
                if !w.trim().is_empty() {
                    out.push_str(&format!("writes = {}\n", toml_quote(w)));
                }
            }
            out.push_str(&format!("edits = {}\n", st.edits));
            out.push_str(&format!("verdict_gate = {}\n", st.verdict_gate));
            if st.verdict_gate {
                if let Some(p) = &st.on_pass {
                    if !p.trim().is_empty() {
                        out.push_str(&format!("on_pass = {}\n", toml_quote(p)));
                    }
                }
                if let Some(r) = &st.on_retry {
                    if !r.trim().is_empty() {
                        out.push_str(&format!("on_retry = {}\n", toml_quote(r)));
                    }
                }
            } else if let Some(n) = &st.next {
                if !n.trim().is_empty() {
                    out.push_str(&format!("next = {}\n", toml_quote(n)));
                }
            }
        }
    }

    Ok(out)
}

pub async fn run_loop_handler(
    State(state): State<Arc<WebAppState>>,
    Json(req): Json<RunLoopRequest>,
) -> Response {
    let ticket_id = match req
        .ticket_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_ticket_id(raw) {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
        None => None,
    };

    let result = run_blocking(move || {
        if let Some(ticket_id) = ticket_id {
            let store = OrchStore::open(&state.db_path)?;
            let Some(ticket) = store.get_ticket(&ticket_id)? else {
                return Err(RouteError::not_found(format!(
                    "Ticket not found: {ticket_id}"
                )));
            };

            let loop_name = req
                .loop_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    ticket
                        .workflow
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .ok_or_else(|| {
                    RouteError::bad_request("No workflow/loop specified on request or ticket")
                })?
                .to_string();

            if !is_valid_slug(&loop_name, 48) {
                return Err(RouteError::bad_request(format!(
                    "Invalid loop name: {loop_name:?}"
                )));
            }

            let args = vec![
                "loop".to_string(),
                "run".to_string(),
                loop_name.clone(),
                "--ticket".to_string(),
                ticket.id.clone(),
            ];
            state.spawner.spawn(&state.repo_root, &args)?;
            let ws = build_workspace_state(&state)?;
            Ok(MessageStateResponse {
                message: format!("Loop '{loop_name}' launched for {}", ticket.id),
                state: ws,
            })
        } else {
            let loop_name = req
                .loop_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RouteError::bad_request("loop_name is required"))?
                .to_string();

            if !is_valid_slug(&loop_name, 48) {
                return Err(RouteError::bad_request(format!(
                    "Invalid loop name: {loop_name:?}"
                )));
            }

            let prompt = req
                .prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| RouteError::bad_request("prompt is required"))?;

            let args = run_prompt_args(&loop_name, prompt);
            state.spawner.spawn(&state.repo_root, &args)?;
            let ws = build_workspace_state(&state)?;
            Ok(MessageStateResponse {
                message: format!("Loop '{loop_name}' launched"),
                state: ws,
            })
        }
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn stop_run_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(raw_run_id): AxumPath<String>,
) -> Response {
    let run_id = match validate_run_id(&raw_run_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let result = run_blocking(move || {
        let args = vec!["loop".to_string(), "stop".to_string(), run_id.clone()];
        state.spawner.spawn(&state.repo_root, &args)?;
        let ws = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Stop requested for run {run_id}"),
            state: ws,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn create_loop_handler(
    State(state): State<Arc<WebAppState>>,
    Json(req): Json<CreateLoopRequest>,
) -> Response {
    let name = req.name.trim().to_string();
    if !is_valid_slug(&name, 48) {
        return crate::web::routes::json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid loop name: {name:?} (expected [a-z0-9-], max 48 chars)"),
        );
    }

    let result = run_blocking(move || {
        let loop_path = state
            .repo_root
            .join(".loops")
            .join("loops")
            .join(format!("{name}.toml"));
        if loop_path.exists() {
            return Err(RouteError::conflict(format!(
                "Loop '{name}' already exists"
            )));
        }

        let input = LoopTomlInput {
            name: name.clone(),
            description: req.description,
            max_cycles: 3,
            stage_timeout_secs: 1800,
            stall_secs: 600,
            tool_stall_secs: 1200,
            max_duration_secs: 7200,
            stages: vec![StageDefDto {
                id: "implement".to_string(),
                is_gate: false,
                role: "worker".to_string(),
                provider: None,
                model: None,
                command: None,
                checks: Vec::new(),
                gate_mode: "fail_fast".to_string(),
                expect_fail: false,
                timeout_secs: None,
                reads: vec!["input.md".to_string()],
                writes: Some("implement.md".to_string()),
                edits: true,
                verdict_gate: true,
                next: None,
                on_pass: Some("done".to_string()),
                on_retry: Some("implement".to_string()),
                on_fail: None,
            }],
        };

        let toml_str = serialize_loop_to_toml(&input)?;
        if let Err(errs) = parse_workflow_unresolved(&toml_str) {
            return Err(RouteError::bad_request(errs.join("; ")));
        }

        atomic_write(&loop_path, toml_str.as_bytes())?;
        let ws = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Loop '{name}' created"),
            state: ws,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn update_loop_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(raw_name): AxumPath<String>,
    Json(req): Json<UpdateLoopRequest>,
) -> Response {
    let name = raw_name.trim().to_string();
    if !is_valid_slug(&name, 48) {
        return crate::web::routes::json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid loop name: {name:?} (expected [a-z0-9-], max 48 chars)"),
        );
    }

    let result = run_blocking(move || {
        let existing =
            load_existing_unresolved_loop(&state.repo_root, &state.paths.config_dir, &name);

        if existing.is_none() && req.stages.is_none() {
            return Err(RouteError::not_found(format!("Loop not found: {name}")));
        }

        let (
            default_desc,
            default_max_cycles,
            default_stage_timeout,
            default_stall,
            default_tool_stall,
            default_max_duration,
            default_stages,
        ) = match existing {
            Some(wf) => (
                wf.description,
                wf.max_cycles,
                wf.stage_timeout_secs,
                wf.stall_secs,
                wf.tool_stall_secs,
                wf.max_duration_secs,
                wf.stages
                    .into_iter()
                    .map(stage_dto_from_unresolved)
                    .collect(),
            ),
            None => (String::new(), 3, 1800, 600, 1200, 7200, Vec::new()),
        };

        let input = LoopTomlInput {
            name: name.clone(),
            description: req.description.unwrap_or(default_desc),
            max_cycles: req.max_cycles.unwrap_or(default_max_cycles),
            stage_timeout_secs: req.stage_timeout_secs.unwrap_or(default_stage_timeout),
            stall_secs: req.stall_secs.unwrap_or(default_stall),
            tool_stall_secs: req.tool_stall_secs.unwrap_or(default_tool_stall),
            max_duration_secs: req.max_duration_secs.unwrap_or(default_max_duration),
            stages: req.stages.unwrap_or(default_stages),
        };

        let toml_str = serialize_loop_to_toml(&input)?;
        if let Err(errs) = parse_workflow_unresolved(&toml_str) {
            return Err(RouteError::bad_request(errs.join("; ")));
        }

        let loop_path = state
            .repo_root
            .join(".loops")
            .join("loops")
            .join(format!("{name}.toml"));
        atomic_write(&loop_path, toml_str.as_bytes())?;

        let ws = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Loop '{name}' updated"),
            state: ws,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}
