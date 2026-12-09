pub mod assistant;
pub mod blocks;
pub mod loops;
pub mod tickets;
pub mod workflows;

use crate::web::dto::ApiError;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub enum RouteError {
    Status(StatusCode, String),
    Internal(anyhow::Error),
}

impl RouteError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::Status(StatusCode::BAD_REQUEST, msg.into())
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::Status(StatusCode::NOT_FOUND, msg.into())
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Status(StatusCode::CONFLICT, msg.into())
    }

    pub fn into_response(self) -> Response {
        match self {
            Self::Status(status, msg) => json_error(status, msg),
            Self::Internal(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        }
    }
}

impl From<anyhow::Error> for RouteError {
    fn from(err: anyhow::Error) -> Self {
        Self::Internal(err)
    }
}

pub fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: msg.into(),
        }),
    )
        .into_response()
}

pub async fn run_blocking<T, F>(f: F) -> Result<T, Response>
where
    F: FnOnce() -> Result<T, RouteError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => Err(err.into_response()),
        Err(err) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("blocking task panicked: {err}"),
        )),
    }
}

pub fn validate_ticket_id(raw: &str) -> Result<String, Response> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.ends_with('/')
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid ticket ID: {raw:?}"),
        ));
    }
    if trimmed
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid ticket ID: {raw:?}"),
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_run_id(raw: &str) -> Result<String, Response> {
    if raw.is_empty()
        || raw.len() > 128
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid run ID: {raw:?}"),
        ));
    }
    Ok(raw.to_string())
}

pub fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn toml_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

pub fn atomic_write(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_name = format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        unix_now_ms()
    );
    let tmp_path = parent.join(tmp_name);

    if let Err(err) = fs::write(&tmp_path, content) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}
