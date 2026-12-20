//! Lightweight interactive emergency PTY shell manager for `pa-helper`.
//!
//! Modeled directly on `dsh-remote`'s minimal terminal design (ADR-094 #5):
//! - Five primitives: `open`, `input`, `output`, `resize`, `close`.
//! - 256 KiB bounded output ring with monotonic `offset` / `next_offset` / `lossy`.
//! - 30-minute idle timeout, hard cap of 8 concurrent sessions, clean reap on
//!   close or helper stdin EOF, and NO auto-reconnect.
//! - Account-level permission boundary (`账号权限边界，不是工作区沙箱`), requiring
//!   explicit `confirm_account_shell: true` before opening.

use std::{
    collections::{HashMap, VecDeque},
    env,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    fcntl::{FcntlArg, FdFlag, fcntl},
    pty::{Winsize, openpty},
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use pa_plugin_protocol::{
    CONFLICT, NOT_FOUND, NOT_READY, RpcError,
    workspace::{
        ACCOUNT_SHELL_BOUNDARY, ACCOUNT_SHELL_WARNING, RemoteEffect, ShellCloseParams,
        ShellCloseResult, ShellInputParams, ShellInputResult, ShellOpenParams, ShellOpenResult,
        ShellOutputParams, ShellOutputResult, ShellResizeParams, ShellResizeResult,
    },
};
use serde_json::json;
use uuid::Uuid;

use crate::fs_ops::{coded_error, normalize_rel_path, resolve_existing_confined};

pub const SHELL_RING_BYTES: usize = 256 * 1024;
pub const SHELL_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const SHELL_MAX_SESSIONS: usize = 8;
const DEFAULT_OUTPUT_MAX_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_READ_BYTES: usize = 256 * 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[allow(unsafe_code)]
fn set_pty_winsize(master_fd: i32, cols: u16, rows: u16) -> io::Result<()> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `master_fd` is a live PTY master descriptor owned by the caller,
    // and `ws` is a valid stack-allocated `libc::winsize` passed to `TIOCSWINSZ`.
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(unsafe_code)]
fn attach_controlling_tty_pre_exec(cmd: &mut Command) {
    // SAFETY: The closure runs in the forked child before `exec` and invokes only
    // async-signal-safe POSIX syscalls (`setsid`, `ioctl(0, TIOCSCTTY, 0)`) with
    // zero allocations or locks.
    unsafe {
        cmd.pre_exec(|| {
            #[cfg(target_os = "linux")]
            {
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

struct ShellRing {
    buf: VecDeque<u8>,
    capacity: usize,
    base_offset: u64,
    total_written: u64,
}

impl ShellRing {
    fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(16 * 1024)),
            capacity,
            base_offset: 0,
            total_written: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.capacity {
            let keep = &data[data.len() - self.capacity..];
            self.buf.clear();
            self.buf.extend(keep);
            self.total_written = self.total_written.saturating_add(data.len() as u64);
            self.base_offset = self.total_written.saturating_sub(self.buf.len() as u64);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.base_offset = self.base_offset.saturating_add(overflow as u64);
        }
        self.buf.extend(data);
        self.total_written = self.total_written.saturating_add(data.len() as u64);
    }

    fn read_from(&self, requested: u64, max_bytes: usize) -> (u64, u64, bool, Vec<u8>, bool) {
        let lossy = requested < self.base_offset;
        let effective = requested.max(self.base_offset).min(self.total_written);
        let start_idx = (effective - self.base_offset) as usize;
        let avail = self.buf.len().saturating_sub(start_idx);
        let take = avail.min(max_bytes);
        let mut bytes: Vec<u8> = self
            .buf
            .iter()
            .skip(start_idx)
            .take(take)
            .copied()
            .collect();
        let mut next = effective.saturating_add(bytes.len() as u64);
        let mut has_more = next < self.total_written;
        if has_more
            && let Err(err) = std::str::from_utf8(&bytes)
            && err.error_len().is_none()
            && err.valid_up_to() > 0
        {
            let valid = err.valid_up_to();
            bytes.truncate(valid);
            next = effective.saturating_add(valid as u64);
            has_more = true;
        }
        (effective, next, lossy, bytes, has_more)
    }
}

struct ShellState {
    ring: ShellRing,
    last_seen: Instant,
    cols: u16,
    rows: u16,
    closed: bool,
    exit_code: Option<i32>,
    signal: Option<i32>,
    note: Option<String>,
}

struct ShellSession {
    master_write: Mutex<Option<File>>,
    close_flag: Arc<AtomicBool>,
    state: Arc<Mutex<ShellState>>,
}

pub struct ShellManager {
    idle_timeout: Duration,
    sessions: Mutex<HashMap<String, Arc<ShellSession>>>,
}

impl ShellManager {
    pub fn new(idle_timeout: Duration) -> Self {
        Self {
            idle_timeout,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn shutdown(&self) {
        let drained: Vec<Arc<ShellSession>> = if let Ok(mut guard) = self.sessions.lock() {
            guard.drain().map(|(_, sess)| sess).collect()
        } else {
            Vec::new()
        };
        for sess in &drained {
            sess.close_flag.store(true, Ordering::Release);
            if let Ok(mut writer) = sess.master_write.lock() {
                let _ = writer.take();
            }
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if drained
                .iter()
                .all(|s| s.state.lock().map(|st| st.closed).unwrap_or(true))
            {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn open(
        &self,
        root_canon: &Path,
        params: ShellOpenParams,
    ) -> Result<ShellOpenResult, RpcError> {
        if !params.confirm_account_shell {
            return Err(RpcError::new(
                CONFLICT,
                "explicit confirmation is required to open an account-level emergency shell",
            )
            .with_data(json!({
                "code": "account_shell_confirmation_required",
                "boundary": ACCOUNT_SHELL_BOUNDARY,
                "warning": ACCOUNT_SHELL_WARNING,
                "effect": RemoteEffect::None,
            })));
        }

        let (rel_cwd, _) = normalize_rel_path(params.cwd.as_deref().unwrap_or(""), true)?;
        let start_dir = resolve_existing_confined(root_canon, &rel_cwd)?;
        if !start_dir.is_dir() {
            return Err(RpcError::invalid_params("shell cwd is not a directory"));
        }

        let cols = params.cols.clamp(2, 1000);
        let rows = params.rows.clamp(2, 1000);

        // Reclaim closed sessions before enforcing active session cap.
        {
            let mut guard = self
                .sessions
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell lock poisoned"))?;
            guard.retain(|_, s| s.state.lock().map(|st| !st.closed).unwrap_or(false));
            if guard.len() >= SHELL_MAX_SESSIONS {
                return Err(coded_error(
                    CONFLICT,
                    "shell_limit_reached",
                    "maximum concurrent emergency shell sessions reached",
                ));
            }
        }

        let ws = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(Some(&ws), None).map_err(|err| {
            coded_error(
                NOT_READY,
                "pty_open_failed",
                format!("failed to allocate remote PTY: {err}"),
            )
        })?;
        let master_fd: OwnedFd = pty.master;
        let slave_fd: OwnedFd = pty.slave;
        // Mark PTY descriptors CLOEXEC so child shells and concurrent processes never
        // inherit the PTY master (Stdio::from dup2s slave onto fds 0/1/2 without CLOEXEC).
        for fd in [&master_fd, &slave_fd] {
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(|_| {
                coded_error(
                    NOT_READY,
                    "pty_open_failed",
                    "failed to set FD_CLOEXEC on PTY",
                )
            })?;
        }

        let master_read_fd = master_fd.try_clone().map_err(|_| {
            coded_error(
                NOT_READY,
                "pty_open_failed",
                "failed to clone PTY master fd",
            )
        })?;
        let slave_stdout = slave_fd.try_clone().map_err(|_| {
            coded_error(NOT_READY, "pty_open_failed", "failed to clone PTY slave fd")
        })?;
        let slave_stderr = slave_fd.try_clone().map_err(|_| {
            coded_error(NOT_READY, "pty_open_failed", "failed to clone PTY slave fd")
        })?;

        let shell_prog = pick_user_shell();
        let mut cmd = Command::new(&shell_prog);
        cmd.current_dir(&start_dir)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(Stdio::from(slave_fd))
            .stdout(Stdio::from(slave_stdout))
            .stderr(Stdio::from(slave_stderr));
        attach_controlling_tty_pre_exec(&mut cmd);

        let mut child = cmd.spawn().map_err(|err| {
            coded_error(
                NOT_READY,
                "shell_spawn_failed",
                format!(
                    "failed to spawn remote shell '{}': {}",
                    shell_prog,
                    err.kind()
                ),
            )
        })?;

        let master_write = File::from(master_fd);
        let mut master_read = File::from(master_read_fd);

        let close_flag = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ShellState {
            ring: ShellRing::new(SHELL_RING_BYTES),
            last_seen: Instant::now(),
            cols,
            rows,
            closed: false,
            exit_code: None,
            signal: None,
            note: None,
        }));

        // Reader thread drains PTY master into the bounded ring until EOF/EIO.
        let read_state = Arc::clone(&state);
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match master_read.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut st) = read_state.lock() {
                            st.ring.push(&chunk[..n]);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        // Reaper thread enforces close requests and idle timeout with clean kill/wait.
        let reaper_flag = Arc::clone(&close_flag);
        let reaper_state = Arc::clone(&state);
        let idle_timeout = self.idle_timeout;
        let child_pgid = i32::try_from(child.id()).ok().map(Pid::from_raw);
        let kill_session = move |child: &mut std::process::Child| {
            if let Some(pgid) = child_pgid {
                let _ = killpg(pgid, Signal::SIGHUP);
                let _ = killpg(pgid, Signal::SIGKILL);
            }
            let _ = child.kill();
        };
        thread::spawn(move || {
            let mut close_reason: Option<&'static str> = None;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Some(st),
                    Ok(None) => {
                        if reaper_flag.load(Ordering::Acquire) {
                            close_reason = Some("closed by request");
                            kill_session(&mut child);
                            break child.wait().ok();
                        }
                        let expired = reaper_state
                            .lock()
                            .map(|st| st.last_seen.elapsed() >= idle_timeout)
                            .unwrap_or(true);
                        if expired {
                            close_reason = Some("closed after idle timeout");
                            kill_session(&mut child);
                            break child.wait().ok();
                        }
                        thread::sleep(POLL_INTERVAL);
                    }
                    Err(_) => {
                        close_reason = Some("shell wait error");
                        kill_session(&mut child);
                        break child.wait().ok();
                    }
                }
            };
            if let Ok(mut st) = reaper_state.lock() {
                st.closed = true;
                st.exit_code = status.and_then(|s| s.code());
                st.signal = status.and_then(|s| s.signal());
                st.note = Some(close_reason.unwrap_or("shell exited").to_string());
            }
        });

        let shell_id = Uuid::new_v4().to_string();
        let session = Arc::new(ShellSession {
            master_write: Mutex::new(Some(master_write)),
            close_flag,
            state,
        });
        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell lock poisoned"))?;
        guard.insert(shell_id.clone(), session);

        Ok(ShellOpenResult {
            shell_id,
            cols,
            rows,
            boundary: ACCOUNT_SHELL_BOUNDARY.to_string(),
            warning: ACCOUNT_SHELL_WARNING.to_string(),
            effect: RemoteEffect::Applied,
        })
    }

    pub fn input(&self, params: ShellInputParams) -> Result<ShellInputResult, RpcError> {
        if params.data.is_empty() || params.data.len() > MAX_INPUT_BYTES {
            return Err(RpcError::invalid_params("invalid shell input size"));
        }
        let sess = self.get_session(&params.shell_id)?;
        {
            let mut st = sess
                .state
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell state poisoned"))?;
            if st.closed {
                return Err(coded_error(
                    CONFLICT,
                    "shell_closed",
                    "emergency shell session is closed",
                ));
            }
            st.last_seen = Instant::now();
        }
        let bytes = params.data.as_bytes();
        let mut writer_guard = sess
            .master_write
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell writer poisoned"))?;
        let Some(writer) = writer_guard.as_mut() else {
            return Err(coded_error(
                CONFLICT,
                "shell_closed",
                "emergency shell session is closed",
            ));
        };
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|_| coded_error(NOT_READY, "shell_write_failed", "failed to write to PTY"))?;
        Ok(ShellInputResult {
            shell_id: params.shell_id,
            bytes_written: bytes.len(),
        })
    }

    pub fn output(&self, params: ShellOutputParams) -> Result<ShellOutputResult, RpcError> {
        let max_bytes = params
            .max_bytes
            .unwrap_or(DEFAULT_OUTPUT_MAX_BYTES)
            .clamp(4, MAX_OUTPUT_READ_BYTES);
        let sess = self.get_session(&params.shell_id)?;
        let mut st = sess
            .state
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell state poisoned"))?;
        let (offset, next_offset, lossy, bytes, has_more) =
            st.ring.read_from(params.offset, max_bytes);
        if !bytes.is_empty() {
            st.last_seen = Instant::now();
        }
        Ok(ShellOutputResult {
            shell_id: params.shell_id,
            offset,
            next_offset,
            lossy,
            output: String::from_utf8_lossy(&bytes).into_owned(),
            has_more,
            closed: st.closed,
            exit_code: st.exit_code,
            signal: st.signal,
            note: st.note.clone(),
        })
    }

    pub fn resize(&self, params: ShellResizeParams) -> Result<ShellResizeResult, RpcError> {
        let cols = params.cols.clamp(2, 1000);
        let rows = params.rows.clamp(2, 1000);
        let sess = self.get_session(&params.shell_id)?;
        {
            let mut st = sess
                .state
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell state poisoned"))?;
            if st.closed {
                return Err(coded_error(
                    CONFLICT,
                    "shell_closed",
                    "emergency shell session is closed",
                ));
            }
            st.last_seen = Instant::now();
            st.cols = cols;
            st.rows = rows;
        }
        let writer_guard = sess
            .master_write
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell writer poisoned"))?;
        let Some(writer) = writer_guard.as_ref() else {
            return Err(coded_error(
                CONFLICT,
                "shell_closed",
                "emergency shell session is closed",
            ));
        };
        set_pty_winsize(writer.as_raw_fd(), cols, rows)
            .map_err(|_| coded_error(NOT_READY, "shell_resize_failed", "failed to resize PTY"))?;
        Ok(ShellResizeResult {
            shell_id: params.shell_id,
            cols,
            rows,
        })
    }

    pub fn close(&self, params: ShellCloseParams) -> Result<ShellCloseResult, RpcError> {
        let removed = {
            let mut guard = self
                .sessions
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell lock poisoned"))?;
            guard.remove(&params.shell_id)
        };
        let Some(sess) = removed else {
            return Ok(ShellCloseResult {
                shell_id: params.shell_id,
                closed: false,
            });
        };
        sess.close_flag.store(true, Ordering::Release);
        if let Ok(mut writer) = sess.master_write.lock() {
            let _ = writer.take();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if sess.state.lock().map(|st| st.closed).unwrap_or(true) {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
        Ok(ShellCloseResult {
            shell_id: params.shell_id,
            closed: true,
        })
    }

    fn get_session(&self, shell_id: &str) -> Result<Arc<ShellSession>, RpcError> {
        let guard = self
            .sessions
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "shell lock poisoned"))?;
        guard
            .get(shell_id)
            .map(Arc::clone)
            .ok_or_else(|| coded_error(NOT_FOUND, "shell_not_found", "emergency shell not found"))
    }
}

fn pick_user_shell() -> String {
    if let Ok(sh) = env::var("SHELL")
        && sh.starts_with('/')
        && Path::new(&sh).is_file()
    {
        return sh;
    }
    if Path::new("/bin/bash").is_file() {
        "/bin/bash".to_string()
    } else {
        "/bin/sh".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn emergency_shell_requires_confirmation_runs_pty_resizes_and_idle_reaps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mgr = ShellManager::new(Duration::from_millis(300));

        // 1. Unconfirmed open fails closed with account-shell warning.
        let unconfirmed = mgr
            .open(
                &root,
                ShellOpenParams {
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    confirm_account_shell: false,
                },
            )
            .unwrap_err();
        let data = unconfirmed.data.unwrap();
        assert_eq!(data["code"], "account_shell_confirmation_required");
        assert_eq!(data["warning"], ACCOUNT_SHELL_WARNING);

        // 2. Confirmed open starts a real interactive PTY.
        let opened = mgr
            .open(
                &root,
                ShellOpenParams {
                    cols: 90,
                    rows: 30,
                    cwd: None,
                    confirm_account_shell: true,
                },
            )
            .unwrap();
        assert_eq!(opened.boundary, ACCOUNT_SHELL_BOUNDARY);
        assert_eq!(opened.warning, ACCOUNT_SHELL_WARNING);

        let resized = mgr
            .resize(ShellResizeParams {
                shell_id: opened.shell_id.clone(),
                cols: 120,
                rows: 40,
            })
            .unwrap();
        assert_eq!((resized.cols, resized.rows), (120, 40));

        mgr.input(ShellInputParams {
            shell_id: opened.shell_id.clone(),
            data: "echo PTY_PHASE6_MARKER\n".into(),
        })
        .unwrap();

        let mut collected = String::new();
        let mut offset = 0u64;
        for _ in 0..30 {
            thread::sleep(Duration::from_millis(40));
            let out = mgr
                .output(ShellOutputParams {
                    shell_id: opened.shell_id.clone(),
                    offset,
                    max_bytes: None,
                })
                .unwrap();
            collected.push_str(&out.output);
            offset = out.next_offset;
            if collected.contains("PTY_PHASE6_MARKER") {
                break;
            }
        }
        assert!(
            collected.contains("PTY_PHASE6_MARKER"),
            "missing PTY output, got: {collected:?}"
        );

        // 3. Explicit close reaps cleanly.
        let closed = mgr
            .close(ShellCloseParams {
                shell_id: opened.shell_id,
            })
            .unwrap();
        assert!(closed.closed);

        // 4. Idle timeout reaps an abandoned session automatically.
        let idle_sess = mgr
            .open(
                &root,
                ShellOpenParams {
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    confirm_account_shell: true,
                },
            )
            .unwrap();
        thread::sleep(Duration::from_millis(450));
        let out = mgr
            .output(ShellOutputParams {
                shell_id: idle_sess.shell_id,
                offset: 0,
                max_bytes: None,
            })
            .unwrap();
        assert!(out.closed);
        assert_eq!(out.note.as_deref(), Some("closed after idle timeout"));
    }
}
