use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static WAITER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Guard holding a heavy-execution slot; releases the slot automatically on drop.
pub struct HeavySlotGuard {
    _slot_file: Option<File>,
}

impl HeavySlotGuard {
    pub fn noop() -> Self {
        Self { _slot_file: None }
    }
}

impl Drop for HeavySlotGuard {
    fn drop(&mut self) {
        if let Some(ref f) = self._slot_file {
            let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

pub enum AcquireOutcome {
    Acquired(HeavySlotGuard),
    Cancelled,
}

pub trait HeavyQueue: Send + Sync {
    fn acquire(&self, cancel: &AtomicBool, on_wait: &dyn Fn()) -> Result<AcquireOutcome>;
}

/// Cross-process and cross-thread FIFO heavy-stage semaphore backed by `flock(2)`.
///
/// Crash-safe: if any process exits or is killed while waiting or holding a slot,
/// the OS kernel releases its `flock` immediately.
pub struct FlockHeavyQueue {
    queue_dir: PathBuf,
    max_heavy: u32,
    poll_interval: Duration,
}

impl FlockHeavyQueue {
    pub fn new(state_dir: &Path, max_heavy: u32) -> Self {
        Self {
            queue_dir: state_dir.join("heavy-queue"),
            max_heavy: max_heavy.max(1),
            poll_interval: Duration::from_millis(50),
        }
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    fn try_acquire_any_slot(&self) -> Result<Option<HeavySlotGuard>> {
        for slot in 0..self.max_heavy {
            let slot_path = self.queue_dir.join(format!("slot-{slot}.lock"));
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .mode(0o600)
                .open(&slot_path)
                .with_context(|| format!("falha ao abrir slot pesado {}", slot_path.display()))?;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Some(HeavySlotGuard {
                    _slot_file: Some(file),
                }));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(err).with_context(|| {
                    format!("falha ao adquirir slot pesado {}", slot_path.display())
                });
            }
        }
        Ok(None)
    }

    /// Counts live waiters ordered ahead of `my_name`, cleaning up stale waiter files
    /// whose owning process has exited.
    fn live_waiters_ahead(&self, waiters_dir: &Path, my_name: &str) -> usize {
        let Ok(entries) = fs::read_dir(waiters_dir) else {
            return 0;
        };
        let mut ahead = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str < my_name && name_str.ends_with(".wait") {
                ahead.push(entry.path());
            }
        }
        let mut live = 0usize;
        for path in ahead {
            if let Ok(f) = OpenOptions::new().read(true).write(true).open(&path) {
                let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    // Owning process is gone; clean up stale waiter ticket.
                    let _ = fs::remove_file(&path);
                    let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
                } else if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                    live += 1;
                }
            }
        }
        live
    }
}

struct WaiterTicket {
    path: PathBuf,
    file: File,
}

impl Drop for WaiterTicket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl HeavyQueue for FlockHeavyQueue {
    fn acquire(&self, cancel: &AtomicBool, on_wait: &dyn Fn()) -> Result<AcquireOutcome> {
        let waiters_dir = self.queue_dir.join("waiters");
        fs::create_dir_all(&waiters_dir).with_context(|| {
            format!(
                "falha ao criar diretório da fila pesada {}",
                waiters_dir.display()
            )
        })?;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = WAITER_SEQ.fetch_add(1, Ordering::Relaxed);
        let my_name = format!("{nanos:020}-{:08}-{seq:06}.wait", std::process::id());
        let waiter_path = waiters_dir.join(&my_name);
        let waiter_file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&waiter_path)
            .with_context(|| format!("falha ao criar ticket de fila {}", waiter_path.display()))?;
        let rc = unsafe { libc::flock(waiter_file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            let _ = fs::remove_file(&waiter_path);
            return Err(io::Error::last_os_error()).with_context(|| {
                format!("falha ao travar ticket de fila {}", waiter_path.display())
            });
        }
        let _ticket = WaiterTicket {
            path: waiter_path,
            file: waiter_file,
        };

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(AcquireOutcome::Cancelled);
            }
            if self.live_waiters_ahead(&waiters_dir, &my_name) < self.max_heavy as usize {
                if let Some(guard) = self.try_acquire_any_slot()? {
                    return Ok(AcquireOutcome::Acquired(guard));
                }
            }
            on_wait();
            std::thread::sleep(self.poll_interval);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn max_heavy_one_serializes_concurrent_acquirers_and_respects_cancel() {
        let tmp = TempDir::new().unwrap();
        let q1 = Arc::new(
            FlockHeavyQueue::new(tmp.path(), 1).with_poll_interval(Duration::from_millis(15)),
        );
        let q2 = Arc::clone(&q1);
        let cancel1 = Arc::new(AtomicBool::new(false));
        let cancel2 = Arc::new(AtomicBool::new(false));

        let g1 = match q1.acquire(&cancel1, &|| {}).unwrap() {
            AcquireOutcome::Acquired(g) => g,
            AcquireOutcome::Cancelled => panic!("unexpected cancel"),
        };

        let started = Arc::new(AtomicBool::new(false));
        let started_t = Arc::clone(&started);
        let c2 = Arc::clone(&cancel2);
        let t = std::thread::spawn(move || {
            let res = q2.acquire(&c2, &|| {}).unwrap();
            started_t.store(true, Ordering::SeqCst);
            matches!(res, AcquireOutcome::Acquired(_))
        });

        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !started.load(Ordering::SeqCst),
            "second acquirer must wait while slot 0 is held"
        );

        drop(g1);
        assert!(
            t.join().unwrap(),
            "second acquirer must proceed after release"
        );

        // Verify cancellation while queued
        let g3 = match q1.acquire(&cancel1, &|| {}).unwrap() {
            AcquireOutcome::Acquired(g) => g,
            AcquireOutcome::Cancelled => panic!("unexpected cancel"),
        };
        let cancel_waiter = Arc::new(AtomicBool::new(false));
        let cw = Arc::clone(&cancel_waiter);
        let q3 = Arc::clone(&q1);
        let t2 = std::thread::spawn(move || {
            matches!(q3.acquire(&cw, &|| {}).unwrap(), AcquireOutcome::Cancelled)
        });
        std::thread::sleep(Duration::from_millis(50));
        cancel_waiter.store(true, Ordering::SeqCst);
        assert!(t2.join().unwrap(), "queued acquirer must honour cancel");
        drop(g3);
    }
}
