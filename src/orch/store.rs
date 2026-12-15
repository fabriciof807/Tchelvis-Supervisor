use crate::loops::infra::PauseLatch;
use crate::orch::legacy_tasks::LegacyDailyTaskStore;
use crate::orch::{
    generate_orch_id, DispatchContext, DispatchStatus, InboxCheckResult, MessageType, OrchMessage,
    OrchRun, OrchTask, PendingPointerTarget, PointerState, QuestionThread, RunStatus, TaskStatus,
    MAX_DELIVERY_ATTEMPTS, MAX_DISPATCH_FAILURES, MAX_ORCH_DEPTH, POINTER_RETRY_BACKOFF_MS,
};
use crate::tickets::{TicketPatch, TicketRecord, TicketStatus, TicketSyncAction};
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

const DISPATCH_COLUMNS: &str =
    "id, run_id, task_id, parent_terminal, assignee_terminal, terminal_created_ms, \
    turn_at_dispatch, agent_kind, worktree_mode, worktree_path, depth, status, \
    idle_since_ms, blocked_since_ms, created_at_ms, updated_at_ms";

/// A loop's end notice is not eligible for a pointer until this long after it was created.
pub const LOOP_NOTIFY_GRACE_MS: i64 = 30_000;

const MESSAGE_SELECT: &str =
    "SELECT m.id, m.run_id, m.task_id, m.dispatch_id, m.from_handle, m.to_handle, m.target_terminal, \
     m.msg_type, m.outcome, m.body, m.pointer_state, m.pointer_terminal, m.delivery_attempts, \
     m.next_retry_at_ms, m.delivered_at_ms, m.acknowledged_at_ms, m.created_at_ms, qt.id \
     FROM messages m \
     LEFT JOIN question_threads qt ON qt.question_msg_id = m.id";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoopRunRecord {
    pub run_id: String,
    pub dir: String,
    pub workflow: String,
    pub status: String,
    pub caller_terminal: Option<String>,
    pub caller_created_ms: Option<i64>,
    pub engine_pid: Option<u32>,
    pub engine_start_ticks: Option<u64>,
    pub orch_run_id: Option<String>,
    pub notify_state: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Structured, durable summary of a finished loop run. Kept separate from
/// [`LoopRunRecord`] so existing callers that build that literal keep compiling.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoopRunHistoryRecord {
    pub run_id: String,
    pub project_root: Option<String>,
    pub campaign_id: Option<String>,
    pub ticket_id: Option<String>,
    pub workflow: String,
    pub status: String,
    pub failure_kind: Option<String>,
    pub reason: Option<String>,
    pub summary: Option<String>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub current_cycle: u32,
    pub max_cycles: u32,
    pub files: Vec<String>,
    pub resumed_from: Option<String>,
    pub execution_mode: Option<String>,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub duration_ms: u64,
    pub rework_json: Option<String>,
    pub cleaned_at_ms: Option<i64>,
}

impl LoopRunHistoryRecord {
    pub fn empty(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            project_root: None,
            campaign_id: None,
            ticket_id: None,
            workflow: String::new(),
            status: "RUNNING".to_string(),
            failure_kind: None,
            reason: None,
            summary: None,
            branch: None,
            commit_sha: None,
            current_cycle: 0,
            max_cycles: 0,
            files: Vec::new(),
            resumed_from: None,
            execution_mode: None,
            started_at_ms: None,
            finished_at_ms: None,
            duration_ms: 0,
            rework_json: None,
            cleaned_at_ms: None,
        }
    }
}

/// One stage execution persisted alongside a loop run's structured history.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LoopStageExecutionRecord {
    pub run_id: String,
    pub seq: i64,
    pub cycle: u32,
    pub gate_retry: Option<u32>,
    pub stage_id: String,
    pub role: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub outcome: String,
    pub verdict: Option<String>,
    pub stop_kind: Option<String>,
    /// Closed failure classification used by evidence-based routing; `None` on success.
    pub failure_kind: Option<String>,
    pub fallback_from: Option<String>,
    pub escalated_from_cycle: Option<u32>,
    pub turns: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Read model for routing: one stage execution plus the project that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageExecutionHistoryRecord {
    pub project_root: Option<String>,
    pub stage_id: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub outcome: String,
    pub failure_kind: Option<String>,
    pub finished_at_ms: Option<i64>,
    pub started_at_ms: i64,
}

/// Durable campaign orchestration row. `config_json` stores the validated policy and the last
/// aggregate summary, so a paused campaign can resume from `orch.db` alone.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CampaignRecord {
    pub id: String,
    pub repo_root: String,
    pub feature: String,
    pub integration_branch: String,
    pub worktree_path: String,
    pub status: String,
    pub max_parallel: u32,
    pub config_json: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone)]
pub struct OrchStore {
    conn: Arc<Mutex<Connection>>,
}

impl OrchStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed opening orchestration DB at {}", path.display()))?;
        Self::init_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Locked connection for modules that own their own tables (e.g. assistant history).
    pub(crate) fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("orch sqlite mutex poisoned")
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS assistant_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                actions_json TEXT,
                outcome TEXT,
                repo_root TEXT
            );
            CREATE TABLE IF NOT EXISTS runs (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                coordinator_terminal TEXT NOT NULL,
                coordinator_created_ms INTEGER NOT NULL,
                status TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS tasks (
                run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                id TEXT NOT NULL,
                title TEXT NOT NULL,
                prompt TEXT NOT NULL,
                deps_json TEXT NOT NULL DEFAULT '[]',
                failure_count INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                result_summary TEXT,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY (run_id, id)
            );
            CREATE TABLE IF NOT EXISTS dispatch_contexts (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                task_id TEXT NOT NULL,
                parent_terminal TEXT NOT NULL,
                assignee_terminal TEXT NOT NULL,
                terminal_created_ms INTEGER NOT NULL,
                turn_at_dispatch INTEGER NOT NULL DEFAULT 0,
                agent_kind TEXT NOT NULL,
                worktree_mode TEXT NOT NULL,
                worktree_path TEXT,
                depth INTEGER NOT NULL DEFAULT 1,
                status TEXT NOT NULL,
                idle_since_ms INTEGER,
                blocked_since_ms INTEGER,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                FOREIGN KEY (run_id, task_id) REFERENCES tasks(run_id, id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                task_id TEXT,
                dispatch_id TEXT,
                from_handle TEXT NOT NULL,
                to_handle TEXT NOT NULL,
                target_terminal TEXT NOT NULL,
                msg_type TEXT NOT NULL,
                outcome TEXT,
                body TEXT NOT NULL,
                pointer_state TEXT NOT NULL,
                pointer_terminal TEXT,
                delivery_attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_at_ms INTEGER,
                delivered_at_ms INTEGER,
                acknowledged_at_ms INTEGER,
                created_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS question_threads (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                dispatch_id TEXT NOT NULL REFERENCES dispatch_contexts(id) ON DELETE CASCADE,
                question_msg_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                reply_msg_id TEXT REFERENCES messages(id) ON DELETE SET NULL,
                status TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                answered_at_ms INTEGER
            );
            CREATE TABLE IF NOT EXISTS mutation_receipts (
                request_id TEXT PRIMARY KEY,
                command TEXT NOT NULL,
                response_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS loop_runs (
                run_id TEXT PRIMARY KEY,
                dir TEXT NOT NULL,
                workflow TEXT NOT NULL,
                status TEXT NOT NULL,
                caller_terminal TEXT,
                caller_created_ms INTEGER,
                engine_pid INTEGER,
                engine_start_ticks INTEGER,
                orch_run_id TEXT,
                notify_state TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                project_root TEXT,
                campaign_id TEXT,
                ticket_id TEXT,
                failure_kind TEXT,
                reason TEXT,
                summary TEXT,
                branch TEXT,
                commit_sha TEXT,
                current_cycle INTEGER,
                max_cycles INTEGER,
                files_json TEXT NOT NULL DEFAULT '[]',
                resumed_from TEXT,
                execution_mode TEXT,
                started_at_ms INTEGER,
                finished_at_ms INTEGER,
                duration_ms INTEGER,
                rework_json TEXT,
                cleaned_at_ms INTEGER
            );
            CREATE TABLE IF NOT EXISTS loop_stage_executions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                cycle INTEGER NOT NULL,
                gate_retry INTEGER,
                stage_id TEXT NOT NULL,
                role TEXT NOT NULL,
                provider TEXT,
                model TEXT,
                outcome TEXT NOT NULL,
                verdict TEXT,
                stop_kind TEXT,
                failure_kind TEXT,
                fallback_from TEXT,
                escalated_from_cycle INTEGER,
                turns INTEGER,
                input_tokens INTEGER,
                output_tokens INTEGER,
                cache_read_tokens INTEGER,
                cost_usd REAL,
                duration_ms INTEGER NOT NULL,
                started_at_ms INTEGER NOT NULL,
                finished_at_ms INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_tasks_run_status ON tasks(run_id, status);
            CREATE INDEX IF NOT EXISTS idx_dispatches_status ON dispatch_contexts(status);
            CREATE INDEX IF NOT EXISTS idx_dispatches_assignee ON dispatch_contexts(assignee_terminal, status);
            CREATE INDEX IF NOT EXISTS idx_messages_target_pointer ON messages(target_terminal, pointer_state, run_id);
            CREATE INDEX IF NOT EXISTS idx_loop_runs_status ON loop_runs(status);
            CREATE INDEX IF NOT EXISTS idx_loop_runs_notify ON loop_runs(notify_state);
            CREATE INDEX IF NOT EXISTS idx_loop_stage_exec_run ON loop_stage_executions(run_id, seq);
            CREATE TABLE IF NOT EXISTS infra_pauses (
                scope TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                provider TEXT,
                paused_at_ms INTEGER NOT NULL,
                sample_run_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_infra_pauses_paused_at ON infra_pauses(paused_at_ms);
            CREATE TABLE IF NOT EXISTS campaigns (
                id TEXT PRIMARY KEY,
                repo_root TEXT NOT NULL,
                feature TEXT NOT NULL,
                integration_branch TEXT NOT NULL,
                worktree_path TEXT NOT NULL,
                status TEXT NOT NULL,
                max_parallel INTEGER NOT NULL,
                config_json TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_campaigns_status ON campaigns(status);
            CREATE INDEX IF NOT EXISTS idx_campaigns_repo_feature ON campaigns(repo_root, feature);
            CREATE TABLE IF NOT EXISTS kv_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS tickets (
                id TEXT PRIMARY KEY,
                repo_root TEXT NOT NULL DEFAULT '',
                feature TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                blocked_by_json TEXT NOT NULL DEFAULT '[]',
                files_json TEXT NOT NULL DEFAULT '[]',
                workflow TEXT,
                gate_cmds_json TEXT NOT NULL DEFAULT '[]',
                domain_json TEXT NOT NULL DEFAULT '[]',
                priority TEXT NOT NULL DEFAULT 'normal',
                source_path TEXT,
                content_hash TEXT,
                briefing_md TEXT NOT NULL DEFAULT '',
                active_loop_run_id TEXT,
                last_cycle INTEGER,
                last_stage TEXT,
                last_verdict TEXT,
                summary_md TEXT,
                worktree_path TEXT,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_tickets_status ON tickets(status);
            CREATE INDEX IF NOT EXISTS idx_tickets_repo_feature ON tickets(repo_root, feature);
            CREATE INDEX IF NOT EXISTS idx_tickets_source_path ON tickets(source_path);
            CREATE INDEX IF NOT EXISTS idx_tickets_loop_run ON tickets(active_loop_run_id);
            ",
        )?;
        let mut has_domain_json = false;
        {
            let mut stmt = conn.prepare("PRAGMA table_info(tickets)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in cols {
                if col? == "domain_json" {
                    has_domain_json = true;
                    break;
                }
            }
        }
        if !has_domain_json {
            conn.execute(
                "ALTER TABLE tickets ADD COLUMN domain_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        Self::ensure_loop_history_schema(conn)?;
        Self::ensure_loop_stage_execution_schema(conn)?;
        Ok(())
    }

    /// Additive migration for backups created before routing stored a per-execution
    /// `failure_kind`. Existing rows stay valid; the new column defaults to `NULL`.
    fn ensure_loop_stage_execution_schema(conn: &Connection) -> Result<()> {
        let mut existing: BTreeSet<String> = BTreeSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(loop_stage_executions)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in cols {
                existing.insert(col?);
            }
        }
        if !existing.contains("failure_kind") {
            conn.execute(
                "ALTER TABLE loop_stage_executions ADD COLUMN failure_kind TEXT",
                [],
            )?;
        }
        Ok(())
    }

    /// Additive, idempotent migration for databases created before the structured
    /// loop history landed. Existing rows keep their values and the new columns
    /// default to `NULL` (or an empty file list).
    fn ensure_loop_history_schema(conn: &Connection) -> Result<()> {
        let mut existing: BTreeSet<String> = BTreeSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(loop_runs)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in cols {
                existing.insert(col?);
            }
        }
        let additions: &[(&str, &str)] = &[
            ("project_root", "TEXT"),
            ("campaign_id", "TEXT"),
            ("ticket_id", "TEXT"),
            ("failure_kind", "TEXT"),
            ("reason", "TEXT"),
            ("summary", "TEXT"),
            ("branch", "TEXT"),
            ("commit_sha", "TEXT"),
            ("current_cycle", "INTEGER"),
            ("max_cycles", "INTEGER"),
            ("files_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("resumed_from", "TEXT"),
            ("execution_mode", "TEXT"),
            ("started_at_ms", "INTEGER"),
            ("finished_at_ms", "INTEGER"),
            ("duration_ms", "INTEGER"),
            ("rework_json", "TEXT"),
            ("cleaned_at_ms", "INTEGER"),
        ];
        for (name, decl) in additions {
            if !existing.contains(*name) {
                conn.execute(
                    &format!("ALTER TABLE loop_runs ADD COLUMN {name} {decl}"),
                    [],
                )?;
            }
        }
        Ok(())
    }

    fn map_run_row(r: &Row<'_>) -> rusqlite::Result<OrchRun> {
        let status_str: String = r.get(4)?;
        let status = RunStatus::from_str(&status_str).unwrap_or(RunStatus::Active);
        Ok(OrchRun {
            id: r.get(0)?,
            title: r.get(1)?,
            coordinator_terminal: r.get(2)?,
            coordinator_created_ms: r.get(3)?,
            status,
            created_at_ms: r.get(5)?,
            updated_at_ms: r.get(6)?,
        })
    }

    fn map_task_row(r: &Row<'_>) -> rusqlite::Result<OrchTask> {
        let deps_json: String = r.get(4)?;
        let deps: Vec<String> = serde_json::from_str(&deps_json).unwrap_or_default();
        let status_str: String = r.get(6)?;
        let status = TaskStatus::from_str(&status_str).unwrap_or(TaskStatus::Pending);
        Ok(OrchTask {
            run_id: r.get(0)?,
            id: r.get(1)?,
            title: r.get(2)?,
            prompt: r.get(3)?,
            deps,
            failure_count: r.get(5)?,
            status,
            result_summary: r.get(7)?,
            created_at_ms: r.get(8)?,
            updated_at_ms: r.get(9)?,
        })
    }

    fn map_dispatch_row(r: &Row<'_>) -> rusqlite::Result<DispatchContext> {
        let turn_i64: i64 = r.get(6)?;
        let status_str: String = r.get(11)?;
        let status = DispatchStatus::from_str(&status_str).unwrap_or(DispatchStatus::Dispatched);
        Ok(DispatchContext {
            id: r.get(0)?,
            run_id: r.get(1)?,
            task_id: r.get(2)?,
            parent_terminal: r.get(3)?,
            assignee_terminal: r.get(4)?,
            terminal_created_ms: r.get(5)?,
            turn_at_dispatch: turn_i64.max(0) as u64,
            agent_kind: r.get(7)?,
            worktree_mode: r.get(8)?,
            worktree_path: r.get(9)?,
            depth: r.get(10)?,
            status,
            idle_since_ms: r.get(12)?,
            blocked_since_ms: r.get(13)?,
            created_at_ms: r.get(14)?,
            updated_at_ms: r.get(15)?,
        })
    }

    fn map_message_row(r: &Row<'_>) -> rusqlite::Result<OrchMessage> {
        let msg_type_str: String = r.get(7)?;
        let msg_type = MessageType::from_str(&msg_type_str).unwrap_or(MessageType::Status);
        let pointer_state_str: String = r.get(10)?;
        let pointer_state =
            PointerState::from_str(&pointer_state_str).unwrap_or(PointerState::Pending);
        Ok(OrchMessage {
            id: r.get(0)?,
            run_id: r.get(1)?,
            task_id: r.get(2)?,
            dispatch_id: r.get(3)?,
            from_handle: r.get(4)?,
            to_handle: r.get(5)?,
            target_terminal: r.get(6)?,
            msg_type,
            outcome: r.get(8)?,
            body: r.get(9)?,
            pointer_state,
            pointer_terminal: r.get(11)?,
            delivery_attempts: r.get(12)?,
            next_retry_at_ms: r.get(13)?,
            delivered_at_ms: r.get(14)?,
            acknowledged_at_ms: r.get(15)?,
            created_at_ms: r.get(16)?,
            question_id: r.get(17)?,
        })
    }

    fn map_question_row(r: &Row<'_>) -> rusqlite::Result<QuestionThread> {
        Ok(QuestionThread {
            id: r.get(0)?,
            run_id: r.get(1)?,
            dispatch_id: r.get(2)?,
            question_msg_id: r.get(3)?,
            reply_msg_id: r.get(4)?,
            status: r.get(5)?,
            created_at_ms: r.get(6)?,
            answered_at_ms: r.get(7)?,
        })
    }

    pub fn get_mutation_receipt(&self, request_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT response_json FROM mutation_receipts WHERE request_id = ?1",
                params![request_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(row)
    }

    pub fn save_mutation_receipt(
        &self,
        request_id: &str,
        command: &str,
        response_json: &str,
        now_ms: i64,
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO mutation_receipts (request_id, command, response_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(request_id) DO UPDATE SET
                 command = excluded.command,
                 response_json = excluded.response_json",
            params![request_id, command, response_json, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn create_run(&self, run: &OrchRun) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO runs (id, title, coordinator_terminal, coordinator_created_ms, status, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                run.id,
                run.title,
                run.coordinator_terminal,
                run.coordinator_created_ms,
                run.status.as_str(),
                run.created_at_ms,
                run.updated_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<OrchRun>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT id, title, coordinator_terminal, coordinator_created_ms, status, created_at_ms, updated_at_ms
                 FROM runs WHERE id = ?1",
                params![run_id],
                Self::map_run_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_runs(&self) -> Result<Vec<OrchRun>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, title, coordinator_terminal, coordinator_created_ms, status, created_at_ms, updated_at_ms
             FROM runs ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([], Self::map_run_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn find_latest_empty_active_run_for_coordinator(
        &self,
        coordinator_terminal: &str,
        coordinator_created_ms: Option<i64>,
    ) -> Result<Option<OrchRun>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = if let Some(created_ms) = coordinator_created_ms {
            conn.query_row(
                "SELECT r.id, r.title, r.coordinator_terminal, r.coordinator_created_ms, r.status, r.created_at_ms, r.updated_at_ms
                 FROM runs r
                 WHERE r.coordinator_terminal = ?1
                   AND r.coordinator_created_ms = ?2
                   AND r.status = 'active'
                   AND NOT EXISTS (SELECT 1 FROM tasks t WHERE t.run_id = r.id)
                 ORDER BY r.created_at_ms DESC, r.rowid DESC
                 LIMIT 1",
                params![coordinator_terminal, created_ms],
                Self::map_run_row,
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT r.id, r.title, r.coordinator_terminal, r.coordinator_created_ms, r.status, r.created_at_ms, r.updated_at_ms
                 FROM runs r
                 WHERE r.coordinator_terminal = ?1
                   AND r.status = 'active'
                   AND NOT EXISTS (SELECT 1 FROM tasks t WHERE t.run_id = r.id)
                 ORDER BY r.created_at_ms DESC, r.rowid DESC
                 LIMIT 1",
                params![coordinator_terminal],
                Self::map_run_row,
            )
            .optional()?
        };
        Ok(row)
    }

    pub fn create_or_update_task(&self, task: &OrchTask) -> Result<OrchTask> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let saved = Self::create_or_update_task_tx(&tx, task)?;
        tx.commit()?;
        Ok(saved)
    }

    fn create_or_update_task_tx(tx: &Transaction<'_>, task: &OrchTask) -> Result<OrchTask> {
        let run_exists: Option<String> = tx
            .query_row(
                "SELECT id FROM runs WHERE id = ?1",
                params![task.run_id],
                |r| r.get(0),
            )
            .optional()?;
        if run_exists.is_none() {
            bail!("run '{}' does not exist", task.run_id);
        }

        for dep_id in &task.deps {
            if dep_id == &task.id {
                bail!("task '{}' cannot depend on itself", task.id);
            }
        }

        let mut all_completed = true;
        let mut any_failed_or_broken = false;

        for dep_id in &task.deps {
            let dep_status_str: Option<String> = tx
                .query_row(
                    "SELECT status FROM tasks WHERE run_id = ?1 AND id = ?2",
                    params![task.run_id, dep_id],
                    |r| r.get(0),
                )
                .optional()?;
            match dep_status_str {
                None => {
                    bail!(
                        "prerequisite task '{}' does not exist in run '{}'",
                        dep_id,
                        task.run_id
                    );
                }
                Some(s) => {
                    let st = TaskStatus::from_str(&s).unwrap_or(TaskStatus::Pending);
                    if st != TaskStatus::Completed {
                        all_completed = false;
                    }
                    if matches!(
                        st,
                        TaskStatus::Failed | TaskStatus::CircuitBroken | TaskStatus::Blocked
                    ) {
                        any_failed_or_broken = true;
                    }
                }
            }
        }

        // Verify no cycle is introduced
        let existing_deps = Self::load_run_deps_map_tx(tx, &task.run_id)?;
        let mut graph = existing_deps;
        graph.insert(task.id.clone(), task.deps.clone());
        if Self::has_cycle(&graph, &task.id) {
            bail!(
                "cycle detected in task dependencies for task '{}' in run '{}'",
                task.id,
                task.run_id
            );
        }

        let computed_status = if task.failure_count >= MAX_DISPATCH_FAILURES {
            TaskStatus::CircuitBroken
        } else if matches!(
            task.status,
            TaskStatus::Dispatched
                | TaskStatus::Completed
                | TaskStatus::Failed
                | TaskStatus::CircuitBroken
        ) {
            task.status
        } else if any_failed_or_broken {
            TaskStatus::Blocked
        } else if all_completed {
            TaskStatus::Ready
        } else {
            TaskStatus::Pending
        };

        let deps_json = serde_json::to_string(&task.deps)?;
        tx.execute(
            "INSERT INTO tasks (run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(run_id, id) DO UPDATE SET
                 title = excluded.title,
                 prompt = excluded.prompt,
                 deps_json = excluded.deps_json,
                 failure_count = excluded.failure_count,
                 status = excluded.status,
                 result_summary = COALESCE(excluded.result_summary, tasks.result_summary),
                 updated_at_ms = excluded.updated_at_ms",
            params![
                task.run_id,
                task.id,
                task.title,
                task.prompt,
                deps_json,
                task.failure_count,
                computed_status.as_str(),
                task.result_summary,
                task.created_at_ms,
                task.updated_at_ms,
            ],
        )?;

        let saved = tx.query_row(
            "SELECT run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms
             FROM tasks WHERE run_id = ?1 AND id = ?2",
            params![task.run_id, task.id],
            Self::map_task_row,
        )?;
        Ok(saved)
    }

    fn load_run_deps_map_tx(
        tx: &Transaction<'_>,
        run_id: &str,
    ) -> Result<BTreeMap<String, Vec<String>>> {
        let mut stmt = tx.prepare("SELECT id, deps_json FROM tasks WHERE run_id = ?1")?;
        let mut map = BTreeMap::new();
        let rows = stmt.query_map(params![run_id], |r| {
            let id: String = r.get(0)?;
            let deps_json: String = r.get(1)?;
            let deps: Vec<String> = serde_json::from_str(&deps_json).unwrap_or_default();
            Ok((id, deps))
        })?;
        for row in rows {
            let (id, deps) = row?;
            map.insert(id, deps);
        }
        Ok(map)
    }

    fn has_cycle(graph: &BTreeMap<String, Vec<String>>, start: &str) -> bool {
        fn dfs(
            node: &str,
            graph: &BTreeMap<String, Vec<String>>,
            visiting: &mut BTreeSet<String>,
            visited: &mut BTreeSet<String>,
        ) -> bool {
            if visiting.contains(node) {
                return true;
            }
            if visited.contains(node) {
                return false;
            }
            visiting.insert(node.to_string());
            if let Some(deps) = graph.get(node) {
                for dep in deps {
                    if dfs(dep, graph, visiting, visited) {
                        return true;
                    }
                }
            }
            visiting.remove(node);
            visited.insert(node.to_string());
            false
        }
        let mut visiting = BTreeSet::new();
        let mut visited = BTreeSet::new();
        dfs(start, graph, &mut visiting, &mut visited)
    }

    pub fn get_task(&self, run_id: &str, task_id: &str) -> Result<Option<OrchTask>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms
                 FROM tasks WHERE run_id = ?1 AND id = ?2",
                params![run_id, task_id],
                Self::map_task_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_tasks(&self, run_id: &str) -> Result<Vec<OrchTask>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms
             FROM tasks WHERE run_id = ?1 ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], Self::map_task_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn promote_or_block_dependent_tasks(&self, run_id: &str, now_ms: i64) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::promote_or_block_dependent_tasks_tx(&tx, run_id, now_ms)?;
        tx.commit()?;
        Ok(())
    }

    fn promote_or_block_dependent_tasks_tx(
        tx: &Transaction<'_>,
        run_id: &str,
        now_ms: i64,
    ) -> Result<()> {
        // Loop until fixed point so multi-hop transitive blocked states propagate cleanly.
        loop {
            let mut stmt = tx.prepare(
                "SELECT run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms
                 FROM tasks WHERE run_id = ?1 ORDER BY created_at_ms ASC, id ASC",
            )?;
            let tasks = stmt
                .query_map(params![run_id], Self::map_task_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let status_map: BTreeMap<String, TaskStatus> =
                tasks.iter().map(|t| (t.id.clone(), t.status)).collect();

            let mut changed = false;
            for task in &tasks {
                if !matches!(task.status, TaskStatus::Pending | TaskStatus::Blocked) {
                    continue;
                }
                let mut all_completed = true;
                let mut any_failed_or_broken = false;
                for dep_id in &task.deps {
                    match status_map.get(dep_id) {
                        Some(TaskStatus::Completed) => {}
                        Some(
                            TaskStatus::Failed | TaskStatus::CircuitBroken | TaskStatus::Blocked,
                        ) => {
                            all_completed = false;
                            any_failed_or_broken = true;
                        }
                        _ => {
                            all_completed = false;
                        }
                    }
                }
                let target_status = if any_failed_or_broken {
                    TaskStatus::Blocked
                } else if all_completed {
                    TaskStatus::Ready
                } else {
                    TaskStatus::Pending
                };

                if target_status != task.status {
                    tx.execute(
                        "UPDATE tasks SET status = ?3, updated_at_ms = ?4 WHERE run_id = ?1 AND id = ?2",
                        params![run_id, task.id, target_status.as_str(), now_ms],
                    )?;
                    changed = true;
                }
            }

            if !changed {
                break;
            }
        }
        Ok(())
    }

    pub fn caller_orchestration_depth(
        &self,
        caller_terminal: &str,
        caller_created_ms: i64,
    ) -> Result<i32> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let parent_depth: Option<i32> = conn
            .query_row(
                "SELECT MAX(depth) FROM dispatch_contexts
                 WHERE assignee_terminal = ?1
                   AND terminal_created_ms = ?2
                   AND status IN ('starting', 'dispatched', 'waiting_for_reply')",
                params![caller_terminal, caller_created_ms],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(parent_depth.map(|d| d + 1).unwrap_or(1))
    }

    pub fn create_dispatch(&self, disp: &DispatchContext) -> Result<()> {
        if disp.depth < 1 || disp.depth > MAX_ORCH_DEPTH {
            bail!(
                "orchestration depth {} exceeds MAX_ORCH_DEPTH ({})",
                disp.depth,
                MAX_ORCH_DEPTH
            );
        }
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let task_row: Option<(i32, String)> = tx
            .query_row(
                "SELECT failure_count, status FROM tasks WHERE run_id = ?1 AND id = ?2",
                params![disp.run_id, disp.task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((failure_count, status_str)) = task_row else {
            bail!(
                "task '{}' does not exist in run '{}'",
                disp.task_id,
                disp.run_id
            );
        };
        let task_status = TaskStatus::from_str(&status_str).unwrap_or(TaskStatus::Pending);
        if failure_count >= MAX_DISPATCH_FAILURES || task_status == TaskStatus::CircuitBroken {
            bail!(
                "circuit breaker tripped for task '{}' in run '{}' (failure_count = {})",
                disp.task_id,
                disp.run_id,
                failure_count
            );
        }

        let insert_sql = format!(
            "INSERT INTO dispatch_contexts ({DISPATCH_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
        );
        tx.execute(
            &insert_sql,
            params![
                disp.id,
                disp.run_id,
                disp.task_id,
                disp.parent_terminal,
                disp.assignee_terminal,
                disp.terminal_created_ms,
                disp.turn_at_dispatch as i64,
                disp.agent_kind,
                disp.worktree_mode,
                disp.worktree_path,
                disp.depth,
                disp.status.as_str(),
                disp.idle_since_ms,
                disp.blocked_since_ms,
                disp.created_at_ms,
                disp.updated_at_ms,
            ],
        )?;

        tx.execute(
            "UPDATE tasks SET status = ?3, updated_at_ms = ?4 WHERE run_id = ?1 AND id = ?2",
            params![
                disp.run_id,
                disp.task_id,
                TaskStatus::Dispatched.as_str(),
                disp.updated_at_ms
            ],
        )?;

        tx.commit()?;
        Ok(())
    }

    fn get_dispatch_tx(tx: &Transaction<'_>, dispatch_id: &str) -> Result<Option<DispatchContext>> {
        let sql = format!("SELECT {DISPATCH_COLUMNS} FROM dispatch_contexts WHERE id = ?1");
        let row = tx
            .query_row(&sql, params![dispatch_id], Self::map_dispatch_row)
            .optional()?;
        Ok(row)
    }

    pub fn get_dispatch(&self, dispatch_id: &str) -> Result<Option<DispatchContext>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let sql = format!("SELECT {DISPATCH_COLUMNS} FROM dispatch_contexts WHERE id = ?1");
        let row = conn
            .query_row(&sql, params![dispatch_id], Self::map_dispatch_row)
            .optional()?;
        Ok(row)
    }

    pub fn list_active_dispatches(&self) -> Result<Vec<DispatchContext>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let sql = format!(
            "SELECT {DISPATCH_COLUMNS}
             FROM dispatch_contexts
             WHERE status IN ('starting', 'dispatched', 'waiting_for_reply')
             ORDER BY created_at_ms ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], Self::map_dispatch_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_dispatches_for_run(&self, run_id: &str) -> Result<Vec<DispatchContext>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let sql = format!(
            "SELECT {DISPATCH_COLUMNS}
             FROM dispatch_contexts
             WHERE run_id = ?1
             ORDER BY created_at_ms ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![run_id], Self::map_dispatch_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn active_dispatches_by_parent(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT parent_terminal, assignee_terminal
             FROM dispatch_contexts
             WHERE status IN ('starting', 'dispatched', 'waiting_for_reply')
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (parent, assignee) = row?;
            let entry = map.entry(parent).or_default();
            if !entry.contains(&assignee) {
                entry.push(assignee);
            }
        }
        Ok(map)
    }

    pub fn update_dispatch_timers(
        &self,
        dispatch_id: &str,
        idle_since_ms: Option<i64>,
        blocked_since_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<(Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT idle_since_ms, blocked_since_ms FROM dispatch_contexts WHERE id = ?1",
                params![dispatch_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((cur_idle, cur_blocked)) = current else {
            return Ok(false);
        };
        if cur_idle == idle_since_ms && cur_blocked == blocked_since_ms {
            return Ok(false);
        }
        tx.execute(
            "UPDATE dispatch_contexts
             SET idle_since_ms = ?2, blocked_since_ms = ?3, updated_at_ms = ?4
             WHERE id = ?1",
            params![dispatch_id, idle_since_ms, blocked_since_ms, now_ms],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn update_dispatch_status(
        &self,
        dispatch_id: &str,
        status: DispatchStatus,
        now_ms: i64,
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE dispatch_contexts SET status = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![dispatch_id, status.as_str(), now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn clear_dispatch_worktree_path(&self, dispatch_id: &str, now_ms: i64) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE dispatch_contexts SET worktree_path = NULL, updated_at_ms = ?2 WHERE id = ?1",
            params![dispatch_id, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_task_failure(
        &self,
        run_id: &str,
        task_id: &str,
        dispatch_id: Option<&str>,
        reason: &str,
        now_ms: i64,
    ) -> Result<TaskStatus> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let coord_term: String = tx
            .query_row(
                "SELECT coordinator_terminal FROM runs WHERE id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?
            .with_context(|| format!("run '{}' not found", run_id))?;

        let cur_failures: i32 = tx
            .query_row(
                "SELECT failure_count FROM tasks WHERE run_id = ?1 AND id = ?2",
                params![run_id, task_id],
                |r| r.get(0),
            )
            .optional()?
            .with_context(|| format!("task '{}' not found in run '{}'", task_id, run_id))?;

        let new_failures = cur_failures + 1;
        let new_status = if new_failures >= MAX_DISPATCH_FAILURES {
            TaskStatus::CircuitBroken
        } else {
            TaskStatus::Failed
        };

        tx.execute(
            "UPDATE tasks
             SET failure_count = ?3, status = ?4, result_summary = ?5, updated_at_ms = ?6
             WHERE run_id = ?1 AND id = ?2",
            params![
                run_id,
                task_id,
                new_failures,
                new_status.as_str(),
                reason,
                now_ms
            ],
        )?;

        let mut target_terminal = coord_term;
        let mut from_handle = format!("task:{task_id}");

        if let Some(disp_id) = dispatch_id {
            if let Some((parent_term, assignee_term)) = tx
                .query_row(
                    "SELECT parent_terminal, assignee_terminal FROM dispatch_contexts WHERE id = ?1",
                    params![disp_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            {
                target_terminal = parent_term;
                from_handle = assignee_term;
            }
            tx.execute(
                "UPDATE dispatch_contexts SET status = ?2, updated_at_ms = ?3 WHERE id = ?1",
                params![disp_id, DispatchStatus::NeedsReview.as_str(), now_ms],
            )?;
        }

        let msg_id = generate_orch_id("msg");
        tx.execute(
            "INSERT INTO messages (
                id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'failed', ?9, ?10, NULL, 0, NULL, NULL, NULL, ?11)",
            params![
                msg_id,
                run_id,
                Some(task_id),
                dispatch_id,
                from_handle,
                target_terminal,
                target_terminal,
                MessageType::Escalation.as_str(),
                reason,
                PointerState::Pending.as_str(),
                now_ms,
            ],
        )?;

        Self::promote_or_block_dependent_tasks_tx(&tx, run_id, now_ms)?;
        tx.commit()?;
        Ok(new_status)
    }

    fn load_and_verify_fenced_dispatch_tx(
        tx: &Transaction<'_>,
        dispatch_id: &str,
        caller_terminal: &str,
        caller_created_ms: i64,
    ) -> Result<DispatchContext> {
        let disp = Self::get_dispatch_tx(tx, dispatch_id)?
            .with_context(|| format!("dispatch '{}' does not exist", dispatch_id))?;

        if disp.assignee_terminal != caller_terminal
            || disp.terminal_created_ms != caller_created_ms
        {
            bail!(
                "attempt fencing rejected for dispatch '{}': expected ({}, {}), got ({}, {})",
                dispatch_id,
                disp.assignee_terminal,
                disp.terminal_created_ms,
                caller_terminal,
                caller_created_ms
            );
        }
        Ok(disp)
    }

    pub fn record_worker_done(
        &self,
        dispatch_id: &str,
        caller_terminal: &str,
        caller_created_ms: i64,
        outcome: &str,
        body: &str,
        now_ms: i64,
    ) -> Result<OrchMessage> {
        if !matches!(outcome, "succeeded" | "failed") {
            bail!(
                "invalid worker_done outcome '{}': must be 'succeeded' or 'failed'",
                outcome
            );
        }
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let disp = Self::load_and_verify_fenced_dispatch_tx(
            &tx,
            dispatch_id,
            caller_terminal,
            caller_created_ms,
        )?;

        if matches!(
            disp.status,
            DispatchStatus::Completed | DispatchStatus::Failed | DispatchStatus::Stopped
        ) {
            bail!(
                "worker_done already recorded for dispatch '{}' (status={}): worker_done may only be reported once per dispatch",
                dispatch_id,
                disp.status
            );
        }

        let already_has_worker_done: Option<String> = tx
            .query_row(
                "SELECT id FROM messages WHERE dispatch_id = ?1 AND msg_type = ?2 LIMIT 1",
                params![dispatch_id, MessageType::WorkerDone.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(existing_msg_id) = already_has_worker_done {
            bail!(
                "worker_done already recorded for dispatch '{}' (message={}): worker_done may only be reported once per dispatch",
                dispatch_id,
                existing_msg_id
            );
        }

        let (disp_status, task_status) = if outcome == "succeeded" {
            (DispatchStatus::Completed, TaskStatus::Completed)
        } else {
            let cur_failures: i32 = tx
                .query_row(
                    "SELECT failure_count FROM tasks WHERE run_id = ?1 AND id = ?2",
                    params![disp.run_id, disp.task_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let next_failures = cur_failures + 1;
            tx.execute(
                "UPDATE tasks SET failure_count = ?3 WHERE run_id = ?1 AND id = ?2",
                params![disp.run_id, disp.task_id, next_failures],
            )?;
            let t_status = if next_failures >= MAX_DISPATCH_FAILURES {
                TaskStatus::CircuitBroken
            } else {
                TaskStatus::Failed
            };
            (DispatchStatus::Failed, t_status)
        };

        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, idle_since_ms = NULL, blocked_since_ms = NULL, updated_at_ms = ?3
             WHERE id = ?1",
            params![disp.id, disp_status.as_str(), now_ms],
        )?;

        tx.execute(
            "UPDATE tasks
             SET status = ?3, result_summary = ?4, updated_at_ms = ?5
             WHERE run_id = ?1 AND id = ?2",
            params![
                disp.run_id,
                disp.task_id,
                task_status.as_str(),
                body,
                now_ms
            ],
        )?;

        let msg = OrchMessage {
            id: generate_orch_id("msg"),
            run_id: disp.run_id.clone(),
            task_id: Some(disp.task_id.clone()),
            dispatch_id: Some(disp.id.clone()),
            from_handle: disp.assignee_terminal.clone(),
            to_handle: disp.parent_terminal.clone(),
            target_terminal: disp.parent_terminal.clone(),
            msg_type: MessageType::WorkerDone,
            outcome: Some(outcome.to_string()),
            body: body.to_string(),
            pointer_state: PointerState::Pending,
            pointer_terminal: None,
            delivery_attempts: 0,
            next_retry_at_ms: None,
            delivered_at_ms: None,
            acknowledged_at_ms: None,
            created_at_ms: now_ms,
            question_id: None,
        };

        Self::insert_message_tx(&tx, &msg)?;
        Self::promote_or_block_dependent_tasks_tx(&tx, &disp.run_id, now_ms)?;
        tx.commit()?;
        Ok(msg)
    }

    pub fn record_worker_message(
        &self,
        dispatch_id: &str,
        caller_terminal: &str,
        caller_created_ms: i64,
        msg_type: MessageType,
        body: &str,
        now_ms: i64,
    ) -> Result<OrchMessage> {
        if !matches!(msg_type, MessageType::Escalation | MessageType::Status) {
            bail!(
                "record_worker_message only accepts Escalation or Status, got {}",
                msg_type
            );
        }
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let disp = Self::load_and_verify_fenced_dispatch_tx(
            &tx,
            dispatch_id,
            caller_terminal,
            caller_created_ms,
        )?;

        let (pointer_state, acknowledged_at_ms) = if msg_type == MessageType::Status {
            (PointerState::Acknowledged, Some(now_ms))
        } else {
            tx.execute(
                "UPDATE dispatch_contexts SET status = ?2, updated_at_ms = ?3 WHERE id = ?1",
                params![disp.id, DispatchStatus::NeedsReview.as_str(), now_ms],
            )?;
            (PointerState::Pending, None)
        };

        let msg = OrchMessage {
            id: generate_orch_id("msg"),
            run_id: disp.run_id.clone(),
            task_id: Some(disp.task_id.clone()),
            dispatch_id: Some(disp.id.clone()),
            from_handle: disp.assignee_terminal.clone(),
            to_handle: disp.parent_terminal.clone(),
            target_terminal: disp.parent_terminal.clone(),
            msg_type,
            outcome: None,
            body: body.to_string(),
            pointer_state,
            pointer_terminal: None,
            delivery_attempts: 0,
            next_retry_at_ms: None,
            delivered_at_ms: None,
            acknowledged_at_ms,
            created_at_ms: now_ms,
            question_id: None,
        };

        Self::insert_message_tx(&tx, &msg)?;
        tx.commit()?;
        Ok(msg)
    }

    pub fn record_question(
        &self,
        dispatch_id: &str,
        caller_terminal: &str,
        caller_created_ms: i64,
        question_body: &str,
        now_ms: i64,
    ) -> Result<(QuestionThread, OrchMessage)> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let disp = Self::load_and_verify_fenced_dispatch_tx(
            &tx,
            dispatch_id,
            caller_terminal,
            caller_created_ms,
        )?;

        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, idle_since_ms = NULL, blocked_since_ms = NULL, updated_at_ms = ?3
             WHERE id = ?1",
            params![disp.id, DispatchStatus::WaitingForReply.as_str(), now_ms],
        )?;

        let q_id = generate_orch_id("q");
        let msg = OrchMessage {
            id: generate_orch_id("msg"),
            run_id: disp.run_id.clone(),
            task_id: Some(disp.task_id.clone()),
            dispatch_id: Some(disp.id.clone()),
            from_handle: disp.assignee_terminal.clone(),
            to_handle: disp.parent_terminal.clone(),
            target_terminal: disp.parent_terminal.clone(),
            msg_type: MessageType::Question,
            outcome: None,
            body: question_body.to_string(),
            pointer_state: PointerState::Pending,
            pointer_terminal: None,
            delivery_attempts: 0,
            next_retry_at_ms: None,
            delivered_at_ms: None,
            acknowledged_at_ms: None,
            created_at_ms: now_ms,
            question_id: Some(q_id.clone()),
        };
        Self::insert_message_tx(&tx, &msg)?;

        let q_thread = QuestionThread {
            id: q_id,
            run_id: disp.run_id,
            dispatch_id: disp.id,
            question_msg_id: msg.id.clone(),
            reply_msg_id: None,
            status: "open".to_string(),
            created_at_ms: now_ms,
            answered_at_ms: None,
        };

        tx.execute(
            "INSERT INTO question_threads (
                id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
             ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, NULL)",
            params![
                q_thread.id,
                q_thread.run_id,
                q_thread.dispatch_id,
                q_thread.question_msg_id,
                q_thread.status,
                q_thread.created_at_ms,
            ],
        )?;

        tx.commit()?;
        Ok((q_thread, msg))
    }

    fn resolve_question_thread_tx(
        tx: &Transaction<'_>,
        question_or_msg_id: &str,
    ) -> Result<QuestionThread> {
        if let Some(q_thread) = tx
            .query_row(
                "SELECT id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
                 FROM question_threads WHERE id = ?1",
                params![question_or_msg_id],
                Self::map_question_row,
            )
            .optional()?
        {
            return Ok(q_thread);
        }

        if let Some(q_thread) = tx
            .query_row(
                "SELECT id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
                 FROM question_threads WHERE question_msg_id = ?1",
                params![question_or_msg_id],
                Self::map_question_row,
            )
            .optional()?
        {
            return Ok(q_thread);
        }

        let msg_row: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT id, dispatch_id, msg_type FROM messages WHERE id = ?1",
                params![question_or_msg_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        if let Some((msg_id, dispatch_id, msg_type)) = msg_row {
            let related_q = tx
                .query_row(
                    "SELECT id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
                     FROM question_threads WHERE reply_msg_id = ?1 LIMIT 1",
                    params![msg_id],
                    Self::map_question_row,
                )
                .optional()?;

            let related_q = match related_q {
                Some(q) => Some(q),
                None => match dispatch_id {
                    Some(ref disp_id) => tx
                        .query_row(
                            "SELECT id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
                             FROM question_threads
                             WHERE dispatch_id = ?1
                             ORDER BY CASE WHEN status = 'open' THEN 0 ELSE 1 END, created_at_ms DESC, rowid DESC
                             LIMIT 1",
                            params![disp_id],
                            Self::map_question_row,
                        )
                        .optional()?,
                    None => None,
                },
            };

            if let Some(q) = related_q {
                bail!(
                    "message '{}' (type={}) is not a question; the question thread for dispatch '{}' is '{}' (status={})",
                    msg_id,
                    msg_type,
                    q.dispatch_id,
                    q.id,
                    q.status
                );
            }
            bail!("message '{}' (type={}) is not a question", msg_id, msg_type);
        }

        bail!("question thread '{}' does not exist", question_or_msg_id)
    }

    pub fn resolve_question_thread(&self, question_or_msg_id: &str) -> Result<QuestionThread> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        Self::resolve_question_thread_tx(&tx, question_or_msg_id)
    }

    pub fn record_reply(
        &self,
        question_id: &str,
        reply_body: &str,
        child_current_turn: u64,
        now_ms: i64,
    ) -> Result<(QuestionThread, OrchMessage)> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut q_thread = Self::resolve_question_thread_tx(&tx, question_id)?;

        if q_thread.status != "open" {
            bail!(
                "question thread '{}' is already '{}'",
                q_thread.id,
                q_thread.status
            );
        }

        let disp = Self::get_dispatch_tx(&tx, &q_thread.dispatch_id)?
            .with_context(|| format!("dispatch '{}' not found", q_thread.dispatch_id))?;

        let msg = OrchMessage {
            id: generate_orch_id("msg"),
            run_id: disp.run_id.clone(),
            task_id: Some(disp.task_id.clone()),
            dispatch_id: Some(disp.id.clone()),
            from_handle: disp.parent_terminal.clone(),
            to_handle: disp.assignee_terminal.clone(),
            target_terminal: disp.assignee_terminal.clone(),
            msg_type: MessageType::Reply,
            outcome: None,
            body: reply_body.to_string(),
            pointer_state: PointerState::Pending,
            pointer_terminal: None,
            delivery_attempts: 0,
            next_retry_at_ms: None,
            delivered_at_ms: None,
            acknowledged_at_ms: None,
            created_at_ms: now_ms,
            question_id: None,
        };
        Self::insert_message_tx(&tx, &msg)?;

        q_thread.reply_msg_id = Some(msg.id.clone());
        q_thread.status = "answered".to_string();
        q_thread.answered_at_ms = Some(now_ms);

        tx.execute(
            "UPDATE question_threads
             SET reply_msg_id = ?2, status = 'answered', answered_at_ms = ?3
             WHERE id = ?1",
            params![q_thread.id, msg.id, now_ms],
        )?;

        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, turn_at_dispatch = ?3, idle_since_ms = NULL, blocked_since_ms = NULL, updated_at_ms = ?4
             WHERE id = ?1",
            params![
                disp.id,
                DispatchStatus::Dispatched.as_str(),
                child_current_turn as i64,
                now_ms
            ],
        )?;

        tx.commit()?;
        Ok((q_thread, msg))
    }

    pub fn get_question_thread(&self, question_id: &str) -> Result<Option<QuestionThread>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
                 FROM question_threads WHERE id = ?1",
                params![question_id],
                Self::map_question_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_open_questions_for_run(&self, run_id: &str) -> Result<Vec<QuestionThread>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, run_id, dispatch_id, question_msg_id, reply_msg_id, status, created_at_ms, answered_at_ms
             FROM question_threads
             WHERE run_id = ?1 AND status = 'open'
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], Self::map_question_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn has_open_question_for_dispatch(&self, dispatch_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let exists: Option<i32> = conn
            .query_row(
                "SELECT 1 FROM question_threads WHERE dispatch_id = ?1 AND status = 'open' LIMIT 1",
                params![dispatch_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn has_message(&self, msg_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let exists: Option<i32> = conn
            .query_row(
                "SELECT 1 FROM messages WHERE id = ?1",
                params![msg_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn record_turn_stop_escalation(
        &self,
        dispatch_id: &str,
        turn: u64,
        reason: &str,
        tail_preview: &str,
        now_ms: i64,
    ) -> Result<Option<OrchMessage>> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let disp = Self::get_dispatch_tx(&tx, dispatch_id)?;
        let Some(disp) = disp else {
            return Ok(None);
        };
        if disp.status != DispatchStatus::Dispatched {
            return Ok(None);
        }

        let open_q: Option<i32> = tx
            .query_row(
                "SELECT 1 FROM question_threads WHERE dispatch_id = ?1 AND status = 'open' LIMIT 1",
                params![dispatch_id],
                |r| r.get(0),
            )
            .optional()?;
        if open_q.is_some() {
            return Ok(None);
        }

        let msg_id = format!("msg_stop_{dispatch_id}_{turn}");
        let body = if tail_preview.trim().is_empty() {
            format!(
                "Worker {} stopped on turn {} (reason: {}).",
                disp.assignee_terminal, turn, reason
            )
        } else {
            format!(
                "Worker {} stopped on turn {} (reason: {}).\n--- last lines ---\n{}",
                disp.assignee_terminal,
                turn,
                reason,
                tail_preview.trim()
            )
        };

        let inserted = tx.execute(
            "INSERT OR IGNORE INTO messages (
                id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, NULL, 0, NULL, NULL, NULL, ?11)",
            params![
                msg_id,
                disp.run_id,
                Some(disp.task_id.clone()),
                Some(disp.id.clone()),
                disp.assignee_terminal,
                disp.parent_terminal,
                disp.parent_terminal,
                MessageType::Escalation.as_str(),
                body,
                PointerState::Pending.as_str(),
                now_ms,
            ],
        )?;

        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, updated_at_ms = ?3
             WHERE id = ?1",
            params![disp.id, DispatchStatus::NeedsReview.as_str(), now_ms],
        )?;

        if inserted == 0 {
            tx.commit()?;
            return Ok(None);
        }

        let query = format!("{MESSAGE_SELECT} WHERE m.id = ?1");
        let msg = tx.query_row(&query, params![msg_id], Self::map_message_row)?;
        tx.commit()?;
        Ok(Some(msg))
    }

    pub fn record_blocked_escalation(
        &self,
        dispatch_id: &str,
        turn: u64,
        status_msg: Option<&str>,
        tail_preview: &str,
        now_ms: i64,
    ) -> Result<Option<OrchMessage>> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let disp = Self::get_dispatch_tx(&tx, dispatch_id)?;
        let Some(disp) = disp else {
            return Ok(None);
        };
        if disp.status != DispatchStatus::Dispatched {
            return Ok(None);
        }

        let msg_id = format!("msg_block_{dispatch_id}_{turn}");
        let status_detail = status_msg.unwrap_or("interactive prompt");
        let body = if tail_preview.trim().is_empty() {
            format!(
                "Worker {} blocked on turn {} (reason: worker_blocked_on_prompt, detail: {}).",
                disp.assignee_terminal, turn, status_detail
            )
        } else {
            format!(
                "Worker {} blocked on turn {} (reason: worker_blocked_on_prompt, detail: {}).\n--- last lines ---\n{}",
                disp.assignee_terminal,
                turn,
                status_detail,
                tail_preview.trim()
            )
        };

        let inserted = tx.execute(
            "INSERT OR IGNORE INTO messages (
                id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, NULL, 0, NULL, NULL, NULL, ?11)",
            params![
                msg_id,
                disp.run_id,
                Some(disp.task_id.clone()),
                Some(disp.id.clone()),
                disp.assignee_terminal,
                disp.parent_terminal,
                disp.parent_terminal,
                MessageType::Escalation.as_str(),
                body,
                PointerState::Pending.as_str(),
                now_ms,
            ],
        )?;

        if inserted == 0 {
            tx.commit()?;
            return Ok(None);
        }

        let query = format!("{MESSAGE_SELECT} WHERE m.id = ?1");
        let msg = tx.query_row(&query, params![msg_id], Self::map_message_row)?;
        tx.commit()?;
        Ok(Some(msg))
    }

    pub fn requeue_expired_pointers_detailed(&self, now_ms: i64) -> Result<(usize, usize)> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let stalled = tx.execute(
            "UPDATE messages
             SET pointer_state = 'delivery_stalled'
             WHERE pointer_state = 'delivered'
               AND id NOT LIKE 'msg_loop_warn_%'
               AND next_retry_at_ms IS NOT NULL
               AND next_retry_at_ms <= ?1
               AND delivery_attempts >= ?2",
            params![now_ms, MAX_DELIVERY_ATTEMPTS],
        )?;

        let requeued = tx.execute(
            "UPDATE messages
             SET pointer_state = 'pending'
             WHERE pointer_state = 'delivered'
               AND id NOT LIKE 'msg_loop_warn_%'
               AND next_retry_at_ms IS NOT NULL
               AND next_retry_at_ms <= ?1
               AND delivery_attempts < ?2",
            params![now_ms, MAX_DELIVERY_ATTEMPTS],
        )?;

        tx.commit()?;
        Ok((requeued, stalled))
    }

    pub fn requeue_expired_pointers(&self, now_ms: i64) -> Result<usize> {
        let (requeued, stalled) = self.requeue_expired_pointers_detailed(now_ms)?;
        Ok(requeued + stalled)
    }

    pub fn pending_pointer_targets(&self, now_ms: i64) -> Result<Vec<PendingPointerTarget>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT target_terminal,
                    run_id,
                    SUM(CASE WHEN pointer_state = 'pending'
                              AND NOT (substr(id, 1, 9) = 'msg_loop_'
                                       AND substr(id, 1, 14) != 'msg_loop_warn_'
                                       AND created_at_ms > ?2)
                             THEN 1 ELSE 0 END) AS pending_cnt,
                    SUM(CASE WHEN pointer_state = 'delivered' AND (next_retry_at_ms IS NULL OR next_retry_at_ms > ?1) THEN 1 ELSE 0 END) AS active_delivered_cnt,
                    MIN(CASE WHEN pointer_state = 'pending'
                              AND NOT (substr(id, 1, 9) = 'msg_loop_'
                                       AND substr(id, 1, 14) != 'msg_loop_warn_'
                                       AND created_at_ms > ?2)
                             THEN created_at_ms END) AS oldest_pending_created_ms
             FROM messages
             WHERE pointer_state IN ('pending', 'delivered')
             GROUP BY target_terminal, run_id
             HAVING pending_cnt > 0
             ORDER BY MIN(created_at_ms) ASC, target_terminal ASC, run_id ASC",
        )?;

        let rows = stmt
            .query_map(params![now_ms, now_ms - LOOP_NOTIFY_GRACE_MS], |r| {
                let target_terminal: String = r.get(0)?;
                let run_id: String = r.get(1)?;
                let pending_cnt: i64 = r.get(2)?;
                let active_delivered_cnt: i64 = r.get(3)?;
                let oldest_pending_created_ms: i64 = r.get(4)?;
                Ok(PendingPointerTarget {
                    target_terminal,
                    run_id,
                    pending_count: pending_cnt.max(0) as usize,
                    has_active_unexpired_pointer: active_delivered_cnt > 0,
                    oldest_pending_created_ms,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn mark_pointer_delivered(
        &self,
        target_terminal: &str,
        run_id: &str,
        now_ms: i64,
    ) -> Result<usize> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_retry = now_ms + POINTER_RETRY_BACKOFF_MS;
        let updated = tx.execute(
            "UPDATE messages
             SET pointer_state = 'delivered',
                 pointer_terminal = ?1,
                 delivery_attempts = delivery_attempts + 1,
                 delivered_at_ms = ?3,
                 next_retry_at_ms = ?4
             WHERE target_terminal = ?1
               AND run_id = ?2
               AND pointer_state = 'pending'",
            params![target_terminal, run_id, now_ms, next_retry],
        )?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn claim_inbox_messages(
        &self,
        target_terminal: &str,
        run_id_filter: Option<&str>,
        peek: bool,
        now_ms: i64,
    ) -> Result<InboxCheckResult> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut messages = if let Some(run_id) = run_id_filter {
            let query = format!(
                "{MESSAGE_SELECT}
                 WHERE m.target_terminal = ?1
                   AND m.run_id = ?2
                   AND m.pointer_state IN ('pending', 'delivered', 'delivery_stalled')
                 ORDER BY m.created_at_ms ASC, m.id ASC"
            );
            let mut stmt = tx.prepare(&query)?;
            let rows = stmt
                .query_map(params![target_terminal, run_id], Self::map_message_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        } else {
            let query = format!(
                "{MESSAGE_SELECT}
                 WHERE m.target_terminal = ?1
                   AND m.pointer_state IN ('pending', 'delivered', 'delivery_stalled')
                 ORDER BY m.created_at_ms ASC, m.id ASC"
            );
            let mut stmt = tx.prepare(&query)?;
            let rows = stmt
                .query_map(params![target_terminal], Self::map_message_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };

        if !peek && !messages.is_empty() {
            if let Some(run_id) = run_id_filter {
                tx.execute(
                    "UPDATE messages
                     SET pointer_state = 'acknowledged',
                         acknowledged_at_ms = ?3
                     WHERE target_terminal = ?1
                       AND run_id = ?2
                       AND pointer_state IN ('pending', 'delivered', 'delivery_stalled')",
                    params![target_terminal, run_id, now_ms],
                )?;
            } else {
                tx.execute(
                    "UPDATE messages
                     SET pointer_state = 'acknowledged',
                         acknowledged_at_ms = ?2
                     WHERE target_terminal = ?1
                       AND pointer_state IN ('pending', 'delivered', 'delivery_stalled')",
                    params![target_terminal, now_ms],
                )?;
            }
            for msg in &mut messages {
                msg.pointer_state = PointerState::Acknowledged;
                msg.acknowledged_at_ms = Some(now_ms);
            }
        }

        let mut relevant_runs = BTreeSet::new();
        if let Some(run_id) = run_id_filter {
            relevant_runs.insert(run_id.to_string());
        } else {
            for msg in &messages {
                relevant_runs.insert(msg.run_id.clone());
            }
            let mut run_stmt = tx.prepare("SELECT id FROM runs WHERE coordinator_terminal = ?1")?;
            let run_ids = run_stmt
                .query_map(params![target_terminal], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for r_id in run_ids {
                relevant_runs.insert(r_id);
            }
        }

        let mut ready_tasks = Vec::new();
        let mut blocked_tasks = Vec::new();
        let mut active_dispatches = Vec::new();

        for r_id in &relevant_runs {
            let mut task_stmt = tx.prepare(
                "SELECT run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms
                 FROM tasks
                 WHERE run_id = ?1 AND status IN ('ready', 'blocked', 'circuit_broken')
                 ORDER BY created_at_ms ASC, id ASC",
            )?;
            let tasks = task_stmt
                .query_map(params![r_id], Self::map_task_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for t in tasks {
                if t.status == TaskStatus::Ready {
                    ready_tasks.push(t);
                } else {
                    blocked_tasks.push(t);
                }
            }

            let disp_sql = format!(
                "SELECT {DISPATCH_COLUMNS}
                 FROM dispatch_contexts
                 WHERE run_id = ?1 AND status IN ('starting', 'dispatched', 'waiting_for_reply', 'needs_review')
                 ORDER BY created_at_ms ASC, id ASC"
            );
            let mut disp_stmt = tx.prepare(&disp_sql)?;
            let disps = disp_stmt
                .query_map(params![r_id], Self::map_dispatch_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            active_dispatches.extend(disps);
        }

        tx.commit()?;
        Ok(InboxCheckResult {
            target_terminal: target_terminal.to_string(),
            run_id_filter: run_id_filter.map(String::from),
            messages,
            ready_tasks,
            blocked_tasks,
            active_dispatches,
        })
    }

    fn verify_parent_caller_tx(
        tx: &Transaction<'_>,
        disp: &DispatchContext,
        caller_terminal: &str,
        caller_created_ms: i64,
    ) -> Result<()> {
        if disp.parent_terminal != caller_terminal {
            bail!(
                "attempt fencing rejected for dispatch '{}': only parent '{}' may act on worker '{}' (got caller '{}')",
                disp.id,
                disp.parent_terminal,
                disp.assignee_terminal,
                caller_terminal
            );
        }

        let coord_created: Option<(String, i64)> = tx
            .query_row(
                "SELECT coordinator_terminal, coordinator_created_ms FROM runs WHERE id = ?1",
                params![disp.run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((coord_term, coord_ms)) = coord_created {
            if coord_term == disp.parent_terminal && coord_ms != caller_created_ms {
                bail!(
                    "attempt fencing rejected for dispatch '{}': expected parent ({}, {}), got ({}, {})",
                    disp.id,
                    disp.parent_terminal,
                    coord_ms,
                    caller_terminal,
                    caller_created_ms
                );
            }
        }
        Ok(())
    }

    pub fn verify_parent_caller(
        &self,
        dispatch_id: &str,
        caller_terminal: &str,
        caller_created_ms: i64,
    ) -> Result<DispatchContext> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let disp = Self::get_dispatch_tx(&tx, dispatch_id)?
            .with_context(|| format!("dispatch '{}' does not exist", dispatch_id))?;
        Self::verify_parent_caller_tx(&tx, &disp, caller_terminal, caller_created_ms)?;
        Ok(disp)
    }

    pub fn list_messages_for_run(&self, run_id: &str) -> Result<Vec<OrchMessage>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let query = format!(
            "{MESSAGE_SELECT}
             WHERE m.run_id = ?1
             ORDER BY m.created_at_ms ASC, m.id ASC"
        );
        let mut stmt = conn.prepare(&query)?;
        let rows = stmt
            .query_map(params![run_id], Self::map_message_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_coordinator_message(
        &self,
        dispatch_id: &str,
        caller_terminal: &str,
        caller_created_ms: i64,
        body: &str,
        delivered_immediately: bool,
        child_current_turn: u64,
        now_ms: i64,
    ) -> Result<(OrchMessage, DispatchStatus)> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let disp = Self::get_dispatch_tx(&tx, dispatch_id)?
            .with_context(|| format!("dispatch '{}' does not exist", dispatch_id))?;
        Self::verify_parent_caller_tx(&tx, &disp, caller_terminal, caller_created_ms)?;

        if matches!(
            disp.status,
            DispatchStatus::Completed
                | DispatchStatus::Failed
                | DispatchStatus::Stopped
                | DispatchStatus::Superseded
        ) {
            bail!("{}", crate::orch::send_to_status_error(&disp));
        }

        let (
            pointer_state,
            pointer_terminal,
            delivery_attempts,
            delivered_at_ms,
            acknowledged_at_ms,
        ) = if delivered_immediately {
            (
                PointerState::Acknowledged,
                Some(disp.assignee_terminal.clone()),
                1,
                Some(now_ms),
                Some(now_ms),
            )
        } else {
            (PointerState::Pending, None, 0, None, None)
        };

        let msg = OrchMessage {
            id: generate_orch_id("msg"),
            run_id: disp.run_id.clone(),
            task_id: Some(disp.task_id.clone()),
            dispatch_id: Some(disp.id.clone()),
            from_handle: disp.parent_terminal.clone(),
            to_handle: disp.assignee_terminal.clone(),
            target_terminal: disp.assignee_terminal.clone(),
            msg_type: MessageType::Directive,
            outcome: None,
            body: body.to_string(),
            pointer_state,
            pointer_terminal,
            delivery_attempts,
            next_retry_at_ms: None,
            delivered_at_ms,
            acknowledged_at_ms,
            created_at_ms: now_ms,
            question_id: None,
        };
        Self::insert_message_tx(&tx, &msg)?;

        let new_disp_status = if disp.status == DispatchStatus::WaitingForReply {
            DispatchStatus::WaitingForReply
        } else {
            DispatchStatus::Dispatched
        };
        let next_turn = child_current_turn.max(disp.turn_at_dispatch);
        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, turn_at_dispatch = ?3, idle_since_ms = NULL, blocked_since_ms = NULL, updated_at_ms = ?4
             WHERE id = ?1",
            params![disp.id, new_disp_status.as_str(), next_turn as i64, now_ms],
        )?;

        tx.commit()?;
        Ok((msg, new_disp_status))
    }

    pub fn supersede_dispatch(&self, dispatch_id: &str, now_ms: i64) -> Result<DispatchContext> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let disp = Self::get_dispatch_tx(&tx, dispatch_id)?
            .with_context(|| format!("dispatch '{}' does not exist", dispatch_id))?;
        if matches!(
            disp.status,
            DispatchStatus::Completed | DispatchStatus::Superseded
        ) {
            bail!(
                "dispatch '{}' has status '{}' and cannot be superseded",
                disp.id,
                disp.status
            );
        }

        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, idle_since_ms = NULL, blocked_since_ms = NULL, updated_at_ms = ?3
             WHERE id = ?1",
            params![disp.id, DispatchStatus::Superseded.as_str(), now_ms],
        )?;
        tx.execute(
            "UPDATE question_threads
             SET status = 'cancelled'
             WHERE dispatch_id = ?1 AND status = 'open'",
            params![disp.id],
        )?;

        let updated = Self::get_dispatch_tx(&tx, &disp.id)?
            .with_context(|| format!("dispatch '{}' disappeared after update", disp.id))?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn stop_dispatch(
        &self,
        dispatch_id: &str,
        now_ms: i64,
    ) -> Result<(DispatchContext, TaskStatus)> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let disp = Self::get_dispatch_tx(&tx, dispatch_id)?
            .with_context(|| format!("dispatch '{}' does not exist", dispatch_id))?;
        if matches!(
            disp.status,
            DispatchStatus::Completed | DispatchStatus::Superseded
        ) {
            bail!(
                "dispatch '{}' has status '{}' and cannot be stopped",
                disp.id,
                disp.status
            );
        }

        tx.execute(
            "UPDATE dispatch_contexts
             SET status = ?2, idle_since_ms = NULL, blocked_since_ms = NULL, updated_at_ms = ?3
             WHERE id = ?1",
            params![disp.id, DispatchStatus::Stopped.as_str(), now_ms],
        )?;
        tx.execute(
            "UPDATE question_threads
             SET status = 'cancelled'
             WHERE dispatch_id = ?1 AND status = 'open'",
            params![disp.id],
        )?;

        let task = tx
            .query_row(
                "SELECT run_id, id, title, prompt, deps_json, failure_count, status, result_summary, created_at_ms, updated_at_ms
                 FROM tasks WHERE run_id = ?1 AND id = ?2",
                params![disp.run_id, disp.task_id],
                Self::map_task_row,
            )
            .optional()?
            .with_context(|| format!("task '{}' not found in run '{}'", disp.task_id, disp.run_id))?;

        let next_task_status = if matches!(
            task.status,
            TaskStatus::CircuitBroken | TaskStatus::Completed
        ) {
            task.status
        } else {
            let other_active: Option<i32> = tx
                .query_row(
                    "SELECT 1 FROM dispatch_contexts
                     WHERE run_id = ?1 AND task_id = ?2 AND id != ?3
                       AND status IN ('starting', 'dispatched', 'waiting_for_reply')
                     LIMIT 1",
                    params![disp.run_id, disp.task_id, disp.id],
                    |r| r.get(0),
                )
                .optional()?;
            if other_active.is_some() {
                TaskStatus::Dispatched
            } else {
                let mut all_completed = true;
                let mut any_failed_or_broken = false;
                for dep_id in &task.deps {
                    let dep_st_str: Option<String> = tx
                        .query_row(
                            "SELECT status FROM tasks WHERE run_id = ?1 AND id = ?2",
                            params![disp.run_id, dep_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    match dep_st_str.and_then(|s| TaskStatus::from_str(&s).ok()) {
                        Some(TaskStatus::Completed) => {}
                        Some(
                            TaskStatus::Failed | TaskStatus::CircuitBroken | TaskStatus::Blocked,
                        ) => {
                            all_completed = false;
                            any_failed_or_broken = true;
                        }
                        _ => {
                            all_completed = false;
                        }
                    }
                }
                if any_failed_or_broken {
                    TaskStatus::Blocked
                } else if all_completed {
                    TaskStatus::Ready
                } else {
                    TaskStatus::Pending
                }
            }
        };

        tx.execute(
            "UPDATE tasks SET status = ?3, updated_at_ms = ?4 WHERE run_id = ?1 AND id = ?2",
            params![disp.run_id, disp.task_id, next_task_status.as_str(), now_ms],
        )?;

        Self::promote_or_block_dependent_tasks_tx(&tx, &disp.run_id, now_ms)?;

        let updated_disp = Self::get_dispatch_tx(&tx, &disp.id)?
            .with_context(|| format!("dispatch '{}' disappeared after update", disp.id))?;
        let final_task_status = tx
            .query_row(
                "SELECT status FROM tasks WHERE run_id = ?1 AND id = ?2",
                params![disp.run_id, disp.task_id],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| TaskStatus::from_str(&s).ok())
            .unwrap_or(next_task_status);

        tx.commit()?;
        Ok((updated_disp, final_task_status))
    }

    fn insert_message_tx(tx: &Transaction<'_>, msg: &OrchMessage) -> Result<()> {
        tx.execute(
            "INSERT INTO messages (
                id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                msg.id,
                msg.run_id,
                msg.task_id,
                msg.dispatch_id,
                msg.from_handle,
                msg.to_handle,
                msg.target_terminal,
                msg.msg_type.as_str(),
                msg.outcome,
                msg.body,
                msg.pointer_state.as_str(),
                msg.pointer_terminal,
                msg.delivery_attempts,
                msg.next_retry_at_ms,
                msg.delivered_at_ms,
                msg.acknowledged_at_ms,
                msg.created_at_ms,
            ],
        )?;
        Ok(())
    }

    fn map_loop_row(r: &Row<'_>) -> rusqlite::Result<LoopRunRecord> {
        let pid_opt: Option<i64> = r.get(6)?;
        let ticks_opt: Option<i64> = r.get(7)?;
        Ok(LoopRunRecord {
            run_id: r.get(0)?,
            dir: r.get(1)?,
            workflow: r.get(2)?,
            status: r.get(3)?,
            caller_terminal: r.get(4)?,
            caller_created_ms: r.get(5)?,
            engine_pid: pid_opt.and_then(|v| u32::try_from(v).ok()),
            engine_start_ticks: ticks_opt.map(|v| v as u64),
            orch_run_id: r.get(8)?,
            notify_state: r.get(9)?,
            created_at_ms: r.get(10)?,
            updated_at_ms: r.get(11)?,
        })
    }

    pub fn register_loop(&self, rec: &LoopRunRecord) -> Result<()> {
        self.register_loop_limited(rec, usize::MAX, &|_| false)
            .map(|_| ())
    }

    /// Registers the loop unless `max` active ones already exist. Counting and inserting are one
    /// transaction, so two loops starting together cannot both take the last slot.
    pub fn register_loop_limited(
        &self,
        rec: &LoopRunRecord,
        max: usize,
        is_active: &dyn Fn(&LoopRunRecord) -> bool,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let running = tx
            .prepare(
                "SELECT run_id, dir, workflow, status, caller_terminal, caller_created_ms,
                        engine_pid, engine_start_ticks, orch_run_id, notify_state, created_at_ms, updated_at_ms
                 FROM loop_runs WHERE status = 'RUNNING'",
            )?
            .query_map([], Self::map_loop_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if running.iter().filter(|r| is_active(r)).count() >= max {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO loop_runs (
                run_id, dir, workflow, status, caller_terminal, caller_created_ms,
                engine_pid, engine_start_ticks, orch_run_id, notify_state, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                rec.run_id,
                rec.dir,
                rec.workflow,
                rec.status,
                rec.caller_terminal,
                rec.caller_created_ms,
                rec.engine_pid.map(i64::from),
                rec.engine_start_ticks.map(|v| v as i64),
                rec.orch_run_id,
                rec.notify_state,
                rec.created_at_ms,
                rec.updated_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn get_loop(&self, run_id: &str) -> Result<Option<LoopRunRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT run_id, dir, workflow, status, caller_terminal, caller_created_ms,
                        engine_pid, engine_start_ticks, orch_run_id, notify_state, created_at_ms, updated_at_ms
                 FROM loop_runs WHERE run_id = ?1",
                params![run_id],
                Self::map_loop_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Records that `run_id` was resumed from `parent_run_id`, so bulk resume does not retake
    /// a parent that already has a child run (even while that child is still running).
    pub fn set_loop_resumed_from(
        &self,
        run_id: &str,
        parent_run_id: &str,
        now_ms: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        conn.execute(
            "UPDATE loop_runs SET resumed_from = ?2, updated_at_ms = ?3 WHERE run_id = ?1",
            params![run_id, parent_run_id, now_ms],
        )?;
        Ok(())
    }

    pub fn is_loop_resumed(&self, parent_run_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let found = conn
            .query_row(
                "SELECT 1 FROM loop_runs WHERE resumed_from = ?1 LIMIT 1",
                params![parent_run_id],
                |_| Ok(()),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn list_loops(&self) -> Result<Vec<LoopRunRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT run_id, dir, workflow, status, caller_terminal, caller_created_ms,
                    engine_pid, engine_start_ticks, orch_run_id, notify_state, created_at_ms, updated_at_ms
             FROM loop_runs
             ORDER BY created_at_ms ASC, run_id ASC",
        )?;
        let rows = stmt
            .query_map([], Self::map_loop_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_watchable_loops(&self) -> Result<Vec<LoopRunRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT run_id, dir, workflow, status, caller_terminal, caller_created_ms,
                    engine_pid, engine_start_ticks, orch_run_id, notify_state, created_at_ms, updated_at_ms
             FROM loop_runs
             WHERE status = 'RUNNING' OR notify_state IN ('pending', 'delivered')
             ORDER BY created_at_ms ASC, run_id ASC",
        )?;
        let rows = stmt
            .query_map([], Self::map_loop_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn map_loop_history_row(r: &Row<'_>) -> rusqlite::Result<LoopRunHistoryRecord> {
        let current_cycle: Option<i64> = r.get(11)?;
        let max_cycles: Option<i64> = r.get(12)?;
        let files_json: String = r.get(13)?;
        let duration_ms: Option<i64> = r.get(18)?;
        Ok(LoopRunHistoryRecord {
            run_id: r.get(0)?,
            project_root: r.get(1)?,
            campaign_id: r.get(2)?,
            ticket_id: r.get(3)?,
            workflow: r.get(4)?,
            status: r.get(5)?,
            failure_kind: r.get(6)?,
            reason: r.get(7)?,
            summary: r.get(8)?,
            branch: r.get(9)?,
            commit_sha: r.get(10)?,
            current_cycle: current_cycle.unwrap_or(0).max(0) as u32,
            max_cycles: max_cycles.unwrap_or(0).max(0) as u32,
            files: serde_json::from_str(&files_json).unwrap_or_default(),
            resumed_from: r.get(14)?,
            execution_mode: r.get(15)?,
            started_at_ms: r.get(16)?,
            finished_at_ms: r.get(17)?,
            duration_ms: duration_ms.unwrap_or(0).max(0) as u64,
            rework_json: r.get(19)?,
            cleaned_at_ms: r.get(20)?,
        })
    }

    const LOOP_HISTORY_COLUMNS: &'static str =
        "run_id, project_root, campaign_id, ticket_id, workflow, status, failure_kind, reason, \
         summary, branch, commit_sha, current_cycle, max_cycles, files_json, resumed_from, \
         execution_mode, started_at_ms, finished_at_ms, duration_ms, rework_json, cleaned_at_ms";

    /// Writes (or updates) the structured history of a run. The row already exists
    /// from `register_loop` in the normal flow; the insert path exists for tests and
    /// for best-effort backfills.
    pub fn record_loop_run_history(&self, rec: &LoopRunHistoryRecord) -> Result<()> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let files: Vec<String> = rec
            .files
            .iter()
            .map(|f| crate::logging::redact_secrets(f))
            .collect();
        let files_json = serde_json::to_string(&files)?;
        let reason = rec.reason.as_deref().map(crate::logging::redact_secrets);
        let summary = rec.summary.as_deref().map(crate::logging::redact_secrets);
        let rework_json = rec
            .rework_json
            .as_deref()
            .map(crate::logging::redact_secrets);
        let stamp = rec.finished_at_ms.or(rec.started_at_ms).unwrap_or_default();
        conn.execute(
            "INSERT INTO loop_runs (
                run_id, dir, workflow, status, notify_state, created_at_ms, updated_at_ms,
                project_root, campaign_id, ticket_id, failure_kind, reason, summary, branch,
                commit_sha, current_cycle, max_cycles, files_json, resumed_from, execution_mode,
                started_at_ms, finished_at_ms, duration_ms, rework_json, cleaned_at_ms
             ) VALUES (
                ?1, '', ?5, ?6, 'none', ?2, ?2,
                ?3, ?4, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22
             )
             ON CONFLICT(run_id) DO UPDATE SET
                workflow = excluded.workflow,
                status = excluded.status,
                project_root = excluded.project_root,
                campaign_id = excluded.campaign_id,
                ticket_id = excluded.ticket_id,
                failure_kind = excluded.failure_kind,
                reason = excluded.reason,
                summary = excluded.summary,
                branch = excluded.branch,
                commit_sha = excluded.commit_sha,
                current_cycle = excluded.current_cycle,
                max_cycles = excluded.max_cycles,
                files_json = excluded.files_json,
                resumed_from = excluded.resumed_from,
                execution_mode = excluded.execution_mode,
                started_at_ms = excluded.started_at_ms,
                finished_at_ms = excluded.finished_at_ms,
                duration_ms = excluded.duration_ms,
                rework_json = excluded.rework_json,
                cleaned_at_ms = excluded.cleaned_at_ms,
                updated_at_ms = CASE WHEN excluded.updated_at_ms > 0
                    THEN excluded.updated_at_ms ELSE loop_runs.updated_at_ms END",
            params![
                rec.run_id,
                stamp,
                rec.project_root,
                rec.campaign_id,
                rec.workflow,
                rec.status,
                rec.ticket_id,
                rec.failure_kind,
                reason,
                summary,
                rec.branch,
                rec.commit_sha,
                i64::from(rec.current_cycle),
                i64::from(rec.max_cycles),
                files_json,
                rec.resumed_from,
                rec.execution_mode,
                rec.started_at_ms,
                rec.finished_at_ms,
                rec.duration_ms as i64,
                rework_json,
                rec.cleaned_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get_loop_run_history(&self, run_id: &str) -> Result<Option<LoopRunHistoryRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let query = format!(
            "SELECT {} FROM loop_runs WHERE run_id = ?1",
            Self::LOOP_HISTORY_COLUMNS
        );
        let row = conn
            .query_row(&query, params![run_id], Self::map_loop_history_row)
            .optional()?;
        Ok(row)
    }

    pub fn list_loop_run_histories(&self) -> Result<Vec<LoopRunHistoryRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let query = format!(
            "SELECT {} FROM loop_runs ORDER BY COALESCE(started_at_ms, created_at_ms) ASC, run_id ASC",
            Self::LOOP_HISTORY_COLUMNS
        );
        let mut stmt = conn.prepare(&query)?;
        let rows = stmt
            .query_map([], Self::map_loop_history_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn replace_loop_stage_executions(
        &self,
        run_id: &str,
        executions: &[LoopStageExecutionRecord],
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM loop_stage_executions WHERE run_id = ?1",
            params![run_id],
        )?;
        for exec in executions {
            tx.execute(
                "INSERT INTO loop_stage_executions (
                    run_id, seq, cycle, gate_retry, stage_id, role, provider, model, outcome,
                    verdict, stop_kind, failure_kind, fallback_from, escalated_from_cycle, turns, input_tokens,
                    output_tokens, cache_read_tokens, cost_usd, duration_ms, started_at_ms, finished_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22
                 )",
                params![
                    exec.run_id,
                    exec.seq,
                    i64::from(exec.cycle),
                    exec.gate_retry.map(i64::from),
                    crate::logging::redact_secrets(&exec.stage_id),
                    crate::logging::redact_secrets(&exec.role),
                    exec.provider,
                    exec.model.as_deref().map(crate::logging::redact_secrets),
                    crate::logging::redact_secrets(&exec.outcome),
                    exec.verdict.as_deref().map(crate::logging::redact_secrets),
                    exec.stop_kind.as_deref().map(crate::logging::redact_secrets),
                    exec.failure_kind
                        .as_deref()
                        .map(crate::logging::redact_secrets),
                    exec.fallback_from
                        .as_deref()
                        .map(crate::logging::redact_secrets),
                    exec.escalated_from_cycle.map(i64::from),
                    exec.turns.map(|v| v as i64),
                    exec.input_tokens.map(|v| v as i64),
                    exec.output_tokens.map(|v| v as i64),
                    exec.cache_read_tokens.map(|v| v as i64),
                    exec.cost_usd,
                    exec.duration_ms as i64,
                    exec.started_at_ms,
                    exec.finished_at_ms,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_loop_stage_executions(
        &self,
        run_id: &str,
    ) -> Result<Vec<LoopStageExecutionRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT run_id, seq, cycle, gate_retry, stage_id, role, provider, model, outcome,
                    verdict, stop_kind, failure_kind, fallback_from, escalated_from_cycle, turns, input_tokens,
                    output_tokens, cache_read_tokens, cost_usd, duration_ms, started_at_ms, finished_at_ms
             FROM loop_stage_executions WHERE run_id = ?1 ORDER BY seq ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                let cycle: i64 = r.get(2)?;
                let gate_retry: Option<i64> = r.get(3)?;
                let escalated_from_cycle: Option<i64> = r.get(13)?;
                let duration_ms: i64 = r.get(19)?;
                Ok(LoopStageExecutionRecord {
                    run_id: r.get(0)?,
                    seq: r.get(1)?,
                    cycle: cycle.max(0) as u32,
                    gate_retry: gate_retry.map(|v| v.max(0) as u32),
                    stage_id: r.get(4)?,
                    role: r.get(5)?,
                    provider: r.get(6)?,
                    model: r.get(7)?,
                    outcome: r.get(8)?,
                    verdict: r.get(9)?,
                    stop_kind: r.get(10)?,
                    failure_kind: r.get(11)?,
                    fallback_from: r.get(12)?,
                    escalated_from_cycle: escalated_from_cycle.map(|v| v.max(0) as u32),
                    turns: r.get::<_, Option<i64>>(14)?.map(|v| v.max(0) as u64),
                    input_tokens: r.get::<_, Option<i64>>(15)?.map(|v| v.max(0) as u64),
                    output_tokens: r.get::<_, Option<i64>>(16)?.map(|v| v.max(0) as u64),
                    cache_read_tokens: r.get::<_, Option<i64>>(17)?.map(|v| v.max(0) as u64),
                    cost_usd: r.get(18)?,
                    duration_ms: duration_ms.max(0) as u64,
                    started_at_ms: r.get(20)?,
                    finished_at_ms: r.get(21)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Stage executions joined with the owning run's project root, newest first. Used by
    /// evidence-based routing to count consecutive failures per `(project, stage, model)`.
    pub fn list_stage_executions_for_project(
        &self,
        project_root: Option<&str>,
    ) -> Result<Vec<StageExecutionHistoryRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT r.project_root, e.stage_id, e.provider, e.model, e.outcome, e.failure_kind,
                    e.finished_at_ms, e.started_at_ms
             FROM loop_stage_executions e
             JOIN loop_runs r ON r.run_id = e.run_id
             WHERE (?1 IS NULL OR r.project_root = ?1)
             ORDER BY COALESCE(e.finished_at_ms, e.started_at_ms) DESC, e.id DESC",
        )?;
        let rows = stmt
            .query_map(params![project_root], |r| {
                Ok(StageExecutionHistoryRecord {
                    project_root: r.get(0)?,
                    stage_id: r.get(1)?,
                    provider: r.get(2)?,
                    model: r.get(3)?,
                    outcome: r.get(4)?,
                    failure_kind: r.get(5)?,
                    finished_at_ms: r.get(6)?,
                    started_at_ms: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Marks a run as cleaned while keeping its structured history and executions.
    pub fn mark_loop_cleaned(&self, run_id: &str, cleaned_at_ms: i64) -> Result<()> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        conn.execute(
            "UPDATE loop_runs SET cleaned_at_ms = ?2, updated_at_ms = ?2 WHERE run_id = ?1",
            params![run_id, cleaned_at_ms],
        )?;
        Ok(())
    }

    /// Removes the run and every stage execution associated with it.
    pub fn purge_loop_run(&self, run_id: &str) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM loop_stage_executions WHERE run_id = ?1",
            params![run_id],
        )?;
        tx.execute("DELETE FROM loop_runs WHERE run_id = ?1", params![run_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_loop_engine_identity(
        &self,
        run_id: &str,
        pid: u32,
        start_ticks: Option<u64>,
        now_ms: i64,
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE loop_runs
             SET engine_pid = ?2, engine_start_ticks = ?3, updated_at_ms = ?4
             WHERE run_id = ?1",
            params![
                run_id,
                i64::from(pid),
                start_ticks.map(|v| v as i64),
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records a non-destructive stall warning for a running loop.
    ///
    /// Warnings are delivered immediately (no end-notice grace period) and never touch
    /// `loop_runs.notify_state`, which remains reserved for the final notice.
    pub fn record_loop_warning(
        &self,
        run_id: &str,
        msg_id: &str,
        caller_terminal: &str,
        body: &str,
        now_ms: i64,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let orch_run_id = format!("loop_{run_id}");
        let caller_created_ms: Option<i64> = tx
            .query_row(
                "SELECT caller_created_ms FROM loop_runs WHERE run_id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let run_title = format!("Loop {run_id}");
        let from_handle = format!("loop:{run_id}");

        tx.execute(
            "INSERT OR IGNORE INTO runs (
                id, title, coordinator_terminal, coordinator_created_ms, status, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?5)",
            params![
                orch_run_id,
                run_title,
                caller_terminal,
                caller_created_ms.unwrap_or(now_ms),
                now_ms,
            ],
        )?;

        let inserted = tx.execute(
            "INSERT OR IGNORE INTO messages (
                id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
             ) VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?4, 'status', NULL, ?5, 'pending', NULL, 0, NULL, NULL, NULL, ?6)",
            params![
                msg_id,
                orch_run_id,
                from_handle,
                caller_terminal,
                body,
                now_ms,
            ],
        )?;
        tx.commit()?;
        Ok(inserted > 0)
    }

    fn ack_loop_warnings_tx(
        tx: &Transaction<'_>,
        run_id: &str,
        caller_terminal: Option<&str>,
        now_ms: i64,
    ) -> Result<usize> {
        let changed = tx.execute(
            "UPDATE messages
             SET pointer_state = 'acknowledged', acknowledged_at_ms = ?3
             WHERE id LIKE 'msg_loop_warn_' || ?1 || '_%'
               AND (?2 IS NULL OR target_terminal = ?2)
               AND pointer_state IN ('pending', 'delivered', 'delivery_stalled')",
            params![run_id, caller_terminal, now_ms],
        )?;
        Ok(changed)
    }

    /// Auto-cancels pending/delivered/stalled warnings of a loop without touching its end notice.
    pub fn ack_loop_warnings(
        &self,
        run_id: &str,
        caller_terminal: Option<&str>,
        now_ms: i64,
    ) -> Result<usize> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = Self::ack_loop_warnings_tx(&tx, run_id, caller_terminal, now_ms)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Stalls pending warning pointers of a loop whose caller terminal is no longer alive.
    pub fn stall_loop_warnings(&self, run_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let changed = conn.execute(
            "UPDATE messages
             SET pointer_state = 'delivery_stalled'
             WHERE id LIKE 'msg_loop_warn_' || ?1 || '_%'
               AND pointer_state = 'pending'",
            params![run_id],
        )?;
        Ok(changed)
    }

    fn finalize_loop_warning_run_tx(tx: &Transaction<'_>, run_id: &str, now_ms: i64) -> Result<()> {
        tx.execute(
            "UPDATE runs
             SET status = 'completed', updated_at_ms = ?2
             WHERE id = 'loop_' || ?1",
            params![run_id, now_ms],
        )?;
        Self::ack_loop_warnings_tx(tx, run_id, None, now_ms)?;
        Ok(())
    }

    pub fn record_loop_final(
        &self,
        run_id: &str,
        status: &str,
        now_ms: i64,
    ) -> Result<Option<OrchMessage>> {
        if !matches!(
            status,
            "PASS" | "ERROR" | "ESCALATE" | "CANCELLED" | "PAUSED"
        ) {
            bail!("invalid final loop status '{status}'");
        }
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let row: LoopRunRecord = tx
            .query_row(
                "SELECT run_id, dir, workflow, status, caller_terminal, caller_created_ms,
                        engine_pid, engine_start_ticks, orch_run_id, notify_state, created_at_ms, updated_at_ms
                 FROM loop_runs WHERE run_id = ?1",
                params![run_id],
                Self::map_loop_row,
            )
            .optional()?
            .with_context(|| format!("loop run '{run_id}' not found"))?;

        if row.status != "RUNNING" {
            tx.commit()?;
            return Ok(None);
        }

        // A paused run is not a final answer for the caller: it must not create a per-run notice.
        // The aggregated `notify_infra_pause` is the only message sent when the latch opens.
        if status == "PAUSED" {
            tx.execute(
                "UPDATE loop_runs
                 SET status = ?2, notify_state = 'none', updated_at_ms = ?3
                 WHERE run_id = ?1",
                params![run_id, status, now_ms],
            )?;
            Self::finalize_loop_warning_run_tx(&tx, run_id, now_ms)?;
            tx.commit()?;
            return Ok(None);
        }

        if let (Some(caller_term), Some(caller_created_ms)) =
            (row.caller_terminal.as_deref(), row.caller_created_ms)
        {
            let orch_run_id = format!("loop_{run_id}");
            let msg_id = format!("msg_loop_{run_id}");
            let run_title = format!("Loop {run_id}");
            let from_handle = format!("loop:{run_id}");
            let body = format!("Loop {run_id}: {status}. Rode: tchelvis loop result {run_id}");

            tx.execute(
                "INSERT OR IGNORE INTO runs (
                    id, title, coordinator_terminal, coordinator_created_ms, status, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'completed', ?5, ?5)",
                params![orch_run_id, run_title, caller_term, caller_created_ms, now_ms],
            )?;

            let inserted = tx.execute(
                "INSERT OR IGNORE INTO messages (
                    id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                    msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                    next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
                 ) VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?4, 'status', ?5, ?6, 'pending', NULL, 0, NULL, NULL, NULL, ?7)",
                params![
                    msg_id,
                    orch_run_id,
                    from_handle,
                    caller_term,
                    status,
                    body,
                    now_ms,
                ],
            )?;

            tx.execute(
                "UPDATE loop_runs
                 SET status = ?2, orch_run_id = ?3, notify_state = 'pending', updated_at_ms = ?4
                 WHERE run_id = ?1",
                params![run_id, status, orch_run_id, now_ms],
            )?;
            tx.execute(
                "UPDATE runs
                 SET status = 'completed', updated_at_ms = ?2
                 WHERE id = ?1",
                params![orch_run_id, now_ms],
            )?;
            Self::ack_loop_warnings_tx(&tx, run_id, None, now_ms)?;

            if inserted == 0 {
                tx.commit()?;
                return Ok(None);
            }

            let query = format!("{MESSAGE_SELECT} WHERE m.id = ?1");
            let msg = tx.query_row(&query, params![msg_id], Self::map_message_row)?;
            tx.commit()?;
            Ok(Some(msg))
        } else {
            tx.execute(
                "UPDATE loop_runs
                 SET status = ?2, notify_state = 'none', updated_at_ms = ?3
                 WHERE run_id = ?1",
                params![run_id, status, now_ms],
            )?;
            Self::finalize_loop_warning_run_tx(&tx, run_id, now_ms)?;
            tx.commit()?;
            Ok(None)
        }
    }

    pub fn mark_loop_launch_failed(&self, run_id: &str, now_ms: i64) -> Result<()> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        conn.execute(
            "UPDATE loop_runs
             SET status = 'ERROR', notify_state = 'none', updated_at_ms = ?2
             WHERE run_id = ?1 AND status = 'RUNNING'",
            params![run_id, now_ms],
        )?;
        Ok(())
    }

    pub fn mark_loop_undelivered(&self, run_id: &str, now_ms: i64) -> Result<bool> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE loop_runs
             SET notify_state = 'undelivered', updated_at_ms = ?2
             WHERE run_id = ?1 AND notify_state = 'pending'",
            params![run_id, now_ms],
        )?;
        let msg_id = format!("msg_loop_{run_id}");
        tx.execute(
            "UPDATE messages
             SET pointer_state = 'delivery_stalled'
             WHERE id = ?1 AND pointer_state = 'pending'",
            params![msg_id],
        )?;
        tx.execute(
            "UPDATE messages
             SET pointer_state = 'delivery_stalled'
             WHERE id LIKE 'msg_loop_warn_' || ?1 || '_%'
               AND pointer_state = 'pending'",
            params![run_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Acknowledges the end notice of a loop for its caller terminal.
    /// Returns true when the message changed.
    pub fn ack_loop_notice(
        &self,
        run_id: &str,
        caller_terminal: &str,
        now_ms: i64,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let msg_id = format!("msg_loop_{run_id}");
        let changed = tx.execute(
            "UPDATE messages
             SET pointer_state = 'acknowledged', acknowledged_at_ms = ?3
             WHERE id = ?1 AND target_terminal = ?2
               AND pointer_state IN ('pending', 'delivered', 'delivery_stalled')",
            params![msg_id, caller_terminal, now_ms],
        )?;
        if changed > 0 {
            tx.execute(
                "UPDATE loop_runs
                 SET notify_state = 'acknowledged', updated_at_ms = ?2
                 WHERE run_id = ?1 AND notify_state != 'acknowledged'",
                params![run_id, now_ms],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn sync_loop_notify_state(&self, run_id: &str, now_ms: i64) -> Result<bool> {
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let msg_id = format!("msg_loop_{run_id}");
        let ptr_state: Option<String> = tx
            .query_row(
                "SELECT pointer_state FROM messages WHERE id = ?1",
                params![msg_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(ptr_state) = ptr_state else {
            tx.commit()?;
            return Ok(false);
        };
        let target_notify = match ptr_state.as_str() {
            "pending" => "pending",
            "delivered" => "delivered",
            "acknowledged" => "acknowledged",
            "delivery_stalled" => "undelivered",
            _ => {
                tx.commit()?;
                return Ok(false);
            }
        };
        let changed = tx.execute(
            "UPDATE loop_runs
             SET notify_state = ?2, updated_at_ms = ?3
             WHERE run_id = ?1 AND notify_state != ?2",
            params![run_id, target_notify, now_ms],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    fn map_infra_pause_row(r: &Row<'_>) -> rusqlite::Result<PauseLatch> {
        Ok(PauseLatch {
            scope: r.get(0)?,
            reason: r.get(1)?,
            provider: r.get(2)?,
            paused_at_ms: r.get(3)?,
            sample_run_id: r.get(4)?,
        })
    }

    /// Opens an infrastructure latch. Returns `true` only when this call created it, so the
    /// coordinator is notified once per activation instead of once per paused run.
    pub fn record_infra_pause(&self, pause: &PauseLatch) -> Result<bool> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let changed = conn.execute(
            "INSERT OR IGNORE INTO infra_pauses (scope, reason, provider, paused_at_ms, sample_run_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                pause.scope,
                pause.reason,
                pause.provider,
                pause.paused_at_ms,
                pause.sample_run_id,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn get_infra_pause(&self, scope: &str) -> Result<Option<PauseLatch>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let row = conn
            .query_row(
                "SELECT scope, reason, provider, paused_at_ms, sample_run_id
                 FROM infra_pauses WHERE scope = ?1",
                params![scope],
                Self::map_infra_pause_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_infra_pauses(&self) -> Result<Vec<PauseLatch>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT scope, reason, provider, paused_at_ms, sample_run_id
             FROM infra_pauses ORDER BY paused_at_ms ASC, scope ASC",
        )?;
        let rows = stmt
            .query_map([], Self::map_infra_pause_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn clear_infra_pause(&self, scope: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let changed = conn.execute("DELETE FROM infra_pauses WHERE scope = ?1", params![scope])?;
        Ok(changed > 0)
    }

    pub fn clear_infra_pauses(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        Ok(conn.execute("DELETE FROM infra_pauses", [])?)
    }

    fn map_campaign_row(r: &Row<'_>) -> rusqlite::Result<CampaignRecord> {
        let max_parallel: i64 = r.get(6)?;
        Ok(CampaignRecord {
            id: r.get(0)?,
            repo_root: r.get(1)?,
            feature: r.get(2)?,
            integration_branch: r.get(3)?,
            worktree_path: r.get(4)?,
            status: r.get(5)?,
            max_parallel: max_parallel.max(1) as u32,
            config_json: r.get(7)?,
            created_at_ms: r.get(8)?,
            updated_at_ms: r.get(9)?,
        })
    }

    const CAMPAIGN_COLUMNS: &'static str = "id, repo_root, feature, integration_branch, \
         worktree_path, status, max_parallel, config_json, created_at_ms, updated_at_ms";

    /// Inserts a campaign or replaces its mutable fields. `created_at_ms` is preserved for an
    /// existing campaign, which lets a resume overwrite status/config without losing history.
    pub fn upsert_campaign(&self, rec: &CampaignRecord) -> Result<CampaignRecord> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        conn.execute(
            "INSERT INTO campaigns (
                id, repo_root, feature, integration_branch, worktree_path, status,
                max_parallel, config_json, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                repo_root = excluded.repo_root,
                feature = excluded.feature,
                integration_branch = excluded.integration_branch,
                worktree_path = excluded.worktree_path,
                status = excluded.status,
                max_parallel = excluded.max_parallel,
                config_json = excluded.config_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                rec.id,
                rec.repo_root,
                rec.feature,
                rec.integration_branch,
                rec.worktree_path,
                rec.status,
                i64::from(rec.max_parallel.max(1)),
                rec.config_json,
                rec.created_at_ms,
                rec.updated_at_ms,
            ],
        )?;
        let query = format!(
            "SELECT {} FROM campaigns WHERE id = ?1",
            Self::CAMPAIGN_COLUMNS
        );
        let stored = conn.query_row(&query, params![rec.id], Self::map_campaign_row)?;
        Ok(stored)
    }

    pub fn create_campaign(&self, rec: &CampaignRecord) -> Result<CampaignRecord> {
        self.upsert_campaign(rec)
    }

    pub fn get_campaign(&self, id: &str) -> Result<Option<CampaignRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let query = format!(
            "SELECT {} FROM campaigns WHERE id = ?1",
            Self::CAMPAIGN_COLUMNS
        );
        let row = conn
            .query_row(&query, params![id], Self::map_campaign_row)
            .optional()?;
        Ok(row)
    }

    pub fn list_campaigns(&self) -> Result<Vec<CampaignRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let query = format!(
            "SELECT {} FROM campaigns ORDER BY created_at_ms ASC, id ASC",
            Self::CAMPAIGN_COLUMNS
        );
        let mut stmt = conn.prepare(&query)?;
        let rows = stmt
            .query_map([], Self::map_campaign_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn update_campaign(
        &self,
        id: &str,
        status: &str,
        max_parallel: Option<u32>,
        config_json: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<CampaignRecord>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        conn.execute(
            "UPDATE campaigns SET
                status = ?2,
                max_parallel = COALESCE(?3, max_parallel),
                config_json = COALESCE(?4, config_json),
                updated_at_ms = ?5
             WHERE id = ?1",
            params![
                id,
                status,
                max_parallel.map(|p| i64::from(p.max(1))),
                config_json,
                now_ms,
            ],
        )?;
        let query = format!(
            "SELECT {} FROM campaigns WHERE id = ?1",
            Self::CAMPAIGN_COLUMNS
        );
        let row = conn
            .query_row(&query, params![id], Self::map_campaign_row)
            .optional()?;
        Ok(row)
    }

    pub fn delete_campaign(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        Ok(conn.execute("DELETE FROM campaigns WHERE id = ?1", params![id])? > 0)
    }

    /// One aggregated notice per latch activation. The caller terminal is the one that
    /// registered the sample run; without a caller nobody can be woken, so this is a no-op.
    pub fn notify_infra_pause(
        &self,
        pause: &PauseLatch,
        caller_terminal: Option<&str>,
        caller_created_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<bool> {
        let Some(caller_terminal) = caller_terminal else {
            return Ok(false);
        };
        let slug: String = pause
            .scope
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let orch_run_id = format!("infra_pause_{slug}_{}", pause.paused_at_ms);
        let msg_id = format!("msg_infra_pause_{slug}_{}", pause.paused_at_ms);
        let title = format!("Infra pause {}", pause.scope);
        let body = format!(
            "Infraestrutura pausou a fila ({}): {}. Novos despachos estão suspensos; rode: {}",
            pause.scope,
            pause.reason,
            crate::loops::infra::RESUME_ALL_PAUSED
        );
        let mut conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO runs (
                id, title, coordinator_terminal, coordinator_created_ms, status, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 'completed', ?5, ?5)",
            params![
                orch_run_id,
                title,
                caller_terminal,
                caller_created_ms.unwrap_or(now_ms),
                now_ms,
            ],
        )?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO messages (
                id, run_id, task_id, dispatch_id, from_handle, to_handle, target_terminal,
                msg_type, outcome, body, pointer_state, pointer_terminal, delivery_attempts,
                next_retry_at_ms, delivered_at_ms, acknowledged_at_ms, created_at_ms
             ) VALUES (?1, ?2, NULL, NULL, 'loop:infra', ?3, ?3, 'status', 'PAUSED', ?4, 'pending', NULL, 0, NULL, NULL, NULL, ?5)",
            params![msg_id, orch_run_id, caller_terminal, body, now_ms],
        )?;
        tx.commit()?;
        Ok(inserted > 0)
    }

    fn map_ticket_row(r: &Row<'_>) -> rusqlite::Result<TicketRecord> {
        let status_str: String = r.get(4)?;
        let status = TicketStatus::from_str(&status_str).unwrap_or(TicketStatus::Ready);
        let blocked_by_json: String = r.get(5)?;
        let files_json: String = r.get(6)?;
        let gate_cmds_json: String = r.get(8)?;
        let domain_json: String = r.get(9)?;
        let last_cycle_i64: Option<i64> = r.get(15)?;
        Ok(TicketRecord {
            id: r.get(0)?,
            repo_root: r.get(1)?,
            feature: r.get(2)?,
            title: r.get(3)?,
            status,
            blocked_by: serde_json::from_str(&blocked_by_json).unwrap_or_default(),
            files: serde_json::from_str(&files_json).unwrap_or_default(),
            workflow: r.get(7)?,
            gate_cmds: serde_json::from_str(&gate_cmds_json).unwrap_or_default(),
            domain: serde_json::from_str(&domain_json).unwrap_or_default(),
            priority: r.get(10)?,
            source_path: r.get(11)?,
            content_hash: r.get(12)?,
            briefing_md: r.get(13)?,
            active_loop_run_id: r.get(14)?,
            last_cycle: last_cycle_i64.map(|c| c.max(0) as u32),
            last_stage: r.get(16)?,
            last_verdict: r.get(17)?,
            summary_md: r.get(18)?,
            worktree_path: r.get(19)?,
            created_at_ms: r.get(20)?,
            updated_at_ms: r.get(21)?,
        })
    }

    pub fn create_ticket(&self, ticket: &TicketRecord) -> Result<TicketRecord> {
        let conn = self.conn.lock().unwrap();
        let blocked_by_json = serde_json::to_string(&ticket.blocked_by)?;
        let files_json = serde_json::to_string(&ticket.files)?;
        let gate_cmds_json = serde_json::to_string(&ticket.gate_cmds)?;
        let domain_json = serde_json::to_string(&ticket.domain)?;
        conn.execute(
            "INSERT INTO tickets (
                id, repo_root, feature, title, status, blocked_by_json, files_json,
                workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                worktree_path, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22
             )",
            params![
                ticket.id,
                ticket.repo_root,
                ticket.feature,
                ticket.title,
                ticket.status.as_str(),
                blocked_by_json,
                files_json,
                ticket.workflow,
                gate_cmds_json,
                domain_json,
                ticket.priority,
                ticket.source_path,
                ticket.content_hash,
                ticket.briefing_md,
                ticket.active_loop_run_id,
                ticket.last_cycle.map(|c| c as i64),
                ticket.last_stage,
                ticket.last_verdict,
                ticket.summary_md,
                ticket.worktree_path,
                ticket.created_at_ms,
                ticket.updated_at_ms,
            ],
        )
        .with_context(|| format!("failed creating ticket '{}'", ticket.id))?;
        Ok(ticket.clone())
    }

    pub fn get_ticket(&self, id: &str) -> Result<Option<TicketRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, repo_root, feature, title, status, blocked_by_json, files_json,
                        workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                        active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                        worktree_path, created_at_ms, updated_at_ms
                 FROM tickets WHERE id = ?1",
                params![id],
                Self::map_ticket_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_ticket_by_source_path(&self, source_path: &str) -> Result<Option<TicketRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, repo_root, feature, title, status, blocked_by_json, files_json,
                        workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                        active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                        worktree_path, created_at_ms, updated_at_ms
                 FROM tickets WHERE source_path = ?1",
                params![source_path],
                Self::map_ticket_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_tickets(
        &self,
        repo_root: Option<&str>,
        feature: Option<&str>,
        status: Option<TicketStatus>,
    ) -> Result<Vec<TicketRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, repo_root, feature, title, status, blocked_by_json, files_json,
                    workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                    active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                    worktree_path, created_at_ms, updated_at_ms
             FROM tickets
             WHERE (?1 IS NULL OR repo_root = ?1)
               AND (?2 IS NULL OR feature = ?2)
               AND (?3 IS NULL OR status = ?3)
             ORDER BY feature ASC, id ASC",
        )?;
        let status_str = status.map(|s| s.as_str().to_string());
        let rows = stmt
            .query_map(
                params![repo_root, feature, status_str],
                Self::map_ticket_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn upsert_ticket_from_sync(&self, ticket: &TicketRecord) -> Result<TicketSyncAction> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id, repo_root, feature, title, status, blocked_by_json, files_json,
                        workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                        active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                        worktree_path, created_at_ms, updated_at_ms
                 FROM tickets WHERE id = ?1",
                params![ticket.id],
                Self::map_ticket_row,
            )
            .optional()?;

        let blocked_by_json = serde_json::to_string(&ticket.blocked_by)?;
        let files_json = serde_json::to_string(&ticket.files)?;
        let gate_cmds_json = serde_json::to_string(&ticket.gate_cmds)?;
        let domain_json = serde_json::to_string(&ticket.domain)?;

        let Some(prev) = existing else {
            tx.execute(
                "INSERT INTO tickets (
                    id, repo_root, feature, title, status, blocked_by_json, files_json,
                    workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                    active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                    worktree_path, created_at_ms, updated_at_ms
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                    ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17, ?18, ?19,
                    ?20, ?21, ?22
                 )",
                params![
                    ticket.id,
                    ticket.repo_root,
                    ticket.feature,
                    ticket.title,
                    ticket.status.as_str(),
                    blocked_by_json,
                    files_json,
                    ticket.workflow,
                    gate_cmds_json,
                    domain_json,
                    ticket.priority,
                    ticket.source_path,
                    ticket.content_hash,
                    ticket.briefing_md,
                    ticket.active_loop_run_id,
                    ticket.last_cycle.map(|c| c as i64),
                    ticket.last_stage,
                    ticket.last_verdict,
                    ticket.summary_md,
                    ticket.worktree_path,
                    ticket.created_at_ms,
                    ticket.updated_at_ms,
                ],
            )?;
            tx.commit()?;
            return Ok(TicketSyncAction::Created);
        };

        let target_status = if prev.status == TicketStatus::Running
            && prev.active_loop_run_id.is_some()
            && !ticket.status.is_terminal()
        {
            TicketStatus::Running
        } else {
            ticket.status
        };

        let unchanged = prev.repo_root == ticket.repo_root
            && prev.feature == ticket.feature
            && prev.title == ticket.title
            && prev.status == target_status
            && prev.blocked_by == ticket.blocked_by
            && prev.files == ticket.files
            && prev.workflow == ticket.workflow
            && prev.gate_cmds == ticket.gate_cmds
            && prev.domain == ticket.domain
            && prev.source_path == ticket.source_path
            && prev.content_hash == ticket.content_hash
            && prev.briefing_md == ticket.briefing_md;

        if unchanged {
            tx.commit()?;
            return Ok(TicketSyncAction::Unchanged);
        }

        // Preserve live execution fields (active_loop_run_id, last_cycle, last_stage,
        // last_verdict, summary_md, worktree_path).
        tx.execute(
            "UPDATE tickets
             SET repo_root = ?2, feature = ?3, title = ?4, status = ?5,
                 blocked_by_json = ?6, files_json = ?7, workflow = ?8,
                 gate_cmds_json = ?9, domain_json = ?10, source_path = ?11, content_hash = ?12,
                 briefing_md = ?13, updated_at_ms = ?14
             WHERE id = ?1",
            params![
                ticket.id,
                ticket.repo_root,
                ticket.feature,
                ticket.title,
                target_status.as_str(),
                blocked_by_json,
                files_json,
                ticket.workflow,
                gate_cmds_json,
                domain_json,
                ticket.source_path,
                ticket.content_hash,
                ticket.briefing_md,
                ticket.updated_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(TicketSyncAction::Updated)
    }

    pub fn update_ticket(
        &self,
        id: &str,
        patch: &TicketPatch,
        now_ms: i64,
    ) -> Result<TicketRecord> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut current = tx
            .query_row(
                "SELECT id, repo_root, feature, title, status, blocked_by_json, files_json,
                        workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                        active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                        worktree_path, created_at_ms, updated_at_ms
                 FROM tickets WHERE id = ?1",
                params![id],
                Self::map_ticket_row,
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("ticket '{}' not found", id))?;

        if let Some(ref title) = patch.title {
            current.title = title.clone();
        }
        if let Some(status) = patch.status {
            current.status = status;
        }
        if let Some(ref blocked_by) = patch.blocked_by {
            current.blocked_by = blocked_by.clone();
        }
        if let Some(ref files) = patch.files {
            current.files = files.clone();
        }
        if let Some(ref workflow) = patch.workflow {
            current.workflow = workflow.clone();
        }
        if let Some(ref gate_cmds) = patch.gate_cmds {
            current.gate_cmds = gate_cmds.clone();
        }
        if let Some(ref domain) = patch.domain {
            current.domain = domain.clone();
        }
        if let Some(ref priority) = patch.priority {
            current.priority = priority.clone();
        }
        if let Some(ref source_path) = patch.source_path {
            current.source_path = source_path.clone();
        }
        if let Some(ref content_hash) = patch.content_hash {
            current.content_hash = content_hash.clone();
        }
        if let Some(ref briefing_md) = patch.briefing_md {
            current.briefing_md = briefing_md.clone();
        }
        if let Some(ref active_loop_run_id) = patch.active_loop_run_id {
            current.active_loop_run_id = active_loop_run_id.clone();
        }
        if let Some(ref summary_md) = patch.summary_md {
            current.summary_md = summary_md.clone();
        }
        if let Some(ref worktree_path) = patch.worktree_path {
            current.worktree_path = worktree_path.clone();
        }
        current.updated_at_ms = now_ms;

        tx.execute(
            "UPDATE tickets
             SET title = ?2, status = ?3, blocked_by_json = ?4, files_json = ?5,
                 workflow = ?6, gate_cmds_json = ?7, domain_json = ?8, priority = ?9, source_path = ?10,
                 content_hash = ?11, briefing_md = ?12, active_loop_run_id = ?13,
                 summary_md = ?14, worktree_path = ?15, updated_at_ms = ?16
             WHERE id = ?1",
            params![
                current.id,
                current.title,
                current.status.as_str(),
                serde_json::to_string(&current.blocked_by)?,
                serde_json::to_string(&current.files)?,
                current.workflow,
                serde_json::to_string(&current.gate_cmds)?,
                serde_json::to_string(&current.domain)?,
                current.priority,
                current.source_path,
                current.content_hash,
                current.briefing_md,
                current.active_loop_run_id,
                current.summary_md,
                current.worktree_path,
                current.updated_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(current)
    }

    pub fn delete_ticket(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute("DELETE FROM tickets WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn link_ticket_loop(
        &self,
        ticket_id: &str,
        run_id: &str,
        worktree_path: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE tickets
             SET active_loop_run_id = ?2,
                 status = ?3,
                 worktree_path = COALESCE(?4, worktree_path),
                 updated_at_ms = ?5
             WHERE id = ?1",
            params![
                ticket_id,
                run_id,
                TicketStatus::Running.as_str(),
                worktree_path,
                now_ms
            ],
        )?;
        if changed == 0 {
            bail!(
                "ticket '{}' not found when linking loop '{}'",
                ticket_id,
                run_id
            );
        }
        Ok(())
    }

    /// Ticket currently linked to a loop run, if any (used for durable history).
    pub fn ticket_id_for_loop_run(&self, run_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("orch sqlite mutex poisoned");
        let id = conn
            .query_row(
                "SELECT id FROM tickets WHERE active_loop_run_id = ?1 LIMIT 1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    pub fn record_ticket_loop_final(
        &self,
        run_id: &str,
        cycle: u32,
        last_stage: Option<&str>,
        verdict: &str,
        mapped_status: TicketStatus,
        now_ms: i64,
    ) -> Result<Option<TicketRecord>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ticket_id: Option<String> = tx
            .query_row(
                "SELECT id FROM tickets WHERE active_loop_run_id = ?1 LIMIT 1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(ticket_id) = ticket_id else {
            tx.commit()?;
            return Ok(None);
        };
        // Monotonic status guard: a loop finishing after the ticket already reached a
        // terminal state must never regress it (merged/done/cancelled stay untouched).
        tx.execute(
            "UPDATE tickets
             SET last_cycle = ?2,
                 last_stage = ?3,
                 last_verdict = ?4,
                 status = CASE
                     WHEN status IN ('merged', 'done', 'cancelled') THEN status
                     ELSE ?5
                 END,
                 updated_at_ms = ?6
             WHERE id = ?1",
            params![
                ticket_id,
                cycle as i64,
                last_stage,
                verdict,
                mapped_status.as_str(),
                now_ms,
            ],
        )?;
        let updated = tx.query_row(
            "SELECT id, repo_root, feature, title, status, blocked_by_json, files_json,
                    workflow, gate_cmds_json, domain_json, priority, source_path, content_hash, briefing_md,
                    active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                    worktree_path, created_at_ms, updated_at_ms
             FROM tickets WHERE id = ?1",
            params![ticket_id],
            Self::map_ticket_row,
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    pub fn migrate_legacy_daily_tasks(&self, legacy_path: &Path, now_ms: i64) -> Result<usize> {
        {
            let conn = self.conn.lock().unwrap();
            let already: Option<String> = conn
                .query_row(
                    "SELECT value FROM kv_meta WHERE key = 'legacy_daily_tasks_migrated'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if already.is_some() {
                return Ok(0);
            }
        }

        let Some(legacy_store) = LegacyDailyTaskStore::load(legacy_path)? else {
            return Ok(0);
        };

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let already: Option<String> = tx
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'legacy_daily_tasks_migrated'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if already.is_some() {
            tx.commit()?;
            return Ok(0);
        }

        let mut migrated = 0usize;
        for task in legacy_store.tasks {
            let id = format!("legacy/{}", task.id);
            let feature = task.project.unwrap_or_else(|| "daily".to_string());
            let status = if task.done {
                TicketStatus::Done
            } else {
                TicketStatus::Ready
            };
            let priority = if task.priority.trim().is_empty() {
                "normal".to_string()
            } else {
                task.priority
            };
            let created_at_ms = (task.created_at as i64).saturating_mul(1000);
            let updated_at_ms = task
                .completed_at
                .map(|t| (t as i64).saturating_mul(1000))
                .unwrap_or(now_ms);
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO tickets (
                    id, repo_root, feature, title, status, blocked_by_json, files_json,
                    workflow, gate_cmds_json, priority, source_path, content_hash, briefing_md,
                    active_loop_run_id, last_cycle, last_stage, last_verdict, summary_md,
                    worktree_path, created_at_ms, updated_at_ms
                 ) VALUES (
                    ?1, '', ?2, ?3, ?4, '[]', '[]',
                    NULL, '[]', ?5, NULL, NULL, '',
                    NULL, NULL, NULL, NULL, NULL,
                    NULL, ?6, ?7
                 )",
                params![
                    id,
                    feature,
                    task.title,
                    status.as_str(),
                    priority,
                    created_at_ms,
                    updated_at_ms,
                ],
            )?;
            migrated += inserted;
        }

        tx.execute(
            "INSERT INTO kv_meta (key, value) VALUES ('legacy_daily_tasks_migrated', ?1)",
            params![now_ms.to_string()],
        )?;
        tx.commit()?;
        Ok(migrated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_run(run_id: &str, coord: &str) -> OrchRun {
        OrchRun {
            id: run_id.to_string(),
            title: format!("Run {run_id}"),
            coordinator_terminal: coord.to_string(),
            coordinator_created_ms: 1_000,
            status: RunStatus::Active,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    fn sample_task(run_id: &str, task_id: &str, deps: Vec<&str>) -> OrchTask {
        OrchTask {
            id: task_id.to_string(),
            run_id: run_id.to_string(),
            title: format!("Task {task_id}"),
            prompt: format!("Do {task_id}"),
            deps: deps.into_iter().map(String::from).collect(),
            failure_count: 0,
            status: TaskStatus::Pending,
            result_summary: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    fn sample_dispatch(
        disp_id: &str,
        run_id: &str,
        task_id: &str,
        parent: &str,
        assignee: &str,
        created_ms: i64,
    ) -> DispatchContext {
        DispatchContext {
            id: disp_id.to_string(),
            run_id: run_id.to_string(),
            task_id: task_id.to_string(),
            parent_terminal: parent.to_string(),
            assignee_terminal: assignee.to_string(),
            terminal_created_ms: created_ms,
            turn_at_dispatch: 0,
            agent_kind: "claude".to_string(),
            worktree_mode: "current".to_string(),
            worktree_path: None,
            depth: 1,
            status: DispatchStatus::Dispatched,
            idle_since_ms: None,
            blocked_since_ms: None,
            created_at_ms: 1_100,
            updated_at_ms: 1_100,
        }
    }

    #[test]
    fn test_composite_task_keys_across_runs_and_dag_promotion() {
        let store = OrchStore::open_in_memory().unwrap();
        store.create_run(&sample_run("run_1", "t1")).unwrap();
        store.create_run(&sample_run("run_2", "t1")).unwrap();

        // Reuse task_a across run_1 and run_2 via composite PRIMARY KEY (run_id, id)
        let t1_a = store
            .create_or_update_task(&sample_task("run_1", "task_a", vec![]))
            .unwrap();
        let t2_a = store
            .create_or_update_task(&sample_task("run_2", "task_a", vec![]))
            .unwrap();
        assert_eq!(t1_a.status, TaskStatus::Ready);
        assert_eq!(t2_a.status, TaskStatus::Ready);

        // Create dependent task_b -> task_a and task_c -> task_b in run_1
        let t1_b = store
            .create_or_update_task(&sample_task("run_1", "task_b", vec!["task_a"]))
            .unwrap();
        let t1_c = store
            .create_or_update_task(&sample_task("run_1", "task_c", vec!["task_b"]))
            .unwrap();
        assert_eq!(t1_b.status, TaskStatus::Pending);
        assert_eq!(t1_c.status, TaskStatus::Pending);

        // Dispatch task_a in run_1
        let disp_a = sample_dispatch("disp_1", "run_1", "task_a", "t1", "t2", 2_000);
        store.create_dispatch(&disp_a).unwrap();
        assert_eq!(
            store.get_task("run_1", "task_a").unwrap().unwrap().status,
            TaskStatus::Dispatched
        );

        // Complete task_a -> task_b promotes to Ready, task_c stays Pending
        store
            .record_worker_done("disp_1", "t2", 2_000, "succeeded", "Done A", 2_500)
            .unwrap();
        assert_eq!(
            store.get_task("run_1", "task_a").unwrap().unwrap().status,
            TaskStatus::Completed
        );
        assert_eq!(
            store.get_task("run_1", "task_b").unwrap().unwrap().status,
            TaskStatus::Ready
        );
        assert_eq!(
            store.get_task("run_1", "task_c").unwrap().unwrap().status,
            TaskStatus::Pending
        );
        // run_2's task_a is untouched
        assert_eq!(
            store.get_task("run_2", "task_a").unwrap().unwrap().status,
            TaskStatus::Ready
        );

        // If task_b fails, task_c transitions to Blocked
        let disp_b = sample_dispatch("disp_2", "run_1", "task_b", "t1", "t3", 3_000);
        store.create_dispatch(&disp_b).unwrap();
        store
            .record_worker_done("disp_2", "t3", 3_000, "failed", "Broken B", 3_500)
            .unwrap();
        assert_eq!(
            store.get_task("run_1", "task_b").unwrap().unwrap().status,
            TaskStatus::Failed
        );
        assert_eq!(
            store.get_task("run_1", "task_c").unwrap().unwrap().status,
            TaskStatus::Blocked
        );
    }

    #[test]
    fn test_attempt_fencing_rejects_mismatched_terminal_or_created_ms() {
        let store = OrchStore::open_in_memory().unwrap();
        store.create_run(&sample_run("run_1", "t1")).unwrap();
        store
            .create_or_update_task(&sample_task("run_1", "task_a", vec![]))
            .unwrap();
        store
            .create_dispatch(&sample_dispatch(
                "disp_1", "run_1", "task_a", "t1", "t2", 5_000,
            ))
            .unwrap();

        // Wrong terminal ID
        let err1 = store
            .record_worker_done("disp_1", "t9", 5_000, "succeeded", "spoof", 5_100)
            .unwrap_err();
        assert!(err1.to_string().contains("attempt fencing rejected"));

        // Same terminal ID (t2), but recycled with a newer created_ms
        let err2 = store
            .record_worker_done("disp_1", "t2", 9_999, "succeeded", "stale", 5_200)
            .unwrap_err();
        assert!(err2.to_string().contains("attempt fencing rejected"));

        // Exact match succeeds
        let msg = store
            .record_worker_done("disp_1", "t2", 5_000, "succeeded", "valid", 5_300)
            .unwrap();
        assert_eq!(msg.msg_type, MessageType::WorkerDone);
    }

    #[test]
    fn test_circuit_breaker_trips_at_three_failures() {
        let store = OrchStore::open_in_memory().unwrap();
        store.create_run(&sample_run("run_1", "t1")).unwrap();
        store
            .create_or_update_task(&sample_task("run_1", "task_a", vec![]))
            .unwrap();
        store
            .create_or_update_task(&sample_task("run_1", "task_b", vec!["task_a"]))
            .unwrap();

        for i in 1..=2 {
            let st = store
                .record_task_failure("run_1", "task_a", None, &format!("fail {i}"), 1_000 + i)
                .unwrap();
            assert_eq!(st, TaskStatus::Failed);
        }

        // 3rd failure trips circuit_broken
        let st3 = store
            .record_task_failure("run_1", "task_a", None, "fail 3", 2_000)
            .unwrap();
        assert_eq!(st3, TaskStatus::CircuitBroken);

        let task_a = store.get_task("run_1", "task_a").unwrap().unwrap();
        assert_eq!(task_a.failure_count, 3);
        assert_eq!(task_a.status, TaskStatus::CircuitBroken);

        // Dependent task_b is blocked
        let task_b = store.get_task("run_1", "task_b").unwrap().unwrap();
        assert_eq!(task_b.status, TaskStatus::Blocked);

        // Further dispatch attempts on task_a are rejected by circuit breaker
        let err = store
            .create_dispatch(&sample_dispatch(
                "disp_blocked",
                "run_1",
                "task_a",
                "t1",
                "t2",
                3_000,
            ))
            .unwrap_err();
        assert!(err.to_string().contains("circuit breaker tripped"));
    }

    #[test]
    fn test_deterministic_escalations_and_target_terminal_scoped_inbox() {
        let store = OrchStore::open_in_memory().unwrap();
        store.create_run(&sample_run("run_1", "t1")).unwrap();
        store
            .create_or_update_task(&sample_task("run_1", "task_a", vec![]))
            .unwrap();
        store
            .create_dispatch(&sample_dispatch(
                "disp_1", "run_1", "task_a", "t1", "t2", 2_000,
            ))
            .unwrap();

        // First blocked escalation on turn 1 inserts msg_block_disp_1_1
        let esc1 = store
            .record_blocked_escalation("disp_1", 1, Some("Allow bash?"), "[y/N]", 3_000)
            .unwrap();
        assert!(esc1.is_some());
        assert_eq!(esc1.unwrap().id, "msg_block_disp_1_1");
        assert!(store.has_message("msg_block_disp_1_1").unwrap());

        // Second call for same (dispatch_id, turn) is ignored via INSERT OR IGNORE
        let esc_dup = store
            .record_blocked_escalation("disp_1", 1, Some("Allow bash?"), "[y/N]", 3_500)
            .unwrap();
        assert!(esc_dup.is_none());

        // Turn-stop escalation transitions dispatch to NeedsReview
        let stop1 = store
            .record_turn_stop_escalation(
                "disp_1",
                1,
                "worker_returned_to_prompt_without_worker_done",
                "prompt$",
                4_000,
            )
            .unwrap();
        assert!(stop1.is_some());
        assert_eq!(stop1.unwrap().id, "msg_stop_disp_1_1");
        assert_eq!(
            store.get_dispatch("disp_1").unwrap().unwrap().status,
            DispatchStatus::NeedsReview
        );

        // Child t2 calling claim_inbox_messages for run_1 must NOT see or claim parent t1's messages
        let child_inbox = store
            .claim_inbox_messages("t2", Some("run_1"), false, 4_100)
            .unwrap();
        assert!(child_inbox.messages.is_empty());

        // Parent t1 sees both messages and acknowledges them
        let parent_inbox = store
            .claim_inbox_messages("t1", Some("run_1"), false, 4_200)
            .unwrap();
        assert_eq!(parent_inbox.messages.len(), 2);
        assert!(parent_inbox
            .messages
            .iter()
            .all(|m| m.pointer_state == PointerState::Acknowledged));

        // Subsequent check by t1 has 0 unacknowledged messages
        let parent_inbox_after = store
            .claim_inbox_messages("t1", Some("run_1"), false, 4_300)
            .unwrap();
        assert!(parent_inbox_after.messages.is_empty());
    }

    #[test]
    fn test_question_reply_and_pointer_lifecycle() {
        let store = OrchStore::open_in_memory().unwrap();
        store.create_run(&sample_run("run_1", "t1")).unwrap();
        store
            .create_or_update_task(&sample_task("run_1", "task_a", vec![]))
            .unwrap();
        store
            .create_dispatch(&sample_dispatch(
                "disp_1", "run_1", "task_a", "t1", "t2", 2_000,
            ))
            .unwrap();

        // Worker t2 asks a question
        let (q, q_msg) = store
            .record_question("disp_1", "t2", 2_000, "15m or 1h?", 2_100)
            .unwrap();
        assert_eq!(q.status, "open");
        assert_eq!(q_msg.target_terminal, "t1");
        assert!(store.has_open_question_for_dispatch("disp_1").unwrap());
        assert_eq!(
            store.get_dispatch("disp_1").unwrap().unwrap().status,
            DispatchStatus::WaitingForReply
        );

        // Pending pointer target for t1
        let targets = store.pending_pointer_targets(2_200).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].target_terminal, "t1");
        assert_eq!(targets[0].pending_count, 1);
        assert!(!targets[0].has_active_unexpired_pointer);

        // Mark pointer delivered
        store.mark_pointer_delivered("t1", "run_1", 2_300).unwrap();
        // Before 30s retry backoff expires, requeue does nothing
        assert_eq!(store.requeue_expired_pointers(10_000).unwrap(), 0);
        // After 30s retry backoff, requeues back to pending
        assert_eq!(store.requeue_expired_pointers(33_000).unwrap(), 1);

        // Parent t1 replies to question
        let (answered_q, reply_msg) = store.record_reply(&q.id, "Use 15m", 2, 34_000).unwrap();
        assert_eq!(answered_q.status, "answered");
        assert_eq!(reply_msg.target_terminal, "t2");
        let disp = store.get_dispatch("disp_1").unwrap().unwrap();
        assert_eq!(disp.status, DispatchStatus::Dispatched);
        assert_eq!(disp.turn_at_dispatch, 2);
    }

    #[test]
    fn test_coordinator_message_supersede_and_stop_lifecycle() {
        let store = OrchStore::open_in_memory().unwrap();
        store.create_run(&sample_run("run_1", "t1")).unwrap();
        store
            .create_or_update_task(&sample_task("run_1", "task_a", vec![]))
            .unwrap();
        store
            .create_dispatch(&sample_dispatch(
                "disp_1", "run_1", "task_a", "t1", "t2", 2_000,
            ))
            .unwrap();

        // Non-parent or wrong created_ms rejected
        let err_wrong_term = store
            .record_coordinator_message("disp_1", "t9", 1_000, "hi", true, 0, 2_100)
            .unwrap_err();
        assert!(err_wrong_term
            .to_string()
            .contains("attempt fencing rejected"));

        let err_wrong_ms = store
            .record_coordinator_message("disp_1", "t1", 9_999, "hi", true, 0, 2_150)
            .unwrap_err();
        assert!(err_wrong_ms
            .to_string()
            .contains("attempt fencing rejected"));

        // Immediate directive recorded as acknowledged
        let (msg1, st1) = store
            .record_coordinator_message("disp_1", "t1", 1_000, "Focus on tests", true, 1, 2_200)
            .unwrap();
        assert_eq!(msg1.msg_type, MessageType::Directive);
        assert_eq!(msg1.pointer_state, PointerState::Acknowledged);
        assert_eq!(msg1.target_terminal, "t2");
        assert_eq!(st1, DispatchStatus::Dispatched);

        // Deferred directive recorded as pending
        let (msg2, _) = store
            .record_coordinator_message("disp_1", "t1", 1_000, "Follow up", false, 1, 2_300)
            .unwrap();
        assert_eq!(msg2.pointer_state, PointerState::Pending);
        assert_eq!(store.list_messages_for_run("run_1").unwrap().len(), 2);

        // Open question cancelled when stopped, task restored to Ready without failure_count increment
        let (q, _) = store
            .record_question("disp_1", "t2", 2_000, "Which port?", 2_400)
            .unwrap();
        let (stopped_disp, stopped_task_st) = store.stop_dispatch("disp_1", 2_500).unwrap();
        assert_eq!(stopped_disp.status, DispatchStatus::Stopped);
        assert_eq!(stopped_task_st, TaskStatus::Ready);
        assert_eq!(
            store.get_question_thread(&q.id).unwrap().unwrap().status,
            "cancelled"
        );
        assert_eq!(
            store
                .get_task("run_1", "task_a")
                .unwrap()
                .unwrap()
                .failure_count,
            0
        );

        // Stopped dispatch cannot receive coordinator messages (suggests orch retry)
        let err_stopped = store
            .record_coordinator_message("disp_1", "t1", 1_000, "Too late", true, 1, 2_600)
            .unwrap_err();
        assert!(err_stopped.to_string().contains("orch retry"));

        // Supersede marks stopped dispatch as Superseded and rejects repeat supersede
        let sup = store.supersede_dispatch("disp_1", 2_700).unwrap();
        assert_eq!(sup.status, DispatchStatus::Superseded);
        assert!(store.supersede_dispatch("disp_1", 2_800).is_err());
    }

    #[test]
    fn tickets_crud_loop_binding_and_legacy_migration() {
        let store = OrchStore::open_in_memory().unwrap();
        let t = TicketRecord {
            id: "feat/01".to_string(),
            repo_root: "/repo".to_string(),
            feature: "feat".to_string(),
            title: "First ticket".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec!["src/a.rs".to_string()],
            workflow: Some("implement-gate-review".to_string()),
            gate_cmds: vec!["cargo test a".to_string()],
            domain: vec![],
            priority: "high".to_string(),
            source_path: Some("/repo/.loops/tickets/feat/01.md".to_string()),
            content_hash: Some("abc".to_string()),
            briefing_md: "Do A".to_string(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        store.create_ticket(&t).unwrap();
        let fetched = store.get_ticket("feat/01").unwrap().unwrap();
        assert_eq!(fetched.gate_cmds, vec!["cargo test a"]);

        store
            .link_ticket_loop("feat/01", "loop_r1", Some("/tmp/wt1"), 200)
            .unwrap();
        let updated = store
            .record_ticket_loop_final(
                "loop_r1",
                2,
                Some("review"),
                "PASS",
                TicketStatus::NeedsDecision,
                300,
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, TicketStatus::NeedsDecision);
        assert_eq!(updated.last_cycle, Some(2));
        assert_eq!(updated.last_stage.as_deref(), Some("review"));
        assert_eq!(updated.last_verdict.as_deref(), Some("PASS"));

        // One-time migration of daily_tasks.json
        let tmp = tempfile::tempdir().unwrap();
        let legacy_path = tmp.path().join("daily_tasks.json");
        assert_eq!(
            store.migrate_legacy_daily_tasks(&legacy_path, 400).unwrap(),
            0
        );

        std::fs::write(
            &legacy_path,
            r#"{"version":1,"next_id":3,"tasks":[{"id":"t-1","title":"Review PR","project":"infra","priority":"high","done":false,"created_at":10},{"id":"t-2","title":"Old done","done":true,"created_at":5,"completed_at":9}]}"#,
        )
        .unwrap();
        assert_eq!(
            store.migrate_legacy_daily_tasks(&legacy_path, 500).unwrap(),
            2
        );
        // Second call is a no-op
        assert_eq!(
            store.migrate_legacy_daily_tasks(&legacy_path, 600).unwrap(),
            0
        );

        let leg1 = store.get_ticket("legacy/t-1").unwrap().unwrap();
        assert_eq!(leg1.feature, "infra");
        assert_eq!(leg1.status, TicketStatus::Ready);
        let leg2 = store.get_ticket("legacy/t-2").unwrap().unwrap();
        assert_eq!(leg2.feature, "daily");
        assert_eq!(leg2.status, TicketStatus::Done);
    }

    #[test]
    fn record_ticket_loop_final_never_regresses_terminal_status() {
        let store = OrchStore::open_in_memory().unwrap();
        let ticket = TicketRecord {
            id: "feat/02".to_string(),
            repo_root: "/repo".to_string(),
            feature: "feat".to_string(),
            title: "Already merged".to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec![],
            workflow: Some("worker-reviewer".to_string()),
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        store.create_ticket(&ticket).unwrap();
        store
            .link_ticket_loop("feat/02", "loop_r2", None, 200)
            .unwrap();
        // The ticket reaches a terminal state while the loop is still linked (e.g. merge).
        store
            .update_ticket(
                "feat/02",
                &TicketPatch {
                    status: Some(TicketStatus::Merged),
                    ..Default::default()
                },
                250,
            )
            .unwrap();

        for mapped in [
            TicketStatus::NeedsDecision,
            TicketStatus::Failed,
            TicketStatus::Ready,
        ] {
            let updated = store
                .record_ticket_loop_final("loop_r2", 3, Some("review"), "RETRY", mapped, 300)
                .unwrap()
                .unwrap();
            assert_eq!(updated.status, TicketStatus::Merged);
            assert_eq!(updated.last_cycle, Some(3));
            assert_eq!(updated.last_verdict.as_deref(), Some("RETRY"));
        }

        // A terminal ticket reached through the generic patch path stays terminal too.
        store
            .update_ticket(
                "feat/02",
                &TicketPatch {
                    status: Some(TicketStatus::Cancelled),
                    ..Default::default()
                },
                400,
            )
            .unwrap();
        let updated = store
            .record_ticket_loop_final(
                "loop_r2",
                4,
                Some("gate"),
                "FAIL",
                TicketStatus::Failed,
                500,
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, TicketStatus::Cancelled);
    }

    #[test]
    fn infra_pauses_latch_is_idempotent_listable_and_clearable() {
        let store = OrchStore::open_in_memory().unwrap();
        let pause = PauseLatch {
            scope: "global".to_string(),
            reason: "ENOSPC: no space left on device".to_string(),
            provider: None,
            paused_at_ms: 1_000,
            sample_run_id: Some("run-a".to_string()),
        };

        assert!(store.record_infra_pause(&pause).unwrap());
        assert!(!store.record_infra_pause(&pause).unwrap());
        let listed = store.list_infra_pauses().unwrap();
        assert_eq!(listed, vec![pause.clone()]);
        assert_eq!(store.get_infra_pause("global").unwrap(), Some(pause));

        let provider = PauseLatch {
            scope: "provider:claude".to_string(),
            reason: "OAuth token revoked".to_string(),
            provider: Some("claude".to_string()),
            paused_at_ms: 2_000,
            sample_run_id: Some("run-b".to_string()),
        };
        assert!(store.record_infra_pause(&provider).unwrap());
        assert_eq!(store.list_infra_pauses().unwrap().len(), 2);

        assert!(store.clear_infra_pause("global").unwrap());
        assert!(!store.clear_infra_pause("global").unwrap());
        assert_eq!(store.list_infra_pauses().unwrap(), vec![provider]);
        assert_eq!(store.clear_infra_pauses().unwrap(), 1);
        assert!(store.list_infra_pauses().unwrap().is_empty());
    }

    #[test]
    fn campaign_rows_persist_status_and_config_across_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("orch.db");
        let rec = CampaignRecord {
            id: "camp-1".to_string(),
            repo_root: "/repo".to_string(),
            feature: "general".to_string(),
            integration_branch: "integration/camp-1".to_string(),
            worktree_path: "/repo/.loops/campaigns/camp-1".to_string(),
            status: "running".to_string(),
            max_parallel: 2,
            config_json: "{\"feature\":\"general\"}".to_string(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        {
            let store = OrchStore::open(&path).unwrap();
            let stored = store.upsert_campaign(&rec).unwrap();
            assert_eq!(stored, rec);
            assert_eq!(store.list_campaigns().unwrap(), vec![rec.clone()]);
            store
                .update_campaign(
                    "camp-1",
                    "paused",
                    Some(3),
                    Some("{\"last_summary\":\"pausada\"}"),
                    2_000,
                )
                .unwrap();
        }

        let reopened = OrchStore::open(&path).unwrap();
        let loaded = reopened.get_campaign("camp-1").unwrap().unwrap();
        assert_eq!(loaded.status, "paused");
        assert_eq!(loaded.max_parallel, 3);
        assert_eq!(loaded.created_at_ms, 1_000);
        assert_eq!(loaded.updated_at_ms, 2_000);
        assert_eq!(loaded.config_json, "{\"last_summary\":\"pausada\"}");

        // Upserting again preserves the original creation stamp.
        let mut resumed = loaded.clone();
        resumed.status = "running".to_string();
        resumed.created_at_ms = 9_999;
        resumed.updated_at_ms = 3_000;
        reopened.upsert_campaign(&resumed).unwrap();
        let loaded = reopened.get_campaign("camp-1").unwrap().unwrap();
        assert_eq!(loaded.status, "running");
        assert_eq!(loaded.created_at_ms, 1_000);
        assert!(reopened.delete_campaign("camp-1").unwrap());
        assert!(reopened.get_campaign("camp-1").unwrap().is_none());
    }

    #[test]
    fn infra_pause_notice_is_aggregated_once_per_latch_activation() {
        let store = OrchStore::open_in_memory().unwrap();
        let pause = PauseLatch {
            scope: "provider:claude".to_string(),
            reason: "OAuth token revoked".to_string(),
            provider: Some("claude".to_string()),
            paused_at_ms: 1_000,
            sample_run_id: Some("run-a".to_string()),
        };
        assert!(store.record_infra_pause(&pause).unwrap());
        assert!(store
            .notify_infra_pause(&pause, Some("t1"), Some(10), 1_100)
            .unwrap());
        // A second paused run in the same scope does not fire the notification again.
        assert!(!store
            .notify_infra_pause(&pause, Some("t1"), Some(10), 1_200)
            .unwrap());
        let msgs = store
            .list_messages_for_run("infra_pause_provider_claude_1000")
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].target_terminal, "t1");
        assert!(msgs[0].body.contains("tchelvis loop resume --all-paused"));
        // Without a caller there is nowhere to deliver the notice.
        assert!(!store.notify_infra_pause(&pause, None, None, 1_300).unwrap());
    }

    #[test]
    fn record_loop_final_accepts_paused_runs() {
        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop("paused-1", "/repo/.loops/runs/paused-1"))
            .unwrap();
        assert!(store
            .record_loop_final("paused-1", "PAUSED", 2_000)
            .unwrap()
            .is_none());
        let rec = store.get_loop("paused-1").unwrap().unwrap();
        assert_eq!(rec.status, "PAUSED");
        assert_eq!(rec.notify_state, "none");

        // Even with a caller terminal, a paused run waits for the aggregated infra notice instead
        // of sending one per-run message that would defeat aggregation.
        let mut called = sample_loop("paused-2", "/repo/.loops/runs/paused-2");
        called.caller_terminal = Some("tty-a".to_string());
        called.caller_created_ms = Some(1_000);
        store.register_loop(&called).unwrap();
        assert!(store
            .record_loop_final("paused-2", "PAUSED", 2_000)
            .unwrap()
            .is_none());
        let rec = store.get_loop("paused-2").unwrap().unwrap();
        assert_eq!(rec.status, "PAUSED");
        assert_eq!(rec.notify_state, "none");
        assert!(store
            .list_messages_for_run("loop_paused-2")
            .unwrap()
            .is_empty());

        store
            .register_loop(&sample_loop("child-1", "/repo/.loops/runs/child-1"))
            .unwrap();
        store
            .set_loop_resumed_from("child-1", "paused-1", 2_100)
            .unwrap();
        assert!(store.is_loop_resumed("paused-1").unwrap());
        assert!(!store.is_loop_resumed("paused-1-not").unwrap());
    }

    fn sample_loop(run_id: &str, dir: &str) -> LoopRunRecord {
        LoopRunRecord {
            run_id: run_id.to_string(),
            dir: dir.to_string(),
            workflow: "worker-reviewer".to_string(),
            status: "RUNNING".to_string(),
            caller_terminal: None,
            caller_created_ms: None,
            engine_pid: None,
            engine_start_ticks: None,
            orch_run_id: None,
            notify_state: "none".to_string(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    #[test]
    fn record_loop_warning_creates_active_run_bypasses_grace_skips_requeue_and_acks_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrchStore::open_in_memory().unwrap();
        let mut rec = sample_loop("warn-run", tmp.path().to_str().unwrap());
        rec.caller_terminal = Some("t1".to_string());
        rec.caller_created_ms = Some(1_000);
        store.register_loop(&rec).unwrap();

        let msg_id = "msg_loop_warn_warn-run_2000";
        assert!(store
            .record_loop_warning("warn-run", msg_id, "t1", "etapa silenciosa", 10_000)
            .unwrap());
        assert!(!store
            .record_loop_warning("warn-run", msg_id, "t1", "etapa silenciosa", 10_001)
            .unwrap());

        let run = store.get_run("loop_warn-run").unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Active);
        assert_eq!(
            store.get_loop("warn-run").unwrap().unwrap().notify_state,
            "none"
        );

        // Warnings bypass the 30s end-notice grace even immediately after creation.
        let targets = store.pending_pointer_targets(10_002).unwrap();
        let target = targets
            .iter()
            .find(|t| t.run_id == "loop_warn-run")
            .expect("warning is immediately visible");
        assert_eq!(target.pending_count, 1);
        assert_eq!(target.oldest_pending_created_ms, 10_000);

        // After the first delivery the warning is not requeued nor stalled again.
        assert_eq!(
            store
                .mark_pointer_delivered("t1", "loop_warn-run", 10_100)
                .unwrap(),
            1
        );
        let (requeued, stalled) = store
            .requeue_expired_pointers_detailed(10_100 + 60_000)
            .unwrap();
        assert_eq!(requeued, 0);
        assert_eq!(stalled, 0);
        let msgs = store.list_messages_for_run("loop_warn-run").unwrap();
        assert_eq!(msgs[0].pointer_state, PointerState::Delivered);

        // Wrong terminal acks nothing; the caller auto-cancels only warning messages.
        assert_eq!(
            store
                .ack_loop_warnings("warn-run", Some("t9"), 20_000)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .ack_loop_warnings("warn-run", Some("t1"), 20_001)
                .unwrap(),
            1
        );
        let msgs = store.list_messages_for_run("loop_warn-run").unwrap();
        assert_eq!(msgs[0].pointer_state, PointerState::Acknowledged);
        assert_eq!(
            store.get_loop("warn-run").unwrap().unwrap().notify_state,
            "none"
        );

        // Another warning is auto-acked when the run finishes, and `runs` becomes completed;
        // the final notice (`msg_loop_<run_id>`) is not touched by warning acking.
        assert!(store
            .record_loop_warning(
                "warn-run",
                "msg_loop_warn_warn-run_hb_2000",
                "t1",
                "heartbeat congelado",
                20_002,
            )
            .unwrap());
        let final_msg = store
            .record_loop_final("warn-run", "PASS", 30_000)
            .unwrap()
            .expect("final notice");
        assert_eq!(final_msg.id, "msg_loop_warn-run");
        assert_eq!(final_msg.pointer_state, PointerState::Pending);
        assert_eq!(
            store.get_run("loop_warn-run").unwrap().unwrap().status,
            RunStatus::Completed
        );
        let msgs = store.list_messages_for_run("loop_warn-run").unwrap();
        let hb_warn = msgs
            .iter()
            .find(|m| m.id == "msg_loop_warn_warn-run_hb_2000")
            .unwrap();
        assert_eq!(hb_warn.pointer_state, PointerState::Acknowledged);
        let final_stored = msgs.iter().find(|m| m.id == "msg_loop_warn-run").unwrap();
        assert_eq!(final_stored.pointer_state, PointerState::Pending);
    }

    #[test]
    fn mark_loop_undelivered_stalls_pending_warnings_too() {
        let store = OrchStore::open_in_memory().unwrap();
        let mut rec = sample_loop("warn-stall", "/tmp/warn-stall");
        rec.caller_terminal = Some("t1".to_string());
        rec.caller_created_ms = Some(1_000);
        rec.notify_state = "pending".to_string();
        store.register_loop(&rec).unwrap();
        store
            .record_loop_warning(
                "warn-stall",
                "msg_loop_warn_warn-stall_1000",
                "t1",
                "silencioso",
                2_000,
            )
            .unwrap();
        store
            .record_loop_final("warn-stall", "PASS", 3_000)
            .unwrap();
        // Re-create a pending warning after final to exercise the undelivered path directly.
        store
            .record_loop_warning(
                "warn-stall",
                "msg_loop_warn_warn-stall_2000",
                "t1",
                "silencioso 2",
                4_000,
            )
            .unwrap();
        assert!(store.mark_loop_undelivered("warn-stall", 5_000).unwrap());
        let msgs = store.list_messages_for_run("loop_warn-stall").unwrap();
        let pending_warn = msgs
            .iter()
            .find(|m| m.id == "msg_loop_warn_warn-stall_2000")
            .unwrap();
        assert_eq!(pending_warn.pointer_state, PointerState::DeliveryStalled);
    }

    #[test]
    fn loop_history_schema_migrates_old_db_additively_and_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("orch.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE loop_runs (
                    run_id TEXT PRIMARY KEY,
                    dir TEXT NOT NULL,
                    workflow TEXT NOT NULL,
                    status TEXT NOT NULL,
                    caller_terminal TEXT,
                    caller_created_ms INTEGER,
                    engine_pid INTEGER,
                    engine_start_ticks INTEGER,
                    orch_run_id TEXT,
                    notify_state TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                INSERT INTO loop_runs VALUES (
                    '20261201-120000-abcd', '/repo/.loops/runs/20261201-120000-abcd',
                    'worker-reviewer', 'PASS', NULL, NULL, NULL, NULL, NULL, 'none', 5, 6
                );",
            )
            .unwrap();
        }

        let store = OrchStore::open(&path).unwrap();
        let rec = store
            .get_loop("20261201-120000-abcd")
            .unwrap()
            .expect("old row survives migration");
        assert_eq!(rec.status, "PASS");
        assert_eq!(rec.created_at_ms, 5);

        let history = store
            .get_loop_run_history("20261201-120000-abcd")
            .unwrap()
            .expect("history view reads the old row");
        assert_eq!(history.workflow, "worker-reviewer");
        assert_eq!(history.status, "PASS");
        assert!(history.files.is_empty());
        assert_eq!(history.started_at_ms, None);

        let cols: BTreeSet<String> = {
            let conn = store.conn.lock().unwrap();
            let mut stmt = conn.prepare("PRAGMA table_info(loop_runs)").unwrap();
            stmt.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<BTreeSet<_>>>()
                .unwrap()
        };
        for col in [
            "project_root",
            "campaign_id",
            "ticket_id",
            "failure_kind",
            "summary",
            "files_json",
            "started_at_ms",
            "cleaned_at_ms",
        ] {
            assert!(cols.contains(col), "missing migrated column {col}");
        }
        {
            let conn = store.conn.lock().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'loop_stage_executions'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1);
        }
        drop(store);

        // Re-opening runs the additive migration again without failing or duplicating data.
        let reopened = OrchStore::open(&path).unwrap();
        assert_eq!(
            reopened
                .list_loops()
                .unwrap()
                .iter()
                .filter(|r| r.run_id == "20261201-120000-abcd")
                .count(),
            1
        );
    }

    #[test]
    fn structured_history_stage_executions_clean_and_purge_roundtrip() {
        let store = OrchStore::open_in_memory().unwrap();
        let run_id = "20261201-130000-hst1";
        store
            .register_loop(&sample_loop(
                run_id,
                "/repo/.loops/runs/20261201-130000-hst1",
            ))
            .unwrap();

        let history = LoopRunHistoryRecord {
            run_id: run_id.to_string(),
            project_root: Some("/repo".to_string()),
            campaign_id: Some("campaign-a".to_string()),
            ticket_id: Some("feat/01".to_string()),
            workflow: "worker-reviewer".to_string(),
            status: "PASS".to_string(),
            failure_kind: None,
            reason: Some("gate ok".to_string()),
            summary: Some("Everything verified cleanly".to_string()),
            branch: Some("loop/worker-reviewer-20261201-130000-hst1".to_string()),
            commit_sha: Some("deadbeef".to_string()),
            current_cycle: 2,
            max_cycles: 3,
            files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
            resumed_from: None,
            execution_mode: Some("interactive".to_string()),
            started_at_ms: Some(1_000),
            finished_at_ms: Some(2_500),
            duration_ms: 1_500,
            rework_json: Some(
                r#"{"command_stage_reruns":2,"cache_hits":3,"cache_misses":1,"cold_builds":0,"cycle_retries":1,"resume_chain_depth":2}"#
                    .to_string(),
            ),
            cleaned_at_ms: None,
        };
        store.record_loop_run_history(&history).unwrap();
        let loaded = store.get_loop_run_history(run_id).unwrap().unwrap();
        assert_eq!(loaded, history);

        let executions = vec![
            LoopStageExecutionRecord {
                run_id: run_id.to_string(),
                seq: 0,
                cycle: 1,
                gate_retry: None,
                stage_id: "implement".to_string(),
                role: "worker".to_string(),
                provider: Some("claude".to_string()),
                model: Some("sonnet".to_string()),
                outcome: "OK".to_string(),
                verdict: None,
                stop_kind: None,
                fallback_from: None,
                escalated_from_cycle: None,
                turns: Some(2),
                input_tokens: Some(100),
                output_tokens: Some(40),
                cache_read_tokens: Some(20),
                cost_usd: Some(0.01),
                duration_ms: 500,
                started_at_ms: 1_100,
                finished_at_ms: Some(1_600),
                failure_kind: None,
            },
            LoopStageExecutionRecord {
                run_id: run_id.to_string(),
                seq: 1,
                cycle: 1,
                gate_retry: Some(1),
                stage_id: "review".to_string(),
                role: "reviewer".to_string(),
                provider: Some("agy".to_string()),
                model: Some("gemini-test".to_string()),
                outcome: "OK".to_string(),
                verdict: Some("PASS".to_string()),
                stop_kind: None,
                fallback_from: None,
                escalated_from_cycle: None,
                turns: Some(1),
                input_tokens: Some(50),
                output_tokens: Some(20),
                cache_read_tokens: Some(5),
                cost_usd: None,
                duration_ms: 700,
                started_at_ms: 1_700,
                finished_at_ms: Some(2_400),
                failure_kind: None,
            },
        ];
        store
            .replace_loop_stage_executions(run_id, &executions)
            .unwrap();
        assert_eq!(
            store.list_loop_stage_executions(run_id).unwrap(),
            executions
        );

        // Replacing is idempotent: no duplicated seq rows.
        store
            .replace_loop_stage_executions(run_id, &executions[..1])
            .unwrap();
        assert_eq!(store.list_loop_stage_executions(run_id).unwrap().len(), 1);

        store.mark_loop_cleaned(run_id, 9_000).unwrap();
        let cleaned = store.get_loop_run_history(run_id).unwrap().unwrap();
        assert_eq!(cleaned.cleaned_at_ms, Some(9_000));
        assert_eq!(
            cleaned.summary.as_deref(),
            Some("Everything verified cleanly")
        );

        store.purge_loop_run(run_id).unwrap();
        assert!(store.get_loop_run_history(run_id).unwrap().is_none());
        assert!(store.list_loop_stage_executions(run_id).unwrap().is_empty());
    }

    #[test]
    fn stored_history_text_is_redacted_for_known_secret_patterns() {
        let store = OrchStore::open_in_memory().unwrap();
        let secret = "ghp_abcdefghijklmnop1234";
        let mut rec = LoopRunHistoryRecord::empty("run-secret");
        rec.workflow = "worker-reviewer".to_string();
        rec.status = "ERROR".to_string();
        rec.reason = Some(format!("request failed with token {secret}"));
        rec.summary = Some(format!("failed using {secret}"));
        rec.files = vec![format!("/tmp/{secret}/file.rs")];
        rec.started_at_ms = Some(1_000);
        rec.finished_at_ms = Some(2_000);
        store.record_loop_run_history(&rec).unwrap();

        let loaded = store.get_loop_run_history("run-secret").unwrap().unwrap();
        let text = format!(
            "{} {} {:?}",
            loaded.reason.unwrap_or_default(),
            loaded.summary.unwrap_or_default(),
            loaded.files
        );
        assert!(!text.contains(secret), "secret leaked into orch.db: {text}");
        assert!(text.contains("[REDACTED]"));

        let stage = LoopStageExecutionRecord {
            run_id: "run-secret".to_string(),
            seq: 0,
            cycle: 1,
            gate_retry: None,
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some("claude".to_string()),
            model: Some(format!("model-{secret}")),
            outcome: "ERROR".to_string(),
            verdict: None,
            stop_kind: None,
            fallback_from: Some(format!("fallback-{secret}")),
            escalated_from_cycle: None,
            turns: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cost_usd: None,
            duration_ms: 1,
            started_at_ms: 1,
            finished_at_ms: None,
            failure_kind: None,
        };
        store
            .replace_loop_stage_executions("run-secret", &[stage])
            .unwrap();
        let stages = store.list_loop_stage_executions("run-secret").unwrap();
        let stage_text = format!(
            "{} {}",
            stages[0].model.as_deref().unwrap_or(""),
            stages[0].fallback_from.as_deref().unwrap_or("")
        );
        assert!(
            !stage_text.contains(secret),
            "secret leaked into stage: {stage_text}"
        );
        assert!(stage_text.contains("[REDACTED]"));
    }
}
