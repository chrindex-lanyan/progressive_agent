#![forbid(unsafe_code)]
//! Remote commands and jobs require Bubblewrap. Only a separately prepared,
//! explicitly approved HostOnce foreground command runs as the SSH account.
//! Neither a sandbox error nor a missing bwrap binary changes the execution mode.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    env, fs,
    io::Read,
    os::fd::AsFd,
    os::unix::{
        fs::PermissionsExt,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
    sys::{
        signal::{Signal, killpg},
        wait::{Id, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::Pid,
};
use pa_plugin_protocol::{
    CONFLICT, NOT_FOUND, NOT_READY, RpcError,
    workspace::{
        BoundedOutput, DEFAULT_JOB_TIMEOUT_MS, JobCancelParams, JobCancelResult, JobReadParams,
        JobReadResult, JobStartParams, JobStartResult, MAX_JOB_TIMEOUT_MS, ProcCancelParams,
        ProcCancelResult, ProcExecParams, ProcExecResult, ProcMount, ProcPrepareParams, ProcScope,
        RemoteEffect,
    },
};
use tempfile::TempDir;
use uuid::Uuid;

use crate::{fs_ops::coded_error, mounts::Directories};

const DEFAULT_EXEC_TIMEOUT_MS: u64 = 30_000;
const MAX_EXEC_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MIN_OUTPUT_BYTES: usize = 1024;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const JOB_RING_CAPACITY: usize = 256 * 1024;
const DEFAULT_JOB_READ_BYTES: usize = 64 * 1024;
const MAX_JOBS: usize = 16;
const MAX_ARGS: usize = 256;
const MAX_ARG_BYTES: usize = 16 * 1024;
const MAX_ENV_VARS: usize = 64;
const MAX_ENV_VAL_BYTES: usize = 4096;
const POLL_INTERVAL: Duration = Duration::from_millis(15);

fn exec_timeout_ms(timeout: Option<u64>) -> u64 {
    timeout
        .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
        .clamp(1, MAX_EXEC_TIMEOUT_MS)
}

fn checked_exec_id(raw: &str) -> Result<String, RpcError> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err(RpcError::invalid_params("invalid exec_id"));
    }
    Ok(id.to_owned())
}

fn cancelled_before_launch() -> RpcError {
    coded_error(NOT_READY, "cancelled", "cancelled before launch")
}

/// Locates an executable `bwrap` binary on `PATH` (falling back to `/usr/bin/bwrap`
/// for minimal non-login SSH environments) and probes whether it can create a
/// working namespace sandbox on this host. Returns the resolved binary path so
/// subsequent `Command::env_clear()` executions never rely on fallback PATH search.
pub fn probe_bwrap() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|raw| env::split_paths(&raw).collect())
        .unwrap_or_default();
    let usr_bin = PathBuf::from("/usr/bin");
    if !dirs.iter().any(|d| d == &usr_bin) {
        dirs.push(usr_bin);
    }
    for dir in dirs {
        let candidate = dir.join("bwrap");
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
            continue;
        }
        // The launcher starts at /, but relative PATH entries belong to the
        // helper's working directory. Probe and reuse exactly the same path.
        let candidate = std::path::absolute(candidate).ok()?;
        match test_bwrap_binary(&candidate, false) {
            Ok(()) => return Some(candidate),
            Err(reason) => {
                eprintln!(
                    "pa-helper: bwrap sandbox self-check failed ({}): {}",
                    candidate.display(),
                    reason
                );
                // First executable `bwrap` failed: fail closed rather than silently searching further.
                return None;
            }
        }
    }
    None
}

fn test_bwrap_binary(bwrap_bin: &Path, view: bool) -> Result<(), String> {
    let mut cmd = pa_linux_sandbox::workspace_command(bwrap_bin, None, None, &[], false, false)
        .map_err(|err| err.to_string())?;
    let target = if view {
        pa_linux_sandbox::workspace::configure_view_probe(&mut cmd, Path::new("/bin/sh"))?
    } else {
        "/bin/sh"
    };
    cmd.args(["--", target, "-c", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let line = String::from_utf8_lossy(&out.stderr)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("non-zero exit")
                .chars()
                .take(200)
                .collect::<String>();
            Err(line)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn bwrap_required_error() -> RpcError {
    coded_error(
        NOT_READY,
        "bwrap_required",
        "bubblewrap (bwrap) is unavailable on the remote host; remote command execution fails closed",
    )
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=128).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn validate_command_inputs(
    root_canon: &Path,
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<Directories, RpcError> {
    if program.is_empty()
        || program.len() > 512
        || program.chars().any(char::is_control)
        || program.contains('\0')
    {
        return Err(RpcError::invalid_params("invalid program name"));
    }
    if args.len() > MAX_ARGS
        || args
            .iter()
            .any(|a| a.len() > MAX_ARG_BYTES || a.contains('\0'))
    {
        return Err(RpcError::invalid_params("invalid command arguments"));
    }
    if env.len() > MAX_ENV_VARS {
        return Err(RpcError::invalid_params("too many environment variables"));
    }
    for (k, v) in env {
        if !valid_env_name(k)
            || k.starts_with("LD_")
            || matches!(k.as_str(), "GIT_CONFIG_NOSYSTEM" | "GIT_OPTIONAL_LOCKS")
            || v.len() > MAX_ENV_VAL_BYTES
            || v.contains('\0')
        {
            return Err(RpcError::invalid_params(format!(
                "invalid environment variable '{k}'"
            )));
        }
    }

    Directories::open(root_canon, cwd.unwrap_or("."))
}

struct BwrapSpec<'a> {
    bwrap_bin: &'a Path,
    scratch: Option<&'a Path>,
    root_canon: &'a Path,
    dirs: &'a Directories,
    mount: Option<ProcMount>,
    program: &'a str,
    args: &'a [String],
    env: &'a BTreeMap<String, String>,
    read_only: bool,
    allow_network: bool,
}

fn build_bwrap_command(spec: BwrapSpec<'_>) -> Result<Command, RpcError> {
    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    let host_path = std::env::var_os("PATH");
    build_bwrap_command_with_host_env(spec, host_home.as_deref(), host_path.as_deref())
}

fn build_bwrap_command_with_host_env(
    spec: BwrapSpec<'_>,
    raw_home: Option<&Path>,
    host_path: Option<&std::ffi::OsStr>,
) -> Result<Command, RpcError> {
    let BwrapSpec {
        bwrap_bin,
        scratch,
        root_canon,
        dirs,
        mount,
        program,
        args,
        env,
        read_only,
        allow_network,
    } = spec;
    let mut cmd = pa_linux_sandbox::workspace_command(
        bwrap_bin,
        raw_home,
        host_path,
        &[root_canon.to_path_buf()],
        allow_network,
        false,
    )
    .map_err(|err| {
        coded_error(
            NOT_READY,
            "bwrap_spawn_failed",
            format!("failed to prepare sandbox: {}", err.kind()),
        )
    })?;
    dirs.bind(&mut cmd, mount, read_only, allow_network)?;
    if matches!(program, "git" | "/bin/git" | "/usr/bin/git") {
        cmd.args(["--setenv", "GIT_OPTIONAL_LOCKS", "0"]);
    }
    for (k, v) in env {
        cmd.arg("--setenv").arg(k).arg(v);
    }
    if let Some(path) = scratch {
        pa_linux_sandbox::bind_scratch(&mut cmd, path);
    }
    cmd.arg("--").arg(program).args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(cmd)
}

struct BoundedRing {
    buf: VecDeque<u8>,
    capacity: usize,
    base_offset: u64,
    total_written: u64,
}

impl BoundedRing {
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
        requested_offset: u64,
        max_bytes: usize,
    ) -> (u64, u64, bool, Vec<u8>, bool) {
        let lossy = requested_offset < self.base_offset;
        let effective = requested_offset
            .max(self.base_offset)
            .min(self.total_written);
        let start_idx = (effective - self.base_offset) as usize;
        let avail = self.buf.len().saturating_sub(start_idx);
        let take = avail.min(max_bytes);
        let out: Vec<u8> = self
            .buf
            .iter()
            .skip(start_idx)
            .take(take)
            .copied()
            .collect();
        let next = effective.saturating_add(out.len() as u64);
        let has_more = next < self.total_written;
        (effective, next, lossy, out, has_more)
    }
}

struct JobEntry {
    ring: BoundedRing,
    state: String,
    reason: Option<String>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    finished_at: Option<Instant>,
}

struct JobRecord {
    cancel: Arc<AtomicBool>,
    inner: Arc<Mutex<JobEntry>>,
}

#[derive(Default)]
struct LaunchState {
    active: HashMap<String, Arc<AtomicBool>>,
    early_cancels: VecDeque<String>,
    scratch: HashMap<Uuid, Arc<TempDir>>,
    stopping: bool,
}

impl LaunchState {
    fn scratch(
        &mut self,
        id: Option<Uuid>,
        read_only: bool,
        mount: Option<ProcMount>,
    ) -> Result<Option<Arc<TempDir>>, RpcError> {
        if self.stopping {
            return Err(cancelled_before_launch());
        }
        let Some(id) = id else { return Ok(None) };
        if read_only || mount.is_some_and(|m| m.scope == ProcScope::HostOnce) {
            return Ok(None);
        }
        if let Some(dir) = self.scratch.get(&id) {
            return Ok(Some(Arc::clone(dir)));
        }
        let dir = tempfile::Builder::new()
            .prefix("pa-scratch-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .map_err(|err| {
                coded_error(
                    NOT_READY,
                    "scratch_unavailable",
                    format!("cannot create a private scratch directory: {}", err.kind()),
                )
            })?;
        let dir = Arc::new(dir);
        self.scratch.insert(id, Arc::clone(&dir));
        Ok(Some(dir))
    }
}

pub struct ProcManager {
    bwrap_bin: Option<PathBuf>,
    view_ready: AtomicBool,
    launches: Mutex<LaunchState>,
    jobs: Mutex<HashMap<String, JobRecord>>,
}

impl ProcManager {
    pub fn new(bwrap_bin: Option<PathBuf>) -> Self {
        Self {
            bwrap_bin,
            view_ready: AtomicBool::new(false),
            launches: Mutex::default(),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn prepare(
        &self,
        root: &Path,
        params: ProcPrepareParams,
    ) -> Result<Vec<ProcMount>, RpcError> {
        let bin = self.require_bwrap()?;
        if params.read_only && !self.view_ready.load(Ordering::Relaxed) {
            test_bwrap_binary(bin, true).map_err(|_| {
                coded_error(
                    NOT_READY,
                    "workspace_sandbox_view_unavailable",
                    "Bubblewrap cannot provide the filtered read-only view",
                )
            })?;
            self.view_ready.store(true, Ordering::Relaxed);
        }
        crate::mounts::prepare(root, params)
    }

    fn require_bwrap(&self) -> Result<&Path, RpcError> {
        self.bwrap_bin.as_deref().ok_or_else(bwrap_required_error)
    }

    pub fn shutdown(&self) {
        let scratch = if let Ok(mut execs) = self.launches.lock() {
            execs.stopping = true;
            for flag in execs.active.values() {
                flag.store(true, Ordering::Release);
            }
            std::mem::take(&mut execs.scratch)
        } else {
            HashMap::new()
        };
        if let Ok(jobs) = self.jobs.lock() {
            for rec in jobs.values() {
                rec.cancel.store(true, Ordering::Release);
            }
        }
        // The watchdog exits without running destructors. Release the registry
        // here, after workers have had a chance to reap their children.
        let deadline = Instant::now() + Duration::from_secs(1);
        thread::sleep(Duration::from_millis(50));
        while Instant::now() < deadline
            && (self
                .launches
                .lock()
                .is_ok_and(|execs| !execs.active.is_empty())
                || scratch.values().any(|dir| Arc::strong_count(dir) > 1))
        {
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn exec(
        &self,
        root_canon: &Path,
        params: ProcExecParams,
    ) -> Result<ProcExecResult, RpcError> {
        let bwrap_bin = self.require_bwrap()?;
        let dirs = validate_command_inputs(
            root_canon,
            &params.program,
            &params.args,
            params.cwd.as_deref(),
            &params.env,
        )?;
        let exec_id = match params.exec_id {
            Some(id) => checked_exec_id(&id)?,
            None => Uuid::new_v4().to_string(),
        };
        let timeout_ms = exec_timeout_ms(params.timeout_ms);
        let max_out = params
            .max_output_bytes
            .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
            .clamp(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let scratch = {
            let mut guard = self
                .launches
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?;
            if let Some(index) = guard.early_cancels.iter().position(|id| id == &exec_id) {
                guard.early_cancels.remove(index);
                return Err(cancelled_before_launch());
            }
            if guard.active.contains_key(&exec_id) {
                return Err(coded_error(
                    CONFLICT,
                    "duplicate_exec_id",
                    "an execution with this exec_id is already running",
                ));
            }
            let scratch = guard.scratch(params.scratch_id, params.read_only, params.mount)?;
            guard
                .active
                .insert(exec_id.clone(), Arc::clone(&cancel_flag));
            scratch
        };

        struct ExecCleanup<'a> {
            mgr: &'a ProcManager,
            exec_id: String,
        }
        impl Drop for ExecCleanup<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.mgr.launches.lock() {
                    guard.active.remove(&self.exec_id);
                }
            }
        }
        let _cleanup = ExecCleanup {
            mgr: self,
            exec_id: exec_id.clone(),
        };

        let host_mount = params.mount.filter(|m| m.scope == ProcScope::HostOnce);
        let mut cmd = if let Some(mount) = host_mount {
            if params.read_only || !params.allow_network || !params.env.is_empty() {
                return Err(RpcError::invalid_params("invalid host_once execution"));
            }
            let mut cmd = pa_linux_sandbox::host_env::command(&params.program);
            dirs.bind_host_once(&mut cmd, mount)?;
            cmd.args(&params.args)
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd
        } else {
            build_bwrap_command(BwrapSpec {
                bwrap_bin,
                scratch: scratch.as_deref().map(TempDir::path),
                root_canon,
                dirs: &dirs,
                mount: params.mount,
                program: &params.program,
                args: &params.args,
                env: &params.env,
                read_only: params.read_only,
                allow_network: params.allow_network,
            })?
        };
        if cancel_flag.load(Ordering::Acquire) {
            return Err(cancelled_before_launch());
        }
        let started = Instant::now();
        let mut child = cmd.spawn().map_err(|err| {
            coded_error(
                NOT_READY,
                if host_mount.is_some() {
                    "host_once_spawn_failed"
                } else {
                    "bwrap_spawn_failed"
                },
                format!("failed to spawn command: {}", err.kind()),
            )
        })?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let finished = Arc::new(AtomicBool::new(false));
        let out_done = Arc::clone(&finished);
        let err_done = Arc::clone(&finished);
        let out_handle =
            thread::spawn(move || read_bounded_stream(stdout_pipe, max_out, &out_done));
        let err_handle =
            thread::spawn(move || read_bounded_stream(stderr_pipe, max_out, &err_done));

        let deadline = started + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let mut cancelled = false;
        // Keep the leader unreaped until the last group signal, so its PID
        // cannot be recycled. In the sandbox bwrap owns descendant cleanup.
        let pid = Pid::from_raw(child.id() as i32);
        let status = loop {
            let running = match waitid(
                Id::Pid(pid),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
            ) {
                Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => false,
                Ok(_) | Err(Errno::EINTR) => true,
                // After try_wait reaps the child we must not signal its PID.
                Err(_) => match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => true,
                    Err(_) => break None,
                },
            };
            if running {
                cancelled = cancel_flag.load(Ordering::Acquire);
                timed_out = !cancelled && Instant::now() >= deadline;
                if !cancelled && !timed_out {
                    thread::sleep(
                        POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                    continue;
                }
            }
            if host_mount.is_some() {
                let _ = killpg(pid, Signal::SIGKILL);
            } else if cancelled || timed_out {
                let _ = child.kill();
            }
            break child.wait().ok();
        };

        finished.store(true, Ordering::Release);
        let (stdout_bytes, stdout_truncated) = out_handle.join().unwrap_or((Vec::new(), true));
        let (stderr_bytes, stderr_truncated) = err_handle.join().unwrap_or((Vec::new(), true));
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let exit_code = status.and_then(|s| s.code());
        let signal = status.and_then(|s| s.signal());
        let effect = if status.is_none() || (host_mount.is_some() && (timed_out || cancelled)) {
            RemoteEffect::Unknown
        } else if params.read_only {
            RemoteEffect::None
        } else {
            RemoteEffect::Applied
        };

        Ok(ProcExecResult {
            exec_id,
            exit_code,
            signal,
            timed_out,
            cancelled,
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            stdout_truncated,
            stderr_truncated,
            duration_ms,
            sandbox: if host_mount.is_some() {
                "host_no_os_sandbox"
            } else {
                "bwrap"
            }
            .to_string(),
            effect,
        })
    }

    pub fn cancel_exec(&self, params: ProcCancelParams) -> Result<ProcCancelResult, RpcError> {
        let _ = self.require_bwrap()?;
        let exec_id = checked_exec_id(&params.exec_id)?;
        let mut guard = self
            .launches
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?;
        let cancelled = if let Some(flag) = guard.active.get(&exec_id) {
            flag.store(true, Ordering::Release);
            true
        } else {
            // Plugin or helper dispatch can deliver cancel before exec. Retain
            // one in-flight window, without claiming the process was stopped.
            if !guard.early_cancels.contains(&exec_id) {
                if guard.early_cancels.len() == crate::linux::MAX_CONCURRENT_EXECS {
                    guard.early_cancels.pop_front();
                }
                guard.early_cancels.push_back(exec_id.clone());
            }
            false
        };
        Ok(ProcCancelResult { exec_id, cancelled })
    }

    pub fn start_job(
        &self,
        root_canon: &Path,
        params: JobStartParams,
    ) -> Result<JobStartResult, RpcError> {
        let bwrap_bin = self.require_bwrap()?;
        let timeout_ms = params.timeout_ms.unwrap_or(DEFAULT_JOB_TIMEOUT_MS);
        if !(1..=MAX_JOB_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(RpcError::invalid_params("invalid job timeout_ms"));
        }
        let dirs = validate_command_inputs(
            root_canon,
            &params.program,
            &params.args,
            params.cwd.as_deref(),
            &params.env,
        )?;

        let job_id = Uuid::new_v4().to_string();
        {
            let mut guard = self
                .jobs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
            if guard.len() >= MAX_JOBS {
                // Evict the oldest finished job if capacity is reached.
                let oldest_finished = guard
                    .iter()
                    .filter_map(|(id, rec)| {
                        rec.inner
                            .lock()
                            .ok()
                            .and_then(|e| e.finished_at.map(|t| (id.clone(), t)))
                    })
                    .min_by_key(|(_, t)| *t)
                    .map(|(id, _)| id);
                if let Some(evict_id) = oldest_finished {
                    guard.remove(&evict_id);
                } else {
                    return Err(coded_error(
                        CONFLICT,
                        "job_limit_reached",
                        "maximum concurrent remote background jobs reached",
                    ));
                }
            }
        }

        let scratch = self
            .launches
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?
            .scratch(params.scratch_id, params.read_only, params.mount)?;
        let mut cmd = build_bwrap_command(BwrapSpec {
            bwrap_bin,
            scratch: scratch.as_deref().map(TempDir::path),
            root_canon,
            dirs: &dirs,
            mount: params.mount,
            program: &params.program,
            args: &params.args,
            env: &params.env,
            read_only: params.read_only,
            allow_network: params.allow_network,
        })?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut child = cmd.spawn().map_err(|err| {
            coded_error(
                NOT_READY,
                "bwrap_spawn_failed",
                format!("failed to spawn sandboxed job: {}", err.kind()),
            )
        })?;

        let cancel = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(Mutex::new(JobEntry {
            ring: BoundedRing::new(JOB_RING_CAPACITY),
            state: "running".to_string(),
            reason: None,
            exit_code: None,
            signal: None,
            finished_at: None,
        }));

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_inner = Arc::clone(&inner);
        let out_thread = thread::spawn(move || pump_pipe_to_ring(stdout_pipe, out_inner));
        let err_inner = Arc::clone(&inner);
        let err_thread = thread::spawn(move || pump_pipe_to_ring(stderr_pipe, err_inner));

        let wait_cancel = Arc::clone(&cancel);
        let wait_inner = Arc::clone(&inner);
        thread::spawn(move || {
            let (status, state, reason) = loop {
                let (state, reason) = match child.try_wait() {
                    Ok(Some(st)) => break (Some(st), "exited", None),
                    Ok(None) if wait_cancel.load(Ordering::Acquire) => ("cancelled", None),
                    Ok(None) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if !remaining.is_zero() {
                            thread::sleep(POLL_INTERVAL.min(remaining));
                            continue;
                        }
                        ("failed", Some("timeout"))
                    }
                    Err(_) => ("failed", Some("wait_failed")),
                };
                // bwrap owns the PID namespace. Stop it, reap it, and drain
                // both output streams before publishing a terminal state.
                let _ = child.kill();
                break match child.wait() {
                    Ok(st) => (Some(st), state, reason),
                    Err(_) => (None, "failed", Some("wait_failed")),
                };
            };
            let _ = out_thread.join();
            let _ = err_thread.join();
            drop(scratch);
            if let Ok(mut entry) = wait_inner.lock() {
                entry.exit_code = status.and_then(|s| s.code());
                entry.signal = status.and_then(|s| s.signal());
                entry.state = state.to_owned();
                entry.reason = reason.map(str::to_owned);
                entry.finished_at = Some(Instant::now());
            }
        });

        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
        guard.insert(job_id.clone(), JobRecord { cancel, inner });

        Ok(JobStartResult {
            job_id,
            state: "running".to_string(),
            sandbox: "bwrap".to_string(),
            effect: if params.read_only {
                RemoteEffect::None
            } else {
                RemoteEffect::Applied
            },
        })
    }

    pub fn read_job(&self, params: JobReadParams) -> Result<JobReadResult, RpcError> {
        let _ = self.require_bwrap()?;
        let max_bytes = params
            .max_bytes
            .unwrap_or(DEFAULT_JOB_READ_BYTES)
            .clamp(1, MAX_OUTPUT_BYTES);
        let inner = {
            let guard = self
                .jobs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
            guard
                .get(&params.job_id)
                .map(|r| Arc::clone(&r.inner))
                .ok_or_else(|| {
                    coded_error(NOT_FOUND, "job_not_found", "background job not found")
                })?
        };
        let entry = inner
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job entry lock poisoned"))?;
        let (offset, mut next_offset, lossy, mut bytes, mut has_more) =
            entry.ring.read_from(params.offset, max_bytes);
        if has_more
            && let Err(err) = std::str::from_utf8(&bytes)
            && err.error_len().is_none()
            && err.valid_up_to() > 0
        {
            let valid = err.valid_up_to();
            bytes.truncate(valid);
            next_offset = offset.saturating_add(valid as u64);
            has_more = true;
        }
        Ok(JobReadResult {
            job_id: params.job_id,
            state: entry.state.clone(),
            reason: entry.reason.clone(),
            exit_code: entry.exit_code,
            signal: entry.signal,
            offset,
            next_offset,
            lossy,
            output: String::from_utf8_lossy(&bytes).into_owned(),
            has_more,
        })
    }

    pub fn cancel_job(&self, params: JobCancelParams) -> Result<JobCancelResult, RpcError> {
        let _ = self.require_bwrap()?;
        let (cancel, inner) = {
            let guard = self
                .jobs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
            let rec = guard.get(&params.job_id).ok_or_else(|| {
                coded_error(NOT_FOUND, "job_not_found", "background job not found")
            })?;
            (Arc::clone(&rec.cancel), Arc::clone(&rec.inner))
        };
        cancel.store(true, Ordering::Release);
        // Wait briefly for reaper to observe cancellation and update state.
        let deadline = Instant::now() + Duration::from_secs(2);
        let state = loop {
            let cur = inner
                .lock()
                .map(|e| e.state.clone())
                .unwrap_or_else(|_| "cancelled".to_string());
            if cur != "running" || Instant::now() >= deadline {
                break cur;
            }
            thread::sleep(POLL_INTERVAL);
        };
        Ok(JobCancelResult {
            job_id: params.job_id,
            cancelled: state == "cancelled",
            state,
        })
    }
}

fn read_bounded_stream<R: Read + AsFd>(
    pipe: Option<R>,
    mut remaining: usize,
    finished: &AtomicBool,
) -> (Vec<u8>, bool) {
    let Some(mut reader) = pipe else {
        return (Vec::new(), true);
    };
    let mut output = BoundedOutput::default();
    let mut chunk = [0u8; 4096];
    let mut drain_until = None;
    loop {
        // A detached descendant can retain a pipe indefinitely. Drain buffered
        // bytes after the foreground process ends, then close our read end.
        if finished.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= *drain_until.get_or_insert_with(|| now + Duration::from_millis(100)) {
                return (output.finish().0, true);
            }
        }
        let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, 50u16) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(_) => return (output.finish().0, true),
        }
        match reader.read(&mut chunk) {
            Ok(0) => return output.finish(),
            Ok(n) => {
                output.push(&chunk[..n], &mut remaining);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return (output.finish().0, true),
        }
    }
}

fn pump_pipe_to_ring<R: Read>(pipe: Option<R>, inner: Arc<Mutex<JobEntry>>) {
    let Some(mut reader) = pipe else {
        return;
    };
    // The ring merges both pipes. A poll or a write from the other pipe must
    // not split a character. Retain only an unfinished suffix in this pump.
    let mut chunk = [0u8; 4096 + 3];
    let mut pending = 0;
    loop {
        let n = match reader.read(&mut chunk[pending..pending + 4096]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => {
                if pending != 0
                    && let Ok(mut entry) = inner.lock()
                {
                    entry.ring.push(&chunk[..pending]);
                }
                return;
            }
            Ok(n) => pending + n,
        };
        let ready = chunk[..n]
            .iter()
            .rposition(|b| b & 0xc0 != 0x80)
            .filter(|&start| {
                std::str::from_utf8(&chunk[start..n]).is_err_and(|e| e.error_len().is_none())
            })
            .unwrap_or(n);
        if ready != 0
            && let Ok(mut entry) = inner.lock()
        {
            entry.ring.push(&chunk[..ready]);
        }
        chunk.copy_within(ready..n, 0);
        pending = n - ready;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_text_joins_split_characters_before_merging_pipes_and_flushes_raw_eof() {
        struct Pipe {
            inner: Arc<Mutex<JobEntry>>,
            reads: usize,
        }
        impl Read for Pipe {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                let bytes: &[u8] = match self.reads {
                    1 => b"A\xff\xf0\x9f",
                    2 => {
                        // A running read sees the complete prefix; the other
                        // pipe may write before the rest of the character.
                        assert_eq!(self.inner.lock().unwrap().ring.read_from(0, 64).3, b"A\xff");
                        pump_pipe_to_ring(Some(&b"warn"[..]), self.inner.clone());
                        return Err(std::io::ErrorKind::Interrupted.into());
                    }
                    3 => b"\x93\x8c\xe4\xb8",
                    _ => return Ok(0),
                };
                buf[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            }
        }
        let inner = Arc::new(Mutex::new(JobEntry {
            ring: BoundedRing::new(64),
            state: "running".into(),
            reason: None,
            exit_code: None,
            signal: None,
            finished_at: None,
        }));
        let pipe = Pipe {
            inner: inner.clone(),
            reads: 0,
        };
        pump_pipe_to_ring(Some(pipe), inner.clone());
        let (_, next, lossy, bytes, more) = inner.lock().unwrap().ring.read_from(0, 64);
        assert_eq!(bytes, b"A\xffwarn\xf0\x9f\x93\x8c\xe4\xb8");
        assert_eq!(next, bytes.len() as u64);
        assert!(!lossy && !more);
    }

    #[test]
    fn exec_timeout_never_extends_a_short_approved_budget() {
        assert_eq!(exec_timeout_ms(None), 30_000);
        assert_eq!(exec_timeout_ms(Some(1)), 1);
        assert_eq!(exec_timeout_ms(Some(99)), 99);
        assert_eq!(exec_timeout_ms(Some(300_001)), 300_000);
    }

    #[test]
    fn bwrap_hard_gate_fails_closed_when_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mgr = ProcManager::new(None);
        assert_eq!(
            mgr.prepare(
                &root,
                ProcPrepareParams {
                    cwds: vec![".".into()],
                    read_only: false,
                    allow_network: true,
                    host_once: true,
                }
            )
            .unwrap_err()
            .data
            .unwrap()["code"],
            "bwrap_required"
        );

        let err = mgr
            .exec(
                &root,
                ProcExecParams {
                    scratch_id: None,
                    mount: None,
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo hi".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(5_000),
                    max_output_bytes: None,
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "bwrap_required");

        let job_err = mgr
            .start_job(
                &root,
                JobStartParams {
                    scratch_id: None,
                    mount: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo hi".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: None,
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap_err();
        assert_eq!(job_err.data.unwrap()["code"], "bwrap_required");
    }

    #[test]
    fn host_once_rechecks_directory_account_and_foreground_constraints() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("src")).unwrap();
        let mgr = ProcManager::new(Some("/bin/false".into()));
        let request = ProcPrepareParams {
            cwds: vec!["src".into()],
            read_only: false,
            allow_network: true,
            host_once: true,
        };
        for invalid in [
            ProcPrepareParams {
                read_only: true,
                ..request.clone()
            },
            ProcPrepareParams {
                allow_network: false,
                ..request.clone()
            },
            ProcPrepareParams {
                cwds: vec![".".into(), "src".into()],
                ..request.clone()
            },
        ] {
            assert!(mgr.prepare(root, invalid).is_err());
        }
        let mount = mgr.prepare(root, request).unwrap()[0];
        let uid = pa_linux_sandbox::host_env::effective_uid();
        assert_eq!(mount.scope, ProcScope::HostOnce);
        assert_eq!(mount.host_uid, Some(uid));
        let params = ProcExecParams {
            scratch_id: Some(Uuid::new_v4()),
            mount: Some(mount),
            exec_id: None,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "touch executed".into()],
            cwd: Some("src".into()),
            env: BTreeMap::new(),
            timeout_ms: None,
            max_output_bytes: None,
            read_only: false,
            allow_network: true,
        };
        for invalid in [
            ProcExecParams {
                read_only: true,
                ..params.clone()
            },
            ProcExecParams {
                allow_network: false,
                ..params.clone()
            },
            ProcExecParams {
                env: BTreeMap::from([("LANG".into(), "C".into())]),
                ..params.clone()
            },
            ProcExecParams {
                mount: Some(ProcMount {
                    host_uid: None,
                    ..mount
                }),
                ..params.clone()
            },
            ProcExecParams {
                mount: Some(ProcMount {
                    host_uid: Some(uid ^ 1),
                    ..mount
                }),
                ..params.clone()
            },
        ] {
            assert!(mgr.exec(root, invalid).is_err());
        }
        let job = JobStartParams {
            scratch_id: None,
            mount: params.mount,
            program: params.program.clone(),
            args: params.args.clone(),
            cwd: params.cwd.clone(),
            env: BTreeMap::new(),
            timeout_ms: None,
            read_only: false,
            allow_network: true,
        };
        assert_eq!(
            mgr.start_job(root, job).unwrap_err().data.unwrap()["code"],
            "workspace_sandbox_scope_unsupported"
        );
        assert!(!root.join("src/executed").exists());
        fs::rename(root.join("src"), root.join("previous")).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        assert_eq!(
            mgr.exec(root, params).unwrap_err().data.unwrap()["code"],
            "conflict"
        );
        assert!(mgr.launches.lock().unwrap().scratch.is_empty());
        assert!(!root.join("src/executed").exists());
    }

    #[test]
    fn cancellation_can_arrive_before_exec_registration() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = ProcManager::new(Some("/bin/false".into()));
        let cancel = |id: &str| {
            let reply = mgr
                .cancel_exec(ProcCancelParams { exec_id: id.into() })
                .unwrap();
            assert!(!reply.cancelled);
        };
        for i in 0..crate::linux::MAX_CONCURRENT_EXECS {
            cancel(&i.to_string());
        }
        cancel("pending");
        cancel("pending");
        let mount = mgr
            .prepare(
                tmp.path(),
                ProcPrepareParams {
                    cwds: vec![".".into()],
                    read_only: false,
                    allow_network: true,
                    host_once: true,
                },
            )
            .unwrap()[0];
        let params: ProcExecParams = serde_json::from_value(serde_json::json!({
            "exec_id":"pending", "mount":mount, "program":"/bin/sh",
            "args":["-c","echo unexpected > ran"], "allow_network":true
        }))
        .unwrap();
        let error = mgr.exec(tmp.path(), params).unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "cancelled");
        assert!(!tmp.path().join("ran").exists());
        let execs = mgr.launches.lock().unwrap();
        assert_eq!(
            execs.early_cancels.len(),
            crate::linux::MAX_CONCURRENT_EXECS - 1
        );
        assert!(
            execs
                .early_cancels
                .iter()
                .all(|id| id != "pending" && id != "0")
        );
    }

    #[test]
    fn host_once_cancels_the_foreground_group_on_timeout_cancel_and_disconnect() {
        for interruption in ["timeout", "cancel", "disconnect"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let mgr = ProcManager::new(Some("/bin/false".into()));
            let mount = mgr
                .prepare(
                    root,
                    ProcPrepareParams {
                        cwds: vec![".".into()],
                        read_only: false,
                        allow_network: true,
                        host_once: true,
                    },
                )
                .unwrap()[0];
            let params = ProcExecParams {
                scratch_id: None,
                mount: Some(mount),
                exec_id: Some("one".into()),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "echo started; : > ready; sleep 10 & wait".into(),
                ],
                cwd: None,
                env: BTreeMap::new(),
                timeout_ms: Some(if interruption == "timeout" { 500 } else { 5000 }),
                max_output_bytes: None,
                read_only: false,
                allow_network: true,
            };
            let result = thread::scope(|s| {
                let running = s.spawn(|| mgr.exec(root, params));
                let deadline = Instant::now() + Duration::from_secs(3);
                while !root.join("ready").exists() && Instant::now() < deadline {
                    thread::sleep(POLL_INTERVAL);
                }
                match interruption {
                    "cancel" => assert!(
                        mgr.cancel_exec(ProcCancelParams {
                            exec_id: "one".into()
                        })
                        .unwrap()
                        .cancelled
                    ),
                    "disconnect" => mgr.shutdown(),
                    _ => {}
                }
                running.join().unwrap().unwrap()
            });
            assert_eq!(result.stdout, "started\n");
            assert_eq!(result.signal, Some(9));
            assert_eq!(result.timed_out, interruption == "timeout");
            assert_eq!(result.cancelled, interruption != "timeout");
            assert!(result.duration_ms < 5000);
            assert_eq!(result.effect, RemoteEffect::Unknown);
        }
    }

    #[test]
    fn prepared_scopes_keep_network_project_files_and_nested_git_separate() {
        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let root = tmp.path();
        let mgr = ProcManager::new(Some(bwrap_bin));
        let prepare = |cwd: &str, allow_network| {
            mgr.prepare(
                root,
                ProcPrepareParams {
                    cwds: vec![cwd.into()],
                    read_only: false,
                    allow_network,
                    host_once: false,
                },
            )
            .map(|plans| plans[0])
        };
        let run = |mount, cwd: &str, allow_network, script: &str| {
            mgr.exec(
                root,
                ProcExecParams {
                    scratch_id: None,
                    mount: Some(mount),
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: Some(cwd.into()),
                    env: BTreeMap::new(),
                    timeout_ms: Some(5000),
                    max_output_bytes: None,
                    read_only: false,
                    allow_network,
                },
            )
        };
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::create_dir_all(root.join("clean")).unwrap();
        fs::create_dir(root.join(" clean ")).unwrap();
        let literal = prepare(" clean ", false).unwrap();
        let written = run(literal, " clean ", false, "touch marker").unwrap();
        assert_eq!(written.exit_code, Some(0), "{written:?}");
        assert!(root.join(" clean /marker").exists());
        assert!(!root.join("clean/marker").exists());
        assert!(run(literal, "clean", false, "true").is_err());
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".ssh")).unwrap();
        fs::write(root.join(".ssh/fixture"), "not visible").unwrap();
        let plain = prepare(".", false).unwrap();
        assert_eq!(plain.scope, ProcScope::Workspace);
        fs::create_dir(root.join("nested/.git")).unwrap();
        let stale = run(plain, ".", false, "touch stale").unwrap_err();
        assert_eq!(
            stale.data.unwrap()["code"],
            "workspace_sandbox_git_metadata_requires_approval"
        );
        assert!(!root.join("stale").exists());
        let git = prepare(".", false).unwrap();
        assert_eq!(git.scope, ProcScope::NestedGit);
        fs::write(root.join(".env"), "example").unwrap();
        let masked = run(
            git,
            ".",
            false,
            "test -d nested/.git && test ! -s .env && test ! -r .ssh/fixture",
        )
        .unwrap();
        assert_eq!(masked.exit_code, Some(0), "{masked:?}");
        let both = prepare(".", false).unwrap();
        assert_eq!(both.scope, ProcScope::ProjectFilesAndGit);
        let granted = run(
            both,
            ".",
            false,
            "test -d nested/.git && test -s .env && test ! -r .ssh/fixture",
        )
        .unwrap();
        assert_eq!(granted.exit_code, Some(0), "{granted:?}");
        assert!(run(both, ".", true, "true").is_err());
        assert!(prepare(".", true).is_err());
        assert!(prepare(".git", false).is_err());
        let child = prepare("clean", true).unwrap();
        assert_eq!(child.scope, ProcScope::WorkingDirectory);
        let narrowed = run(
            child,
            "clean",
            true,
            "test ! -e .git && test ! -e nested && test ! -e .env && touch child",
        )
        .unwrap();
        assert_eq!(narrowed.exit_code, Some(0), "{narrowed:?}");
        assert!(root.join("clean/child").exists());
        assert!(!root.join("child").exists());
    }

    #[test]
    fn scratch_is_private_and_outlives_its_registry_while_in_use() {
        let mut state = LaunchState::default();
        let id = Some(Uuid::new_v4());
        assert!(state.scratch(id, true, None).unwrap().is_none());
        assert!(state.scratch.is_empty());
        let held = state.scratch(id, false, None).unwrap().unwrap();
        let path = held.path().to_path_buf();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(Arc::ptr_eq(
            &held,
            &state.scratch(id, false, None).unwrap().unwrap()
        ));
        drop(state);
        assert!(path.is_dir());
        drop(held);
        assert!(!path.exists());
    }

    #[test]
    fn bwrap_scratch_survives_failed_commands_and_jobs_but_not_shutdown() {
        let Some(bwrap) = probe_bwrap() else { return };
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let mgr = ProcManager::new(Some(bwrap));
        let id = Uuid::new_v4();
        let exec = |owner, read_only, script: &str| {
            mgr.exec(
                root,
                ProcExecParams {
                    scratch_id: Some(owner),
                    mount: None,
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-ec".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(5_000),
                    max_output_bytes: None,
                    read_only,
                    allow_network: false,
                },
            )
            .unwrap()
        };
        let failed = exec(
            id,
            false,
            r#"test "$PA_SCRATCH" = /scratch; touch /tmp/transient; echo probe > "$PA_SCRATCH/code"; exit 7"#,
        );
        assert_eq!(failed.exit_code, Some(7), "{failed:?}");
        let verify =
            r#"test ! -e /tmp/transient; cd "$PA_SCRATCH"; grep -qx probe code; echo ok > result"#;
        let job = mgr
            .start_job(
                root,
                JobStartParams {
                    scratch_id: Some(id),
                    mount: None,
                    program: "/bin/sh".into(),
                    args: vec!["-ec".into(), verify.into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(5_000),
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap();
        let done = read_finished_job(&mgr, &job.job_id);
        assert_eq!(done.exit_code, Some(0), "{done:?}");
        assert_eq!(exec(id, false, "cat /scratch/result").stdout, "ok\n");
        let peer = exec(
            Uuid::new_v4(),
            false,
            "test -d /scratch; test ! -e /scratch/result",
        );
        assert_eq!(peer.exit_code, Some(0), "{peer:?}");
        let read = exec(id, true, r#"test -z "$PA_SCRATCH"; test ! -e /scratch"#);
        assert_eq!(read.exit_code, Some(0), "{read:?}");
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        let path = mgr.launches.lock().unwrap().scratch[&id]
            .path()
            .to_path_buf();
        mgr.shutdown();
        assert!(!path.exists());
    }

    #[test]
    fn bwrap_exec_and_job_isolate_workspace_and_enforce_read_only_and_timeout() {
        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        // Use the host's /tmp, hidden by the private /tmp even when TMPDIR is in HOME.
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::write(outside.path().join("host_secret.txt"), "do-not-read").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();

        let mgr = ProcManager::new(Some(bwrap_bin));
        // 1. Exec confined to /workspace/sub cannot read the host temporary directory.
        let outside_path = outside.path().join("host_secret.txt");
        let res = mgr
            .exec(
                &root,
                ProcExecParams {
                    scratch_id: None,
                    mount: None,
                    exec_id: Some("e-iso".into()),
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        format!(
                            "pwd && echo ok > wrote.txt && (cat '{}' 2>&1 || echo BLOCKED)",
                            outside_path.display()
                        ),
                    ],
                    cwd: Some("sub".into()),
                    env: BTreeMap::from([("PA_MARKER".into(), "hello".into())]),
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap();
        assert_eq!(res.exit_code, Some(0));
        assert!(res.stdout.contains("/workspace/sub"));
        assert!(res.stdout.contains("BLOCKED"));
        assert!(!res.stdout.contains("do-not-read"));
        assert_eq!(
            fs::read_to_string(root.join("sub/wrote.txt")).unwrap(),
            "ok\n"
        );

        // 2. Read-only mount forbids workspace writes.
        let ro = mgr
            .exec(
                &root,
                ProcExecParams {
                    scratch_id: None,
                    mount: None,
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo nope > ro_fail.txt".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    read_only: true,
                    allow_network: false,
                },
            )
            .unwrap();
        assert_ne!(ro.exit_code, Some(0));
        assert!(!root.join("ro_fail.txt").exists());

        // 3. Timeout kills bwrap cleanly.
        let to = mgr
            .exec(
                &root,
                ProcExecParams {
                    scratch_id: None,
                    mount: None,
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "sleep 10".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(150),
                    max_output_bytes: None,
                    read_only: true,
                    allow_network: false,
                },
            )
            .unwrap();
        assert!(to.timed_out);

        // 4. Background job start + incremental read + cancel.
        let started = mgr
            .start_job(
                &root,
                JobStartParams {
                    scratch_id: None,
                    mount: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo line1; sleep 10".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(5_000),
                    read_only: true,
                    allow_network: false,
                },
            )
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        let r1 = mgr
            .read_job(JobReadParams {
                job_id: started.job_id.clone(),
                offset: 0,
                max_bytes: None,
            })
            .unwrap();
        assert!(r1.output.contains("line1"));
        assert_eq!(r1.state, "running");

        let cancelled = mgr
            .cancel_job(JobCancelParams {
                job_id: started.job_id.clone(),
            })
            .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.state, "cancelled");
        let result = read_finished_job(&mgr, &started.job_id);
        assert_eq!(result.state, "cancelled");
        assert_eq!(result.reason, None);
    }

    fn read_finished_job(mgr: &ProcManager, job_id: &str) -> JobReadResult {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = mgr
                .read_job(JobReadParams {
                    job_id: job_id.to_owned(),
                    offset: 0,
                    max_bytes: None,
                })
                .unwrap();
            if result.state != "running" {
                return result;
            }
            assert!(Instant::now() < deadline, "job still running: {result:?}");
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn bwrap_job_timeout_reaps_descendants_and_preserves_output() {
        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mgr = ProcManager::new(Some(bwrap_bin));
        let mut params = JobStartParams {
            scratch_id: None,
            mount: None,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo done".into()],
            cwd: None,
            env: BTreeMap::new(),
            timeout_ms: None,
            read_only: true,
            allow_network: false,
        };
        let normal = mgr.start_job(&root, params.clone()).unwrap();
        let result = read_finished_job(&mgr, &normal.job_id);
        assert_eq!(result.state, "exited");
        assert_eq!(result.reason, None);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.output, "done\n");

        for timeout in [0, MAX_JOB_TIMEOUT_MS + 1] {
            params.timeout_ms = Some(timeout);
            assert!(mgr.start_job(&root, params.clone()).is_err());
        }

        // The child inherits both pipes. If it survives the timeout, neither
        // output pump can finish before the 5s test deadline.
        let limit_ms = 750;
        params.timeout_ms = Some(limit_ms);
        params.args = vec![
            "-c".into(),
            "readlink /proc/self/ns/net; sleep 30 & echo started >&2; wait".into(),
        ];
        let before = Instant::now();
        let started = mgr.start_job(&root, params).unwrap();
        let result = read_finished_job(&mgr, &started.job_id);
        assert!(before.elapsed() >= Duration::from_millis(limit_ms));
        assert_eq!(result.state, "failed");
        assert_eq!(result.reason.as_deref(), Some("timeout"));
        assert_eq!(result.signal, Some(libc::SIGKILL));
        assert!(result.output.contains("started"));
        assert!(result.output.contains("net:["));
        let host_net = fs::read_link("/proc/self/ns/net").unwrap();
        assert!(!result.output.contains(host_net.to_str().unwrap()));
        let late = mgr
            .cancel_job(JobCancelParams {
                job_id: started.job_id.clone(),
            })
            .unwrap();
        assert!(!late.cancelled);
        assert_eq!(read_finished_job(&mgr, &started.job_id), result);
    }

    #[test]
    fn bwrap_exposes_user_toolchains_ro_and_masks_sensitive_blacklist_and_workspace_home_alias() {
        use std::os::unix::fs::PermissionsExt;

        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let fake_home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(fake_home.path()).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let tool = home.join(".local/bin/demo-remote-tool");
        fs::write(
            &tool,
            "#!/bin/sh
echo remote-tool-ok
",
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "REMOTE-KEY").unwrap();
        fs::create_dir_all(home.join(".progressive-agent")).unwrap();
        fs::write(home.join(".progressive-agent/token"), "LOCAL-PA").unwrap();
        fs::create_dir_all(home.join(".progressive-agent-server/helper")).unwrap();
        fs::write(
            home.join(".progressive-agent-server/helper/pa-helper"),
            "REMOTE-HELPER",
        )
        .unwrap();
        fs::create_dir_all(home.join(".cargo")).unwrap();
        fs::write(home.join(".cargo/config.toml"), "REMOTE-CARGO-CFG").unwrap();
        fs::write(home.join(".cargo/credentials.toml"), "REMOTE-CARGO-TOKEN").unwrap();
        fs::write(home.join(".netrc"), "REMOTE-NETRC").unwrap();
        let ws = home.join("project");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("hello.txt"), "hi").unwrap();

        let script = format!(
            r#"
set -e
[ "$HOME" = "/tmp/home" ]
touch "$HOME/writable"
[ "$(demo-remote-tool)" = "remote-tool-ok" ]
[ "$(cat /workspace/hello.txt)" = "hi" ]
if touch "{home}/ro-test" 2>/dev/null; then exit 11; fi
[ -z "$(ls -A "{home}/.ssh")" ]
[ -z "$(ls -A "{home}/.progressive-agent")" ]
[ -z "$(ls -A "{home}/.progressive-agent-server")" ]
[ "$CARGO_HOME" = "{home}/.cargo" ]
[ "$(cat "{home}/.cargo/config.toml")" = "REMOTE-CARGO-CFG" ]
[ ! -s "{home}/.cargo/credentials.toml" ]
[ ! -s "{home}/.netrc" ]
[ -z "$(ls -A "{ws}")" ]
echo REMOTE_OK
"#,
            home = home.display(),
            ws = ws.display(),
        );
        let dirs = Directories::open(&ws, ".").unwrap();
        let out = build_bwrap_command_with_host_env(
            BwrapSpec {
                bwrap_bin: &bwrap_bin,
                scratch: None,
                root_canon: &ws,
                dirs: &dirs,
                mount: None,
                program: "/bin/sh",
                args: &["-c".into(), script],
                env: &BTreeMap::new(),
                read_only: true,
                allow_network: false,
            },
            Some(&home),
            Some(std::ffi::OsStr::new("/usr/bin:/bin")),
        )
        .unwrap()
        .output()
        .unwrap();
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("REMOTE_OK"));
    }

    #[test]
    fn detached_pipe_writer_cannot_delay_a_finished_command() {
        use std::io::Write;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"before exit").unwrap();
        let mut holder = Command::new("/bin/sleep")
            .arg("2")
            .process_group(0)
            .stdout(writer)
            .spawn()
            .unwrap();
        let (output, clipped) = read_bounded_stream(Some(reader), 4096, &AtomicBool::new(true));
        let still_running = holder.try_wait().unwrap().is_none();
        let _ = holder.kill();
        holder.wait().unwrap();
        assert!(still_running, "capture waited for the detached pipe writer");
        assert_eq!(output, b"before exit");
        assert!(clipped);
    }

    #[test]
    fn read_bounded_stream_preserves_head_and_tail_when_overflowing() {
        let read = |bytes: &[u8], limit| {
            use std::io::Write;
            let (reader, mut writer) = std::io::pipe().unwrap();
            writer.write_all(bytes).unwrap();
            drop(writer);
            read_bounded_stream(Some(reader), limit, &AtomicBool::new(true))
        };
        let head = b"BUILD_START\n";
        let middle = "中".repeat(1200);
        let tail = b"\nERROR: test failed\n";
        let mut payload = Vec::new();
        payload.extend_from_slice(head);
        payload.extend_from_slice(middle.as_bytes());
        payload.extend_from_slice(tail);

        let (exact, truncated_exact) = read(&payload, payload.len());
        assert!(!truncated_exact);
        assert_eq!(exact, payload);

        let (clipped, truncated) = read(&payload, 512);
        assert!(truncated);
        assert!(clipped.len() <= 512, "len {} > 512", clipped.len());
        let text = String::from_utf8_lossy(&clipped);
        assert!(text.starts_with("BUILD_START\n"));
        assert!(text.contains("bytes omitted"));
        assert!(text.ends_with("\nERROR: test failed\n"));

        // An early invalid non-UTF-8 byte must not wipe the rest of `head`.
        let mut with_bad_byte = b"PRE\xffPOST_HEAD_OK\n".to_vec();
        with_bad_byte.extend_from_slice(&vec![b'x'; 2000]);
        with_bad_byte.extend_from_slice(b"\nTAIL_OK\n");
        let (clipped2, trunc2) = read(&with_bad_byte, 512);
        assert!(trunc2);
        let text2 = String::from_utf8_lossy(&clipped2);
        assert!(text2.contains("POST_HEAD_OK"), "head wiped: {text2}");
        assert!(text2.ends_with("\nTAIL_OK\n"));
    }
}
