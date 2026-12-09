use crate::loops::workflow::{
    is_valid_slug, serialize_gate_template, GateMode, GateTemplate,
};
use crate::web::dto::WorkspaceStateDto;
use crate::web::routes::{atomic_write, run_blocking, RouteError};
use crate::web::state::{build_workspace_state, WebAppState};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct MessageStateResponse {
    message: String,
    state: WorkspaceStateDto,
}

#[derive(Debug, Deserialize)]
pub struct UpdateRoleRequest {
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateGateRequest {
    #[serde(default)]
    pub description: Option<String>,
    pub checks: Vec<String>,
    #[serde(default)]
    pub gate_mode: Option<String>,
    #[serde(default)]
    pub writes: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn parse_gate_mode(raw: Option<&str>) -> Result<GateMode, RouteError> {
    match raw.unwrap_or("").trim() {
        "" | "fail_fast" => Ok(GateMode::FailFast),
        "run_all" | "collect_all" => Ok(GateMode::CollectAll),
        other => Err(RouteError::bad_request(format!(
            "Invalid gate_mode {other:?} (expected fail_fast or run_all)"
        ))),
    }
}

pub async fn update_role_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(name): AxumPath<String>,
    Json(req): Json<UpdateRoleRequest>,
) -> Response {
    let result = run_blocking(move || {
        if !is_valid_slug(&name, 32) {
            return Err(RouteError::bad_request(format!(
                "Invalid role name {name:?}: use [a-z0-9-], no leading '-', max 32 chars"
            )));
        }

        let path = state
            .repo_root
            .join(".loops")
            .join("roles")
            .join(format!("{name}.md"));
        atomic_write(&path, req.content.as_bytes())?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Role '{name}' saved"),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn update_gate_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(name): AxumPath<String>,
    Json(req): Json<UpdateGateRequest>,
) -> Response {
    let result = run_blocking(move || {
        if !is_valid_slug(&name, 48) {
            return Err(RouteError::bad_request(format!(
                "Invalid gate template name {name:?}: use [a-z0-9-], no leading '-', max 48 chars"
            )));
        }

        if req.checks.is_empty() || req.checks.iter().all(|c| c.trim().is_empty()) {
            return Err(RouteError::bad_request(
                "Gate template must define at least one non-empty check",
            ));
        }

        let gate_mode = parse_gate_mode(req.gate_mode.as_deref())?;
        let writes = req.writes.and_then(|w| {
            let trimmed = w.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        let tpl = GateTemplate {
            name: name.clone(),
            description: req.description.unwrap_or_default(),
            gate_mode,
            expect_fail: false,
            checks: req.checks,
            timeout_secs: req.timeout_secs,
            writes,
        };
        let toml_str = serialize_gate_template(&tpl).map_err(RouteError::bad_request)?;

        let path = state
            .repo_root
            .join(".loops")
            .join("gates")
            .join(format!("{name}.toml"));
        atomic_write(&path, toml_str.as_bytes())?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Gate template '{name}' saved"),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}
