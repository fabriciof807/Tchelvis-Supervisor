use crate::herdr::FleetTracker;
use crate::loops::config::DEFAULT_WARN_STALL_SECS;
use crate::loops::live_watch::load_watch_config;
use crate::loops::state::{load_state, save_state, RunState, RunStatus};
use crate::loops::workflow::effective_warn_stall_secs;
use crate::orch::store::{LoopRunRecord, OrchStore};
use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub trait ProcTable: Send + Sync {
    fn is_alive(&self, pid: u32, expected_start_ticks: Option<u64>) -> bool;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxProcTable;

fn read_proc_state_and_start_ticks(pid: u32) -> Option<(char, u64)> {
    if pid == 0 {
        return None;
    }
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = raw.rfind(')')?;
    let fields: Vec<&str> = raw.get(rparen + 1..)?.split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0].chars().next()?;
    let start_ticks = fields[19].parse::<u64>().ok()?;
    Some((state, start_ticks))
}

impl ProcTable for LinuxProcTable {
    fn is_alive(&self, pid: u32, expected_start_ticks: Option<u64>) -> bool {
        let Some((state, start_ticks)) = read_proc_state_and_start_ticks(pid) else {
            return false;
        };
        if state == 'Z' || state == 'X' {
            return false;
        }
        expected_start_ticks.is_none_or(|exp| exp == start_ticks)
    }
}

pub fn current_process_identity() -> (u32, Option<u64>) {
    let pid = std::process::id();
    let ticks = read_proc_state_and_start_ticks(pid).map(|(_, t)| t);
    (pid, ticks)
}

fn caller_is_alive_for_delivery(tracker: &FleetTracker, rec: &LoopRunRecord) -> bool {
    let (Some(terminal), Some(expected_ms)) =
        (rec.caller_terminal.as_deref(), rec.caller_created_ms)
    else {
        return false;
    };
    let Some(term) = tracker.terminals.get(terminal) else {
        return false;
    };
    if term.is_finished() {
        return false;
    }
    term.created_ms == Some(expected_ms)
}

/// How long a registered loop may take to report its engine process.
pub const ENGINE_START_GRACE_MS: i64 = 60_000;

/// How long a frozen engine heartbeat must remain unchanged (in daemon monotonic time)
/// before a non-destructive heartbeat-stall warning is emitted.
pub const HEARTBEAT_STALL_SECS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatObservation {
    pub changed: bool,
    pub stalled: bool,
}

/// Monotonic per-run heartbeat tracker kept by the daemon across watch ticks.
///
/// Wall-clock jumps (sleep/suspend) cannot fake a frozen heartbeat because elapsed time is
/// measured with `Instant`; a single observation never warns, keeping
/// `live_engine_with_old_heartbeat_is_not_killed` intact.
#[derive(Debug, Default)]
pub struct HeartbeatStallTracker {
    seen: HashMap<String, (i64, Instant)>,
}

impl HeartbeatStallTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe_at(
        &mut self,
        run_id: &str,
        heartbeat_at_ms: i64,
        mono_now: Instant,
    ) -> HeartbeatObservation {
        match self.seen.get(run_id).copied() {
            Some((last_hb, first_seen)) if last_hb == heartbeat_at_ms => {
                let elapsed = mono_now.saturating_duration_since(first_seen);
                HeartbeatObservation {
                    changed: false,
                    stalled: elapsed >= Duration::from_secs(HEARTBEAT_STALL_SECS),
                }
            }
            _ => {
                self.seen
                    .insert(run_id.to_string(), (heartbeat_at_ms, mono_now));
                HeartbeatObservation {
                    changed: true,
                    stalled: false,
                }
            }
        }
    }

    pub fn clear(&mut self, run_id: &str) {
        self.seen.remove(run_id);
    }

    pub fn is_tracking(&self, run_id: &str) -> bool {
        self.seen.contains_key(run_id)
    }
}

pub fn watch_loops(
    store: &OrchStore,
    tracker: &FleetTracker,
    procs: &dyn ProcTable,
    now_ms: i64,
) -> Result<usize> {
    let mut heartbeat_tracker = HeartbeatStallTracker::new();
    watch_loops_with_tracker(store, tracker, procs, now_ms, &mut heartbeat_tracker)
}

pub fn watch_loops_with_tracker(
    store: &OrchStore,
    tracker: &FleetTracker,
    procs: &dyn ProcTable,
    now_ms: i64,
    heartbeat_tracker: &mut HeartbeatStallTracker,
) -> Result<usize> {
    watch_loops_with_tracker_at(
        store,
        tracker,
        procs,
        now_ms,
        heartbeat_tracker,
        Instant::now(),
    )
}

pub fn watch_loops_with_tracker_at(
    store: &OrchStore,
    tracker: &FleetTracker,
    procs: &dyn ProcTable,
    now_ms: i64,
    heartbeat_tracker: &mut HeartbeatStallTracker,
    mono_now: Instant,
) -> Result<usize> {
    let mut updates = 0usize;
    for rec in store.list_watchable_loops()? {
        let run_id = rec.run_id.clone();
        // One loop that cannot be updated must not keep the others from being noticed.
        match watch_one(
            store,
            tracker,
            procs,
            rec,
            now_ms,
            heartbeat_tracker,
            mono_now,
        ) {
            Ok(n) => updates += n,
            Err(err) => tracing::warn!(run = %run_id, "loop watch failed: {err:#}"),
        }
    }
    Ok(updates)
}

fn final_status(dir: &Path) -> Option<RunStatus> {
    load_state(dir)
        .ok()
        .map(|st| st.status)
        .filter(RunStatus::is_final)
}

/// The final status to record for a loop still marked as running, if it ended.
fn ended_status(rec: &LoopRunRecord, procs: &dyn ProcTable, now_ms: i64) -> Option<RunStatus> {
    let dir = PathBuf::from(&rec.dir);
    if let Some(status) = final_status(&dir) {
        return Some(status);
    }
    let engine = rec
        .engine_pid
        .map(|pid| (pid, rec.engine_start_ticks))
        .or_else(|| {
            let st = load_state(&dir).ok()?;
            Some((st.engine_pid?, st.engine_start_ticks))
        });
    let dead = match engine {
        Some((pid, ticks)) => !procs.is_alive(pid, ticks),
        None => now_ms.saturating_sub(rec.created_at_ms) > ENGINE_START_GRACE_MS,
    };
    if !dead {
        return None;
    }
    // The engine may have saved its result and exited between the two checks. It is gone now, so
    // nothing else writes the state from here on.
    if let Some(status) = final_status(&dir) {
        return Some(status);
    }
    if let Ok(mut st) = load_state(&dir) {
        st.status = RunStatus::Error;
        st.reason = Some("ENGINE_DIED".to_string());
        if st.summary.trim().is_empty() {
            st.summary = "ENGINE_DIED".to_string();
        }
        st.active_stage = None;
        st.finished_at_ms = Some(now_ms);
        if let Err(err) = save_state(&dir, &st) {
            tracing::warn!(run = %rec.run_id, "could not mark the loop state as dead: {err:#}");
        }
    }
    Some(RunStatus::Error)
}

/// Reconciles a `RUNNING` `RunState` on disk when its engine process is no longer alive.
///
/// If the engine died without writing a final state (crash, `kill -9`, machine reboot),
/// marks `state.json` as `ERROR` (`ENGINE_DIED`), persists it, and updates `orch.db` if provided.
pub fn reconcile_run_state(
    run_dir: &Path,
    mut state: RunState,
    store: Option<&OrchStore>,
    procs: &dyn ProcTable,
    now_ms: i64,
) -> RunState {
    if state.status.is_final() {
        return state;
    }
    let dead = match state.engine_pid {
        Some(pid) => !procs.is_alive(pid, state.engine_start_ticks),
        None => now_ms.saturating_sub(state.started_at_ms) > ENGINE_START_GRACE_MS,
    };
    if !dead {
        return state;
    }
    // The engine may have saved its final state and exited just before our liveness check.
    if let Ok(fresh) = load_state(run_dir) {
        if fresh.status.is_final() {
            if let Some(st) = store {
                let _ = st.record_loop_final(&fresh.run_id, fresh.status.as_str(), now_ms);
            }
            return fresh;
        }
        state = fresh;
    }
    state.status = RunStatus::Error;
    state.reason = Some("ENGINE_DIED".to_string());
    if state.summary.trim().is_empty() {
        state.summary = "ENGINE_DIED".to_string();
    }
    state.active_stage = None;
    state.finished_at_ms = Some(now_ms);
    if let Err(err) = save_state(run_dir, &state) {
        tracing::warn!(run = %state.run_id, "could not mark the loop state as dead: {err:#}");
    }
    if let Some(st) = store {
        if let Err(err) = st.record_loop_final(&state.run_id, state.status.as_str(), now_ms) {
            tracing::warn!(run = %state.run_id, "could not record dead loop in orch.db: {err:#}");
        }
    }
    state
}

fn load_warn_stall_secs(dir: &Path) -> u64 {
    if let Ok(Some(config)) = load_watch_config(dir) {
        return config.warn_stall_secs.unwrap_or_else(|| {
            effective_warn_stall_secs(&config.workflow, DEFAULT_WARN_STALL_SECS)
        });
    }
    // A partially written/minimal frozen.json (e.g. tests) still carries the effective value.
    if let Ok(raw) = fs::read_to_string(dir.join("frozen.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(secs) = value.get("warn_stall_secs").and_then(|v| v.as_u64()) {
                return secs;
            }
            if let Some(secs) = value
                .get("workflow")
                .and_then(|wf| wf.get("warn_stall_secs"))
                .and_then(|v| v.as_u64())
            {
                return secs;
            }
        }
    }
    DEFAULT_WARN_STALL_SECS
}

fn watch_running_warnings(
    store: &OrchStore,
    rec: &LoopRunRecord,
    state: &RunState,
    procs: &dyn ProcTable,
    now_ms: i64,
    heartbeat_tracker: &mut HeartbeatStallTracker,
    mono_now: Instant,
) -> Result<usize> {
    let mut updates = 0usize;
    let dir = Path::new(&rec.dir);
    let caller_terminal = rec.caller_terminal.as_deref().unwrap_or_default();
    if caller_terminal.is_empty() {
        return Ok(0);
    }

    let warn_stall_secs = load_warn_stall_secs(dir);
    let warn_stall_ms = warn_stall_secs.saturating_mul(1000).min(i64::MAX as u64) as i64;
    let active = state
        .active_stage
        .as_ref()
        .filter(|_| state.status == RunStatus::Running);
    let idle_ms = now_ms.saturating_sub(state.last_activity_at_ms);
    let stage_silent = active.is_some() && warn_stall_secs > 0 && idle_ms >= warn_stall_ms;

    let engine_alive = rec
        .engine_pid
        .map(|pid| procs.is_alive(pid, rec.engine_start_ticks))
        .or_else(|| {
            state
                .engine_pid
                .map(|pid| procs.is_alive(pid, state.engine_start_ticks))
        })
        .unwrap_or(false);
    let observation = heartbeat_tracker.observe_at(&rec.run_id, state.heartbeat_at_ms, mono_now);
    let after_start_grace = now_ms.saturating_sub(state.started_at_ms) > ENGINE_START_GRACE_MS;
    let heartbeat_stalled = engine_alive && after_start_grace && observation.stalled;

    if stage_silent {
        if let Some(stage) = active {
            let msg_id = format!("msg_loop_warn_{}_{}", rec.run_id, stage.started_at_ms);
            let body = format!(
                "[tchelvis] aviso: etapa '{}' (c{}) sem atividade há {}s — loop continua rodando (use 'tchelvis loop watch {}' ou 'stop')",
                stage.stage_id,
                state.current_cycle,
                idle_ms.max(0) / 1000,
                rec.run_id,
            );
            if store.record_loop_warning(&rec.run_id, &msg_id, caller_terminal, &body, now_ms)? {
                updates += 1;
            }
        }
    }

    if heartbeat_stalled {
        let msg_id = format!("msg_loop_warn_{}_hb_{}", rec.run_id, state.heartbeat_at_ms);
        let body = format!(
            "[tchelvis] aviso: heartbeat do loop {} está congelado há mais de {}s — loop continua rodando (use 'tchelvis loop watch {}' ou 'stop')",
            rec.run_id, HEARTBEAT_STALL_SECS, rec.run_id,
        );
        if store.record_loop_warning(&rec.run_id, &msg_id, caller_terminal, &body, now_ms)? {
            updates += 1;
        }
    }

    // Auto-cancel warnings as soon as the run recovers (activity/heartbeat flowing again) or
    // has no active stage anymore. Keep them alive while either condition is still stalled.
    if !stage_silent && !heartbeat_stalled {
        let acked = store.ack_loop_warnings(&rec.run_id, None, now_ms)?;
        if acked > 0 {
            updates += 1;
        }
    }
    Ok(updates)
}

fn watch_one(
    store: &OrchStore,
    tracker: &FleetTracker,
    procs: &dyn ProcTable,
    mut rec: LoopRunRecord,
    now_ms: i64,
    heartbeat_tracker: &mut HeartbeatStallTracker,
    mono_now: Instant,
) -> Result<usize> {
    let mut updates = 0usize;
    if rec.status == "RUNNING" {
        let Some(status) = ended_status(&rec, procs, now_ms) else {
            if !caller_is_alive_for_delivery(tracker, &rec) {
                heartbeat_tracker.clear(&rec.run_id);
                if store.stall_loop_warnings(&rec.run_id)? > 0 {
                    updates += 1;
                }
                return Ok(updates);
            }
            let state = load_state(Path::new(&rec.dir)).ok();
            let Some(state) = state else {
                return Ok(0);
            };
            updates += watch_running_warnings(
                store,
                &rec,
                &state,
                procs,
                now_ms,
                heartbeat_tracker,
                mono_now,
            )?;
            return Ok(updates);
        };
        store.record_loop_final(&rec.run_id, status.as_str(), now_ms)?;
        updates += 1;
        if let Some(refreshed) = store.get_loop(&rec.run_id)? {
            rec = refreshed;
        }
    }
    heartbeat_tracker.clear(&rec.run_id);

    if matches!(rec.notify_state.as_str(), "pending" | "delivered") {
        if store.sync_loop_notify_state(&rec.run_id, now_ms)? {
            updates += 1;
            if let Some(refreshed) = store.get_loop(&rec.run_id)? {
                rec = refreshed;
            }
        }
        if rec.notify_state == "pending"
            && !caller_is_alive_for_delivery(tracker, &rec)
            && store.mark_loop_undelivered(&rec.run_id, now_ms)?
        {
            updates += 1;
        }
    }
    Ok(updates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::state::{
        load_state, save_state, ActiveStage, CallerInfo, RunState, RunStatus,
        LOOP_STATE_SCHEMA_VERSION,
    };
    use crate::orch::store::LoopRunRecord;
    use crate::orch::{
        DispatchContext, DispatchStatus, OrchRun, OrchTask, PointerState,
        RunStatus as OrchRunStatus, TaskStatus,
    };
    use crate::runtime::Pane;
    use rusqlite::Connection;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    struct FakeProcTable {
        alive: HashMap<u32, u64>,
    }

    #[test]
    fn watch_loops_skips_finished_and_notified_runs_without_touching_disk() {
        let store = OrchStore::open_in_memory().unwrap();
        // A finished loop with notify_state = "none" or "acknowledged" pointing to a nonexistent dir
        // should be filtered out at the SQL level and never fail or touch disk.
        store
            .register_loop(&LoopRunRecord {
                run_id: "done-none".to_string(),
                dir: "/nonexistent/path/done-none".to_string(),
                workflow: "worker-reviewer-critic".to_string(),
                status: "PASS".to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "none".to_string(),
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })
            .unwrap();
        store
            .register_loop(&LoopRunRecord {
                run_id: "done-ack".to_string(),
                dir: "/nonexistent/path/done-ack".to_string(),
                workflow: "worker-reviewer-critic".to_string(),
                status: "ERROR".to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "acknowledged".to_string(),
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })
            .unwrap();
        assert!(store.list_watchable_loops().unwrap().is_empty());

        let tracker = FleetTracker::new();
        let procs = FakeProcTable {
            alive: HashMap::new(),
        };
        let updates = watch_loops(&store, &tracker, &procs, 2_000).unwrap();
        assert_eq!(updates, 0);
    }

    impl ProcTable for FakeProcTable {
        fn is_alive(&self, pid: u32, expected_start_ticks: Option<u64>) -> bool {
            match self.alive.get(&pid) {
                None => false,
                Some(&ticks) => expected_start_ticks.is_none_or(|exp| exp == ticks),
            }
        }
    }

    fn make_terminal(addr: &str, created_ms: i64, state: &str) -> Pane {
        Pane {
            id: addr.to_string(),
            state_raw: state.to_string(),
            created_ms: Some(created_ms),
            ..Default::default()
        }
    }

    fn sample_run_state(
        dir: &Path,
        run_id: &str,
        pid: u32,
        ticks: u64,
        heartbeat: i64,
    ) -> RunState {
        let state = RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            workflow: "worker-reviewer-critic".to_string(),
            status: RunStatus::Running,
            failure_kind: None,
            reason: None,
            sandbox: "bwrap".to_string(),
            sandbox_exposures: vec![],
            preflight: vec![],
            current_cycle: 1,
            max_cycles: 3,
            branch: None,
            base_commit: Some("deadbeef".to_string()),
            resumed_from: None,
            engine_pid: Some(pid),
            engine_start_ticks: Some(ticks),
            caller: Some(CallerInfo {
                terminal: "t1".to_string(),
                created_ms: 1_000,
            }),
            heartbeat_at_ms: heartbeat,
            last_activity_at_ms: heartbeat,
            started_at_ms: 1_000,
            finished_at_ms: None,
            executions: vec![],
            files: vec![],
            summary: String::new(),
            active_stage: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        };
        save_state(dir, &state).unwrap();
        state
    }

    fn sample_loop_rec(
        run_id: &str,
        dir: &Path,
        pid: u32,
        ticks: u64,
        caller: Option<(&str, i64)>,
    ) -> LoopRunRecord {
        LoopRunRecord {
            run_id: run_id.to_string(),
            dir: dir.display().to_string(),
            workflow: "worker-reviewer-critic".to_string(),
            status: "RUNNING".to_string(),
            caller_terminal: caller.map(|(t, _)| t.to_string()),
            caller_created_ms: caller.map(|(_, ms)| ms),
            engine_pid: Some(pid),
            engine_start_ticks: Some(ticks),
            orch_run_id: None,
            notify_state: if caller.is_some() {
                "pending".to_string()
            } else {
                "none".to_string()
            },
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        }
    }

    #[test]
    fn final_state_creates_one_message_even_when_called_twice_or_from_two_connections() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("orch.db");
        let store1 = OrchStore::open(&db_path).unwrap();
        let store2 = OrchStore::open(&db_path).unwrap();

        let rec = sample_loop_rec("20261124-001", tmp.path(), 42, 999, Some(("t1", 1_000)));
        store1.register_loop(&rec).unwrap();

        let first = store1
            .record_loop_final("20261124-001", "PASS", 2_000)
            .unwrap();
        assert!(first.is_some());

        let second_same = store1
            .record_loop_final("20261124-001", "PASS", 2_100)
            .unwrap();
        assert!(second_same.is_none());

        let second_other_conn = store2
            .record_loop_final("20261124-001", "ERROR", 2_200)
            .unwrap();
        assert!(second_other_conn.is_none());

        // Concurrent race across two separate DB connections on another run
        let rec2 = sample_loop_rec("20261124-002", tmp.path(), 43, 1000, Some(("t1", 1_000)));
        store1.register_loop(&rec2).unwrap();
        let results: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let s1 = store1.clone();
        let s2 = store2.clone();
        let r1 = Arc::clone(&results);
        let r2 = Arc::clone(&results);
        std::thread::scope(|s| {
            s.spawn(move || {
                let m = s1.record_loop_final("20261124-002", "PASS", 3_000).unwrap();
                r1.lock().unwrap().push(m.map(|x| x.id));
            });
            s.spawn(move || {
                let m = s2
                    .record_loop_final("20261124-002", "ESCALATE", 3_001)
                    .unwrap();
                r2.lock().unwrap().push(m.map(|x| x.id));
            });
        });
        let res = results.lock().unwrap();
        assert_eq!(res.iter().filter(|x| x.is_some()).count(), 1);

        let msgs1 = store1.list_messages_for_run("loop_20261124-001").unwrap();
        assert_eq!(msgs1.len(), 1);
        assert_eq!(msgs1[0].id, "msg_loop_20261124-001");
        assert_eq!(
            msgs1[0].body,
            "Loop 20261124-001: PASS. Rode: tchelvis loop result 20261124-001"
        );
        let msgs2 = store2.list_messages_for_run("loop_20261124-002").unwrap();
        assert_eq!(msgs2.len(), 1);
    }

    #[test]
    fn dead_engine_becomes_error_engine_died() {
        let tmp = TempDir::new().unwrap();
        let run1_dir = tmp.path().join("r1");
        let run2_dir = tmp.path().join("r2");
        std::fs::create_dir_all(&run1_dir).unwrap();
        std::fs::create_dir_all(&run2_dir).unwrap();

        let store = OrchStore::open_in_memory().unwrap();
        // Run 1: pid is gone completely.
        sample_run_state(&run1_dir, "run-gone", 5001, 111, 1_000);
        store
            .register_loop(&sample_loop_rec(
                "run-gone",
                &run1_dir,
                5001,
                111,
                Some(("t1", 1_000)),
            ))
            .unwrap();

        // Run 2: pid exists in proc table, but with DIFFERENT start_ticks (PID reused!).
        sample_run_state(&run2_dir, "run-reused", 5002, 222, 1_000);
        store
            .register_loop(&sample_loop_rec(
                "run-reused",
                &run2_dir,
                5002,
                222,
                Some(("t1", 1_000)),
            ))
            .unwrap();

        let procs = FakeProcTable {
            alive: HashMap::from([(5002, 999)]),
        };
        let mut tracker = FleetTracker::new();
        tracker.apply_snapshot(vec![make_terminal("t1", 1_000, "running")], 5_000);

        let updates = watch_loops(&store, &tracker, &procs, 5_000).unwrap();
        assert_eq!(updates, 2);

        for (rid, rdir) in [("run-gone", &run1_dir), ("run-reused", &run2_dir)] {
            let st = load_state(rdir).unwrap();
            assert_eq!(st.status, RunStatus::Error);
            assert_eq!(st.reason.as_deref(), Some("ENGINE_DIED"));
            let rec = store.get_loop(rid).unwrap().unwrap();
            assert_eq!(rec.status, "ERROR");
            let msgs = store.list_messages_for_run(&format!("loop_{rid}")).unwrap();
            assert_eq!(msgs.len(), 1);
            assert_eq!(
                msgs[0].body,
                format!("Loop {rid}: ERROR. Rode: tchelvis loop result {rid}")
            );
            assert!(!msgs[0].body.contains("ENGINE_DIED"));
        }
    }

    #[test]
    fn live_engine_with_old_heartbeat_is_not_killed() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("r-live");
        std::fs::create_dir_all(&run_dir).unwrap();
        sample_run_state(&run_dir, "run-live", 6001, 333, 1_000);

        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop_rec(
                "run-live",
                &run_dir,
                6001,
                333,
                Some(("t1", 1_000)),
            ))
            .unwrap();

        let procs = FakeProcTable {
            alive: HashMap::from([(6001, 333)]),
        };
        let mut tracker = FleetTracker::new();
        tracker.apply_snapshot(vec![make_terminal("t1", 1_000, "running")], 99_999_999);

        let updates = watch_loops(&store, &tracker, &procs, 99_999_999).unwrap();
        assert_eq!(updates, 0);

        let st = load_state(&run_dir).unwrap();
        assert_eq!(st.status, RunStatus::Running);
        let rec = store.get_loop("run-live").unwrap().unwrap();
        assert_eq!(rec.status, "RUNNING");
        assert!(store
            .list_messages_for_run("loop_run-live")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn caller_with_other_created_ms_or_absent_is_marked_undelivered() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();

        store
            .register_loop(&sample_loop_rec(
                "run-reused-term",
                tmp.path(),
                7001,
                10,
                Some(("t1", 1_000)),
            ))
            .unwrap();
        store
            .register_loop(&sample_loop_rec(
                "run-absent-term",
                tmp.path(),
                7002,
                11,
                Some(("t2", 1_000)),
            ))
            .unwrap();

        store
            .record_loop_final("run-reused-term", "PASS", 2_000)
            .unwrap();
        store
            .record_loop_final("run-absent-term", "PASS", 2_000)
            .unwrap();

        // t1 exists now with DIFFERENT created_ms (2_500 != 1_000); t2 is absent.
        let mut tracker = FleetTracker::new();
        tracker.apply_snapshot(vec![make_terminal("t1", 2_500, "running")], 3_000);

        let procs = FakeProcTable {
            alive: HashMap::new(),
        };
        watch_loops(&store, &tracker, &procs, 3_000).unwrap();

        let rec1 = store.get_loop("run-reused-term").unwrap().unwrap();
        let rec2 = store.get_loop("run-absent-term").unwrap().unwrap();
        assert_eq!(rec1.notify_state, "undelivered");
        assert_eq!(rec2.notify_state, "undelivered");

        // DeliveryScheduler must never pick up messages for reused or absent terminals.
        assert!(store.pending_pointer_targets(3_000).unwrap().is_empty());
        let msg1 = store.list_messages_for_run("loop_run-reused-term").unwrap();
        assert_eq!(msg1[0].pointer_state, PointerState::DeliveryStalled);
    }

    #[test]
    fn orch_check_shows_the_loop_message() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop_rec(
                "run-check",
                tmp.path(),
                8001,
                44,
                Some(("t1", 1_000)),
            ))
            .unwrap();
        store.record_loop_final("run-check", "PASS", 2_000).unwrap();

        let inbox = store
            .claim_inbox_messages("t1", None, false, 2_500)
            .unwrap();
        assert_eq!(inbox.messages.len(), 1);
        assert_eq!(inbox.messages[0].id, "msg_loop_run-check");
        assert_eq!(
            inbox.messages[0].body,
            "Loop run-check: PASS. Rode: tchelvis loop result run-check"
        );
    }

    #[test]
    fn existing_database_is_migrated() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("legacy_orch.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE runs (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    coordinator_terminal TEXT NOT NULL,
                    coordinator_created_ms INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );",
            )
            .unwrap();
        }
        let store = OrchStore::open(&db_path).unwrap();
        assert!(store.list_loops().unwrap().is_empty());
        let rec = sample_loop_rec("migrated-run", tmp.path(), 9001, 1, None);
        store.register_loop(&rec).unwrap();
        assert_eq!(store.list_loops().unwrap().len(), 1);
    }

    #[test]
    fn unreadable_state_json_does_not_break_the_daemon_cycle() {
        let tmp = TempDir::new().unwrap();
        let bad_dir = tmp.path().join("corrupt");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("state.json"), "{ not valid json").unwrap();

        let missing_dir = tmp.path().join("missing-dir");

        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop_rec(
                "bad-json-live",
                &bad_dir,
                9101,
                77,
                Some(("t1", 1_000)),
            ))
            .unwrap();
        store
            .register_loop(&sample_loop_rec(
                "missing-dir-dead",
                &missing_dir,
                9102,
                88,
                Some(("t1", 1_000)),
            ))
            .unwrap();

        let procs = FakeProcTable {
            alive: HashMap::from([(9101, 77)]),
        };
        let mut tracker = FleetTracker::new();
        tracker.apply_snapshot(vec![make_terminal("t1", 1_000, "running")], 5_000);

        let res = watch_loops(&store, &tracker, &procs, 5_000);
        assert!(res.is_ok(), "watch_loops should not fail: {res:?}");
        assert_eq!(
            store.get_loop("bad-json-live").unwrap().unwrap().status,
            "RUNNING"
        );
        assert_eq!(
            store.get_loop("missing-dir-dead").unwrap().unwrap().status,
            "ERROR"
        );
    }

    #[test]
    fn linux_proc_table_checks_live_and_reused_ticks() {
        let (pid, ticks) = current_process_identity();
        assert!(ticks.is_some());
        let procs = LinuxProcTable;
        assert!(procs.is_alive(pid, ticks));
        assert!(!procs.is_alive(pid, ticks.map(|t| t.wrapping_add(1))));
        assert!(!procs.is_alive(0, None));
    }

    struct FinishesWhileChecked {
        dir: std::path::PathBuf,
    }

    impl ProcTable for FinishesWhileChecked {
        fn is_alive(&self, _pid: u32, _ticks: Option<u64>) -> bool {
            // The engine saves its final state and exits between the two checks.
            let mut st = load_state(&self.dir).unwrap();
            st.status = RunStatus::Pass;
            st.summary = "tudo certo".to_string();
            save_state(&self.dir, &st).unwrap();
            false
        }
    }

    #[test]
    fn engine_that_finishes_during_the_check_keeps_its_result() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();
        sample_run_state(tmp.path(), "r1", 10, 20, 1_000);
        store
            .register_loop(&sample_loop_rec("r1", tmp.path(), 10, 20, None))
            .unwrap();
        let procs = FinishesWhileChecked {
            dir: tmp.path().to_path_buf(),
        };
        watch_loops(&store, &FleetTracker::new(), &procs, 5_000).unwrap();
        assert_eq!(store.get_loop("r1").unwrap().unwrap().status, "PASS");
        let st = load_state(tmp.path()).unwrap();
        assert_eq!(st.status, RunStatus::Pass);
        assert_eq!(st.summary, "tudo certo");
    }

    #[test]
    fn engine_that_never_started_is_an_error_after_a_minute() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();
        let mut rec = sample_loop_rec("r1", tmp.path(), 1, 1, None);
        rec.engine_pid = None;
        rec.engine_start_ticks = None;
        store.register_loop(&rec).unwrap();
        let none = FakeProcTable {
            alive: HashMap::new(),
        };
        let status = |now: i64| {
            watch_loops(&store, &FleetTracker::new(), &none, now).unwrap();
            store.get_loop("r1").unwrap().unwrap().status
        };
        assert_eq!(status(1_000 + 59_000), "RUNNING");
        assert_eq!(status(1_000 + 61_000), "ERROR");
    }

    #[test]
    fn one_bad_row_does_not_stop_the_others() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("orch.db");
        let store = OrchStore::open(&db).unwrap();
        for id in ["a-bad", "b-good"] {
            let dir = tmp.path().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            sample_run_state(&dir, id, 10, 20, 1_000);
            store
                .register_loop(&sample_loop_rec(id, &dir, 10, 20, None))
                .unwrap();
        }
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER bad BEFORE UPDATE ON loop_runs WHEN OLD.run_id = 'a-bad'
                 BEGIN SELECT RAISE(ABORT, 'disco'); END;",
            )
            .unwrap();
        let none = FakeProcTable {
            alive: HashMap::new(),
        };
        let _ = watch_loops(&store, &FleetTracker::new(), &none, 5_000);
        assert_eq!(store.get_loop("b-good").unwrap().unwrap().status, "ERROR");
    }

    #[test]
    fn ack_loop_notice_acks_pending_delivered_and_stalled_for_the_caller_only() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();

        for id in ["a-pending", "a-delivered", "a-stalled"] {
            store
                .register_loop(&sample_loop_rec(
                    id,
                    tmp.path(),
                    42,
                    999,
                    Some(("t1", 1_000)),
                ))
                .unwrap();
            store.record_loop_final(id, "PASS", 2_000).unwrap();
        }

        // Another terminal acknowledges nothing.
        assert!(!store.ack_loop_notice("a-pending", "t9", 3_000).unwrap());
        let msgs = store.list_messages_for_run("loop_a-pending").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].pointer_state, PointerState::Pending);
        assert_eq!(
            store.get_loop("a-pending").unwrap().unwrap().notify_state,
            "pending"
        );

        // The caller acknowledges the pending message, once.
        assert!(store.ack_loop_notice("a-pending", "t1", 3_000).unwrap());
        let msgs = store.list_messages_for_run("loop_a-pending").unwrap();
        assert_eq!(msgs[0].pointer_state, PointerState::Acknowledged);
        assert_eq!(
            store.get_loop("a-pending").unwrap().unwrap().notify_state,
            "acknowledged"
        );
        assert!(!store.ack_loop_notice("a-pending", "t1", 3_000).unwrap());

        // A delivered pointer is still acknowledged by reading the result.
        store
            .mark_pointer_delivered("t1", "loop_a-delivered", 2_500)
            .unwrap();
        assert!(store.ack_loop_notice("a-delivered", "t1", 3_000).unwrap());
        let msgs = store.list_messages_for_run("loop_a-delivered").unwrap();
        assert_eq!(msgs[0].pointer_state, PointerState::Acknowledged);

        // A stalled delivery is acknowledged too, and notify_state follows.
        store.mark_loop_undelivered("a-stalled", 2_500).unwrap();
        assert!(store.ack_loop_notice("a-stalled", "t1", 3_000).unwrap());
        let msgs = store.list_messages_for_run("loop_a-stalled").unwrap();
        assert_eq!(msgs[0].pointer_state, PointerState::Acknowledged);
        assert_eq!(
            store.get_loop("a-stalled").unwrap().unwrap().notify_state,
            "acknowledged"
        );

        // Nothing is left to point at.
        let targets = store.pending_pointer_targets(10_000_000).unwrap();
        for id in ["a-pending", "a-delivered", "a-stalled"] {
            assert!(!targets.iter().any(|t| t.run_id == format!("loop_{id}")));
        }
    }

    #[test]
    fn ack_loop_notice_without_a_message_is_a_no_op() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();

        store
            .register_loop(&sample_loop_rec("no-caller", tmp.path(), 42, 999, None))
            .unwrap();
        store.record_loop_final("no-caller", "PASS", 2_000).unwrap();
        assert!(!store.ack_loop_notice("no-caller", "t1", 3_000).unwrap());

        assert!(!store.ack_loop_notice("unknown-run", "t1", 3_000).unwrap());
    }

    #[test]
    fn loop_notice_waits_out_the_grace_but_other_messages_do_not() {
        let tmp = TempDir::new().unwrap();
        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop_rec(
                "g1",
                tmp.path(),
                42,
                999,
                Some(("t1", 1_000)),
            ))
            .unwrap();
        store.record_loop_final("g1", "PASS", 100_000).unwrap();

        let targets = store.pending_pointer_targets(110_000).unwrap();
        assert!(!targets.iter().any(|t| t.run_id == "loop_g1"));

        let targets = store.pending_pointer_targets(131_000).unwrap();
        let target = targets
            .iter()
            .find(|t| t.run_id == "loop_g1")
            .expect("loop notice becomes eligible after the grace");
        assert_eq!(target.pending_count, 1);
        assert_eq!(target.oldest_pending_created_ms, 100_000);

        // A non-loop message for the same terminal is eligible immediately.
        store
            .create_run(&OrchRun {
                id: "run_x".to_string(),
                title: "Run x".to_string(),
                coordinator_terminal: "t1".to_string(),
                coordinator_created_ms: 1_000,
                status: OrchRunStatus::Active,
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })
            .unwrap();
        store
            .create_or_update_task(&OrchTask {
                id: "task_x".to_string(),
                run_id: "run_x".to_string(),
                title: "Task x".to_string(),
                prompt: "Do x".to_string(),
                deps: vec![],
                failure_count: 0,
                status: TaskStatus::Pending,
                result_summary: None,
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })
            .unwrap();
        store
            .create_dispatch(&DispatchContext {
                id: "disp_x".to_string(),
                run_id: "run_x".to_string(),
                task_id: "task_x".to_string(),
                parent_terminal: "t1".to_string(),
                assignee_terminal: "t2".to_string(),
                terminal_created_ms: 1_000,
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
            })
            .unwrap();
        store
            .record_question("disp_x", "t2", 1_000, "q?", 130_000)
            .unwrap();

        let targets = store.pending_pointer_targets(131_000).unwrap();
        let target = targets
            .iter()
            .find(|t| t.run_id == "run_x")
            .expect("non-loop message waits for no grace");
        assert_eq!(target.oldest_pending_created_ms, 130_000);
    }

    #[test]
    fn reconcile_run_state_marks_dead_engine_as_error_and_persists() {
        let store = OrchStore::open_in_memory().unwrap();
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        let state = sample_run_state(run_dir, "run_dead_cli", 151_628, 9999, 1_000);
        save_state(run_dir, &state).unwrap();
        store
            .register_loop(&LoopRunRecord {
                run_id: "run_dead_cli".to_string(),
                workflow: "wf".to_string(),
                dir: run_dir.to_string_lossy().to_string(),
                status: "RUNNING".to_string(),
                caller_terminal: Some("term1".to_string()),
                caller_created_ms: Some(1_000),
                engine_pid: Some(151_628),
                engine_start_ticks: Some(9999),
                orch_run_id: None,
                notify_state: "none".to_string(),
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })
            .unwrap();

        let procs = FakeProcTable {
            alive: HashMap::new(),
        };
        let reconciled = reconcile_run_state(run_dir, state, Some(&store), &procs, 7_200_000);

        assert_eq!(reconciled.status, RunStatus::Error);
        assert_eq!(reconciled.reason.as_deref(), Some("ENGINE_DIED"));
        assert_eq!(reconciled.finished_at_ms, Some(7_200_000));
        assert!(reconciled.active_stage.is_none());

        let on_disk = load_state(run_dir).unwrap();
        assert_eq!(on_disk.status, RunStatus::Error);
        assert_eq!(on_disk.reason.as_deref(), Some("ENGINE_DIED"));

        let rec = store.get_loop("run_dead_cli").unwrap().unwrap();
        assert_eq!(rec.status, "ERROR");
    }

    #[test]
    fn reconcile_run_state_keeps_live_engine_running() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        let state = sample_run_state(run_dir, "run_alive_cli", 4242, 777, 1_000);
        save_state(run_dir, &state).unwrap();

        let mut alive = HashMap::new();
        alive.insert(4242, 777);
        let procs = FakeProcTable { alive };

        let reconciled = reconcile_run_state(run_dir, state, None, &procs, 5_000);
        assert_eq!(reconciled.status, RunStatus::Running);
        assert_eq!(reconciled.reason, None);
        assert_eq!(reconciled.finished_at_ms, None);
    }

    #[test]
    fn watch_loops_emits_one_warning_on_silent_stage_and_auto_cancels_on_recovery() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-silent");
        std::fs::create_dir_all(&run_dir).unwrap();
        let mut state = sample_run_state(&run_dir, "run-silent", 7101, 41, 2_000);
        state.active_stage = Some(ActiveStage {
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: None,
            started_at_ms: 2_000,
        });
        state.last_activity_at_ms = 2_000;
        save_state(&run_dir, &state).unwrap();

        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop_rec(
                "run-silent",
                &run_dir,
                7101,
                41,
                Some(("t1", 1_000)),
            ))
            .unwrap();
        let procs = FakeProcTable {
            alive: HashMap::from([(7101, 41)]),
        };
        let mut tracker = FleetTracker::new();
        tracker.apply_snapshot(vec![make_terminal("t1", 1_000, "running")], 302_000);

        // Healthy run (idle < warn_stall_secs) produces zero messages.
        let updates = watch_loops(&store, &tracker, &procs, 2_500).unwrap();
        assert_eq!(updates, 0);
        assert!(store
            .list_messages_for_run("loop_run-silent")
            .unwrap()
            .is_empty());

        // Silent for the default 300s emits exactly one deduplicated warning.
        watch_loops(&store, &tracker, &procs, 302_000).unwrap();
        watch_loops(&store, &tracker, &procs, 302_001).unwrap();
        let msgs = store.list_messages_for_run("loop_run-silent").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "msg_loop_warn_run-silent_2000");
        assert_eq!(msgs[0].pointer_state, PointerState::Pending);
        assert_eq!(
            store.get_loop("run-silent").unwrap().unwrap().status,
            "RUNNING"
        );

        // Activity resumes -> pending warning is auto-cancelled.
        state.last_activity_at_ms = 303_000;
        state.heartbeat_at_ms = 303_000;
        save_state(&run_dir, &state).unwrap();
        watch_loops(&store, &tracker, &procs, 303_500).unwrap();
        let msgs = store.list_messages_for_run("loop_run-silent").unwrap();
        assert_eq!(msgs[0].pointer_state, PointerState::Acknowledged);
        assert!(store.pending_pointer_targets(303_500).unwrap().is_empty());
    }

    #[test]
    fn watch_loops_monotonic_heartbeat_stall_ignores_wall_clock_jumps_and_preserves_existing_test()
    {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-hb");
        std::fs::create_dir_all(&run_dir).unwrap();
        let state = sample_run_state(&run_dir, "run-hb", 7201, 51, 2_000);
        save_state(&run_dir, &state).unwrap();

        let store = OrchStore::open_in_memory().unwrap();
        store
            .register_loop(&sample_loop_rec(
                "run-hb",
                &run_dir,
                7201,
                51,
                Some(("t1", 1_000)),
            ))
            .unwrap();
        let procs = FakeProcTable {
            alive: HashMap::from([(7201, 51)]),
        };
        let mut tracker = FleetTracker::new();
        tracker.apply_snapshot(vec![make_terminal("t1", 1_000, "running")], 500_000);

        let mut heartbeat_tracker = HeartbeatStallTracker::new();
        let base = Instant::now();
        // Single pass with an old wall-clock heartbeat never warns.
        let updates = watch_loops_with_tracker_at(
            &store,
            &tracker,
            &procs,
            99_999_999,
            &mut heartbeat_tracker,
            base,
        )
        .unwrap();
        assert_eq!(updates, 0);
        assert!(store
            .list_messages_for_run("loop_run-hb")
            .unwrap()
            .is_empty());

        // Unchanged heartbeat across >= 120s of monotonic daemon elapsed warns once.
        watch_loops_with_tracker_at(
            &store,
            &tracker,
            &procs,
            99_999_999,
            &mut heartbeat_tracker,
            base + Duration::from_secs(HEARTBEAT_STALL_SECS + 1),
        )
        .unwrap();
        watch_loops_with_tracker_at(
            &store,
            &tracker,
            &procs,
            99_999_999,
            &mut heartbeat_tracker,
            base + Duration::from_secs(HEARTBEAT_STALL_SECS + 2),
        )
        .unwrap();
        let msgs = store.list_messages_for_run("loop_run-hb").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "msg_loop_warn_run-hb_hb_2000");
        assert_eq!(msgs[0].pointer_state, PointerState::Pending);
    }
}
