//! Durable chat history for the `[3] Assistente` TUI tab, stored in `orch.db`.
//!
//! One general history capped at [`MAX_HISTORY_MESSAGES`]; the oldest message is dropped
//! (FIFO) when a new one enters. `repo_root` is metadata only.

use crate::assistant::client::{ChatMessage, ChatRole};
use crate::assistant::context::AssistantAction;
use crate::orch::store::OrchStore;
use anyhow::{bail, Context, Result};
use rusqlite::params;

pub const MAX_HISTORY_MESSAGES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Applied,
    Discarded,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Discarded => "discarded",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "pending" => Ok(Self::Pending),
            "applied" => Ok(Self::Applied),
            "discarded" => Ok(Self::Discarded),
            other => bail!("unknown outcome '{other}' in assistant history"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: i64,
    pub message: ChatMessage,
    pub created_at_ms: i64,
    pub actions: Vec<AssistantAction>,
    pub outcome: Option<Outcome>,
    pub repo_root: Option<String>,
}

pub fn append_message(
    store: &OrchStore,
    message: &ChatMessage,
    actions: Option<&[AssistantAction]>,
    outcome: Option<Outcome>,
    repo_root: &str,
    now_ms: i64,
) -> Result<i64> {
    append_message_with_limit(
        store,
        message,
        actions,
        outcome,
        repo_root,
        now_ms,
        MAX_HISTORY_MESSAGES,
    )
}

fn append_message_with_limit(
    store: &OrchStore,
    message: &ChatMessage,
    actions: Option<&[AssistantAction]>,
    outcome: Option<Outcome>,
    repo_root: &str,
    now_ms: i64,
    limit: usize,
) -> Result<i64> {
    let role = match message.role {
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
        ChatRole::System => bail!("system messages are not persisted"),
    };
    let actions = actions.filter(|a| !a.is_empty());
    let actions_json = actions
        .map(serde_json::to_string)
        .transpose()
        .context("failed serializing assistant actions")?;
    let mut conn = store.conn();
    let tx = conn.transaction()?;
    if actions.is_some() {
        tx.execute(
            "UPDATE assistant_messages SET outcome = 'discarded' WHERE outcome = 'pending'",
            [],
        )?;
    }
    tx.execute(
        "INSERT INTO assistant_messages
            (role, content, created_at_ms, actions_json, outcome, repo_root)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            role,
            message.content,
            now_ms,
            actions_json,
            outcome.map(Outcome::as_str),
            repo_root
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "DELETE FROM assistant_messages WHERE id NOT IN
            (SELECT id FROM assistant_messages ORDER BY id DESC LIMIT ?1)",
        params![limit as i64],
    )?;
    tx.commit()?;
    Ok(id)
}

pub fn set_outcome(store: &OrchStore, msg_id: i64, outcome: Outcome) -> Result<()> {
    store.conn().execute(
        "UPDATE assistant_messages SET outcome = ?1 WHERE id = ?2",
        params![outcome.as_str(), msg_id],
    )?;
    Ok(())
}

/// Messages in chronological order. A row with an unknown role or outcome is an error;
/// invalid `actions_json` only drops that row's actions.
pub fn load_history(store: &OrchStore) -> Result<Vec<StoredMessage>> {
    let conn = store.conn();
    let mut stmt = conn.prepare(
        "SELECT id, role, content, created_at_ms, actions_json, outcome, repo_root
         FROM assistant_messages ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, role, content, created_at_ms, actions_json, outcome, repo_root) = row?;
        let role = match role.as_str() {
            "user" => ChatRole::User,
            "assistant" => ChatRole::Assistant,
            other => bail!("unknown role '{other}' in assistant history (message {id})"),
        };
        let actions = actions_json
            .and_then(|j| serde_json::from_str::<Vec<AssistantAction>>(&j).ok())
            .unwrap_or_default();
        let outcome = outcome.as_deref().map(Outcome::parse).transpose()?;
        out.push(StoredMessage {
            id,
            message: ChatMessage { role, content },
            created_at_ms,
            actions,
            outcome,
            repo_root,
        });
    }
    Ok(out)
}

pub fn clear_history(store: &OrchStore) -> Result<()> {
    store.conn().execute("DELETE FROM assistant_messages", [])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: ChatRole, text: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: text.to_string(),
        }
    }

    fn action(title: &str) -> AssistantAction {
        AssistantAction::UpdateTicket {
            id: "t-1".to_string(),
            title: Some(title.to_string()),
            status: None,
            blocked_by: None,
            summary_md: None,
        }
    }

    #[test]
    fn round_trips_message_actions_and_metadata() {
        let store = OrchStore::open_in_memory().unwrap();
        append_message(&store, &msg(ChatRole::User, "hi"), None, None, "/r", 10).unwrap();
        let acts = vec![action("x")];
        let id = append_message(
            &store,
            &msg(ChatRole::Assistant, "plan"),
            Some(&acts),
            Some(Outcome::Pending),
            "/r",
            20,
        )
        .unwrap();
        let h = load_history(&store).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].message, msg(ChatRole::User, "hi"));
        assert_eq!(h[0].created_at_ms, 10);
        assert_eq!(h[0].outcome, None);
        assert!(h[0].actions.is_empty());
        assert_eq!(h[1].id, id);
        assert_eq!(h[1].actions, acts);
        assert_eq!(h[1].outcome, Some(Outcome::Pending));
        assert_eq!(h[1].repo_root.as_deref(), Some("/r"));
    }

    #[test]
    fn set_outcome_updates_the_row() {
        let store = OrchStore::open_in_memory().unwrap();
        let acts = vec![action("x")];
        let id = append_message(
            &store,
            &msg(ChatRole::Assistant, "p"),
            Some(&acts),
            Some(Outcome::Pending),
            "/r",
            1,
        )
        .unwrap();
        set_outcome(&store, id, Outcome::Applied).unwrap();
        assert_eq!(
            load_history(&store).unwrap()[0].outcome,
            Some(Outcome::Applied)
        );
    }

    #[test]
    fn new_reply_with_actions_discards_previous_pending() {
        let store = OrchStore::open_in_memory().unwrap();
        let acts = vec![action("x")];
        for n in 0..2 {
            append_message(
                &store,
                &msg(ChatRole::Assistant, &format!("p{n}")),
                Some(&acts),
                Some(Outcome::Pending),
                "/r",
                n,
            )
            .unwrap();
        }
        let h = load_history(&store).unwrap();
        assert_eq!(h[0].outcome, Some(Outcome::Discarded));
        assert_eq!(h[1].outcome, Some(Outcome::Pending));
    }

    #[test]
    fn fifo_drops_the_oldest_when_over_the_limit_and_keeps_order() {
        let store = OrchStore::open_in_memory().unwrap();
        for n in 0..4 {
            append_message_with_limit(
                &store,
                &msg(ChatRole::User, &format!("m{n}")),
                None,
                None,
                "/r",
                n,
                3,
            )
            .unwrap();
        }
        let texts: Vec<String> = load_history(&store)
            .unwrap()
            .into_iter()
            .map(|m| m.message.content)
            .collect();
        assert_eq!(texts, vec!["m1", "m2", "m3"]);
    }

    #[test]
    fn clear_history_removes_everything() {
        let store = OrchStore::open_in_memory().unwrap();
        append_message(&store, &msg(ChatRole::User, "a"), None, None, "/r", 1).unwrap();
        clear_history(&store).unwrap();
        assert!(load_history(&store).unwrap().is_empty());
    }

    #[test]
    fn invalid_actions_json_loads_message_without_actions_and_bad_role_errors() {
        let store = OrchStore::open_in_memory().unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO assistant_messages (role, content, created_at_ms, actions_json)
                 VALUES ('assistant', 'x', 1, 'not json')",
                [],
            )
            .unwrap();
        let h = load_history(&store).unwrap();
        assert_eq!(h.len(), 1);
        assert!(h[0].actions.is_empty());

        store
            .conn()
            .execute(
                "INSERT INTO assistant_messages (role, content, created_at_ms)
                 VALUES ('alien', 'y', 2)",
                [],
            )
            .unwrap();
        assert!(load_history(&store).is_err());
    }
}
