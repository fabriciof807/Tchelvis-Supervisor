use crate::orch::store::OrchStore;
use crate::runtime::model::ProgramStatus;
use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension, Row};
use std::collections::{BTreeMap, HashSet};

const PENDING_BACKEND: &str = "pending";

/// Persisted multiplexer-agnostic pane metadata stored in `orch.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRecord {
    pub backend: String,
    pub pane_id: String,
    pub spawn_token: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub parent: Option<String>,
    pub status: Option<ProgramStatus>,
    pub status_ms: Option<i64>,
    pub created_ms: Option<i64>,
    pub finished_ms: Option<i64>,
}

/// SQLite-backed store for pane labels, parent relationships, spawn tokens, and shim status.
#[derive(Clone)]
pub struct PaneStore {
    store: OrchStore,
}

impl PaneStore {
    pub fn new(store: OrchStore) -> Self {
        Self { store }
    }

    pub fn ensure_schema(&self) -> Result<()> {
        self.store
            .conn()
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS runtime_panes (
                    backend TEXT NOT NULL,
                    pane_id TEXT NOT NULL,
                    spawn_token TEXT,
                    labels_json TEXT NOT NULL DEFAULT '{}',
                    parent TEXT,
                    status_json TEXT,
                    status_ms INTEGER,
                    created_ms INTEGER,
                    finished_ms INTEGER,
                    PRIMARY KEY (backend, pane_id)
                );
                CREATE INDEX IF NOT EXISTS idx_runtime_panes_token ON runtime_panes(spawn_token);
                ",
            )
            .context("failed initializing runtime_panes schema")?;
        Ok(())
    }

    pub fn upsert_spawn(
        &self,
        backend: &str,
        pane_id: &str,
        spawn_token: Option<&str>,
        parent: Option<&str>,
        labels: &[(String, String)],
        created_ms: i64,
    ) -> Result<()> {
        let mut label_map = BTreeMap::new();
        apply_label_updates(&mut label_map, labels);
        let labels_json =
            serde_json::to_string(&label_map).context("failed serializing pane labels")?;

        self.store
            .conn()
            .execute(
                "
                INSERT INTO runtime_panes (
                    backend, pane_id, spawn_token, labels_json, parent, created_ms, finished_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
                ON CONFLICT(backend, pane_id) DO UPDATE SET
                    spawn_token = COALESCE(excluded.spawn_token, runtime_panes.spawn_token),
                    labels_json = excluded.labels_json,
                    parent = COALESCE(excluded.parent, runtime_panes.parent),
                    created_ms = COALESCE(runtime_panes.created_ms, excluded.created_ms),
                    finished_ms = NULL
                ",
                params![
                    backend,
                    pane_id,
                    spawn_token,
                    labels_json,
                    parent,
                    created_ms
                ],
            )
            .with_context(|| format!("failed upserting spawn for {backend}:{pane_id}"))?;
        Ok(())
    }

    /// Associates `spawn_token` with `(backend, pane_id)`, merging any status written by the shim
    /// to a pending placeholder row before `spawn()` returned.
    pub fn bind_spawn_token(&self, backend: &str, spawn_token: &str, pane_id: &str) -> Result<()> {
        let mut conn = self.store.conn();
        let tx = conn.transaction()?;

        let pending_pane_id = pending_pane_id(spawn_token);
        let pending_status: Option<(Option<String>, Option<i64>)> = tx
            .query_row(
                "
                SELECT status_json, status_ms
                FROM runtime_panes
                WHERE backend = ?1 AND (spawn_token = ?2 OR pane_id = ?3)
                LIMIT 1
                ",
                params![PENDING_BACKEND, spawn_token, pending_pane_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let target_exists: Option<(Option<String>, Option<i64>)> = tx
            .query_row(
                "
                SELECT status_json, status_ms
                FROM runtime_panes
                WHERE backend = ?1 AND pane_id = ?2
                ",
                params![backend, pane_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        match (target_exists, pending_status) {
            (Some((target_json, target_ms)), Some((pend_json, pend_ms))) => {
                let (merged_json, merged_ms) =
                    pick_newer_status(target_json, target_ms, pend_json, pend_ms);
                tx.execute(
                    "
                    UPDATE runtime_panes
                    SET spawn_token = ?1, status_json = ?2, status_ms = ?3
                    WHERE backend = ?4 AND pane_id = ?5
                    ",
                    params![spawn_token, merged_json, merged_ms, backend, pane_id],
                )?;
                tx.execute(
                    "
                    DELETE FROM runtime_panes
                    WHERE backend = ?1 AND (spawn_token = ?2 OR pane_id = ?3)
                    ",
                    params![PENDING_BACKEND, spawn_token, pending_pane_id],
                )?;
            }
            (Some(_), None) => {
                tx.execute(
                    "
                    UPDATE runtime_panes
                    SET spawn_token = ?1
                    WHERE backend = ?2 AND pane_id = ?3
                    ",
                    params![spawn_token, backend, pane_id],
                )?;
            }
            (None, Some((pend_json, pend_ms))) => {
                tx.execute(
                    "
                    INSERT INTO runtime_panes (
                        backend, pane_id, spawn_token, labels_json, status_json, status_ms
                    ) VALUES (?1, ?2, ?3, '{}', ?4, ?5)
                    ",
                    params![backend, pane_id, spawn_token, pend_json, pend_ms],
                )?;
                tx.execute(
                    "
                    DELETE FROM runtime_panes
                    WHERE backend = ?1 AND (spawn_token = ?2 OR pane_id = ?3)
                    ",
                    params![PENDING_BACKEND, spawn_token, pending_pane_id],
                )?;
            }
            (None, None) => {
                tx.execute(
                    "
                    INSERT INTO runtime_panes (backend, pane_id, spawn_token, labels_json)
                    VALUES (?1, ?2, ?3, '{}')
                    ",
                    params![backend, pane_id, spawn_token],
                )?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Updates labels on `(backend, pane_id)`. Empty values remove the corresponding key.
    pub fn set_labels(
        &self,
        backend: &str,
        pane_id: &str,
        labels: &[(String, String)],
    ) -> Result<()> {
        let mut conn = self.store.conn();
        let tx = conn.transaction()?;

        let existing_json: Option<String> = tx
            .query_row(
                "SELECT labels_json FROM runtime_panes WHERE backend = ?1 AND pane_id = ?2",
                params![backend, pane_id],
                |row| row.get(0),
            )
            .optional()?;

        let mut map = match existing_json {
            Some(raw) => serde_json::from_str::<BTreeMap<String, String>>(&raw)
                .context("failed parsing existing pane labels_json")?,
            None => BTreeMap::new(),
        };
        apply_label_updates(&mut map, labels);
        let updated_json =
            serde_json::to_string(&map).context("failed serializing updated pane labels")?;

        tx.execute(
            "
            INSERT INTO runtime_panes (backend, pane_id, labels_json)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(backend, pane_id) DO UPDATE SET
                labels_json = excluded.labels_json
            ",
            params![backend, pane_id, updated_json],
        )?;

        tx.commit()?;
        Ok(())
    }

    /// Records status for `spawn_token`, inserting a pending placeholder row if the token is not
    /// yet bound to a concrete `(backend, pane_id)`.
    pub fn upsert_status_by_token(
        &self,
        spawn_token: &str,
        status: &ProgramStatus,
        status_ms: i64,
    ) -> Result<()> {
        let status_json =
            serde_json::to_string(status).context("failed serializing program status")?;
        let mut conn = self.store.conn();
        let tx = conn.transaction()?;

        let updated = tx.execute(
            "
            UPDATE runtime_panes
            SET status_json = ?1, status_ms = ?2
            WHERE spawn_token = ?3
            ",
            params![status_json, status_ms, spawn_token],
        )?;

        if updated == 0 {
            let placeholder_id = pending_pane_id(spawn_token);
            tx.execute(
                "
                INSERT INTO runtime_panes (
                    backend, pane_id, spawn_token, labels_json, status_json, status_ms
                ) VALUES (?1, ?2, ?3, '{}', ?4, ?5)
                ON CONFLICT(backend, pane_id) DO UPDATE SET
                    spawn_token = excluded.spawn_token,
                    status_json = excluded.status_json,
                    status_ms = excluded.status_ms
                ",
                params![
                    PENDING_BACKEND,
                    placeholder_id,
                    spawn_token,
                    status_json,
                    status_ms
                ],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    pub fn upsert_status(
        &self,
        backend: &str,
        pane_id: &str,
        status: &ProgramStatus,
        status_ms: i64,
    ) -> Result<()> {
        let status_json =
            serde_json::to_string(status).context("failed serializing program status")?;
        self.store
            .conn()
            .execute(
                "
                INSERT INTO runtime_panes (backend, pane_id, labels_json, status_json, status_ms)
                VALUES (?1, ?2, '{}', ?3, ?4)
                ON CONFLICT(backend, pane_id) DO UPDATE SET
                    status_json = excluded.status_json,
                    status_ms = excluded.status_ms
                ",
                params![backend, pane_id, status_json, status_ms],
            )
            .with_context(|| format!("failed upserting status for {backend}:{pane_id}"))?;
        Ok(())
    }

    pub fn get_pane(&self, backend: &str, pane_id: &str) -> Result<Option<PaneRecord>> {
        self.store
            .conn()
            .query_row(
                "
                SELECT backend, pane_id, spawn_token, labels_json, parent,
                       status_json, status_ms, created_ms, finished_ms
                FROM runtime_panes
                WHERE backend = ?1 AND pane_id = ?2
                ",
                params![backend, pane_id],
                row_to_pane_record,
            )
            .optional()
            .with_context(|| format!("failed loading pane {backend}:{pane_id}"))
    }

    pub fn list_panes(&self, backend: &str) -> Result<Vec<PaneRecord>> {
        let conn = self.store.conn();
        let mut stmt = conn.prepare(
            "
            SELECT backend, pane_id, spawn_token, labels_json, parent,
                   status_json, status_ms, created_ms, finished_ms
            FROM runtime_panes
            WHERE backend = ?1
            ORDER BY COALESCE(created_ms, 0) ASC, pane_id ASC
            ",
        )?;
        let rows = stmt.query_map(params![backend], row_to_pane_record)?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Marks panes absent from `live_pane_ids` with `finished_ms` and deletes rows whose
    /// `finished_ms` is at least `ttl_ms` old. Returns the number of deleted rows.
    pub fn reconcile_missing(
        &self,
        backend: &str,
        live_pane_ids: &[String],
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<usize> {
        let live: HashSet<&str> = live_pane_ids.iter().map(String::as_str).collect();
        let mut conn = self.store.conn();
        let tx = conn.transaction()?;

        let mut to_mark = Vec::new();
        {
            let mut stmt = tx.prepare(
                "
                SELECT pane_id
                FROM runtime_panes
                WHERE backend = ?1 AND finished_ms IS NULL
                ",
            )?;
            let rows = stmt.query_map(params![backend], |row| row.get::<_, String>(0))?;
            for row in rows {
                let pane_id = row?;
                if !live.contains(pane_id.as_str()) {
                    to_mark.push(pane_id);
                }
            }
        }

        for pane_id in to_mark {
            tx.execute(
                "
                UPDATE runtime_panes
                SET finished_ms = COALESCE(finished_ms, ?1)
                WHERE backend = ?2 AND pane_id = ?3
                ",
                params![now_ms, backend, pane_id],
            )?;
        }

        let deleted = tx.execute(
            "
            DELETE FROM runtime_panes
            WHERE backend = ?1
              AND finished_ms IS NOT NULL
              AND (?2 - finished_ms) >= ?3
            ",
            params![backend, now_ms, ttl_ms],
        )?;

        tx.commit()?;
        Ok(deleted)
    }

    pub fn mark_finished(&self, backend: &str, pane_id: &str, now_ms: i64) -> Result<()> {
        self.store
            .conn()
            .execute(
                "
                UPDATE runtime_panes
                SET finished_ms = COALESCE(finished_ms, ?1)
                WHERE backend = ?2 AND pane_id = ?3
                ",
                params![now_ms, backend, pane_id],
            )
            .with_context(|| format!("failed marking pane finished for {backend}:{pane_id}"))?;
        Ok(())
    }

    /// Ensures a live pane has a persisted `created_ms` timestamp and returns it.
    pub fn ensure_seen(&self, backend: &str, pane_id: &str, now_ms: i64) -> Result<i64> {
        let mut conn = self.store.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "
            INSERT INTO runtime_panes (
                backend, pane_id, labels_json, created_ms, finished_ms
            ) VALUES (?1, ?2, '{}', ?3, NULL)
            ON CONFLICT(backend, pane_id) DO UPDATE SET
                created_ms = COALESCE(runtime_panes.created_ms, excluded.created_ms),
                finished_ms = NULL
            ",
            params![backend, pane_id, now_ms],
        )
        .with_context(|| format!("failed ensuring seen timestamp for {backend}:{pane_id}"))?;
        let created_ms: Option<i64> = tx
            .query_row(
                "SELECT created_ms FROM runtime_panes WHERE backend = ?1 AND pane_id = ?2",
                params![backend, pane_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        tx.commit()?;
        Ok(created_ms.unwrap_or(now_ms))
    }
}

fn pending_pane_id(spawn_token: &str) -> String {
    format!("token:{spawn_token}")
}

fn apply_label_updates(map: &mut BTreeMap<String, String>, labels: &[(String, String)]) {
    for (k, v) in labels {
        if v.is_empty() {
            map.remove(k);
        } else {
            map.insert(k.clone(), v.clone());
        }
    }
}

fn pick_newer_status(
    target_json: Option<String>,
    target_ms: Option<i64>,
    pending_json: Option<String>,
    pending_ms: Option<i64>,
) -> (Option<String>, Option<i64>) {
    match (target_ms, pending_ms) {
        (Some(t_ms), Some(p_ms)) if t_ms > p_ms => (target_json, Some(t_ms)),
        (_, Some(p_ms)) if pending_json.is_some() => (pending_json, Some(p_ms)),
        _ => (target_json.or(pending_json), target_ms.or(pending_ms)),
    }
}

fn row_to_pane_record(row: &Row<'_>) -> rusqlite::Result<PaneRecord> {
    let labels_json: String = row.get(3)?;
    let labels = serde_json::from_str::<BTreeMap<String, String>>(&labels_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
    })?;

    let status_json: Option<String> = row.get(5)?;
    let status = status_json
        .map(|raw| {
            serde_json::from_str::<ProgramStatus>(&raw).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
        })
        .transpose()?;

    Ok(PaneRecord {
        backend: row.get(0)?,
        pane_id: row.get(1)?,
        spawn_token: row.get(2)?,
        labels,
        parent: row.get(4)?,
        status,
        status_ms: row.get(6)?,
        created_ms: row.get(7)?,
        finished_ms: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BlockedKind;
    use crate::runtime::model::ProgramState;

    fn open_store() -> PaneStore {
        let orch = OrchStore::open_in_memory().expect("open in-memory store");
        let store = PaneStore::new(orch);
        store.ensure_schema().expect("ensure runtime_panes schema");
        store
    }

    #[test]
    fn upsert_spawn_and_set_labels_removes_empty_values() {
        let store = open_store();
        store
            .upsert_spawn(
                "tmux",
                "%1",
                Some("tok-1"),
                Some("%0"),
                &[
                    ("role".to_string(), "worker".to_string()),
                    ("empty".to_string(), "".to_string()),
                ],
                1000,
            )
            .unwrap();

        let rec = store.get_pane("tmux", "%1").unwrap().expect("pane exists");
        assert_eq!(rec.spawn_token.as_deref(), Some("tok-1"));
        assert_eq!(rec.parent.as_deref(), Some("%0"));
        assert_eq!(rec.created_ms, Some(1000));
        assert_eq!(rec.labels.get("role").map(String::as_str), Some("worker"));
        assert!(!rec.labels.contains_key("empty"));

        store
            .set_labels(
                "tmux",
                "%1",
                &[
                    ("role".to_string(), "".to_string()),
                    ("task".to_string(), "t1".to_string()),
                ],
            )
            .unwrap();

        let updated = store.get_pane("tmux", "%1").unwrap().unwrap();
        assert!(!updated.labels.contains_key("role"));
        assert_eq!(updated.labels.get("task").map(String::as_str), Some("t1"));
    }

    #[test]
    fn bind_spawn_token_merges_pending_shim_status() {
        let store = open_store();
        let early_status = ProgramStatus {
            state: ProgramState::Working,
            kind: None,
            msg: Some("booting".to_string()),
            app: Some("codex".to_string()),
            since_ms: 500,
        };
        store
            .upsert_status_by_token("tok-early", &early_status, 500)
            .unwrap();

        store
            .upsert_spawn("tmux", "%42", None, Some("%0"), &[], 600)
            .unwrap();
        store.bind_spawn_token("tmux", "tok-early", "%42").unwrap();

        let rec = store.get_pane("tmux", "%42").unwrap().unwrap();
        assert_eq!(rec.spawn_token.as_deref(), Some("tok-early"));
        assert_eq!(rec.status, Some(early_status));
        assert_eq!(rec.status_ms, Some(500));
        assert!(store.list_panes(PENDING_BACKEND).unwrap().is_empty());

        let later_status = ProgramStatus {
            state: ProgramState::Blocked,
            kind: Some(BlockedKind::Question),
            msg: Some("confirm?".to_string()),
            app: Some("codex".to_string()),
            since_ms: 900,
        };
        store
            .upsert_status_by_token("tok-early", &later_status, 900)
            .unwrap();
        let rec2 = store.get_pane("tmux", "%42").unwrap().unwrap();
        assert_eq!(rec2.status, Some(later_status));
        assert_eq!(rec2.status_ms, Some(900));
    }

    #[test]
    fn bind_spawn_token_promotes_pending_row_when_spawn_not_yet_recorded() {
        let store = open_store();
        let status = ProgramStatus {
            state: ProgramState::Done,
            ..Default::default()
        };
        store
            .upsert_status_by_token("tok-only", &status, 200)
            .unwrap();
        store.bind_spawn_token("tmux", "tok-only", "%9").unwrap();

        let rec = store.get_pane("tmux", "%9").unwrap().unwrap();
        assert_eq!(rec.status, Some(status));
        assert_eq!(rec.status_ms, Some(200));
        assert!(store.list_panes(PENDING_BACKEND).unwrap().is_empty());
    }

    #[test]
    fn upsert_status_and_list_panes_isolated_by_backend() {
        let store = open_store();
        let st = ProgramStatus {
            state: ProgramState::Idle,
            ..Default::default()
        };
        store.upsert_status("tmux", "%1", &st, 100).unwrap();
        store.upsert_status("zellij", "z1", &st, 150).unwrap();

        let tmux_panes = store.list_panes("tmux").unwrap();
        assert_eq!(tmux_panes.len(), 1);
        assert_eq!(tmux_panes[0].pane_id, "%1");
        assert_eq!(tmux_panes[0].status, Some(st));
    }

    #[test]
    fn reconcile_missing_marks_finished_and_purges_after_ttl() {
        let store = open_store();
        store
            .upsert_spawn("tmux", "%1", None, None, &[], 100)
            .unwrap();
        store
            .upsert_spawn("tmux", "%2", None, None, &[], 200)
            .unwrap();

        // %2 disappears at t=1000; ttl=500 -> marked finished, not yet deleted.
        let deleted = store
            .reconcile_missing("tmux", &["%1".to_string()], 1000, 500)
            .unwrap();
        assert_eq!(deleted, 0);
        let p2 = store.get_pane("tmux", "%2").unwrap().unwrap();
        assert_eq!(p2.finished_ms, Some(1000));
        assert_eq!(
            store.get_pane("tmux", "%1").unwrap().unwrap().finished_ms,
            None
        );

        // At t=1499, still within TTL.
        let deleted = store
            .reconcile_missing("tmux", &["%1".to_string()], 1499, 500)
            .unwrap();
        assert_eq!(deleted, 0);
        assert!(store.get_pane("tmux", "%2").unwrap().is_some());

        // At t=1500, TTL elapsed -> deleted.
        let deleted = store
            .reconcile_missing("tmux", &["%1".to_string()], 1500, 500)
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(store.get_pane("tmux", "%2").unwrap().is_none());
        assert!(store.get_pane("tmux", "%1").unwrap().is_some());
    }

    #[test]
    fn ensure_seen_persists_stable_created_ms_and_clears_finished() {
        let store = open_store();
        let t1 = store.ensure_seen("command", "25769803802", 10_000).unwrap();
        assert_eq!(t1, 10_000);

        store
            .mark_finished("command", "25769803802", 12_000)
            .unwrap();
        let t2 = store.ensure_seen("command", "25769803802", 15_000).unwrap();
        assert_eq!(t2, 10_000);

        let rec = store.get_pane("command", "25769803802").unwrap().unwrap();
        assert_eq!(rec.created_ms, Some(10_000));
        assert_eq!(rec.finished_ms, None);
    }
}
