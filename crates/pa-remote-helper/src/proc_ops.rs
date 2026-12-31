#![forbid(unsafe_code)]
//! `bwrap`-sandboxed remote command execution and background job manager for `pa-helper`.
//!
//! Security boundary (ADR-094 #1):
//! - `bwrap` is a hard gate for all remote command and job execution.
//! - When `bwrap` is unavailable, every `proc.*` and `job.*` call fails closed
//!   with `code: "bwrap_required"` and never falls back to un-sandboxed exec.
//! - Every command runs with `canonical_root` bound ONLY to `/workspace`, cleared
//!   host environment, isolated namespaces, `--cap-drop ALL`, `--new-session`, and
//!   `--die-with-parent`.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    env, fs,
    io::Read,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use pa_plugin_protocol::{
    CONFLICT, NOT_FOUND, NOT_READY, RpcError,
    workspace::{
        BoundedOutput, DEFAULT_JOB_TIMEOUT_MS, JobCancelParams, JobCancelResult, JobReadParams,
        JobReadResult, JobStartParams, JobStartResult, MAX_JOB_TIMEOUT_MS, ProcCancelParams,
        ProcCancelResult, ProcExecParams, ProcExecResult, ProcMount, ProcPrepareParams,
        RemoteEffect,
    },
};
use uuid::Uuid;

use crate::{fs_ops::coded_error, mounts::Directories};

const DEFAULT_EXEC_TIMEOUT_MS: u64 = 30_000;
const MIN_EXEC_TIMEOUT_MS: u64 = 100;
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

pub struct ProcManager {
    bwrap_bin: Option<PathBuf>,
    view_ready: AtomicBool,
    active_execs: Mutex<HashMap<String, Arc<AtomicBool>>>,
    jobs: Mutex<HashMap<String, JobRecord>>,
}

impl ProcManager {
    pub fn new(bwrap_bin: Option<PathBuf>) -> Self {
        Self {
            bwrap_bin,
            view_ready: AtomicBool::new(false),
            active_execs: Mutex::new(HashMap::new()),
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
        if let Ok(execs) = self.active_execs.lock() {
            for flag in execs.values() {
                flag.store(true, Ordering::Release);
            }
        }
        if let Ok(jobs) = self.jobs.lock() {
            for rec in jobs.values() {
                rec.cancel.store(true, Ordering::Release);
            }
        }
        // Brief grace window so reaper threads call child.kill() + child.wait().
        thread::sleep(Duration::from_millis(50));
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
            Some(id) => {
                let trimmed = id.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 128
                    || trimmed.chars().any(char::is_control)
                {
                    return Err(RpcError::invalid_params("invalid exec_id"));
                }
                trimmed.to_string()
            }
            None => Uuid::new_v4().to_string(),
        };
        let timeout_ms = params
            .timeout_ms
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
            .clamp(MIN_EXEC_TIMEOUT_MS, MAX_EXEC_TIMEOUT_MS);
        let max_out = params
            .max_output_bytes
            .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
            .clamp(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self
                .active_execs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?;
            if guard.contains_key(&exec_id) {
                return Err(coded_error(
                    CONFLICT,
                    "duplicate_exec_id",
                    "an execution with this exec_id is already running",
                ));
            }
            guard.insert(exec_id.clone(), Arc::clone(&cancel_flag));
        }

        struct ExecCleanup<'a> {
            mgr: &'a ProcManager,
            exec_id: String,
        }
        impl Drop for ExecCleanup<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.mgr.active_execs.lock() {
                    guard.remove(&self.exec_id);
                }
            }
        }
        let _cleanup = ExecCleanup {
            mgr: self,
            exec_id: exec_id.clone(),
        };

        let mut cmd = build_bwrap_command(BwrapSpec {
            bwrap_bin,
            root_canon,
            dirs: &dirs,
            mount: params.mount,
            program: &params.program,
            args: &params.args,
            env: &params.env,
            read_only: params.read_only,
            allow_network: params.allow_network,
        })?;
        if cancel_flag.load(Ordering::Acquire) {
            return Err(coded_error(
                NOT_READY,
                "cancelled",
                "cancelled before launch",
            ));
        }
        let started = Instant::now();
        let mut child = cmd.spawn().map_err(|err| {
            coded_error(
                NOT_READY,
                "bwrap_spawn_failed",
                format!("failed to spawn sandboxed command: {}", err.kind()),
            )
        })?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_handle = thread::spawn(move || read_bounded_stream(stdout_pipe, max_out));
        let err_handle = thread::spawn(move || read_bounded_stream(stderr_pipe, max_out));

        let deadline = started + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let mut cancelled = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if cancel_flag.load(Ordering::Acquire) {
                        cancelled = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(_) => {
                    let _ = child.kill();
                    break child.wait().ok();
                }
            }
        };

        let (stdout_bytes, stdout_truncated) = out_handle.join().unwrap_or((Vec::new(), true));
        let (stderr_bytes, stderr_truncated) = err_handle.join().unwrap_or((Vec::new(), true));
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let exit_code = status.and_then(|s| s.code());
        let signal = status.and_then(|s| s.signal());
        let effect = if status.is_none() {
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
            sandbox: "bwrap".to_string(),
            effect,
        })
    }

    pub fn cancel_exec(&self, params: ProcCancelParams) -> Result<ProcCancelResult, RpcError> {
        let _ = self.require_bwrap()?;
        let guard = self
            .active_execs
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?;
        let cancelled = if let Some(flag) = guard.get(&params.exec_id) {
            flag.store(true, Ordering::Release);
            true
        } else {
            false
        };
        Ok(ProcCancelResult {
            exec_id: params.exec_id,
            cancelled,
        })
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

        let mut cmd = build_bwrap_command(BwrapSpec {
            bwrap_bin,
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

fn read_bounded_stream<R: Read>(pipe: Option<R>, mut remaining: usize) -> (Vec<u8>, bool) {
    let Some(mut reader) = pipe else {
        return (Vec::new(), true);
    };
    let mut output = BoundedOutput::default();
    let mut chunk = [0u8; 4096];
    loop {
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
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        if let Ok(mut entry) = inner.lock() {
            entry.ring.push(&chunk[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_hard_gate_fails_closed_when_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mgr = ProcManager::new(None);

        let err = mgr
            .exec(
                &root,
                ProcExecParams {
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
    fn prepared_scopes_keep_network_project_files_and_nested_git_separate() {
        use pa_plugin_protocol::workspace::ProcScope;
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
                },
            )
            .map(|plans| plans[0])
        };
        let run = |mount, cwd: &str, allow_network, script: &str| {
            mgr.exec(
                root,
                ProcExecParams {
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
    fn read_bounded_stream_preserves_head_and_tail_when_overflowing() {
        let head = b"BUILD_START\n";
        let middle = "中".repeat(1200);
        let tail = b"\nERROR: test failed\n";
        let mut payload = Vec::new();
        payload.extend_from_slice(head);
        payload.extend_from_slice(middle.as_bytes());
        payload.extend_from_slice(tail);

        let (exact, truncated_exact) =
            read_bounded_stream(Some(std::io::Cursor::new(&payload)), payload.len());
        assert!(!truncated_exact);
        assert_eq!(exact, payload);

        let (clipped, truncated) = read_bounded_stream(Some(std::io::Cursor::new(&payload)), 512);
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
        let (clipped2, trunc2) =
            read_bounded_stream(Some(std::io::Cursor::new(&with_bad_byte)), 512);
        assert!(trunc2);
        let text2 = String::from_utf8_lossy(&clipped2);
        assert!(text2.contains("POST_HEAD_OK"), "head wiped: {text2}");
        assert!(text2.ends_with("\nTAIL_OK\n"));
    }
}
