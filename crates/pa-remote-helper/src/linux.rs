//! Remote Linux workspace helper binary (`pa-helper`).
//!
//! Launched over an SSH exec channel by `pa-workspace-ssh`; communicates solely
//! via bounded newline-delimited JSON-RPC 2.0 on stdin/stdout, never binds TCP
//! ports, never installs system services, and exits cleanly on stdin EOF.

use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use pa_plugin_protocol::{
    CONFLICT, MAX_FRAME_BYTES, NOT_READY, RESPONSE_TOO_LARGE, RpcError, failure, success,
    validate_request,
    workspace::{
        BoundedOutput, FsGlobParams, FsInstructionsParams, FsListParams, FsMkdirParams,
        FsReadParams, FsRemoveParams, FsRenameParams, FsSearchParams, FsStatParams, FsTextParams,
        FsWriteParams, HELPER_METHOD_HANDSHAKE, HELPER_METHOD_PING, HELPER_PROTOCOL_MAJOR,
        HelperHandshakeParams, HelperHandshakeResult, JobCancelParams, JobReadParams,
        JobStartParams, METHOD_FS_GLOB, METHOD_FS_INSTRUCTIONS, METHOD_FS_LIST, METHOD_FS_MKDIR,
        METHOD_FS_READ, METHOD_FS_READ_TEXT, METHOD_FS_REMOVE, METHOD_FS_RENAME, METHOD_FS_SEARCH,
        METHOD_FS_STAT, METHOD_FS_WRITE, METHOD_GIT_DIFF, METHOD_GIT_QUERY_DIFF, METHOD_GIT_REVIEW,
        METHOD_GIT_STATUS, METHOD_GIT_WRITE, METHOD_JOB_CANCEL, METHOD_JOB_READ, METHOD_JOB_START,
        METHOD_PROC_CANCEL, METHOD_PROC_EXEC, METHOD_PROC_PREPARE, METHOD_SHELL_CLOSE,
        METHOD_SHELL_INPUT, METHOD_SHELL_OPEN, METHOD_SHELL_OUTPUT, METHOD_SHELL_RESIZE,
        ProcCancelParams, ProcExecParams, ShellCloseParams, ShellInputParams, ShellOpenParams,
        ShellOutputParams, ShellResizeParams, helper_protocol_version, normalize_linux_arch,
    },
};
use serde_json::{Value, json};

use crate::{
    fs_ops,
    proc_ops::{self, ProcManager},
    search,
    shell::{SHELL_IDLE_TIMEOUT, ShellManager},
};

const HELPER_VERSION: &str = pa_plugin_protocol::APP_VERSION;
pub(crate) const MAX_CONCURRENT_EXECS: usize = 16;
/// Default host-inactivity exit window (30 min, VS Code Server-like self-cleanup
/// when the host disconnects silently or never sends heartbeats).
const DEFAULT_HOST_IDLE_TIMEOUT_SECS: u64 = 30 * 60;
const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_secs(5);

struct HelperState {
    canonical_root: PathBuf,
    bwrap_available: bool,
    procs: ProcManager,
    shells: ShellManager,
    inflight_execs: AtomicUsize,
}

impl HelperState {
    fn open(root: &Path) -> Result<Self, String> {
        let canonical = fs::canonicalize(root)
            .map_err(|err| format!("failed to canonicalize workspace root: {err}"))?;
        let meta = fs::metadata(&canonical)
            .map_err(|err| format!("failed to stat workspace root: {err}"))?;
        if !meta.is_dir() {
            return Err("workspace root is not a directory".to_string());
        }
        let bwrap_bin = proc_ops::probe_bwrap();
        let bwrap_available = bwrap_bin.is_some();
        Ok(Self {
            canonical_root: canonical,
            bwrap_available,
            procs: ProcManager::new(bwrap_bin),
            shells: ShellManager::new(SHELL_IDLE_TIMEOUT),
            inflight_execs: AtomicUsize::new(0),
        })
    }

    fn shutdown(&self) {
        self.procs.shutdown();
        self.shells.shutdown();
    }

    fn capabilities(&self) -> Vec<String> {
        let mut caps = vec!["fs".to_string(), "search".to_string(), "shell".to_string()];
        // ADR-094: command execution is enabled only on bwrap-capable targets.
        if self.bwrap_available {
            caps.push("exec".to_string());
            caps.push("job".to_string());
            caps.push("sandbox".to_string());
        }
        caps
    }

    fn handle_frame(&self, line: &str) -> Option<Value> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => {
                return Some(failure(
                    Value::Null,
                    RpcError::new(-32700, "invalid JSON frame"),
                ));
            }
        };
        let id = value.get("id").cloned().unwrap_or(Value::Null);
        if let Err(err) = validate_request(&value) {
            return Some(failure(id, err));
        }
        value.get("id")?;

        let method = value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = value.get("params").cloned().unwrap_or_else(|| json!({}));

        self.dispatch(id, method, params)
    }

    fn dispatch(&self, id: Value, method: &str, params: Value) -> Option<Value> {
        match method {
            HELPER_METHOD_HANDSHAKE => {
                let parsed: HelperHandshakeParams = match serde_json::from_value(params) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        return Some(failure(
                            id,
                            RpcError::invalid_params("invalid helper.handshake params"),
                        ));
                    }
                };
                if parsed.protocol.major != HELPER_PROTOCOL_MAJOR {
                    return Some(failure(
                        id,
                        RpcError::new(
                            NOT_READY,
                            format!(
                                "unsupported helper protocol major {}; expected {}",
                                parsed.protocol.major, HELPER_PROTOCOL_MAJOR
                            ),
                        )
                        .with_data(json!({"code": "unsupported_helper_protocol"})),
                    ));
                }
                if parsed.expected_version != HELPER_VERSION {
                    return Some(failure(
                        id,
                        RpcError::new(
                            NOT_READY,
                            format!(
                                "helper version mismatch: running {}, expected {}",
                                HELPER_VERSION, parsed.expected_version
                            ),
                        )
                        .with_data(json!({"code": "helper_version_mismatch"})),
                    ));
                }
                let requested_root = fs::canonicalize(&parsed.workspace_root).ok();
                if requested_root.as_deref() != Some(self.canonical_root.as_path()) {
                    return Some(failure(
                        id,
                        RpcError::new(
                            NOT_READY,
                            "handshake workspace_root does not match helper canonical_root",
                        )
                        .with_data(json!({"code": "workspace_root_mismatch"})),
                    ));
                }
                let arch = normalize_linux_arch(env::consts::ARCH).unwrap_or(env::consts::ARCH);
                let result = HelperHandshakeResult {
                    protocol: helper_protocol_version(),
                    helper_version: HELPER_VERSION.to_string(),
                    os: env::consts::OS.to_string(),
                    arch: arch.to_string(),
                    canonical_root: self.canonical_root.to_string_lossy().into_owned(),
                    bwrap_available: self.bwrap_available,
                    capabilities: self.capabilities(),
                };
                Some(success(id, json!(result)))
            }
            HELPER_METHOD_PING => Some(success(
                id,
                json!({
                    "ok": true,
                    "helper_version": HELPER_VERSION,
                    "bwrap_available": self.bwrap_available,
                }),
            )),
            METHOD_FS_LIST => dispatch_typed(id, params, |p: FsListParams| {
                fs_ops::list(&self.canonical_root, p)
            }),
            METHOD_FS_STAT => dispatch_typed(id, params, |p: FsStatParams| {
                fs_ops::stat(&self.canonical_root, p)
            }),
            METHOD_FS_READ_TEXT => dispatch_typed(id, params, |p: FsTextParams| {
                fs_ops::read_text(&self.canonical_root, p)
            }),
            METHOD_FS_INSTRUCTIONS => dispatch_typed(id, params, |p: FsInstructionsParams| {
                fs_ops::instructions(&self.canonical_root, p)
            }),
            METHOD_FS_READ => dispatch_typed(id, params, |p: FsReadParams| {
                fs_ops::read(&self.canonical_root, p)
            }),
            METHOD_GIT_STATUS => dispatch_typed(
                id,
                params,
                |_: pa_plugin_protocol::workspace::GitStatusParams| {
                    pa_plugin_protocol::git_read::status(&self.canonical_root)
                        .map_err(pa_plugin_protocol::workspace::git_error)
                },
            ),
            METHOD_GIT_REVIEW => dispatch_typed(
                id,
                params,
                |p: pa_plugin_protocol::git_read::ReviewParams| {
                    pa_plugin_protocol::git_read::review(&self.canonical_root, p)
                        .map_err(pa_plugin_protocol::workspace::git_error)
                },
            ),
            METHOD_GIT_QUERY_DIFF => {
                dispatch_typed(id, params, |p: pa_plugin_protocol::git_read::DiffQuery| {
                    pa_plugin_protocol::git_read::query_diff(&self.canonical_root, &p, |path| {
                        !path
                            .split('/')
                            .any(pa_linux_sandbox::workspace::secret_component)
                    })
                    .map_err(pa_plugin_protocol::workspace::git_error)
                })
            }
            METHOD_GIT_DIFF => {
                dispatch_typed(id, params, |p: pa_plugin_protocol::git_read::DiffParams| {
                    pa_plugin_protocol::git_read::diff(&self.canonical_root, &p.path, &p.group)
                        .map_err(pa_plugin_protocol::workspace::git_error)
                })
            }
            METHOD_GIT_WRITE => dispatch_typed(
                id,
                params,
                |p: pa_plugin_protocol::git_write::WriteParams| {
                    pa_plugin_protocol::git_write::apply(&self.canonical_root, p, |_| true)
                        .map_err(pa_plugin_protocol::workspace::git_error)
                },
            ),
            METHOD_FS_WRITE => dispatch_typed(id, params, |p: FsWriteParams| {
                fs_ops::write(&self.canonical_root, p)
            }),
            METHOD_FS_MKDIR => dispatch_typed(id, params, |p: FsMkdirParams| {
                fs_ops::mkdir(&self.canonical_root, p)
            }),
            METHOD_FS_REMOVE => dispatch_typed(id, params, |p: FsRemoveParams| {
                fs_ops::remove(&self.canonical_root, p)
            }),
            METHOD_FS_RENAME => dispatch_typed(id, params, |p: FsRenameParams| {
                fs_ops::rename(&self.canonical_root, p)
            }),
            METHOD_FS_GLOB => dispatch_typed(id, params, |p: FsGlobParams| {
                search::glob(&self.canonical_root, p)
            })
            .map(fit_search_page),
            METHOD_FS_SEARCH => dispatch_typed(id, params, |p: FsSearchParams| {
                search::search(&self.canonical_root, p)
            })
            .map(fit_search_page),
            METHOD_PROC_PREPARE => {
                dispatch_typed(id, params, |p| self.procs.prepare(&self.canonical_root, p))
            }
            METHOD_PROC_EXEC => dispatch_typed(id, params, |p: ProcExecParams| {
                self.procs.exec(&self.canonical_root, p)
            })
            .map(fit_command_reply),
            METHOD_PROC_CANCEL => {
                dispatch_typed(id, params, |p: ProcCancelParams| self.procs.cancel_exec(p))
            }
            METHOD_JOB_START => dispatch_typed(id, params, |p: JobStartParams| {
                self.procs.start_job(&self.canonical_root, p)
            }),
            METHOD_JOB_READ => {
                dispatch_typed(id, params, |p: JobReadParams| self.procs.read_job(p))
            }
            METHOD_JOB_CANCEL => {
                dispatch_typed(id, params, |p: JobCancelParams| self.procs.cancel_job(p))
            }
            METHOD_SHELL_OPEN => dispatch_typed(id, params, |p: ShellOpenParams| {
                self.shells.open(&self.canonical_root, p)
            }),
            METHOD_SHELL_INPUT => {
                dispatch_typed(id, params, |p: ShellInputParams| self.shells.input(p))
            }
            METHOD_SHELL_OUTPUT => {
                dispatch_typed(id, params, |p: ShellOutputParams| self.shells.output(p))
            }
            METHOD_SHELL_RESIZE => {
                dispatch_typed(id, params, |p: ShellResizeParams| self.shells.resize(p))
            }
            METHOD_SHELL_CLOSE => {
                dispatch_typed(id, params, |p: ShellCloseParams| self.shells.close(p))
            }
            _ => Some(failure(
                id,
                RpcError::new(-32601, format!("method not found: {method}")),
            )),
        }
    }
}

fn dispatch_typed<P, R, F>(id: Value, params: Value, handler: F) -> Option<Value>
where
    P: serde::de::DeserializeOwned,
    R: serde::Serialize,
    F: FnOnce(P) -> Result<R, RpcError>,
{
    let value = if params.is_null() { json!({}) } else { params };
    let parsed: P = match serde_json::from_value(value) {
        Ok(p) => p,
        Err(_) => return Some(failure(id, RpcError::invalid_params("invalid RPC params"))),
    };
    match handler(parsed) {
        Ok(res) => Some(success(id, json!(res))),
        Err(err) => Some(failure(id, err)),
    }
}

// JSON can expand a control byte to six bytes. Keep the actual exit receipt
// when the encoded output alone would exceed the transport limit.
fn fit_command_reply(mut frame: Value) -> Value {
    let id_padding = 20usize.saturating_sub(frame["id"].to_string().len());
    if frame.to_string().len() + 1 + id_padding <= MAX_FRAME_BYTES {
        return frame;
    }
    let result = &mut frame["result"];
    for stream in ["stdout", "stderr"] {
        // Reserve 1 KiB for the bounded exec ID, status fields and envelope.
        let mut budget = (MAX_FRAME_BYTES - 1024) / 2 / 6;
        let Some(text) = result[stream].as_str().filter(|s| s.len() > budget) else {
            continue;
        };
        let mut output = BoundedOutput::default();
        output.push(text.as_bytes(), &mut budget);
        result[stream] = json!(String::from_utf8_lossy(&output.finish().0));
        result[format!("{stream}_truncated")] = json!(true);
    }
    frame
}

// Only paged searches can resume from a shortened response. Count encoded
// bytes (including JSON escapes and LF), allowing for the SSH plugin to
// replace the helper's numeric request ID with a different u64.
fn fit_search_page(mut frame: Value) -> Value {
    let glob = frame["result"]["has_more"].is_boolean();
    if !glob && !frame["result"]["page"].is_object() {
        return frame;
    }
    let id_padding = 20usize.saturating_sub(frame["id"].to_string().len());
    let mut bytes = frame.to_string().len() + 1 + id_padding;
    if bytes <= MAX_FRAME_BYTES {
        return frame;
    }
    let result = &mut frame["result"];
    let entries = if result["page"]["files"].is_array() {
        &mut result["page"]["files"]
    } else {
        &mut result["matches"]
    };
    if let Some(rows) = entries.as_array_mut() {
        // Each removed tail row costs its own encoded size plus a comma.
        // Never return an empty page that would repeat the same offset.
        while bytes > MAX_FRAME_BYTES && rows.len() > 1 {
            if let Some(row) = rows.pop() {
                bytes -= row.to_string().len() + 1;
            }
        }
    }
    if bytes > MAX_FRAME_BYTES {
        return failure(
            frame["id"].take(),
            RpcError::new(RESPONSE_TOO_LARGE, "helper response exceeds frame limit"),
        );
    }
    if glob {
        result["has_more"] = json!(true);
    } else {
        result["page"]["has_more"] = json!(true);
    }
    result["truncated"] = json!(true);
    frame
}

fn write_bounded_frame(writer: &Mutex<io::Stdout>, frame: &Value) -> bool {
    let mut out = match serde_json::to_vec(frame) {
        Ok(bytes) => bytes,
        Err(_) => return true,
    };
    out.push(b'\n');
    if out.len() > MAX_FRAME_BYTES {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let fallback = failure(
            id,
            RpcError::new(RESPONSE_TOO_LARGE, "helper response exceeds frame limit"),
        );
        out = match serde_json::to_vec(&fallback) {
            Ok(mut bytes) => {
                bytes.push(b'\n');
                bytes
            }
            Err(_) => return true,
        };
    }
    let Ok(mut guard) = writer.lock() else {
        return false;
    };
    guard.write_all(&out).is_ok() && guard.flush().is_ok()
}

fn is_blocking_worker_request(line: &str) -> bool {
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .and_then(|v| {
            v.get("method").and_then(Value::as_str).map(|m| {
                matches!(
                    m,
                    METHOD_PROC_EXEC
                        | METHOD_PROC_PREPARE
                        | METHOD_FS_READ_TEXT
                        | METHOD_FS_INSTRUCTIONS
                        | METHOD_FS_SEARCH
                        | METHOD_FS_GLOB
                        | METHOD_GIT_STATUS
                        | METHOD_GIT_DIFF
                        | METHOD_GIT_QUERY_DIFF
                        | METHOD_GIT_REVIEW
                        | METHOD_GIT_WRITE
                )
            })
        })
        .unwrap_or(false)
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<Option<bool>> {
    buf.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if buf.is_empty() && !oversized {
                Ok(None)
            } else {
                Ok(Some(oversized))
            };
        }
        let mut consumed = 0usize;
        let mut found_nl = false;
        for &byte in available {
            consumed += 1;
            if byte == b'\n' {
                found_nl = true;
                break;
            }
            if byte == b'\r' {
                continue;
            }
            if buf.len() < MAX_FRAME_BYTES {
                buf.push(byte);
            } else {
                oversized = true;
            }
        }
        reader.consume(consumed);
        if found_nl {
            return Ok(Some(oversized));
        }
    }
}

struct CliConfig {
    workspace_root: PathBuf,
    idle_timeout_secs: u64,
}

fn default_idle_timeout_secs() -> u64 {
    env::var("PA_HELPER_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_HOST_IDLE_TIMEOUT_SECS)
}

fn parse_cli(args: &[String]) -> Result<Option<CliConfig>, String> {
    let mut i = 1usize;
    let mut workspace_root: Option<PathBuf> = None;
    let mut idle_timeout_secs: Option<u64> = None;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => return Ok(None),
            "--workspace-root" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--workspace-root requires a path".to_string())?;
                workspace_root = Some(PathBuf::from(value));
                i += 2;
            }
            "--idle-timeout-secs" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--idle-timeout-secs requires an integer".to_string())?;
                let parsed = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --idle-timeout-secs: {value}"))?;
                idle_timeout_secs = Some(parsed);
                i += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let root =
        workspace_root.ok_or_else(|| "missing required --workspace-root <path>".to_string())?;
    Ok(Some(CliConfig {
        workspace_root: root,
        idle_timeout_secs: idle_timeout_secs.unwrap_or_else(default_idle_timeout_secs),
    }))
}

pub(crate) fn run() {
    let args: Vec<String> = env::args().collect();
    let cli = match parse_cli(&args) {
        Ok(None) => {
            println!("{HELPER_VERSION}");
            return;
        }
        Ok(Some(cli)) => cli,
        Err(msg) => {
            eprintln!("pa-helper: {msg}");
            std::process::exit(2);
        }
    };
    let state = match HelperState::open(&cli.workspace_root) {
        Ok(state) => Arc::new(state),
        Err(msg) => {
            eprintln!("pa-helper: {msg}");
            std::process::exit(3);
        }
    };

    // Host-liveness watchdog: if the host silently disconnects (e.g. half-open
    // TCP drop) and sends no RPC or helper.ping for `idle_timeout_secs`, tear
    // down remote jobs/shells cleanly and exit rather than lingering forever.
    let started_at = Instant::now();
    let last_host_activity = Arc::new(AtomicU64::new(0));
    if cli.idle_timeout_secs > 0 {
        let wd_state = Arc::clone(&state);
        let wd_activity = Arc::clone(&last_host_activity);
        let timeout_secs = cli.idle_timeout_secs;
        let _ = thread::Builder::new()
            .name("pa-helper-watchdog".into())
            .spawn(move || loop {
                thread::sleep(WATCHDOG_POLL_INTERVAL);
                let now_secs = started_at.elapsed().as_secs();
                let last_secs = wd_activity.load(Ordering::Acquire);
                if now_secs.saturating_sub(last_secs) >= timeout_secs {
                    eprintln!(
                        "pa-helper: no host activity for {timeout_secs}s; shutting down remote helper"
                    );
                    wd_state.shutdown();
                    std::process::exit(0);
                }
            });
    }

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let writer = Arc::new(Mutex::new(io::stdout()));
    let mut raw = Vec::with_capacity(4096);

    while let Ok(Some(oversized)) = read_bounded_line(&mut reader, &mut raw) {
        last_host_activity.store(started_at.elapsed().as_secs(), Ordering::Release);
        if oversized {
            let frame = failure(
                Value::Null,
                RpcError::new(-32600, "request frame exceeds maximum size"),
            );
            if !write_bounded_frame(&writer, &frame) {
                break;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&raw).into_owned();
        if line.trim().is_empty() {
            continue;
        }
        // Run blocking commands and filesystem operations on a bounded worker
        // thread so proc.cancel, job.*, shell.*, helper.ping, and stdin EOF
        // stay responsive in real time.
        if is_blocking_worker_request(&line) {
            let cur = state.inflight_execs.fetch_add(1, Ordering::AcqRel);
            if cur >= MAX_CONCURRENT_EXECS {
                state.inflight_execs.fetch_sub(1, Ordering::AcqRel);
                let id = serde_json::from_str::<Value>(line.trim())
                    .ok()
                    .and_then(|v| v.get("id").cloned())
                    .unwrap_or(Value::Null);
                let frame = failure(
                    id,
                    RpcError::new(CONFLICT, "too many concurrent remote command executions")
                        .with_data(json!({"code": "exec_limit_reached"})),
                );
                if !write_bounded_frame(&writer, &frame) {
                    break;
                }
                continue;
            }
            let st = Arc::clone(&state);
            let wr = Arc::clone(&writer);
            thread::spawn(move || {
                struct SlotGuard(Arc<HelperState>);
                impl Drop for SlotGuard {
                    fn drop(&mut self) {
                        self.0.inflight_execs.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                let _guard = SlotGuard(Arc::clone(&st));
                if let Some(frame) = st.handle_frame(&line) {
                    let _ = write_bounded_frame(&wr, &frame);
                }
            });
            continue;
        }
        if let Some(frame) = state.handle_frame(&line)
            && !write_bounded_frame(&writer, &frame)
        {
            break;
        }
    }

    state.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_plugin_protocol::ProtocolVersion;

    #[test]
    fn text_read_is_dispatched_off_the_control_loop() {
        let line = pa_plugin_protocol::request(7, METHOD_FS_READ_TEXT, json!({})).to_string();
        assert!(is_blocking_worker_request(&line));
    }

    #[test]
    fn git_rpc_binds_the_helper_root_and_rejects_path_escape() {
        let dir = tempfile::tempdir().unwrap();
        let state = HelperState {
            canonical_root: dir.path().canonicalize().unwrap(),
            bwrap_available: false,
            procs: ProcManager::new(None),
            shells: ShellManager::new(SHELL_IDLE_TIMEOUT),
            inflight_execs: AtomicUsize::new(0),
        };
        let call = |method, args| {
            let line = pa_plugin_protocol::request(7, method, args).to_string();
            assert!(is_blocking_worker_request(&line));
            state.handle_frame(&line).unwrap()
        };
        assert_eq!(
            call(METHOD_GIT_STATUS, json!({"root":"/"}))["error"]["code"],
            -32602
        );
        assert_eq!(
            call(METHOD_GIT_STATUS, json!({}))["error"]["data"]["code"],
            "git_not_repository"
        );
        assert_eq!(
            call(
                METHOD_GIT_DIFF,
                json!({"path":"../file", "group":"unstaged"})
            )["error"]["code"],
            -32602
        );
    }

    #[test]
    fn escaped_command_output_keeps_exit_receipt_in_one_frame() {
        let text = format!("begin{}end", "\0".repeat(128 * 1024));
        let reply = fit_command_reply(success(
            json!(1),
            json!({
                "exec_id":"test", "exit_code":7, "effect":"applied",
                "stdout":text, "stderr":text, "stdout_truncated":false, "stderr_truncated":false
            }),
        ));
        let result = &reply["result"];
        assert!(success(json!(u64::MAX), result.clone()).to_string().len() < MAX_FRAME_BYTES);
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["effect"], "applied");
        for stream in ["stdout", "stderr"] {
            assert_eq!(result[format!("{stream}_truncated")], true);
            let value = result[stream].as_str().unwrap();
            assert!(value.starts_with("begin") && value.ends_with("end"));
        }
    }

    #[test]
    fn large_utf8_search_pages_fit_the_frame_and_resume_without_skipping_lines() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("hit{}\n", "中".repeat(1020));
        fs::write(dir.path().join("long.txt"), line.repeat(105)).unwrap();
        let state = HelperState {
            canonical_root: dir.path().canonicalize().unwrap(),
            bwrap_available: false,
            procs: ProcManager::new(None),
            shells: ShellManager::new(SHELL_IDLE_TIMEOUT),
            inflight_execs: AtomicUsize::new(0),
        };
        let mut offset = 0;
        loop {
            let request = pa_plugin_protocol::request(
                7,
                METHOD_FS_SEARCH,
                json!({
                    "query":"hit", "limit":100, "context_lines":2,
                    "page":{"output":"matches", "offset":offset}
                }),
            );
            let reply = state.handle_frame(&request.to_string()).unwrap();
            assert_eq!(reply["id"], 7);
            assert!(reply.get("error").is_none());
            let forwarded = success(json!(u64::MAX), reply["result"].clone());
            assert!(forwarded.to_string().len() < MAX_FRAME_BYTES);
            let result = &reply["result"];
            let rows = result["matches"].as_array().unwrap();
            assert!(!rows.is_empty());
            assert!(rows.len() < 100);
            for row in rows {
                offset += 1;
                assert_eq!(row["line"], offset);
                assert_eq!(row["text"], line.trim_end());
            }
            let more = offset < 105;
            assert_eq!(result["page"]["has_more"], more);
            assert_eq!(result["truncated"], more);
            if !more {
                break;
            }
        }
        assert_eq!(offset, 105);
    }

    #[test]
    fn search_frame_limit_preserves_counts_and_rejects_an_unpageable_row() {
        let path = "\"".repeat(MAX_FRAME_BYTES / 3);
        let reply = fit_search_page(success(
            json!(8),
            json!({
                "matches":[], "truncated":false,
                "page":{"has_more":false,"total_matches":9,"files":[
                    {"path":path,"count":4},{"path":path,"count":5}
                ]}
            }),
        ));
        assert!(reply.to_string().len() < MAX_FRAME_BYTES);
        assert_eq!(
            reply["result"]["page"]["files"].as_array().unwrap().len(),
            1
        );
        assert_eq!(reply["result"]["page"]["total_matches"], 9);
        assert_eq!(reply["result"]["page"]["has_more"], true);
        assert_eq!(reply["result"]["truncated"], true);

        let oversized = json!({"matches":[{"text":path.repeat(2)}],"truncated":false});
        let legacy = success(json!(9), oversized.clone());
        assert_eq!(fit_search_page(legacy.clone()), legacy);
        let mut paged = oversized;
        paged["page"] = json!({"has_more":false});
        let error = fit_search_page(success(json!(9), paged));
        assert_eq!(error["id"], 9);
        assert_eq!(error["error"]["code"], RESPONSE_TOO_LARGE);
    }

    #[test]
    fn handshake_and_ping_enforce_version_protocol_and_bwrap_gate() {
        let tmp_canonical = fs::canonicalize("/tmp").unwrap();
        let state_with_bwrap = HelperState {
            canonical_root: tmp_canonical.clone(),
            bwrap_available: true,
            procs: ProcManager::new(Some(PathBuf::from("/usr/bin/bwrap"))),
            shells: ShellManager::new(SHELL_IDLE_TIMEOUT),
            inflight_execs: AtomicUsize::new(0),
        };
        let req = pa_plugin_protocol::request(
            1,
            HELPER_METHOD_HANDSHAKE,
            json!(HelperHandshakeParams {
                protocol: helper_protocol_version(),
                expected_version: HELPER_VERSION.to_string(),
                workspace_root: tmp_canonical.to_string_lossy().into_owned(),
            }),
        );
        let reply = state_with_bwrap.handle_frame(&req.to_string()).unwrap();
        let hs: HelperHandshakeResult = serde_json::from_value(reply["result"].clone()).unwrap();
        assert!(hs.validate(HELPER_VERSION).is_ok());
        assert!(hs.bwrap_available);
        assert!(hs.capabilities.contains(&"sandbox".to_string()));

        // Without bwrap, exec/job/sandbox are omitted per ADR-094 hard gate.
        let state_no_bwrap = HelperState {
            canonical_root: tmp_canonical.clone(),
            bwrap_available: false,
            procs: ProcManager::new(None),
            shells: ShellManager::new(SHELL_IDLE_TIMEOUT),
            inflight_execs: AtomicUsize::new(0),
        };
        let reply2 = state_no_bwrap.handle_frame(&req.to_string()).unwrap();
        let hs2: HelperHandshakeResult = serde_json::from_value(reply2["result"].clone()).unwrap();
        assert!(hs2.validate(HELPER_VERSION).is_ok());
        assert!(!hs2.bwrap_available);
        assert_eq!(hs2.capabilities, vec!["fs", "search", "shell"]);

        // Version mismatch fails closed.
        let bad_ver = pa_plugin_protocol::request(
            2,
            HELPER_METHOD_HANDSHAKE,
            json!(HelperHandshakeParams {
                protocol: helper_protocol_version(),
                expected_version: "9.9.9".to_string(),
                workspace_root: "/tmp".to_string(),
            }),
        );
        let bad_reply = state_with_bwrap.handle_frame(&bad_ver.to_string()).unwrap();
        assert_eq!(bad_reply["error"]["code"], NOT_READY);

        // Protocol major mismatch fails closed.
        let bad_proto = pa_plugin_protocol::request(
            3,
            HELPER_METHOD_HANDSHAKE,
            json!(HelperHandshakeParams {
                protocol: ProtocolVersion {
                    major: 99,
                    minor: 0
                },
                expected_version: HELPER_VERSION.to_string(),
                workspace_root: "/tmp".to_string(),
            }),
        );
        let bad_proto_reply = state_with_bwrap
            .handle_frame(&bad_proto.to_string())
            .unwrap();
        assert_eq!(bad_proto_reply["error"]["code"], NOT_READY);

        // Mismatched workspace_root fails closed.
        let bad_root = pa_plugin_protocol::request(
            5,
            HELPER_METHOD_HANDSHAKE,
            json!(HelperHandshakeParams {
                protocol: helper_protocol_version(),
                expected_version: HELPER_VERSION.to_string(),
                workspace_root: "/".to_string(),
            }),
        );
        let bad_root_reply = state_with_bwrap
            .handle_frame(&bad_root.to_string())
            .unwrap();
        assert_eq!(bad_root_reply["error"]["code"], NOT_READY);
        assert_eq!(
            bad_root_reply["error"]["data"]["code"],
            "workspace_root_mismatch"
        );

        // Ping works cleanly.
        let ping = pa_plugin_protocol::request(4, HELPER_METHOD_PING, json!({}));
        let ping_reply = state_with_bwrap.handle_frame(&ping.to_string()).unwrap();
        assert_eq!(ping_reply["result"]["ok"], true);
    }
}
