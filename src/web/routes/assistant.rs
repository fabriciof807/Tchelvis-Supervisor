use crate::assistant::client::{resolve_assistant_key, ChatMessage, ChatRole};
use crate::assistant::context::{
    apply_assistant_actions, build_board_context, build_chat_messages_windowed,
    build_plan_tickets_messages, build_summarize_ticket_messages, parse_assistant_actions,
};
use crate::assistant::history::{
    append_message, clear_history, load_history, set_outcome, Outcome,
};
use crate::orch::store::OrchStore;
use crate::tui::projects::canonical_or_normalized;
use crate::web::dto::WorkspaceStateDto;
use crate::web::routes::{run_blocking, unix_now_ms, RouteError};
use crate::web::state::{build_workspace_state, WebAppState};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct ChatResponse {
    message: Option<String>,
    state: WorkspaceStateDto,
}

#[derive(Debug, Serialize)]
struct MessageStateResponse {
    message: String,
    state: WorkspaceStateDto,
}

#[derive(Debug, Deserialize)]
pub struct AssistantChatRequest {
    pub prompt: String,
    #[serde(default)]
    pub selected_ticket_id: Option<String>,
}

pub async fn chat_handler(
    State(state): State<Arc<WebAppState>>,
    Json(req): Json<AssistantChatRequest>,
) -> Response {
    let result = run_blocking(move || {
        let prompt = req.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err(RouteError::bad_request("Prompt must not be empty"));
        }

        let selected_ticket_id = req
            .selected_ticket_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let store = OrchStore::open(&state.db_path)?;
        let history = load_history(&store)?;
        let chat_history: Vec<ChatMessage> = history.into_iter().map(|m| m.message).collect();

        let board_context =
            build_board_context(&store, &state.repo_root, selected_ticket_id.as_deref())?;

        let messages = if let Some(goal) = prompt.strip_prefix("/plan ") {
            build_plan_tickets_messages(&board_context, goal.trim())
        } else if (prompt == "/summarize" || prompt.starts_with("/summarize "))
            && selected_ticket_id.is_some()
        {
            let ticket_id = selected_ticket_id.as_deref().unwrap_or_default();
            build_summarize_ticket_messages(&board_context, ticket_id)
        } else {
            build_chat_messages_windowed(&board_context, &chat_history, &prompt).0
        };

        let repo_key = canonical_or_normalized(&state.repo_root)
            .to_string_lossy()
            .to_string();

        let user_msg = ChatMessage {
            role: ChatRole::User,
            content: prompt,
        };
        append_message(&store, &user_msg, None, None, &repo_key, unix_now_ms())?;

        let api_key = resolve_assistant_key(&state.config.assistant, &state.paths);
        let client = (state.llm_factory)(&state.config.assistant, api_key.as_deref());
        let raw_reply = client.complete(&messages)?;

        let (cleaned_reply, actions) = parse_assistant_actions(&raw_reply);
        let reply_body = if cleaned_reply.is_empty() && !actions.is_empty() {
            format!("({} proposed action(s))", actions.len())
        } else if cleaned_reply.is_empty() {
            raw_reply
        } else {
            cleaned_reply
        };

        let assistant_msg = ChatMessage {
            role: ChatRole::Assistant,
            content: reply_body,
        };
        let outcome = if actions.is_empty() {
            None
        } else {
            Some(Outcome::Pending)
        };
        let actions_slice = (!actions.is_empty()).then_some(actions.as_slice());
        append_message(
            &store,
            &assistant_msg,
            actions_slice,
            outcome,
            &repo_key,
            unix_now_ms(),
        )?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(ChatResponse {
            message: None,
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn apply_handler(State(state): State<Arc<WebAppState>>) -> Response {
    let result = run_blocking(move || {
        let store = OrchStore::open(&state.db_path)?;
        let history = load_history(&store)?;
        let pending = history
            .into_iter()
            .rev()
            .find(|m| m.outcome == Some(Outcome::Pending))
            .ok_or_else(|| RouteError::bad_request("No pending assistant actions to apply"))?;

        let applied = apply_assistant_actions(
            &store,
            &state.repo_root,
            &pending.actions,
            true,
            unix_now_ms(),
        )?;
        set_outcome(&store, pending.id, Outcome::Applied)?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: format!("Applied {} action(s)", applied.len()),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn discard_handler(State(state): State<Arc<WebAppState>>) -> Response {
    let result = run_blocking(move || {
        let store = OrchStore::open(&state.db_path)?;
        let history = load_history(&store)?;
        if let Some(pending) = history
            .into_iter()
            .rev()
            .find(|m| m.outcome == Some(Outcome::Pending))
        {
            set_outcome(&store, pending.id, Outcome::Discarded)?;
        }

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: "Pending actions discarded".to_string(),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}

pub async fn clear_handler(State(state): State<Arc<WebAppState>>) -> Response {
    let result = run_blocking(move || {
        let store = OrchStore::open(&state.db_path)?;
        clear_history(&store)?;

        let workspace_state = build_workspace_state(&state)?;
        Ok(MessageStateResponse {
            message: "Assistant history cleared".to_string(),
            state: workspace_state,
        })
    })
    .await;

    match result {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => err,
    }
}
