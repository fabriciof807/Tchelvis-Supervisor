use crate::config::{CockpitConfig, CockpitPaths};
use crate::herdr::{parse_hc_event_line, FleetTracker, HerdrClient};
use crate::model::{IpcOp, IpcRequest};
use crate::orch::delivery::{DeliveryScheduler, ScheduleOutcome};
use crate::orch::reconciler::OrchReconciler;
use crate::orch::store::OrchStore;
use crate::runtime::polling::PollingEventSource;
use crate::runtime::select::select_runtime;
use crate::runtime::Multiplexer;
use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::mpsc;

pub const DEFAULT_IDLE_SHUTDOWN_SECS: u64 = 300;
const DAEMON_START_POLL_INTERVAL: Duration = Duration::from_millis(50);
const DAEMON_START_MAX_ATTEMPTS: usize = 20;
const MAX_DRAIN_EVENT_LINES: usize = 64;

pub async fn ensure_daemon_running(paths: &CockpitPaths) -> Result<()> {
    let exe = std::env::current_exe().context("failed resolving current tchelvis executable")?;
    ensure_daemon_running_with_exe(
        paths,
        &exe,
        DAEMON_START_POLL_INTERVAL,
        DAEMON_START_MAX_ATTEMPTS,
    )
    .await
}

async fn ensure_daemon_running_with_exe(
    paths: &CockpitPaths,
    exe: &Path,
    poll_interval: Duration,
    max_attempts: usize,
) -> Result<()> {
    let sock_path = paths.socket_file();
    if UnixStream::connect(&sock_path).await.is_ok() {
        return Ok(());
    }
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid() and signal(SIGHUP, SIG_IGN) are async-signal-safe and detach the
    // auto-spawned daemon from any ephemeral caller PTY before exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed spawning daemon process `{}`", exe.display()))?;

    let mut last_connect_err = None;
    for _ in 0..max_attempts.max(1) {
        tokio::time::sleep(poll_interval).await;
        match UnixStream::connect(&sock_path).await {
            Ok(_) => return Ok(()),
            Err(err) => last_connect_err = Some(err),
        }
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                bail!(
                    "daemon process `{}` exited with status {} before socket `{}` accepted connections",
                    exe.display(),
                    status,
                    sock_path.display()
                );
            }
        }
    }

    let err_detail = last_connect_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "socket never became connectable".to_string());
    bail!(
        "timed out waiting for daemon socket `{}` to accept connections (exe `{}`): {}",
        sock_path.display(),
        exe.display(),
        err_detail
    )
}

/// Wakes a running daemon via `OrchWake`, or spawns one if the socket is absent/unresponsive
/// and then delivers `OrchWake`.
pub async fn wake_or_ensure_daemon(paths: &CockpitPaths) {
    let req = IpcRequest {
        op: IpcOp::OrchWake,
    };
    if query_socket_once::<serde_json::Value>(&paths.socket_file(), &req)
        .await
        .is_ok()
    {
        return;
    }

    #[cfg(debug_assertions)]
    if std::env::var_os("TCHELVIS_TEST_NO_DAEMON").is_some() {
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    wake_or_ensure_daemon_with_exe(
        paths,
        &exe,
        DAEMON_START_POLL_INTERVAL,
        DAEMON_START_MAX_ATTEMPTS,
    )
    .await;
}

async fn wake_or_ensure_daemon_with_exe(
    paths: &CockpitPaths,
    exe: &Path,
    poll_interval: Duration,
    max_attempts: usize,
) {
    let sock_path = paths.socket_file();
    let req = IpcRequest {
        op: IpcOp::OrchWake,
    };
    if query_socket_once::<serde_json::Value>(&sock_path, &req)
        .await
        .is_ok()
    {
        return;
    }
    if ensure_daemon_running_with_exe(paths, exe, poll_interval, max_attempts)
        .await
        .is_ok()
    {
        let _ = query_socket_once::<serde_json::Value>(&sock_path, &req).await;
    }
}

pub struct DaemonLock {
    file: File,
}

impl DaemonLock {
    pub fn try_acquire(lock_path: &Path) -> Result<Option<Self>> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .with_context(|| format!("failed opening lock file {}", lock_path.display()))?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Ok(None);
        }
        Ok(Some(Self { file }))
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn has_active_work(
    orch_store: &OrchStore,
    delivery_scheduler: &DeliveryScheduler,
    now_ms: i64,
) -> bool {
    if delivery_scheduler.in_flight_count() > 0 {
        return true;
    }
    if orch_store
        .list_active_dispatches()
        .is_ok_and(|d| !d.is_empty())
    {
        return true;
    }
    if orch_store
        .list_watchable_loops()
        .is_ok_and(|l| !l.is_empty())
    {
        return true;
    }
    orch_store
        .pending_pointer_targets(now_ms)
        .is_ok_and(|p| !p.is_empty())
}

async fn run_orch_cycle(
    orch_store: &OrchStore,
    runtime: &dyn Multiplexer,
    delivery_scheduler: &mut DeliveryScheduler,
    tracker: &FleetTracker,
    ts_ms: i64,
    source: &str,
) -> (crate::orch::ReconcileOutcome, ScheduleOutcome) {
    let reconcile_outcome = match OrchReconciler::reconcile_active_dispatches(
        orch_store, runtime, tracker, ts_ms,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!("orch reconcile failed ({source}): {err:#}");
            Default::default()
        }
    };
    let schedule_outcome = match delivery_scheduler.schedule_pending(orch_store, tracker, ts_ms) {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!("orch pointer scheduling failed ({source}): {err:#}");
            Default::default()
        }
    };
    (reconcile_outcome, schedule_outcome)
}

async fn read_event_line_cancel_safe<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    loop {
        let n = reader.read_until(b'\n', buf).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            let raw = std::mem::take(buf);
            return Ok(Some(String::from_utf8_lossy(&raw).into_owned()));
        }
        if buf.ends_with(b"\n") {
            let raw = std::mem::take(buf);
            return Ok(Some(String::from_utf8_lossy(&raw).into_owned()));
        }
    }
}

async fn drain_ready_event_lines<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    event_buf: &mut Vec<u8>,
    tracker: &mut FleetTracker,
    herdr_connected: &mut bool,
    ts_ms: i64,
    max_drain: usize,
) -> (bool, bool) {
    let mut any_changed = false;
    let mut stream_closed = false;
    for _ in 0..max_drain {
        tokio::select! {
            biased;
            next_res = read_event_line_cancel_safe(reader, event_buf) => {
                match next_res {
                    Ok(Some(next_line)) => {
                        if let Ok(item) = parse_hc_event_line(next_line.trim()) {
                            *herdr_connected = true;
                            if tracker.apply_stream_item(item, ts_ms) {
                                any_changed = true;
                            }
                        }
                    }
                    Ok(None) => {
                        stream_closed = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!("hc events stream read error: {err}");
                        stream_closed = true;
                        break;
                    }
                }
            }
            _ = std::future::ready(()) => break,
        }
    }
    (any_changed, stream_closed)
}

async fn kill_and_reap_events_child(
    event_child_and_reader: &mut Option<(
        tokio::process::Child,
        BufReader<tokio::process::ChildStdout>,
    )>,
) {
    if let Some((mut child, reader)) = event_child_and_reader.take() {
        drop(reader);
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    }
}

/// Runs the single-instance on-demand orchestration & loop relay daemon.
pub async fn run_daemon(
    cfg: CockpitConfig,
    paths: CockpitPaths,
    custom_socket: Option<PathBuf>,
) -> Result<()> {
    run_daemon_with_idle_timeout(
        cfg,
        paths,
        custom_socket,
        Duration::from_secs(DEFAULT_IDLE_SHUTDOWN_SECS),
    )
    .await
}

/// Runs the relay daemon, shutting down cleanly once `idle_timeout` elapses with no active
/// dispatches, watchable loops, pending pointers, or IPC wakeups (`Duration::ZERO` disables).
pub async fn run_daemon_with_idle_timeout(
    cfg: CockpitConfig,
    paths: CockpitPaths,
    custom_socket: Option<PathBuf>,
    idle_timeout: Duration,
) -> Result<()> {
    match select_runtime(&cfg, &paths).await {
        Ok(selected) => {
            let herdr_events = if selected.backend == "herdr" {
                Some(HerdrClient::default())
            } else {
                None
            };
            run_daemon_with_runtime(
                cfg,
                paths,
                custom_socket,
                selected.mux,
                herdr_events,
                idle_timeout,
            )
            .await
        }
        Err(_) => {
            run_daemon_with_herdr(
                cfg,
                paths,
                custom_socket,
                HerdrClient::default(),
                idle_timeout,
            )
            .await
        }
    }
}

async fn run_daemon_with_herdr(
    cfg: CockpitConfig,
    paths: CockpitPaths,
    custom_socket: Option<PathBuf>,
    herdr: HerdrClient,
    idle_timeout: Duration,
) -> Result<()> {
    let runtime: Arc<dyn Multiplexer> = Arc::new(herdr.clone());
    run_daemon_with_runtime(
        cfg,
        paths,
        custom_socket,
        runtime,
        Some(herdr),
        idle_timeout,
    )
    .await
}

pub async fn run_daemon_with_runtime(
    cfg: CockpitConfig,
    paths: CockpitPaths,
    custom_socket: Option<PathBuf>,
    runtime: Arc<dyn Multiplexer>,
    herdr_events: Option<HerdrClient>,
    idle_timeout: Duration,
) -> Result<()> {
    paths.ensure_dirs()?;
    let lock_path = paths.lock_file();
    let Some(_lock_guard) = DaemonLock::try_acquire(&lock_path)? else {
        tracing::info!("Another tchelvis daemon instance holds daemon.lock; exiting");
        return Ok(());
    };

    let sock_path = custom_socket.unwrap_or_else(|| paths.socket_file());
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed binding Unix socket at {}", sock_path.display()))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    let orch_store = OrchStore::open(&paths.orch_db_file())?;
    let mut tracker = FleetTracker::new();
    let pid = std::process::id();

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut herdr_connected = match runtime.list().await {
        Ok(terms) => {
            tracker.apply_snapshot(terms, now_ms);
            true
        }
        Err(_) => false,
    };

    let (orch_wake_tx, mut orch_wake_rx) = mpsc::channel::<()>(32);
    let mut event_child_and_reader = herdr_events
        .as_ref()
        .and_then(|h| h.spawn_events_stream().ok());
    let mut event_buf: Vec<u8> = Vec::new();
    let (mut pane_event_rx, poll_handle) = if runtime.capabilities().native_events {
        (runtime.events(), None)
    } else {
        let poll_ms = cfg.runtime.poll_interval_ms.max(100);
        let (rx, handle) =
            PollingEventSource::spawn(Arc::clone(&runtime), Duration::from_millis(poll_ms));
        (Some(rx), Some(handle))
    };

    let tick_ms = if !idle_timeout.is_zero() && idle_timeout < Duration::from_millis(500) {
        (idle_timeout.as_millis() as u64 / 3).max(10)
    } else {
        500
    };
    let mut orch_tick = tokio::time::interval(Duration::from_millis(tick_ms));
    let mut reconcile_tick = tokio::time::interval(Duration::from_secs(5));
    let mut delivery_scheduler = DeliveryScheduler::new(Arc::clone(&runtime));
    let mut heartbeat_stall_tracker = crate::loops::watch::HeartbeatStallTracker::new();
    let mut last_active = Instant::now();

    loop {
        let has_event_stream = event_child_and_reader.is_some();
        let has_pane_event_rx = pane_event_rx.is_some();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            conn_res = listener.accept() => {
                if let Ok((stream, _)) = conn_res {
                    let o_tx = orch_wake_tx.clone();
                    tokio::spawn(async move {
                        let _ = handle_ipc_client(stream, o_tx, pid).await;
                    });
                }
            }
            Some(()) = orch_wake_rx.recv() => {
                last_active = Instant::now();
                let ts_ms = chrono::Utc::now().timestamp_millis();
                if herdr_connected {
                    if let Err(err) = crate::loops::watch::watch_loops_with_tracker(
                        &orch_store,
                        &tracker,
                        &crate::loops::watch::LinuxProcTable,
                        ts_ms,
                        &mut heartbeat_stall_tracker,
                    ) {
                        tracing::warn!("loop watch failed (wake): {err:#}");
                    }
                }
                let _ = run_orch_cycle(
                    &orch_store,
                    runtime.as_ref(),
                    &mut delivery_scheduler,
                    &tracker,
                    ts_ms,
                    "wake",
                )
                .await;
            }
            Some(completed) = delivery_scheduler.recv_completed() => {
                last_active = Instant::now();
                let ts_ms = chrono::Utc::now().timestamp_millis();
                match delivery_scheduler.handle_completed(&orch_store, completed, ts_ms) {
                    Ok(true) => {
                        let _ = delivery_scheduler.schedule_pending(&orch_store, &tracker, ts_ms);
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!("orch pointer completion update failed: {err:#}");
                    }
                }
            }
            line_res = async {
                if let Some((_, ref mut reader)) = event_child_and_reader {
                    read_event_line_cancel_safe(reader, &mut event_buf).await
                } else {
                    std::future::pending().await
                }
            }, if has_event_stream => {
                let ts_ms = chrono::Utc::now().timestamp_millis();
                let mut any_changed = false;
                let mut stream_closed = false;

                match line_res {
                    Ok(Some(line)) => {
                        if let Ok(item) = parse_hc_event_line(line.trim()) {
                            herdr_connected = true;
                            if tracker.apply_stream_item(item, ts_ms) {
                                any_changed = true;
                            }
                        }
                        if let Some((_, ref mut reader)) = event_child_and_reader {
                            let (drained_changed, drained_closed) = drain_ready_event_lines(
                                reader,
                                &mut event_buf,
                                &mut tracker,
                                &mut herdr_connected,
                                ts_ms,
                                MAX_DRAIN_EVENT_LINES,
                            )
                            .await;
                            any_changed |= drained_changed;
                            stream_closed |= drained_closed;
                        }
                    }
                    Ok(None) => {
                        stream_closed = true;
                    }
                    Err(err) => {
                        tracing::warn!("hc events stream read error: {err}");
                        stream_closed = true;
                    }
                }

                if stream_closed {
                    kill_and_reap_events_child(&mut event_child_and_reader).await;
                    event_buf.clear();
                }

                if any_changed && has_active_work(&orch_store, &delivery_scheduler, ts_ms) {
                    last_active = Instant::now();
                    let _ = run_orch_cycle(
                        &orch_store,
                        runtime.as_ref(),
                        &mut delivery_scheduler,
                        &tracker,
                        ts_ms,
                        "event",
                    )
                    .await;
                }
            }
            Some(ev) = async {
                if let Some(ref mut rx) = pane_event_rx {
                    rx.recv().await
                } else {
                    std::future::pending().await
                }
            }, if has_pane_event_rx => {
                let ts_ms = chrono::Utc::now().timestamp_millis();
                herdr_connected = true;
                let mut any_changed = tracker.apply_pane_event(ev, ts_ms);
                if let Some(ref mut rx) = pane_event_rx {
                    for _ in 0..MAX_DRAIN_EVENT_LINES {
                        match rx.try_recv() {
                            Ok(next_ev) => {
                                any_changed |= tracker.apply_pane_event(next_ev, ts_ms);
                            }
                            Err(_) => break,
                        }
                    }
                }
                if any_changed && has_active_work(&orch_store, &delivery_scheduler, ts_ms) {
                    last_active = Instant::now();
                    let _ = run_orch_cycle(
                        &orch_store,
                        runtime.as_ref(),
                        &mut delivery_scheduler,
                        &tracker,
                        ts_ms,
                        "event",
                    )
                    .await;
                }
            }
            _ = orch_tick.tick() => {
                let ts_ms = chrono::Utc::now().timestamp_millis();
                if has_active_work(&orch_store, &delivery_scheduler, ts_ms) {
                    last_active = Instant::now();
                    let _ = run_orch_cycle(
                        &orch_store,
                        runtime.as_ref(),
                        &mut delivery_scheduler,
                        &tracker,
                        ts_ms,
                        "tick",
                    )
                    .await;
                } else if !idle_timeout.is_zero() && last_active.elapsed() >= idle_timeout {
                    tracing::info!(
                        idle_secs = idle_timeout.as_secs(),
                        "tchelvis relay daemon idle timeout reached; shutting down"
                    );
                    break;
                }
            }
            _ = reconcile_tick.tick() => {
                let ts_ms = chrono::Utc::now().timestamp_millis();
                if event_child_and_reader.is_none() {
                    event_buf.clear();
                    event_child_and_reader = herdr_events
                        .as_ref()
                        .and_then(|h| h.spawn_events_stream().ok());
                }
                if !has_active_work(&orch_store, &delivery_scheduler, ts_ms) {
                    continue;
                }
                last_active = Instant::now();
                match runtime.list().await {
                    Ok(terms) => {
                        herdr_connected = true;
                        tracker.apply_snapshot(terms, ts_ms);
                        if let Err(err) = crate::loops::watch::watch_loops_with_tracker(
                            &orch_store,
                            &tracker,
                            &crate::loops::watch::LinuxProcTable,
                            ts_ms,
                            &mut heartbeat_stall_tracker,
                        ) {
                            tracing::warn!("loop watch failed (reconcile): {err:#}");
                        }
                        let _ = run_orch_cycle(
                            &orch_store,
                            runtime.as_ref(),
                            &mut delivery_scheduler,
                            &tracker,
                            ts_ms,
                            "reconcile",
                        )
                        .await;
                    }
                    Err(err) => {
                        tracing::warn!("runtime list failed during reconcile: {err:#}");
                        herdr_connected = false;
                    }
                }
            }
        }
    }

    if let Some(handle) = poll_handle {
        handle.abort();
    }
    kill_and_reap_events_child(&mut event_child_and_reader).await;
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

async fn handle_ipc_client(
    stream: UnixStream,
    orch_wake_tx: mpsc::Sender<()>,
    pid: u32,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut req_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut req_line)).await??;
    if n == 0 {
        return Ok(());
    }
    let req: IpcRequest = serde_json::from_str(req_line.trim())?;

    match req.op {
        IpcOp::Ping => {
            let reply = format!("{{\"ok\":true,\"pid\":{pid}}}\n");
            write_half.write_all(reply.as_bytes()).await?;
        }
        IpcOp::OrchWake => {
            let _ = orch_wake_tx.try_send(());
            write_half.write_all(b"{\"ok\":true}\n").await?;
        }
    }
    Ok(())
}

pub async fn query_socket_once<T: serde::de::DeserializeOwned>(
    sock_path: &Path,
    req: &IpcRequest,
) -> Result<T> {
    let stream = tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(sock_path))
        .await
        .context("socket connect timeout")??;
    let (read_half, mut write_half) = stream.into_split();
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    write_half.write_all(line.as_bytes()).await?;
    write_half.flush().await?;

    let mut reader = BufReader::new(read_half);
    let mut resp_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut resp_line))
        .await
        .context("socket read timeout")??;
    if n == 0 {
        bail!("empty response from tchelvis.sock");
    }
    Ok(serde_json::from_str(resp_line.trim())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_daemon_lock_prevents_second_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_file = tmp.path().join("daemon.lock");
        let lock1 = DaemonLock::try_acquire(&lock_file).unwrap();
        assert!(lock1.is_some());
        let lock2 = DaemonLock::try_acquire(&lock_file).unwrap();
        assert!(lock2.is_none());
        drop(lock1);
        let lock3 = DaemonLock::try_acquire(&lock_file).unwrap();
        assert!(lock3.is_some());
    }

    fn make_test_paths(root: &Path) -> CockpitPaths {
        let paths = CockpitPaths {
            home_dir: root.to_path_buf(),
            config_dir: root.join("cfg"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            runtime_dir: root.join("run"),
        };
        paths.ensure_dirs().unwrap();
        paths
    }

    #[tokio::test]
    async fn ipc_ping_and_orch_wake_reply_ok() {
        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        let (wake_tx, mut wake_rx) = mpsc::channel::<()>(4);

        let srv = tokio::spawn(handle_ipc_client(server_stream, wake_tx.clone(), 4242));
        let (rh, mut wh) = client_stream.into_split();
        wh.write_all(b"{\"op\":\"ping\"}\n").await.unwrap();
        let mut reader = BufReader::new(rh);
        let mut resp = String::new();
        reader.read_line(&mut resp).await.unwrap();
        let val: serde_json::Value = serde_json::from_str(resp.trim()).unwrap();
        assert_eq!(val["ok"], true);
        assert_eq!(val["pid"], 4242);
        srv.await.unwrap().unwrap();

        let (server_stream2, client_stream2) = UnixStream::pair().unwrap();
        let srv2 = tokio::spawn(handle_ipc_client(server_stream2, wake_tx, 4242));
        let (rh2, mut wh2) = client_stream2.into_split();
        wh2.write_all(b"{\"op\":\"orch_wake\"}\n").await.unwrap();
        let mut reader2 = BufReader::new(rh2);
        let mut resp2 = String::new();
        reader2.read_line(&mut resp2).await.unwrap();
        let val2: serde_json::Value = serde_json::from_str(resp2.trim()).unwrap();
        assert_eq!(val2["ok"], true);
        assert!(wake_rx.try_recv().is_ok());
        srv2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn relay_daemon_shuts_down_after_idle_timeout_and_removes_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_test_paths(tmp.path());
        let sock_path = paths.socket_file();
        let cfg = CockpitConfig::default();

        let res = tokio::time::timeout(
            Duration::from_secs(10),
            run_daemon_with_herdr(
                cfg,
                paths,
                Some(sock_path.clone()),
                HerdrClient::new("/nonexistent-hc"),
                Duration::from_millis(80),
            ),
        )
        .await
        .expect("daemon should exit promptly on idle timeout");
        assert!(res.is_ok());
        assert!(!sock_path.exists());
    }

    struct KillOnDrop(Option<libc::pid_t>);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[tokio::test]
    async fn ensure_daemon_running_detaches_from_controlling_tty_and_survives_sighup() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_test_paths(tmp.path());
        let sock_path = paths.socket_file();
        let info_path = tmp.path().join("daemon-info.json");
        let fake_exe = tmp.path().join("fake-daemon");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, socket, sys

sock_path = {sock:?}
info_path = {info:?}

stat = open("/proc/self/stat").read()
after_comm = stat.rsplit(")", 1)[1].split()
tty_nr = int(after_comm[4])

info = {{
    "pid": os.getpid(),
    "sid": os.getsid(0),
    "pgid": os.getpgrp(),
    "tty_nr": tty_nr,
    "fds": [os.path.realpath(f"/proc/self/fd/{{fd}}") for fd in (0, 1, 2)],
}}

srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(16)

tmp_info = info_path + ".tmp"
with open(tmp_info, "w") as f:
    json.dump(info, f)
os.replace(tmp_info, info_path)

while True:
    conn, _ = srv.accept()
    try:
        data = conn.recv(4096)
        if data:
            conn.sendall(b'{{"ok":true}}\n')
    finally:
        conn.close()
"#,
            sock = sock_path.to_string_lossy(),
            info = info_path.to_string_lossy(),
        );

        fs::write(&fake_exe, script).unwrap();
        fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o755)).unwrap();

        ensure_daemon_running_with_exe(&paths, &fake_exe, Duration::from_millis(20), 50)
            .await
            .expect("fake daemon should start and accept connections");

        let raw = fs::read_to_string(&info_path).expect("daemon info should be written");
        let info: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let pid = info["pid"].as_i64().unwrap() as libc::pid_t;
        let _guard = KillOnDrop(Some(pid));

        let sid = info["sid"].as_i64().unwrap() as libc::pid_t;
        let pgid = info["pgid"].as_i64().unwrap() as libc::pid_t;
        let tty_nr = info["tty_nr"].as_i64().unwrap();
        let fds = info["fds"].as_array().unwrap();

        assert_eq!(sid, pid, "daemon should run in its own session (setsid)");
        assert_eq!(pgid, pid, "daemon should lead its own process group");
        assert_eq!(tty_nr, 0, "daemon should have no controlling terminal");
        assert_eq!(fds[0], "/dev/null");
        assert_eq!(fds[1], "/dev/null");
        assert_eq!(fds[2], "/dev/null");

        // Send SIGHUP and verify the daemon ignores it and remains reachable.
        let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
        assert_eq!(rc, 0, "kill(SIGHUP) should succeed");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let alive_rc = unsafe { libc::kill(pid, 0) };
        assert_eq!(alive_rc, 0, "daemon should survive SIGHUP");

        let resp: serde_json::Value =
            query_socket_once(&sock_path, &IpcRequest { op: IpcOp::Ping })
                .await
                .expect("daemon should still respond to ping after SIGHUP");
        assert_eq!(resp["ok"], true);
    }

    #[tokio::test]
    async fn wake_or_ensure_daemon_respawns_when_socket_absent_and_delivers_wake() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_test_paths(tmp.path());
        let sock_path = paths.socket_file();

        // Case A: socket is already listening -> wakes without spawning.
        let listener = UnixListener::bind(&sock_path).unwrap();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rh, mut wh) = stream.into_split();
            let mut reader = BufReader::new(rh);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            wh.write_all(b"{\"ok\":true}\n").await.unwrap();
            line
        });

        wake_or_ensure_daemon_with_exe(
            &paths,
            Path::new("/nonexistent-tchelvis-exe"),
            Duration::from_millis(20),
            10,
        )
        .await;

        let received = server_task.await.unwrap();
        let req: IpcRequest = serde_json::from_str(received.trim()).unwrap();
        assert_eq!(req.op, IpcOp::OrchWake);

        // Case B: socket absent -> spawns daemon and delivers OrchWake.
        let _ = fs::remove_file(&sock_path);
        let marker_path = tmp.path().join("wake-marker.txt");
        let fake_exe = tmp.path().join("fake-wake-daemon");
        let script = format!(
            r#"#!/usr/bin/env python3
import socket

sock_path = {sock:?}
marker_path = {marker:?}

srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(16)

while True:
    conn, _ = srv.accept()
    try:
        data = conn.recv(4096)
        if data:
            text = data.decode("utf-8", errors="replace").strip()
            with open(marker_path, "a") as f:
                f.write(text + "\n")
            conn.sendall(b'{{"ok":true}}\n')
            if "orch_wake" in text:
                break
    finally:
        conn.close()
"#,
            sock = sock_path.to_string_lossy(),
            marker = marker_path.to_string_lossy(),
        );
        fs::write(&fake_exe, script).unwrap();
        fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o755)).unwrap();

        wake_or_ensure_daemon_with_exe(&paths, &fake_exe, Duration::from_millis(20), 50).await;

        let marker = fs::read_to_string(&marker_path)
            .expect("respawned fake daemon should have recorded the wake request");
        assert!(
            marker.contains("orch_wake"),
            "expected orch_wake in marker, got: {marker:?}"
        );
    }
}
