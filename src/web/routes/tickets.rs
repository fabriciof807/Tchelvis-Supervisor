use crate::orch::store::OrchStore;
use crate::tickets::markdown::{
    local_dependency_id, materialize_ticket_file, patch_ticket_file, sha256_hex, sync_repo_tickets,
    TicketFilePatch,
};
use crate::tickets::{TicketPatch, TicketRecord, TicketStatus};
use crate::tui::projects::canonical_or_normalized;
use crate::web::dto::{StateActionResponse, WorkspaceStateDto};
use crate::web::routes::{run_blocking, unix_now_ms, validate_ticket_id, RouteError};
use crate::web::state::{build_workspace_state, WebAppState};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Deserializer, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct MessageStateResponse {
    message: String,
    state: WorkspaceStateDto,
}

#[derive(Debug, Serialize)]
struct TicketExtra {
    ticket: TicketRecord,
}

#[derive(Debug, Deserialize)]
pub struct CreateTicketRequest {
    pub title: String,
    #[serde(default)]
    pub feature: String,
    #[serde(default)]
    pub workflow: String,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default)]
    pub briefing_md: String,
    #[serde(default)]
    pub is_general: bool,
}

#[derive(Debug, Deserialize)]
pub struct UpdateTicketRequest {
    pub title: Option<String>,
    pub status: Option<TicketStatus>,
    pub blocked_by: Option<Vec<String>>,
    pub files: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub workflow: Option<Option<String>>,
    pub gate_cmds: Option<Vec<String>>,
    pub priority: Option<String>,
    pub briefing_md: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub summary_md: Option<Option<String>>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}

fn is_safe_feature_name(feature: &str) -> bool {
    !feature.is_empty()
        && !feature.contains("..")
        && !feature.contains('/')
        && !feature.contains('\\')
        && !feature.contains('\0')
}

fn is_inside_tickets_dir(repo_root: &str, src: &str) -> bool {
    if repo_root.trim().is_empty() {
        return false;
    }
    let tickets_dir = Path::new(repo_root).join(".loops").join("tickets");
    match (fs::canonicalize(src), fs::canonicalize(&tickets_dir)) {
        (Ok(f), Ok(d)) => f.starts_with(d),
        _ => false,
    }
}

pub async fn sync_tickets_handler(State(state): State<Arc<WebAppState>>) -> Response {
    let result = run_blocking(move || {
        let store = OrchStore::open(&state.db_path)?;
        let report = sync_repo_tickets(&store, &state.repo_root, unix_now_ms())?;
        let ws = build_workspace_state(&state)?;
        let message = format!(
            "Synced tickets: {} created, {} updated, {} unchanged",
            report.created, report.updated, report.unchanged
        );
        Ok(MessageStateResponse { message, state: ws })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn create_ticket_handler(
    State(state): State<Arc<WebAppState>>,
    Json(req): Json<CreateTicketRequest>,
) -> Response {
    let result = run_blocking(move || {
        let title = req.title.trim().to_string();
        if title.is_empty() {
            return Err(RouteError::bad_request("Ticket title cannot be empty"));
        }

        let feature = if req.feature.trim().is_empty() {
            "general".to_string()
        } else {
            req.feature.trim().to_string()
        };
        if !is_safe_feature_name(&feature) {
            return Err(RouteError::bad_request(format!(
                "Invalid feature name: {feature:?}"
            )));
        }

        let store = OrchStore::open(&state.db_path)?;
        for dep in &req.blocked_by {
            if store.get_ticket(dep)?.is_none() {
                return Err(RouteError::bad_request(format!(
                    "Unknown blocked_by ticket: {dep}"
                )));
            }
        }

        let now_ms = unix_now_ms();
        let base_local = format!("t-{}", now_ms % 1_000_000);
        let mut id = format!("{feature}/{base_local}");
        let mut suffix = 1usize;
        while store.get_ticket(&id)?.is_some() {
            id = format!("{feature}/{base_local}-{suffix}");
            suffix += 1;
        }

        let repo_root = if req.is_general {
            String::new()
        } else {
            canonical_or_normalized(&state.repo_root)
                .to_string_lossy()
                .to_string()
        };

        let workflow = if req.workflow.trim().is_empty() {
            Some("implement-gate-review".to_string())
        } else {
            Some(req.workflow.trim().to_string())
        };

        let briefing_md = if req.briefing_md.trim().is_empty() {
            format!("## Goal\n{title}\n")
        } else {
            format!("{}\n", req.briefing_md.trim_end())
        };

        let mut record = TicketRecord {
            id: id.clone(),
            repo_root: repo_root.clone(),
            feature,
            title,
            status: TicketStatus::Ready,
            blocked_by: req.blocked_by,
            files: Vec::new(),
            workflow,
            gate_cmds: Vec::new(),
            domain: Vec::new(),
            priority: "medium".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md,
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };

        if !req.is_general {
            let root_path = PathBuf::from(&repo_root);
            let path = materialize_ticket_file(&root_path, &record)?;
            let raw = fs::read_to_string(&path).unwrap_or_default();
            record.source_path = Some(path.to_string_lossy().to_string());
            record.content_hash = Some(sha256_hex(&raw));
        }

        let created = store.create_ticket(&record)?;
        let ws = build_workspace_state(&state)?;
        Ok(StateActionResponse {
            message: Some(format!("Ticket created: {}", created.id)),
            state: ws,
            extra: TicketExtra { ticket: created },
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn update_ticket_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(raw_id): AxumPath<String>,
    Json(req): Json<UpdateTicketRequest>,
) -> Response {
    let id = match validate_ticket_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let result = run_blocking(move || {
        let store = OrchStore::open(&state.db_path)?;
        let Some(current) = store.get_ticket(&id)? else {
            return Err(RouteError::not_found(format!("Ticket not found: {id}")));
        };

        if let Some(ref t) = req.title {
            if t.trim().is_empty() {
                return Err(RouteError::bad_request("Ticket title cannot be empty"));
            }
        }

        if let Some(ref deps) = req.blocked_by {
            for dep in deps {
                if dep == &id {
                    return Err(RouteError::bad_request(
                        "A ticket cannot be blocked by itself",
                    ));
                }
                if store.get_ticket(dep)?.is_none() {
                    return Err(RouteError::bad_request(format!(
                        "Unknown blocked_by ticket: {dep}"
                    )));
                }
            }
        }

        let mut patch = TicketPatch::default();
        let mut file_patch = TicketFilePatch::default();
        let mut has_file_patch = false;

        if let Some(title) = req.title {
            patch.title = Some(title.clone());
            file_patch.title = Some(title);
            has_file_patch = true;
        }
        if let Some(status) = req.status {
            patch.status = Some(status);
            file_patch.status = Some(status);
            has_file_patch = true;
        }
        if let Some(blocked_by) = req.blocked_by {
            file_patch.blocked_by = Some(
                blocked_by
                    .iter()
                    .map(|d| local_dependency_id(&current.feature, d))
                    .collect(),
            );
            patch.blocked_by = Some(blocked_by);
            has_file_patch = true;
        }
        if let Some(files) = req.files {
            patch.files = Some(files.clone());
            file_patch.files = Some(files);
            has_file_patch = true;
        }
        if let Some(workflow) = req.workflow {
            patch.workflow = Some(workflow.clone());
            file_patch.workflow = Some(workflow);
            has_file_patch = true;
        }
        if let Some(gate_cmds) = req.gate_cmds {
            patch.gate_cmds = Some(gate_cmds.clone());
            file_patch.gate_cmds = Some(gate_cmds);
            has_file_patch = true;
        }
        if let Some(priority) = req.priority {
            patch.priority = Some(priority.clone());
            file_patch.priority = Some(priority);
            has_file_patch = true;
        }
        if let Some(briefing) = req.briefing_md {
            let normalized = format!("{}\n", briefing.trim_end());
            patch.briefing_md = Some(normalized.clone());
            file_patch.body = Some(normalized);
            has_file_patch = true;
        }
        if let Some(summary_md) = req.summary_md {
            patch.summary_md = Some(summary_md);
        }

        if has_file_patch {
            if let Some(src) = current.source_path.as_deref() {
                if is_inside_tickets_dir(&current.repo_root, src) {
                    let src_path = Path::new(src);
                    if src_path.is_file() {
                        patch_ticket_file(src_path, &file_patch)?;
                        let raw = fs::read_to_string(src_path).unwrap_or_default();
                        patch.content_hash = Some(Some(sha256_hex(&raw)));
                    }
                }
            }
        }

        let updated = store.update_ticket(&id, &patch, unix_now_ms())?;
        let ws = build_workspace_state(&state)?;
        Ok(StateActionResponse {
            message: Some(format!("Ticket updated: {id}")),
            state: ws,
            extra: TicketExtra { ticket: updated },
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn delete_ticket_handler(
    State(state): State<Arc<WebAppState>>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let id = match validate_ticket_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let result = run_blocking(move || {
        let store = OrchStore::open(&state.db_path)?;
        let Some(ticket) = store.get_ticket(&id)? else {
            return Err(RouteError::not_found(format!("Ticket not found: {id}")));
        };

        if let Some(ref run_id) = ticket.active_loop_run_id {
            if let Some(loop_rec) = store.get_loop(run_id)? {
                if loop_rec.status.eq_ignore_ascii_case("RUNNING") {
                    return Err(RouteError::conflict(format!(
                        "Loop {run_id} is still RUNNING; stop it before deleting ticket"
                    )));
                }
            }
        }

        store.delete_ticket(&id)?;

        let mut message = format!("Ticket deleted: {id}");
        if let Some(src) = ticket.source_path.as_deref() {
            if is_inside_tickets_dir(&ticket.repo_root, src) {
                if let Err(err) = fs::remove_file(src) {
                    message = format!("{message} (file not removed: {err})");
                }
            }
        }

        let ws = build_workspace_state(&state)?;
        Ok(MessageStateResponse { message, state: ws })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(resp) => resp,
    }
}
