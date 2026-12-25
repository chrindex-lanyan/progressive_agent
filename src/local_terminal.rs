//! Interactive local PTY terminal manager (Unix `openpty` + Windows ConPTY).
//!
//! Exposes the same five-primitive wire contract as remote SSH workspaces
//! (`workspace.terminal.open`, `input`, `output`, `resize`, `close`):
//! - Bounded 256 KiB output ring with monotonic byte offsets.
//! - 30-minute idle timeout and hard cap of 8 concurrent sessions per workspace.
//! - Clean process-tree teardown on close, idle expiry, or `Drop`.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use pa_plugin_protocol::workspace::{
    ACCOUNT_SHELL_BOUNDARY, ACCOUNT_SHELL_WARNING, RemoteEffect, ShellCloseParams,
    ShellCloseResult, ShellInputParams, ShellInputResult, ShellOpenParams, ShellOpenResult,
    ShellOutputParams, ShellOutputResult, ShellResizeParams, ShellResizeResult,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    platform::{canonicalize_normalized, path_within_root},
    wire::{CONFLICT, NOT_FOUND, NOT_READY, RpcError},
    workspace_backend::WorkspaceTerminalOp,
};

pub const SHELL_RING_BYTES: usize = 256 * 1024;
pub const SHELL_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const SHELL_MAX_SESSIONS: usize = 8;
const DEFAULT_OUTPUT_MAX_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_READ_BYTES: usize = 256 * 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(25);

fn coded_error(code: i64, err_code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message).with_data(json!({ "code": err_code }))
}

fn internal_error() -> RpcError {
    RpcError::new(-32603, "internal error")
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

    fn read_from(
        &self,
        requested: u64,
        max_bytes: usize,
        closed: bool,
    ) -> (u64, u64, bool, Vec<u8>, bool) {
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
        let had_more = next < self.total_written;
        let mut has_more = had_more;
        // Hold back a trailing incomplete UTF-8 sequence while the PTY is still open
        // (or more bytes follow) so multi-byte characters are never split into U+FFFD.
        if (had_more || !closed)
            && let Err(err) = std::str::from_utf8(&bytes)
            && err.error_len().is_none()
        {
            let valid = err.valid_up_to();
            if valid > 0 || !closed {
                bytes.truncate(valid);
                next = effective.saturating_add(valid as u64);
                has_more = had_more && valid > 0;
            }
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

struct LocalSession {
    master_write: Mutex<Option<File>>,
    #[cfg(windows)]
    conpty: Arc<Mutex<Option<windows_pty::OwnedPseudoConsole>>>,
    close_flag: Arc<AtomicBool>,
    state: Arc<Mutex<ShellState>>,
}

impl LocalSession {
    fn request_close(&self) {
        self.close_flag.store(true, Ordering::Release);
        if let Ok(mut writer) = self.master_write.lock() {
            let _ = writer.take();
        }
    }
}

pub struct LocalTerminalManager {
    idle_timeout: Duration,
    shutting_down: AtomicBool,
    sessions: Mutex<HashMap<String, Arc<LocalSession>>>,
}

impl Default for LocalTerminalManager {
    fn default() -> Self {
        Self::new(SHELL_IDLE_TIMEOUT)
    }
}

impl Drop for LocalTerminalManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl LocalTerminalManager {
    pub fn new(idle_timeout: Duration) -> Self {
        Self {
            idle_timeout,
            shutting_down: AtomicBool::new(false),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let drained: Vec<Arc<LocalSession>> = if let Ok(mut guard) = self.sessions.lock() {
            guard.drain().map(|(_, sess)| sess).collect()
        } else {
            Vec::new()
        };
        for sess in &drained {
            sess.request_close();
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if drained
                .iter()
                .all(|s| s.state.lock().map(|st| st.closed).unwrap_or(true))
            {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn dispatch(
        &self,
        workspace_root: &Path,
        op: WorkspaceTerminalOp,
        params: Value,
    ) -> Result<Value, RpcError> {
        match op {
            WorkspaceTerminalOp::Open => {
                let args: ShellOpenParams = serde_json::from_value(params)
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                let res = self.open(workspace_root, args)?;
                serde_json::to_value(res).map_err(|_| internal_error())
            }
            WorkspaceTerminalOp::Input => {
                let args: ShellInputParams = serde_json::from_value(params)
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                let res = self.input(args)?;
                serde_json::to_value(res).map_err(|_| internal_error())
            }
            WorkspaceTerminalOp::Output => {
                let args: ShellOutputParams = serde_json::from_value(params)
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                let res = self.output(args)?;
                serde_json::to_value(res).map_err(|_| internal_error())
            }
            WorkspaceTerminalOp::Resize => {
                let args: ShellResizeParams = serde_json::from_value(params)
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                let res = self.resize(args)?;
                serde_json::to_value(res).map_err(|_| internal_error())
            }
            WorkspaceTerminalOp::Close => {
                let args: ShellCloseParams = serde_json::from_value(params)
                    .map_err(|err| RpcError::invalid_params(err.to_string()))?;
                let res = self.close(args)?;
                serde_json::to_value(res).map_err(|_| internal_error())
            }
        }
    }

    pub fn open(
        &self,
        workspace_root: &Path,
        params: ShellOpenParams,
    ) -> Result<ShellOpenResult, RpcError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(coded_error(
                NOT_READY,
                "terminal_unavailable",
                "terminal manager is shutting down",
            ));
        }
        let start_dir = resolve_start_dir(workspace_root, params.cwd.as_deref())?;
        let cols = params.cols.clamp(2, 1000);
        let rows = params.rows.clamp(2, 1000);

        {
            let mut guard = self
                .sessions
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal lock poisoned"))?;
            if guard.len() >= SHELL_MAX_SESSIONS {
                guard.retain(|_, s| s.state.lock().map(|st| !st.closed).unwrap_or(false));
            }
            if guard.len() >= SHELL_MAX_SESSIONS {
                return Err(coded_error(
                    CONFLICT,
                    "shell_limit_reached",
                    "maximum concurrent terminal sessions reached",
                ));
            }
        }

        let session = spawn_platform_pty(&start_dir, cols, rows, self.idle_timeout)?;
        let shell_id = Uuid::new_v4().to_string();
        let mut guard = match self.sessions.lock() {
            Ok(guard) => guard,
            Err(_) => {
                session.request_close();
                return Err(coded_error(
                    NOT_READY,
                    "lock_poisoned",
                    "terminal lock poisoned",
                ));
            }
        };
        if self.shutting_down.load(Ordering::Acquire) {
            drop(guard);
            session.request_close();
            return Err(coded_error(
                NOT_READY,
                "terminal_unavailable",
                "terminal manager is shutting down",
            ));
        }
        if guard.len() >= SHELL_MAX_SESSIONS {
            guard.retain(|_, s| s.state.lock().map(|st| !st.closed).unwrap_or(false));
        }
        if guard.len() >= SHELL_MAX_SESSIONS {
            drop(guard);
            session.request_close();
            return Err(coded_error(
                CONFLICT,
                "shell_limit_reached",
                "maximum concurrent terminal sessions reached",
            ));
        }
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
            return Err(RpcError::invalid_params("invalid terminal input size"));
        }
        let sess = self.get_session(&params.shell_id)?;
        {
            let mut st = sess
                .state
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal state poisoned"))?;
            if st.closed {
                return Err(coded_error(
                    CONFLICT,
                    "shell_closed",
                    "terminal session is closed",
                ));
            }
            st.last_seen = Instant::now();
        }
        let bytes = params.data.as_bytes();
        let mut writer_guard = sess
            .master_write
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal writer poisoned"))?;
        let Some(writer) = writer_guard.as_mut() else {
            return Err(coded_error(
                CONFLICT,
                "shell_closed",
                "terminal session is closed",
            ));
        };
        writer.write_all(bytes).map_err(|err| {
            coded_error(
                CONFLICT,
                "shell_write_failed",
                format!("failed to write to terminal: {}", err.kind()),
            )
        })?;
        let _ = writer.flush();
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
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal state poisoned"))?;
        let closed = st.closed;
        let (offset, next_offset, lossy, bytes, has_more) =
            st.ring.read_from(params.offset, max_bytes, closed);
        if !bytes.is_empty() {
            st.last_seen = Instant::now();
        }
        let output = String::from_utf8_lossy(&bytes).into_owned();
        let exit_code = st.exit_code;
        let signal = st.signal;
        let note = st.note.clone();
        drop(st);
        if closed
            && !has_more
            && let Ok(mut guard) = self.sessions.lock()
        {
            guard.remove(&params.shell_id);
        }
        Ok(ShellOutputResult {
            shell_id: params.shell_id,
            offset,
            next_offset,
            lossy,
            output,
            has_more,
            closed,
            exit_code,
            signal,
            note,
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
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal state poisoned"))?;
            if st.closed {
                return Err(coded_error(
                    CONFLICT,
                    "shell_closed",
                    "terminal session is closed",
                ));
            }
            st.last_seen = Instant::now();
        }
        resize_platform_pty(&sess, cols, rows)?;
        if let Ok(mut st) = sess.state.lock() {
            st.cols = cols;
            st.rows = rows;
        }
        Ok(ShellResizeResult {
            shell_id: params.shell_id,
            cols,
            rows,
        })
    }

    pub fn close(&self, params: ShellCloseParams) -> Result<ShellCloseResult, RpcError> {
        let sess = {
            let mut guard = self
                .sessions
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal lock poisoned"))?;
            guard.remove(&params.shell_id)
        };
        let Some(sess) = sess else {
            return Ok(ShellCloseResult {
                shell_id: params.shell_id,
                closed: false,
            });
        };
        sess.request_close();
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if sess.state.lock().map(|st| st.closed).unwrap_or(true) {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        Ok(ShellCloseResult {
            shell_id: params.shell_id,
            closed: true,
        })
    }

    fn get_session(&self, shell_id: &str) -> Result<Arc<LocalSession>, RpcError> {
        let guard = self
            .sessions
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal lock poisoned"))?;
        guard
            .get(shell_id)
            .cloned()
            .ok_or_else(|| coded_error(NOT_FOUND, "shell_not_found", "terminal session not found"))
    }
}

fn resolve_start_dir(workspace_root: &Path, cwd: Option<&str>) -> Result<PathBuf, RpcError> {
    let root = canonicalize_normalized(workspace_root)
        .map_err(|_| coded_error(NOT_READY, "invalid_workspace", "workspace root unavailable"))?;
    let Some(raw) = cwd.map(str::trim).filter(|s| !s.is_empty() && *s != ".") else {
        return Ok(root);
    };
    if raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err(RpcError::invalid_params("invalid terminal cwd"));
    }
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return Err(RpcError::invalid_params("terminal cwd must be relative"));
    }
    let mut cleaned = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => cleaned.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RpcError::invalid_params("terminal cwd escapes workspace"));
            }
        }
    }
    let candidate = root.join(cleaned);
    let canon = canonicalize_normalized(&candidate)
        .map_err(|_| RpcError::invalid_params("terminal cwd does not exist"))?;
    if !path_within_root(&canon, &root) || !canon.is_dir() {
        return Err(RpcError::invalid_params(
            "terminal cwd is not a valid directory",
        ));
    }
    Ok(canon)
}

#[cfg(unix)]
fn spawn_platform_pty(
    start_dir: &Path,
    cols: u16,
    rows: u16,
    idle_timeout: Duration,
) -> Result<Arc<LocalSession>, RpcError> {
    unix_pty::spawn(start_dir, cols, rows, idle_timeout)
}

#[cfg(unix)]
fn resize_platform_pty(sess: &LocalSession, cols: u16, rows: u16) -> Result<(), RpcError> {
    unix_pty::resize(sess, cols, rows)
}

#[cfg(windows)]
fn spawn_platform_pty(
    start_dir: &Path,
    cols: u16,
    rows: u16,
    idle_timeout: Duration,
) -> Result<Arc<LocalSession>, RpcError> {
    windows_pty::spawn(start_dir, cols, rows, idle_timeout)
}

#[cfg(windows)]
fn resize_platform_pty(sess: &LocalSession, cols: u16, rows: u16) -> Result<(), RpcError> {
    windows_pty::resize(sess, cols, rows)
}

#[cfg(not(any(unix, windows)))]
fn spawn_platform_pty(
    _start_dir: &Path,
    _cols: u16,
    _rows: u16,
    _idle_timeout: Duration,
) -> Result<Arc<LocalSession>, RpcError> {
    Err(coded_error(
        NOT_READY,
        "terminal_unavailable",
        "local terminal is not supported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn resize_platform_pty(_sess: &LocalSession, _cols: u16, _rows: u16) -> Result<(), RpcError> {
    Err(coded_error(
        NOT_READY,
        "terminal_unavailable",
        "local terminal is not supported on this platform",
    ))
}

#[cfg(unix)]
mod unix_pty {
    use super::*;
    use nix::{
        fcntl::{FcntlArg, FdFlag, fcntl},
        libc,
        pty::{Winsize, openpty},
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    use std::{
        env,
        os::{
            fd::{AsRawFd, OwnedFd},
            unix::{
                fs::PermissionsExt,
                process::{CommandExt, ExitStatusExt},
            },
        },
        process::{Command, Stdio},
        thread,
    };

    fn set_pty_winsize(master_fd: i32, cols: u16, rows: u16) -> io::Result<()> {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `master_fd` is an open PTY master descriptor owned by the caller
        // and `ws` is a valid stack-allocated `libc::winsize` for `TIOCSWINSZ`.
        let rc = unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn attach_controlling_tty_pre_exec(cmd: &mut Command) {
        // SAFETY: Runs in the forked child before `exec` and invokes only
        // async-signal-safe POSIX syscalls (`prctl`, `setsid`, `ioctl(TIOCSCTTY)`).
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

    fn is_executable_file(path: &Path) -> bool {
        std::fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }

    fn pick_user_shell() -> String {
        if let Ok(shell) = env::var("SHELL") {
            let trimmed = shell.trim();
            let path = Path::new(trimmed);
            if !trimmed.is_empty() && path.is_absolute() && is_executable_file(path) {
                return trimmed.to_string();
            }
        }
        for candidate in ["/bin/bash", "/usr/bin/bash", "/bin/sh"] {
            if is_executable_file(Path::new(candidate)) {
                return candidate.to_string();
            }
        }
        "/bin/sh".to_string()
    }

    pub(super) fn spawn(
        start_dir: &Path,
        cols: u16,
        rows: u16,
        idle_timeout: Duration,
    ) -> Result<Arc<LocalSession>, RpcError> {
        use std::sync::{Condvar, mpsc};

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
                format!("failed to allocate local PTY: {err}"),
            )
        })?;
        let master_fd: OwnedFd = pty.master;
        let slave_fd: OwnedFd = pty.slave;
        for fd in [&master_fd, &slave_fd] {
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(|_| {
                coded_error(
                    NOT_READY,
                    "pty_open_failed",
                    "failed to set FD_CLOEXEC on local PTY",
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
        cmd.current_dir(start_dir)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(Stdio::from(slave_fd))
            .stdout(Stdio::from(slave_stdout))
            .stderr(Stdio::from(slave_stderr));
        attach_controlling_tty_pre_exec(&mut cmd);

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
        let reader_done = Arc::new((Mutex::new(false), Condvar::new()));

        // Spawn the child on the long-lived reaper thread so Linux
        // `PR_SET_PDEATHSIG` binds to a persistent thread rather than an
        // ephemeral Tokio `spawn_blocking` worker thread (which exits after
        // ~10s idle and would otherwise SIGKILL the live shell).
        let (spawn_tx, spawn_rx) = mpsc::sync_channel::<Result<(), RpcError>>(1);
        let reaper_flag = Arc::clone(&close_flag);
        let reaper_state = Arc::clone(&state);
        let reaper_reader_done = Arc::clone(&reader_done);
        thread::spawn(move || {
            let mut child = match cmd.spawn() {
                Ok(child) => {
                    let _ = spawn_tx.send(Ok(()));
                    child
                }
                Err(err) => {
                    let _ = spawn_tx.send(Err(coded_error(
                        NOT_READY,
                        "shell_spawn_failed",
                        format!("failed to spawn local shell '{shell_prog}': {}", err.kind()),
                    )));
                    return;
                }
            };
            // Drop `cmd` immediately so our copies of the slave fds close and
            // master reads receive EOF as soon as the shell process exits.
            drop(cmd);

            let child_pgid = i32::try_from(child.id()).ok().map(Pid::from_raw);
            let kill_session = move |child: &mut std::process::Child| {
                if let Some(pgid) = child_pgid {
                    let _ = killpg(pgid, Signal::SIGHUP);
                    let _ = killpg(pgid, Signal::SIGKILL);
                }
                let _ = child.kill();
            };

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

            // Give the reader thread a bounded window to drain final PTY bytes
            // before publishing `closed = true` (bounded so a detached child
            // holding the slave fd open cannot wedge the reaper).
            let (lock, cvar) = &*reaper_reader_done;
            if let Ok(mut done) = lock.lock() {
                let deadline = Instant::now() + Duration::from_millis(100);
                while !*done {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let Ok((guard, timeout)) = cvar.wait_timeout(done, remaining) else {
                        break;
                    };
                    done = guard;
                    if timeout.timed_out() {
                        break;
                    }
                }
            }

            if let Ok(mut st) = reaper_state.lock() {
                st.closed = true;
                st.exit_code = status.and_then(|s| s.code());
                st.signal = status.and_then(|s| s.signal());
                st.note = Some(close_reason.unwrap_or("shell exited").to_string());
            }
        });

        match spawn_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(coded_error(
                    NOT_READY,
                    "shell_spawn_failed",
                    "local shell spawn thread exited unexpectedly",
                ));
            }
        }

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
            let (lock, cvar) = &*reader_done;
            if let Ok(mut done) = lock.lock() {
                *done = true;
                cvar.notify_all();
            }
        });

        Ok(Arc::new(LocalSession {
            master_write: Mutex::new(Some(master_write)),
            close_flag,
            state,
        }))
    }

    pub(super) fn resize(sess: &LocalSession, cols: u16, rows: u16) -> Result<(), RpcError> {
        let writer_guard = sess
            .master_write
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal writer poisoned"))?;
        let Some(writer) = writer_guard.as_ref() else {
            return Err(coded_error(
                CONFLICT,
                "shell_closed",
                "terminal session is closed",
            ));
        };
        set_pty_winsize(writer.as_raw_fd(), cols, rows).map_err(|err| {
            coded_error(
                CONFLICT,
                "shell_resize_failed",
                format!("failed to resize terminal: {}", err.kind()),
            )
        })
    }
}

#[cfg(windows)]
mod windows_pty {
    use super::*;
    use crate::platform::WindowsJob;
    use std::{
        collections::BTreeMap,
        env,
        ffi::{OsStr, c_void},
        mem::{self, ManuallyDrop},
        os::windows::{ffi::OsStrExt, io::FromRawHandle},
        ptr, thread,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, S_OK, WAIT_FAILED, WAIT_OBJECT_0},
        System::{
            Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
            Pipes::CreatePipe,
            Threading::{
                CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
                DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread,
                STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
                UpdateProcThreadAttribute, WaitForSingleObject,
            },
        },
    };

    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 kernel handles are safe to transfer between threads when
    // uniquely owned and closed once on `Drop`.
    unsafe impl Send for OwnedHandle {}

    impl OwnedHandle {
        fn raw(&self) -> HANDLE {
            self.0
        }

        fn into_file(self) -> File {
            let this = ManuallyDrop::new(self);
            // SAFETY: `this.0` is a valid uniquely-owned Win32 pipe handle;
            // `ManuallyDrop` transfers ownership to `File` without double-close.
            unsafe { File::from_raw_handle(this.0) }
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is a live uniquely-owned handle closed once.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) struct OwnedPseudoConsole(HPCON);

    // SAFETY: `HPCON` is an opaque Win32 ConPTY handle serialized behind a `Mutex`.
    unsafe impl Send for OwnedPseudoConsole {}

    impl OwnedPseudoConsole {
        fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let size = COORD {
                X: cols.min(i16::MAX as u16) as i16,
                Y: rows.min(i16::MAX as u16) as i16,
            };
            // SAFETY: `self.0` is a live ConPTY handle owned by `self`.
            let hr = unsafe { ResizePseudoConsole(self.0, size) };
            if hr == S_OK {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(hr))
            }
        }
    }

    impl Drop for OwnedPseudoConsole {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` is uniquely owned and closed once.
                unsafe {
                    ClosePseudoConsole(self.0);
                }
                self.0 = 0;
            }
        }
    }

    struct ProcThreadAttrList {
        _storage: Vec<u64>,
        ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl ProcThreadAttrList {
        fn with_pseudoconsole(hpc: HPCON) -> io::Result<Self> {
            let mut size: usize = 0;
            // SAFETY: First call queries the required byte size for 1 attribute.
            unsafe {
                let _ = InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size);
            }
            if size == 0 {
                return Err(io::Error::last_os_error());
            }
            let words = size.div_ceil(mem::size_of::<u64>());
            let mut storage = vec![0u64; words];
            let list_ptr = storage.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            // SAFETY: `storage` is 8-byte aligned and at least `size` bytes long.
            if unsafe { InitializeProcThreadAttributeList(list_ptr, 1, 0, &mut size) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let list = Self {
                _storage: storage,
                ptr: list_ptr,
            };
            // SAFETY: For `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, Win32 expects the
            // `HPCON` value itself passed as `lpValue` with `cbSize = size_of::<HPCON>()`.
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    list.ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    hpc as *const c_void,
                    mem::size_of::<HPCON>(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(list)
        }
    }

    impl Drop for ProcThreadAttrList {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was successfully initialized by `InitializeProcThreadAttributeList`.
            unsafe {
                DeleteProcThreadAttributeList(self.ptr);
            }
        }
    }

    fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut read: HANDLE = ptr::null_mut();
        let mut write: HANDLE = ptr::null_mut();
        // SAFETY: Output pointers are valid stack locals; null security attributes
        // create non-inheritable anonymous pipe handles.
        if unsafe { CreatePipe(&mut read, &mut write, ptr::null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((OwnedHandle(read), OwnedHandle(write)))
    }

    fn to_wide_nul(text: impl AsRef<OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain(Some(0)).collect()
    }

    fn find_on_path(binary: &str) -> Option<PathBuf> {
        let path_var = env::var_os("PATH")?;
        for dir in env::split_paths(&path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(binary);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn pick_windows_shell_command() -> String {
        if let Some(pwsh) = find_on_path("pwsh.exe") {
            return format!("\"{}\" -NoLogo", pwsh.display());
        }
        if let Some(ps) = find_on_path("powershell.exe") {
            return format!("\"{}\" -NoLogo", ps.display());
        }
        if let Ok(comspec) = env::var("COMSPEC") {
            let trimmed = comspec.trim();
            if !trimmed.is_empty() && Path::new(trimmed).is_file() {
                return format!("\"{trimmed}\"");
            }
        }
        "cmd.exe".to_string()
    }

    fn build_unicode_env_block() -> Vec<u16> {
        let mut merged: BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
        for (k, v) in env::vars_os() {
            if k.eq_ignore_ascii_case("PA_DESKTOP_BROWSER_TOKEN") {
                continue;
            }
            let kw: Vec<u16> = k.encode_wide().collect();
            let vw: Vec<u16> = v.encode_wide().collect();
            if kw.is_empty() || kw.contains(&(b'=' as u16)) || kw.contains(&0) || vw.contains(&0) {
                continue;
            }
            let key_upper: Vec<u16> = kw
                .iter()
                .map(|&u| {
                    if (b'a' as u16..=b'z' as u16).contains(&u) {
                        u - 32
                    } else {
                        u
                    }
                })
                .collect();
            merged.insert(key_upper, (kw, vw));
        }
        for (name, val) in [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")] {
            let kw: Vec<u16> = name.encode_utf16().collect();
            let vw: Vec<u16> = val.encode_utf16().collect();
            merged.insert(kw.clone(), (kw, vw));
        }
        let mut wide = Vec::new();
        for (k, v) in merged.into_values() {
            wide.extend_from_slice(&k);
            wide.push(b'=' as u16);
            wide.extend_from_slice(&v);
            wide.push(0);
        }
        wide.push(0);
        wide
    }

    pub(super) fn spawn(
        start_dir: &Path,
        cols: u16,
        rows: u16,
        idle_timeout: Duration,
    ) -> Result<Arc<LocalSession>, RpcError> {
        // Declared first so on any early error return, `pty_out_read` and
        // `pty_in_write` are dropped *before* `ClosePseudoConsole` runs,
        // preventing ConPTY teardown from blocking when no reader exists.
        let mut conpty_slot: Option<OwnedPseudoConsole>;

        let (pty_in_read, pty_in_write) = create_pipe().map_err(|err| {
            coded_error(
                NOT_READY,
                "pty_open_failed",
                format!("failed to create ConPTY input pipe: {}", err.kind()),
            )
        })?;
        let (pty_out_read, pty_out_write) = create_pipe().map_err(|err| {
            coded_error(
                NOT_READY,
                "pty_open_failed",
                format!("failed to create ConPTY output pipe: {}", err.kind()),
            )
        })?;

        let size = COORD {
            X: cols.min(i16::MAX as u16) as i16,
            Y: rows.min(i16::MAX as u16) as i16,
        };
        let mut raw_hpc: HPCON = 0;
        // SAFETY: Pipe handles are valid live handles; `raw_hpc` receives the new HPCON.
        let hr = unsafe {
            CreatePseudoConsole(
                size,
                pty_in_read.raw(),
                pty_out_write.raw(),
                0,
                &mut raw_hpc,
            )
        };
        if hr != S_OK || raw_hpc == 0 {
            return Err(coded_error(
                NOT_READY,
                "pty_open_failed",
                format!("CreatePseudoConsole failed (0x{:08x})", hr as u32),
            ));
        }
        conpty_slot = Some(OwnedPseudoConsole(raw_hpc));
        // Close our copies of the ConPTY-owned ends immediately so EOF fires when ConPTY closes.
        drop(pty_in_read);
        drop(pty_out_write);

        let attr_list = ProcThreadAttrList::with_pseudoconsole(raw_hpc).map_err(|err| {
            coded_error(
                NOT_READY,
                "pty_open_failed",
                format!("failed to initialize ConPTY attributes: {}", err.kind()),
            )
        })?;

        let si = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: mem::size_of::<STARTUPINFOEXW>() as u32,
                // Prevent Windows from inheriting the parent process's redirected
                // stdio pipes; ConPTY supplies the child's console handles instead.
                dwFlags: STARTF_USESTDHANDLES,
                ..unsafe { mem::zeroed() }
            },
            lpAttributeList: attr_list.ptr,
        };
        let mut cmdline = to_wide_nul(pick_windows_shell_command());
        let cwd_wide = to_wide_nul(start_dir);
        let mut env_block = build_unicode_env_block();
        let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };
        let job = WindowsJob::new().map_err(|err| {
            coded_error(
                NOT_READY,
                "pty_open_failed",
                format!("failed to create terminal job object: {}", err.kind()),
            )
        })?;

        let creation_flags =
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
        // SAFETY: All wide buffers are NUL-terminated and live across `CreateProcessW`;
        // `si` points to the live `attr_list` and `pi` receives the new process/thread handles.
        let ok = unsafe {
            CreateProcessW(
                ptr::null(),
                cmdline.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                creation_flags,
                env_block.as_mut_ptr().cast(),
                cwd_wide.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return Err(coded_error(
                NOT_READY,
                "shell_spawn_failed",
                format!("failed to spawn local Windows shell: {}", err.kind()),
            ));
        }
        let proc_handle = OwnedHandle(pi.hProcess);
        let thread_handle = OwnedHandle(pi.hThread);
        if let Err(err) = job.assign_raw_handle(proc_handle.raw()) {
            // Process is not yet in `job`; terminate it directly so it is not
            // leaked in a suspended state attached to `conpty`.
            // SAFETY: `proc_handle` is a live handle to the newly created process.
            unsafe {
                let _ = TerminateProcess(proc_handle.raw(), 1);
            }
            return Err(coded_error(
                NOT_READY,
                "shell_spawn_failed",
                format!(
                    "failed to bind terminal shell to job object: {}",
                    err.kind()
                ),
            ));
        }
        // SAFETY: `thread_handle` is the valid primary thread of the newly suspended shell.
        if unsafe { ResumeThread(thread_handle.raw()) } == u32::MAX {
            job.terminate(1);
            return Err(coded_error(
                NOT_READY,
                "shell_spawn_failed",
                "failed to resume local Windows shell thread",
            ));
        }
        drop(thread_handle);
        drop(attr_list);

        let Some(conpty) = conpty_slot.take() else {
            job.terminate(1);
            return Err(coded_error(
                NOT_READY,
                "pty_open_failed",
                "ConPTY handle unexpectedly missing",
            ));
        };
        let master_write = pty_in_write.into_file();
        let mut master_read = pty_out_read.into_file();
        let conpty = Arc::new(Mutex::new(Some(conpty)));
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

        let read_state = Arc::clone(&state);
        let reader_handle = thread::spawn(move || {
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

        let reaper_flag = Arc::clone(&close_flag);
        let reaper_state = Arc::clone(&state);
        let reaper_conpty = Arc::clone(&conpty);
        thread::spawn(move || {
            let mut close_reason: Option<&'static str> = None;
            loop {
                // SAFETY: `proc_handle` is a live process handle owned by this thread.
                let waited = unsafe { WaitForSingleObject(proc_handle.raw(), 25) };
                if waited == WAIT_OBJECT_0 {
                    break;
                }
                if waited == WAIT_FAILED {
                    close_reason = Some("shell wait error");
                    job.terminate(1);
                    break;
                }
                if reaper_flag.load(Ordering::Acquire) {
                    close_reason = Some("closed by request");
                    job.terminate(1);
                    // SAFETY: Wait briefly for terminated process exit.
                    unsafe {
                        let _ = WaitForSingleObject(proc_handle.raw(), 250);
                    }
                    break;
                }
                let expired = reaper_state
                    .lock()
                    .map(|st| st.last_seen.elapsed() >= idle_timeout)
                    .unwrap_or(true);
                if expired {
                    close_reason = Some("closed after idle timeout");
                    job.terminate(1);
                    unsafe {
                        let _ = WaitForSingleObject(proc_handle.raw(), 250);
                    }
                    break;
                }
            }
            let mut raw_exit: u32 = 0;
            // SAFETY: `proc_handle` is live and `raw_exit` is a valid stack u32.
            let exit_code = if unsafe { GetExitCodeProcess(proc_handle.raw(), &mut raw_exit) } != 0
            {
                Some(raw_exit as i32)
            } else {
                None
            };
            // Terminate any lingering child processes in `job` before closing
            // ConPTY so `ClosePseudoConsole` returns promptly and signals EOF
            // on the output pipe, then join `reader_handle` before marking closed
            // so fast-exit trailing output is never truncated.
            drop(job);
            drop(proc_handle);
            if let Ok(mut guard) = reaper_conpty.lock() {
                let _ = guard.take();
            }
            let _ = reader_handle.join();
            if let Ok(mut st) = reaper_state.lock() {
                st.closed = true;
                st.exit_code = exit_code;
                st.note = Some(close_reason.unwrap_or("shell exited").to_string());
            }
        });

        Ok(Arc::new(LocalSession {
            master_write: Mutex::new(Some(master_write)),
            conpty,
            close_flag,
            state,
        }))
    }

    pub(super) fn resize(sess: &LocalSession, cols: u16, rows: u16) -> Result<(), RpcError> {
        let guard = sess
            .conpty
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "terminal lock poisoned"))?;
        let Some(pty) = guard.as_ref() else {
            return Err(coded_error(
                CONFLICT,
                "shell_closed",
                "terminal session is closed",
            ));
        };
        pty.resize(cols, rows).map_err(|err| {
            coded_error(
                CONFLICT,
                "shell_resize_failed",
                format!("failed to resize terminal: {}", err.kind()),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_holds_back_incomplete_utf8_until_closed_or_completed() {
        let mut ring = ShellRing::new(64);
        let text = "你好";
        let bytes = text.as_bytes();
        // Push first 4 bytes: full '你' (3 bytes) + 1st byte of '好'
        ring.push(&bytes[..4]);
        let (off, next, lossy, out, has_more) = ring.read_from(0, 64, false);
        assert_eq!(off, 0);
        assert_eq!(next, 3);
        assert!(!lossy);
        assert!(!has_more);
        assert_eq!(std::str::from_utf8(&out).unwrap(), "你");

        // Complete the remaining 2 bytes of '好'
        ring.push(&bytes[4..]);
        let (off2, next2, _, out2, _) = ring.read_from(next, 64, false);
        assert_eq!(off2, 3);
        assert_eq!(next2, 6);
        assert_eq!(std::str::from_utf8(&out2).unwrap(), "好");
    }

    #[test]
    fn local_pty_opens_runs_command_resizes_and_closes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LocalTerminalManager::new(Duration::from_secs(60));
        let opened = mgr
            .open(
                dir.path(),
                ShellOpenParams {
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    confirm_account_shell: false,
                },
            )
            .unwrap();
        assert_eq!(opened.cols, 80);
        assert_eq!(opened.rows, 24);

        let resized = mgr
            .resize(ShellResizeParams {
                shell_id: opened.shell_id.clone(),
                cols: 100,
                rows: 30,
            })
            .unwrap();
        assert_eq!(resized.cols, 100);
        assert_eq!(resized.rows, 30);

        let cmd = if cfg!(windows) {
            "echo PA_LOCAL_TERM_OK\r\n"
        } else {
            "echo PA_LOCAL_TERM_OK\n"
        };
        mgr.input(ShellInputParams {
            shell_id: opened.shell_id.clone(),
            data: cmd.to_string(),
        })
        .unwrap();

        let mut offset = 0u64;
        let mut acc = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !acc.contains("PA_LOCAL_TERM_OK") {
            let chunk = mgr
                .output(ShellOutputParams {
                    shell_id: opened.shell_id.clone(),
                    offset,
                    max_bytes: None,
                })
                .unwrap();
            offset = chunk.next_offset;
            acc.push_str(&chunk.output);
            if !acc.contains("PA_LOCAL_TERM_OK") {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        assert!(
            acc.contains("PA_LOCAL_TERM_OK"),
            "expected echoed marker in local PTY output, got: {acc:?}"
        );

        let closed = mgr
            .close(ShellCloseParams {
                shell_id: opened.shell_id,
            })
            .unwrap();
        assert!(closed.closed);
    }

    #[test]
    fn local_pty_survives_spawning_thread_exit_and_drains_fast_exit_output() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = Arc::new(LocalTerminalManager::new(Duration::from_secs(60)));
        let mgr_open = Arc::clone(&mgr);
        let root = dir.path().to_path_buf();
        // Open on a short-lived thread that exits immediately (mimicking Tokio
        // `spawn_blocking` worker retirement on Linux with `PR_SET_PDEATHSIG`).
        let opened = std::thread::spawn(move || {
            mgr_open
                .open(
                    &root,
                    ShellOpenParams {
                        cols: 80,
                        rows: 24,
                        cwd: None,
                        confirm_account_shell: false,
                    },
                )
                .unwrap()
        })
        .join()
        .unwrap();

        std::thread::sleep(Duration::from_millis(120));
        let cmd = if cfg!(windows) {
            "echo PA_FAST_EXIT_OK; exit 0\r\n"
        } else {
            "echo PA_FAST_EXIT_OK && exit 0\n"
        };
        mgr.input(ShellInputParams {
            shell_id: opened.shell_id.clone(),
            data: cmd.to_string(),
        })
        .unwrap();

        let mut offset = 0u64;
        let mut acc = String::new();
        let mut saw_closed = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !saw_closed {
            let chunk = mgr
                .output(ShellOutputParams {
                    shell_id: opened.shell_id.clone(),
                    offset,
                    max_bytes: Some(2), // exercises minimum-4 UTF-8 clamp
                })
                .unwrap();
            offset = chunk.next_offset;
            acc.push_str(&chunk.output);
            if chunk.closed && !chunk.has_more {
                saw_closed = true;
            } else if !chunk.has_more {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        assert!(saw_closed, "shell should exit cleanly; acc={acc:?}");
        assert!(
            acc.contains("PA_FAST_EXIT_OK"),
            "trailing output before fast exit must not be lost; got: {acc:?}"
        );
    }
}
