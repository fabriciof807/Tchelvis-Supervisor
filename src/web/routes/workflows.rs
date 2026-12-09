use crate::loops::pipeline::{
    load_pipeline_state, parse_pipeline_toml, WorkflowRunState, MAX_PIPELINE_NAME_LEN,
};
use crate::loops::workflow::is_valid_slug;
use crate::tui::launch::{workflow_control_args, workflow_resume_args, workflow_run_args};
use crate::web::dto::WorkspaceStateDto;
use crate::web::routes::{atomic_write, run_blocking, toml_quote, RouteError};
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
pub struct CreateWorkflowRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowStepInput {
    pub id: String,
    pub loop_name: String,
    #[serde(default)]
    pub input_kind: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub input_file: String,
    #[serde(default)]
    pub on_escalate: String,
    #[serde(default)]
    pub on_error: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateWorkflowRequest {
    pub description: Option<String>,
    pub steps: Option<Vec<WorkflowStepInput>>,
}

#[derive(Debug, Deserialize)]
pub struct ControlWorkflowRequest {
    pub action: String,
    #[serde(default)]
    pub prompt: Option<String>,
}

fn validate_workflow_name(name: &str) -> Result<(), RouteError> {
    if !is_valid_slug(name, MAX_PIPELINE_NAME_LEN) {
        return Err(RouteError::bad_request(format!(
            "Invalid workflow name {name:?}: use [a-z0-9-], no leading '-', max {MAX_PIPELINE_NAME_LEN} chars"
        )));
    }
    Ok(())
}

fn normalize_failure_policy(raw: &str, field: &str) -> Result<&'static str, RouteError> {
    match raw.trim() {
        "" | "pause" => Ok("pause"),
        "continue" => Ok("continue"),
        "abort" => Ok("abort"),
        other => Err(RouteError::bad_request(format!(
            "Invalid {field}: {other:?} (expected pause, continue, or abort)"
        ))),
    }
}

fn serialize_workflow_toml(
    name: &str,
    description: &str,
    steps: &[WorkflowStepInput],
) -> Result<String, RouteError> {
    if steps.is_empty() {
        return Err(RouteError::bad_request(
            "Workflow must contain at least one step",
        ));
    }

    let mut out = String::new();
    out.push_str(&format!("name = {}\n", toml_quote(name)));
    if !description.trim().is_empty() {
        out.push_str(&format!("description = {}\n", toml_quote(description)));
    }

    for step in steps {
        let on_escalate = normalize_failure_policy(&step.on_escalate, "on_escalate")?;
        let on_error = normalize_failure_policy(&step.on_error, "on_error")?;
        let kind = step.input_kind.trim();
        let use_input_file = match kind {
            "input_file" => true,
            "prompt" | "" => {
                kind.is_empty()
                    && !step.input_file.trim().is_empty()
                    && step.prompt.trim().is_empty()
            }
            other => {
                return Err(RouteError::bad_request(format!(
                    "Invalid step input_kind {other:?} for step {:?}",
                    step.id
                )));
            }
        };

        out.push('\n');
        out.push_str("[[steps]]\n");
        out.push_str(&format!("id = {}\n", toml_quote(&step.id)));
        out.push_str(&format!("loop = {}\n", toml_quote(&step.loop_name)));
        if use_input_file {
            out.push_str(&format!("input_file = {}\n", toml_quote(&step.input_file)));
        } else {
            out.push_str(&format!("prompt = {}\n", toml_quote(&step.prompt)));
        }
        out.push_str(&format!("on_escalate = {}\n", toml_quote(on_escalate)));
        out.push_str(&format!("on_error = {}\n", toml_quote(on_error)));
    }

    Ok(out)
}

fn find_latest_workflow_run(repo_root: &Path, workflow_name: &str) -> Option<WorkflowRunState> {
    let runs_dir = repo_root.join(".loops").join("workflow-runs");
    let entries = fs::read_dir(&runs_dir).ok()?;
    let mut latest: Option<WorkflowRunState> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Ok(run) = load_pipeline_state(&path) {
            if run.workflow_name == workflow_name {
                let replace = latest
                    .as_ref()
                    .map(|prev| run.started_at_ms >= prev.started_at_ms)
                    .unwrap_or(true);
                if replace {
                    latest = Some(run);
                }
            }
        }
    }
    latest
}

pub async fn create_workflow_handler(
    State(state): State<Arc<WebAppState>>,
    Json(req): Json<CreateWorkflowRequest>,
) -> Response {
    let result = run_blocking(move || {
        let name = req.name.trim().to_string();
        validate_workflow_name(&name)?;

        let path = state
            .repo_root
            .join(".loops")
            .join("workflows")
            .join(format!("{name}.toml"));
        if path.exists() {
            return Err(RouteError::conflict(format!(
                "Workflow '{name}' already exists"
            )));
        }

        let starter_steps = vec![WorkflowStepInput {
            id: "step-1".to_string(),
            loop_name: "worker".to_string(),
            input_kind: "prompt".to_string(),
            prompt: "Describe the task".to_string(),
            input_file: String::new(),
            on_escalate: "pause".to_string(),
            on_error: "pause".to_string(),
        }];
        let raw = serialize_workflow_toml(&name, &req.description, &starter_steps)?;
        parse_pipeline_toml(&raw).map_err(|e| RouteError::bad_request(e.to_string()))?;

        atomic_write(&path, raw.as_bytes())?;
        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Workflow '{name}' created"),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn update_workflow_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(name): AxumPath<String>,
    Json(req): Json<UpdateWorkflowRequest>,
) -> Response {
    let result = run_blocking(move || {
        validate_workflow_name(&name)?;

        let steps = req.steps.ok_or_else(|| {
            RouteError::bad_request("Workflow update requires a non-empty 'steps' array")
        })?;
        let description = req.description.unwrap_or_default();
        let raw = serialize_workflow_toml(&name, &description, &steps)?;
        parse_pipeline_toml(&raw).map_err(|e| RouteError::bad_request(e.to_string()))?;

        let path = state
            .repo_root
            .join(".loops")
            .join("workflows")
            .join(format!("{name}.toml"));
        atomic_write(&path, raw.as_bytes())?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Workflow '{name}' saved"),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn run_workflow_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let result = run_blocking(move || {
        validate_workflow_name(&name)?;

        let path = state
            .repo_root
            .join(".loops")
            .join("workflows")
            .join(format!("{name}.toml"));
        if !path.is_file() {
            return Err(RouteError::not_found(format!(
                "Workflow '{name}' not found"
            )));
        }

        let args = workflow_run_args(&name);
        state.spawner.spawn(&state.repo_root, &args)?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Started workflow '{name}'"),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn control_workflow_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(name): AxumPath<String>,
    Json(req): Json<ControlWorkflowRequest>,
) -> Response {
    let result = run_blocking(move || {
        validate_workflow_name(&name)?;

        let action = req.action.trim();
        let args = match action {
            "resume" => {
                let run = find_latest_workflow_run(&state.repo_root, &name).ok_or_else(|| {
                    RouteError::not_found(format!("No workflow run found for '{name}'"))
                })?;
                workflow_resume_args(&run.pipeline_run_id, req.prompt.as_deref())
            }
            "stop" | "skip" | "abort" => {
                let run = find_latest_workflow_run(&state.repo_root, &name).ok_or_else(|| {
                    RouteError::not_found(format!("No workflow run found for '{name}'"))
                })?;
                workflow_control_args(action, &run.pipeline_run_id)
            }
            other => {
                return Err(RouteError::bad_request(format!(
                    "Invalid workflow control action {other:?} (expected stop, resume, skip, or abort)"
                )));
            }
        };

        state.spawner.spawn(&state.repo_root, &args)?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Workflow '{name}' {action} requested"),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}
