use crate::runtime::osc7501::{Osc7501Event, Osc7501Parser};
use anyhow::{bail, Context};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

static SIGWINCH_RECEIVED: AtomicBool = AtomicBool::new(false);
static SIGINT_RECEIVED: AtomicBool = AtomicBool::new(false);
static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    SIGWINCH_RECEIVED.store(true, Ordering::Release);
}

extern "C" fn handle_sigint(_sig: libc::c_int) {
    SIGINT_RECEIVED.store(true, Ordering::Release);
}

extern "C" fn handle_sigterm(_sig: libc::c_int) {
    SIGTERM_RECEIVED.store(true, Ordering::Release);
}

struct TermiosGuard {
    fd: RawFd,
    orig: libc::termios,
}

impl TermiosGuard {
    fn enter_raw_if_tty(fd: RawFd) -> anyhow::Result<Option<Self>> {
        if unsafe { libc::isatty(fd) } != 1 {
            return Ok(None);
        }
        let mut orig = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(std::io::Error::last_os_error()).context("tcgetattr failed");
        }
        let mut raw = orig;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(std::io::Error::last_os_error()).context("tcsetattr raw failed");
        }
        Ok(Some(Self { fd, orig }))
    }
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
        }
    }
}

struct SignalGuard {
    prev_winch: libc::sigaction,
    prev_int: libc::sigaction,
    prev_term: libc::sigaction,
}

impl SignalGuard {
    fn install() -> anyhow::Result<Self> {
        SIGWINCH_RECEIVED.store(false, Ordering::Release);
        SIGINT_RECEIVED.store(false, Ordering::Release);
        SIGTERM_RECEIVED.store(false, Ordering::Release);

        let prev_winch = install_handler(libc::SIGWINCH, handle_sigwinch)?;
        let prev_int = install_handler(libc::SIGINT, handle_sigint)?;
        let prev_term = install_handler(libc::SIGTERM, handle_sigterm)?;

        Ok(Self {
            prev_winch,
            prev_int,
            prev_term,
        })
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::sigaction(libc::SIGWINCH, &self.prev_winch, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
        }
    }
}

fn install_handler(
    sig: libc::c_int,
    handler: extern "C" fn(libc::c_int),
) -> anyhow::Result<libc::sigaction> {
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handler as usize;
    sa.sa_flags = 0; // Omit SA_RESTART so poll() wakes immediately with EINTR.
    unsafe { libc::sigemptyset(&mut sa.sa_mask) };

    let mut prev: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(sig, &sa, &mut prev) } != 0 {
        return Err(std::io::Error::last_os_error()).context("sigaction failed");
    }
    Ok(prev)
}

fn open_pty() -> anyhow::Result<(OwnedFd, OwnedFd)> {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("openpty failed");
    }
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    Ok((master, slave))
}

fn sync_winsize(src_fd: RawFd, dst_fd: RawFd) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(src_fd, libc::TIOCGWINSZ, &mut ws) } == 0 {
        unsafe {
            libc::ioctl(dst_fd, libc::TIOCSWINSZ, &ws);
        }
    }
}

fn set_nonblocking(fd: RawFd) -> anyhow::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error()).context("fcntl F_GETFL failed");
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error()).context("fcntl F_SETFL failed");
    }
    Ok(())
}

fn write_all_nonblocking(fd: RawFd, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if written > 0 {
            data = &data[written as usize..];
            continue;
        }
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wrote 0 bytes to pty master",
            ));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 50) };
            }
            _ => return Err(err),
        }
    }
    Ok(())
}

/// Runs `argv` inside an intermediary PTY, forwarding I/O, terminal resizes, and signals while
/// parsing OSC 7501 status sequences from the child output and emitting unmodified bytes to stdout.
pub fn run_exec_shim<F>(argv: &[String], mut on_status: F) -> anyhow::Result<i32>
where
    F: FnMut(Osc7501Event) + Send + 'static,
{
    if argv.is_empty() {
        bail!("exec shim requires a non-empty command");
    }

    let (master_fd, slave_fd) = open_pty()?;
    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

    let _termios_guard = TermiosGuard::enter_raw_if_tty(libc::STDIN_FILENO)?;
    if _termios_guard.is_some() {
        sync_winsize(libc::STDIN_FILENO, master_raw);
    }

    let _signal_guard = SignalGuard::install()?;

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    unsafe {
        cmd.pre_exec(move || {
            libc::close(master_raw);
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(slave_raw, libc::STDIN_FILENO) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(slave_raw, libc::STDOUT_FILENO) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(slave_raw, libc::STDERR_FILENO) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if slave_raw > libc::STDERR_FILENO {
                libc::close(slave_raw);
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("failed to spawn child process")?;
    drop(slave_fd);

    set_nonblocking(master_raw)?;

    let child_pgid = child.id() as libc::pid_t;
    let mut parser = Osc7501Parser::new();
    let mut stdin_open = true;
    let mut stdout = std::io::stdout();
    let mut buf = [0u8; 4096];

    loop {
        if SIGWINCH_RECEIVED.swap(false, Ordering::AcqRel) {
            sync_winsize(libc::STDIN_FILENO, master_raw);
        }
        if SIGINT_RECEIVED.swap(false, Ordering::AcqRel) {
            unsafe {
                libc::kill(-child_pgid, libc::SIGINT);
            }
        }
        if SIGTERM_RECEIVED.swap(false, Ordering::AcqRel) {
            unsafe {
                libc::kill(-child_pgid, libc::SIGTERM);
            }
        }

        let mut fds = [
            libc::pollfd {
                fd: master_raw,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if stdin_open { 2 } else { 1 };

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, 100) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err).context("poll failed");
        }

        let master_revents = fds[0].revents;
        if master_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut master_closed = false;
            loop {
                let n = unsafe { libc::read(master_raw, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let chunk = &buf[..n as usize];
                    for ev in parser.feed(chunk) {
                        on_status(ev);
                    }
                    stdout.write_all(chunk)?;
                    stdout.flush()?;
                } else if n == 0 {
                    master_closed = true;
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    match err.raw_os_error() {
                        Some(libc::EAGAIN) => break,
                        Some(libc::EINTR) => continue,
                        Some(libc::EIO) => {
                            master_closed = true;
                            break;
                        }
                        _ => return Err(err).context("failed reading from pty master"),
                    }
                }
            }
            if master_closed {
                break;
            }
        }

        if stdin_open {
            let stdin_revents = fds[1].revents;
            if stdin_revents & libc::POLLIN != 0 {
                let n =
                    unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    if write_all_nonblocking(master_raw, &buf[..n as usize]).is_err() {
                        stdin_open = false;
                    }
                } else if n == 0 {
                    stdin_open = false;
                } else {
                    let err = std::io::Error::last_os_error();
                    if !matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                        stdin_open = false;
                    }
                }
            } else if stdin_revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                stdin_open = false;
            }
        }
    }

    let status = child.wait().context("failed to wait for child process")?;
    let exit_code = status
        .code()
        .unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1));
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::model::{ProgramState, ProgramStatus};
    use std::sync::{Arc, Mutex};

    #[test]
    fn captures_osc7501_and_preserves_exit_code() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);

        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            r#"printf "\033]7501;state=working:app=test\033\\"; exit 7"#.to_string(),
        ];

        let code = run_exec_shim(&argv, move |ev| {
            events_cb.lock().expect("lock events").push(ev);
        })
        .expect("run_exec_shim succeeds");

        assert_eq!(code, 7);
        let captured = events.lock().expect("lock events");
        assert_eq!(
            captured.as_slice(),
            &[Osc7501Event::Status(ProgramStatus {
                state: ProgramState::Working,
                kind: None,
                msg: None,
                app: Some("test".to_string()),
                since_ms: 0,
            })]
        );
    }

    #[test]
    fn rejects_empty_argv() {
        let err = run_exec_shim(&[], |_| {}).expect_err("empty argv must fail");
        assert!(err.to_string().contains("non-empty"));
    }
}
