//! Optional WebUI-owned Python3 dedicated `venv` manager for PDF/Office display extraction.
//!
//! Architectural boundaries (#11, #14, #16):
//! - Lives strictly inside the WebUI ingress plugin (`pa-webui`); Core remains display-agnostic.
//! - Default state is **disabled / absent**: reading `webui.venv.status` NEVER creates a venv
//!   or downloads packages.
//! - Only curated allowlisted feature groups (`pdf`, `office`) may be installed/uninstalled,
//!   always gated by explicit `confirm: true` from an authenticated browser session.
//! - Zero shell invocations; processes run with sanitized environment variables (no Core/provider
//!   secrets forwarded), strict timeouts, and bounded output capture.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use pa_plugin_protocol::{self as wire, RpcError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::timeout;
use uuid::Uuid;

const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(180);
const UNINSTALL_TIMEOUT: Duration = Duration::from_secs(60);
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CMD_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_EXTRACT_STDOUT_BYTES: usize = 256 * 1024;
const MAX_PREVIEW_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_INLINE_BASE64_BYTES: usize = 512 * 1024;
const READ_CHUNK_BYTES: usize = 384 * 1024;

static MUTATION_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

struct PackageGroup {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    packages: &'static [&'static str],
    imports: &'static [&'static str],
    extensions: &'static [&'static str],
}

const GROUPS: &[PackageGroup] = &[
    PackageGroup {
        id: "pdf",
        label: "PDF 预览",
        description: "分页提取 PDF 文本与页码信息",
        packages: &["pypdf"],
        imports: &["pypdf"],
        extensions: &["pdf"],
    },
    PackageGroup {
        id: "office",
        label: "Office 预览",
        description: "提取 DOCX / XLSX / PPTX 文本与表格",
        packages: &["python-docx", "openpyxl", "python-pptx"],
        imports: &["docx", "openpyxl", "pptx"],
        extensions: &["docx", "xlsx", "pptx"],
    },
];

const PIP_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
    "PIP_TRUSTED_HOST",
    "PIP_CACHE_DIR",
];

const EXTRACTOR_SCRIPT: &str = r#"
import json, sys

MAX_SECTIONS = 40
MAX_CHARS = 120000
MAX_ROWS = 120
MAX_COLS = 24

ext = sys.argv[1].lower()
path = sys.argv[2]
sections = []
total_chars = 0
truncated = False
total_sections = 0
title = ""

def push_section(label, text):
    global total_chars, truncated
    clean = (text or "").replace("\r\n", "\n").replace("\r", "\n").strip()
    if len(sections) >= MAX_SECTIONS:
        truncated = True
        return False
    remain = MAX_CHARS - total_chars
    if remain <= 0:
        truncated = True
        return False
    if len(clean) > remain:
        clean = clean[:remain] + "\n…（内容已截断）"
        truncated = True
    sections.append({"label": label, "text": clean})
    total_chars += len(clean)
    return not truncated

if ext == "pdf":
    from pypdf import PdfReader
    reader = PdfReader(path)
    meta = getattr(reader, "metadata", None)
    if meta and getattr(meta, "title", None):
        title = str(meta.title)[:200]
    total_sections = len(reader.pages)
    for idx, page in enumerate(reader.pages):
        if not push_section(f"第 {idx + 1} 页", page.extract_text() or "（本页无可提取文本）"):
            break
elif ext == "docx":
    import docx
    doc = docx.Document(path)
    if doc.core_properties and doc.core_properties.title:
        title = str(doc.core_properties.title)[:200]
    paras = [p.text.strip() for p in doc.paragraphs if p.text and p.text.strip()]
    tables = list(doc.tables)
    total_sections = (1 if paras else 0) + len(tables)
    if paras:
        push_section("正文段落", "\n\n".join(paras))
    for t_idx, table in enumerate(tables):
        rows = []
        for r_idx, row in enumerate(table.rows):
            if r_idx >= MAX_ROWS:
                rows.append("…（表格行已截断）")
                truncated = True
                break
            cells = [c.text.replace("\n", " ").strip() for c in row.cells[:MAX_COLS]]
            rows.append(" | ".join(cells))
        if not push_section(f"表格 {t_idx + 1}", "\n".join(rows)):
            break
    if not sections:
        total_sections = 1
        push_section("正文", "（文档无文本内容）")
elif ext == "xlsx":
    import openpyxl
    wb = openpyxl.load_workbook(path, read_only=True, data_only=True)
    try:
        names = list(wb.sheetnames)
        total_sections = len(names)
        for name in names:
            ws = wb[name]
            rows = []
            for r_idx, row in enumerate(ws.iter_rows(values_only=True)):
                if r_idx >= MAX_ROWS:
                    rows.append("…（工作表行已截断）")
                    truncated = True
                    break
                vals = ["" if v is None else str(v).replace("\n", " ") for v in row[:MAX_COLS]]
                if any(vals):
                    rows.append(" | ".join(vals))
            if not push_section(f"工作表：{name}", "\n".join(rows) or "（空工作表）"):
                break
    finally:
        wb.close()
elif ext == "pptx":
    from pptx import Presentation
    prs = Presentation(path)
    slides = list(prs.slides)
    total_sections = len(slides)
    for idx, slide in enumerate(slides):
        lines = []
        for shape in slide.shapes:
            if getattr(shape, "has_text_frame", False) and shape.text_frame:
                txt = shape.text_frame.text.strip()
                if txt:
                    lines.append(txt)
            elif getattr(shape, "has_table", False) and shape.table:
                for r_idx, row in enumerate(shape.table.rows):
                    if r_idx >= MAX_ROWS:
                        truncated = True
                        break
                    lines.append(" | ".join(c.text.replace("\n", " ").strip() for c in row.cells[:MAX_COLS]))
        if not push_section(f"幻灯片 {idx + 1}", "\n".join(lines) or "（无文本）"):
            break
else:
    raise ValueError("unsupported_extension")

sys.stdout.write(json.dumps({
    "kind": ext,
    "title": title,
    "total_sections": total_sections,
    "truncated": truncated,
    "sections": sections,
}, ensure_ascii=False))
sys.stdout.flush()
"#;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct EmptyParams {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupMutationParams {
    group: String,
    #[serde(default)]
    confirm: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractPreviewParams {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    content_base64: Option<String>,
}

struct TempDirGuard {
    dir: PathBuf,
}

impl TempDirGuard {
    fn create() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("pa-webui-venv-{}", Uuid::new_v4().simple()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn is_venv_method(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|m| m.starts_with("webui.venv."))
}

pub(crate) fn requires_workspace_scope(request: &Value) -> bool {
    request
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|m| {
            m == "webui.venv.extract_preview"
                && request
                    .get("params")
                    .and_then(|p| p.get("path"))
                    .and_then(Value::as_str)
                    .is_some()
        })
}

fn coded(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message).with_data(json!({ "code": reason }))
}

fn find_group(id: &str) -> Option<&'static PackageGroup> {
    GROUPS.iter().find(|g| g.id == id)
}

fn group_for_extension(ext: &str) -> Option<&'static PackageGroup> {
    GROUPS.iter().find(|g| g.extensions.contains(&ext))
}

fn resolve_venv_dir() -> PathBuf {
    if let Some(raw) = std::env::var_os("PA_WEBUI_VENV_DIR")
        && !raw.is_empty()
    {
        return PathBuf::from(raw);
    }
    if let Some(raw) = std::env::var_os("PA_WEBUI_DATA_DIR")
        && !raw.is_empty()
    {
        return PathBuf::from(raw).join("webui-venv");
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg)
            .join("progressive-agent")
            .join("webui-venv");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("progressive-agent")
            .join("webui-venv");
    }
    std::env::temp_dir().join("progressive-agent-webui-venv")
}

fn venv_python(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        dir.join("Scripts").join("python.exe")
    }
    #[cfg(not(windows))]
    {
        dir.join("bin").join("python")
    }
}

fn python3_program() -> String {
    std::env::var("PA_WEBUI_PYTHON3")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "python3".to_owned())
}

async fn read_capped<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remain = limit.saturating_sub(out.len());
        if remain > 0 {
            let take = n.min(remain);
            out.extend_from_slice(&chunk[..take]);
        }
        if n > remain {
            truncated = true;
        }
        // Keep draining until EOF so pip/python never fails with SIGPIPE on verbose logs.
    }
    Ok((out, truncated))
}

async fn run_bounded(
    mut cmd: Command,
    limit_stdout: usize,
    limit_stderr: usize,
    deadline: Duration,
) -> Result<(bool, Vec<u8>, Vec<u8>, bool), RpcError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and places
        // the helper process in its own group so timeout reaping terminates descendants.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().map_err(|_| {
        coded(
            wire::NOT_READY,
            "webui_python_unavailable",
            "unable to spawn python3 process",
        )
    })?;
    let pid = child.id();
    let Some(mut stdout) = child.stdout.take() else {
        return Err(RpcError::new(-32603, "missing child stdout"));
    };
    let Some(mut stderr) = child.stderr.take() else {
        return Err(RpcError::new(-32603, "missing child stderr"));
    };

    let work = async {
        let (out_res, err_res, status_res) = tokio::join!(
            read_capped(&mut stdout, limit_stdout),
            read_capped(&mut stderr, limit_stderr),
            child.wait()
        );
        let (out_bytes, out_trunc) = out_res.unwrap_or_default();
        let (err_bytes, err_trunc) = err_res.unwrap_or_default();
        let ok = status_res.map(|s| s.success()).unwrap_or(false);
        (ok, out_bytes, err_bytes, out_trunc || err_trunc)
    };

    match timeout(deadline, work).await {
        Ok(res) => Ok(res),
        Err(_) => {
            #[cfg(target_os = "linux")]
            if let Some(raw_pid) = pid
                && let Ok(pgid) = i32::try_from(raw_pid)
                && pgid > 1
            {
                // SAFETY: `pgid` was assigned by `setpgid(0, 0)` in `pre_exec`.
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
            }
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
            Err(coded(
                wire::NOT_READY,
                "webui_venv_timeout",
                "python venv operation timed out",
            ))
        }
    }
}

fn configure_sanitized_env(cmd: &mut Command, allow_pip: bool) {
    cmd.env_clear();
    let list: &[&str] = if allow_pip {
        PIP_ENV_ALLOWLIST
    } else {
        &["PATH", "LANG", "LC_ALL"]
    };
    for key in list {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("PYTHONIOENCODING", "utf-8");
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");
}

fn combine_output(stdout: &[u8], stderr: &[u8], truncated: bool) -> String {
    let mut text = String::new();
    let s_out = String::from_utf8_lossy(stdout);
    let s_err = String::from_utf8_lossy(stderr);
    if !s_out.trim().is_empty() {
        text.push_str(s_out.trim_end());
    }
    if !s_err.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(s_err.trim_end());
    }
    if truncated {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("…（输出已截断）");
    }
    text
}

pub(crate) async fn status_for(dir: &Path) -> Value {
    let py3 = python3_program();
    let mut ver_cmd = Command::new(&py3);
    ver_cmd.arg("--version");
    configure_sanitized_env(&mut ver_cmd, false);
    let (py3_ok, py3_version) = match run_bounded(ver_cmd, 256, 256, PROBE_TIMEOUT).await {
        Ok((true, out, err, _)) => {
            let line = combine_output(&out, &err, false)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_owned();
            (true, Some(line))
        }
        _ => (false, None),
    };

    let venv_mod_ok = if py3_ok {
        let mut mod_cmd = Command::new(&py3);
        mod_cmd.args(["-m", "venv", "--help"]);
        configure_sanitized_env(&mut mod_cmd, false);
        matches!(
            run_bounded(mod_cmd, 256, 256, PROBE_TIMEOUT).await,
            Ok((true, _, _, _))
        )
    } else {
        false
    };

    let py_bin = venv_python(dir);
    let exists = dir.join("pyvenv.cfg").is_file() && py_bin.is_file();

    let installed_map: serde_json::Map<String, Value> = if exists {
        let probe = r#"import importlib.util, json, sys
print(json.dumps({m: importlib.util.find_spec(m) is not None for m in sys.argv[1:]}))"#;
        let mut cmd = Command::new(&py_bin);
        cmd.args(["-I", "-c", probe]);
        for group in GROUPS {
            for imp in group.imports {
                cmd.arg(imp);
            }
        }
        configure_sanitized_env(&mut cmd, false);
        match run_bounded(cmd, 4096, 1024, PROBE_TIMEOUT).await {
            Ok((true, out, _, _)) => serde_json::from_slice::<Value>(&out)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            _ => serde_json::Map::new(),
        }
    } else {
        serde_json::Map::new()
    };

    let groups: Vec<Value> = GROUPS
        .iter()
        .map(|g| {
            let installed = exists
                && g.imports
                    .iter()
                    .all(|imp| installed_map.get(*imp).and_then(Value::as_bool) == Some(true));
            json!({
                "id": g.id,
                "label": g.label,
                "description": g.description,
                "packages": g.packages,
                "extensions": g.extensions,
                "installed": installed,
            })
        })
        .collect();

    let busy = MUTATION_LOCK.try_lock().is_err();

    json!({
        "venv_dir": dir.to_string_lossy(),
        "exists": exists,
        "python3_available": py3_ok,
        "python3_version": py3_version,
        "venv_module_available": venv_mod_ok,
        "busy": busy,
        "groups": groups,
    })
}

async fn install_group(dir: &Path, params: Value) -> Result<Value, RpcError> {
    let args: GroupMutationParams = serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("invalid webui.venv.install parameters"))?;
    if !args.confirm {
        return Err(coded(
            -32602,
            "confirm_required",
            "explicit confirm=true is required before installing packages into webui venv",
        ));
    }
    let Some(group) = find_group(&args.group) else {
        return Err(coded(
            -32602,
            "invalid_venv_group",
            "unsupported optional package group (allowed: pdf, office)",
        ));
    };
    let Ok(_guard) = MUTATION_LOCK.try_lock() else {
        return Err(coded(
            wire::BUSY,
            "webui_venv_busy",
            "another webui venv install/uninstall is already running",
        ));
    };

    let mut log_parts = Vec::new();
    let py_bin = venv_python(dir);
    if !(dir.join("pyvenv.cfg").is_file() && py_bin.is_file()) {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent).map_err(|_| {
                RpcError::new(
                    wire::NOT_READY,
                    "unable to create parent directory for webui venv",
                )
            })?;
        }
        let mut create_cmd = Command::new(python3_program());
        create_cmd.arg("-m").arg("venv").arg(dir);
        configure_sanitized_env(&mut create_cmd, true);
        let (ok, out, err, trunc) = run_bounded(
            create_cmd,
            MAX_CMD_OUTPUT_BYTES,
            MAX_CMD_OUTPUT_BYTES,
            INSTALL_TIMEOUT,
        )
        .await?;
        let text = combine_output(&out, &err, trunc);
        if !text.is_empty() {
            log_parts.push(text);
        }
        if !ok {
            return Err(RpcError::new(
                wire::NOT_READY,
                "failed to create webui python3 venv (ensure python3-venv is installed)",
            )
            .with_data(json!({
                "code": "webui_venv_create_failed",
                "output": log_parts.join("\n"),
            })));
        }
    }

    let mut pip_cmd = Command::new(&py_bin);
    pip_cmd.args([
        "-m",
        "pip",
        "install",
        "--disable-pip-version-check",
        "--no-input",
    ]);
    pip_cmd.args(group.packages);
    configure_sanitized_env(&mut pip_cmd, true);
    let (ok, out, err, trunc) = run_bounded(
        pip_cmd,
        MAX_CMD_OUTPUT_BYTES,
        MAX_CMD_OUTPUT_BYTES,
        INSTALL_TIMEOUT,
    )
    .await?;
    let pip_text = combine_output(&out, &err, trunc);
    if !pip_text.is_empty() {
        log_parts.push(pip_text);
    }
    let output = log_parts.join("\n");
    if !ok {
        return Err(
            RpcError::new(wire::NOT_READY, "pip install failed for webui venv group").with_data(
                json!({
                    "code": "webui_venv_install_failed",
                    "group": group.id,
                    "output": output,
                }),
            ),
        );
    }
    drop(_guard);
    Ok(json!({
        "installed_group": group.id,
        "ok": true,
        "output": output,
        "status": status_for(dir).await,
    }))
}

async fn uninstall_group(dir: &Path, params: Value) -> Result<Value, RpcError> {
    let args: GroupMutationParams = serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("invalid webui.venv.uninstall parameters"))?;
    if !args.confirm {
        return Err(coded(
            -32602,
            "confirm_required",
            "explicit confirm=true is required before uninstalling webui venv packages",
        ));
    }
    if args.group != "all" && find_group(&args.group).is_none() {
        return Err(coded(
            -32602,
            "invalid_venv_group",
            "unsupported optional package group (allowed: pdf, office, all)",
        ));
    }
    let Ok(_guard) = MUTATION_LOCK.try_lock() else {
        return Err(coded(
            wire::BUSY,
            "webui_venv_busy",
            "another webui venv install/uninstall is already running",
        ));
    };

    let mut output = String::new();
    if args.group == "all" {
        if dir.exists() {
            // Safety guard: refuse deleting a directory that does not look like a Python venv.
            if !dir.join("pyvenv.cfg").is_file() {
                return Err(coded(
                    wire::CONFLICT,
                    "webui_venv_unrecognized_dir",
                    "target directory lacks pyvenv.cfg and was not removed",
                ));
            }
            std::fs::remove_dir_all(dir)
                .map_err(|_| RpcError::new(wire::NOT_READY, "unable to remove webui venv"))?;
            output = "已移除 WebUI 专用 venv 目录。".to_owned();
        }
    } else if let Some(group) = find_group(&args.group) {
        let py_bin = venv_python(dir);
        if dir.join("pyvenv.cfg").is_file() && py_bin.is_file() {
            let mut pip_cmd = Command::new(&py_bin);
            pip_cmd.args(["-m", "pip", "uninstall", "-y", "--no-input"]);
            pip_cmd.args(group.packages);
            configure_sanitized_env(&mut pip_cmd, true);
            let (ok, out, err, trunc) = run_bounded(
                pip_cmd,
                MAX_CMD_OUTPUT_BYTES,
                MAX_CMD_OUTPUT_BYTES,
                UNINSTALL_TIMEOUT,
            )
            .await?;
            output = combine_output(&out, &err, trunc);
            if !ok {
                return Err(RpcError::new(
                    wire::NOT_READY,
                    "pip uninstall failed for webui venv group",
                )
                .with_data(json!({
                    "code": "webui_venv_uninstall_failed",
                    "group": group.id,
                    "output": output,
                })));
            }
        }
    }
    drop(_guard);
    Ok(json!({
        "removed_group": args.group,
        "ok": true,
        "output": output,
        "status": status_for(dir).await,
    }))
}

async fn fetch_workspace_bytes<F, Fut>(path: &str, forward: &mut F) -> Result<Vec<u8>, RpcError>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let mut offset: u64 = 0;
    let mut out = Vec::new();
    let mut step: u64 = 0;
    loop {
        step += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": format!("venv-read-{step}"),
            "method": "workspace.files.read",
            "params": {
                "path": path,
                "encoding": "base64",
                "offset": offset,
                "max_bytes": READ_CHUNK_BYTES,
            }
        });
        let reply = forward(req).await?;
        if let Some(err_obj) = reply.get("error").and_then(Value::as_object) {
            let code = err_obj
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(-32603);
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("failed to read workspace file");
            let mut rpc_err = RpcError::new(code, msg);
            if let Some(data) = err_obj.get("data").cloned() {
                rpc_err = rpc_err.with_data(data);
            }
            return Err(rpc_err);
        }
        let Some(result) = reply.get("result") else {
            return Err(RpcError::new(-32603, "missing workspace.files.read result"));
        };
        let total = result.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        if total > MAX_PREVIEW_SOURCE_BYTES as u64 {
            return Err(coded(
                -32602,
                "workspace_file_too_large",
                "document exceeds 4 MiB preview extraction limit",
            ));
        }
        let encoded = result.get("content").and_then(Value::as_str).unwrap_or("");
        let decoded = BASE64
            .decode(encoded)
            .map_err(|_| RpcError::new(-32603, "invalid base64 chunk from core"))?;
        if out.len().saturating_add(decoded.len()) > MAX_PREVIEW_SOURCE_BYTES {
            return Err(coded(
                -32602,
                "workspace_file_too_large",
                "document exceeds 4 MiB preview extraction limit",
            ));
        }
        out.extend_from_slice(&decoded);
        let has_more = result
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next = result
            .get("next_offset")
            .and_then(Value::as_u64)
            .unwrap_or(offset);
        if !has_more || next <= offset {
            break;
        }
        offset = next;
    }
    Ok(out)
}

async fn extract_preview<F, Fut>(
    dir: &Path,
    params: Value,
    has_scope: bool,
    forward: &mut F,
) -> Result<Value, RpcError>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let args: ExtractPreviewParams = serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("invalid webui.venv.extract_preview parameters"))?;
    let name_hint = match (&args.path, &args.filename, &args.content_base64) {
        (Some(p), None, None) => {
            if !has_scope {
                return Err(RpcError::invalid_params("workspace scope required"));
            }
            p.as_str()
        }
        (None, Some(f), Some(_)) => f.as_str(),
        _ => {
            return Err(RpcError::invalid_params(
                "provide either {path} or {filename, content_base64}",
            ));
        }
    };
    let ext = Path::new(name_hint)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let Some(group) = group_for_extension(&ext) else {
        return Err(coded(
            -32602,
            "unsupported_preview_format",
            "supported preview formats: pdf, docx, xlsx, pptx",
        ));
    };

    let py_bin = venv_python(dir);
    let current = status_for(dir).await;
    let group_installed = current["groups"]
        .as_array()
        .and_then(|arr| arr.iter().find(|g| g["id"] == group.id))
        .and_then(|g| g["installed"].as_bool())
        .unwrap_or(false);
    if !group_installed || !py_bin.is_file() {
        return Err(RpcError::new(
            wire::NOT_READY,
            "optional webui preview dependency is not installed",
        )
        .with_data(json!({
            "code": "webui_venv_missing_group",
            "group": group.id,
            "packages": group.packages,
        })));
    }

    let bytes = if let Some(ref rel_path) = args.path {
        fetch_workspace_bytes(rel_path, forward).await?
    } else {
        let encoded = args.content_base64.as_deref().unwrap_or("");
        if encoded.len() > MAX_INLINE_BASE64_BYTES * 2 {
            return Err(coded(
                -32602,
                "workspace_file_too_large",
                "inline payload exceeds 512 KiB limit",
            ));
        }
        let decoded = BASE64
            .decode(encoded)
            .map_err(|_| RpcError::invalid_params("invalid content_base64"))?;
        if decoded.len() > MAX_INLINE_BASE64_BYTES {
            return Err(coded(
                -32602,
                "workspace_file_too_large",
                "inline payload exceeds 512 KiB limit",
            ));
        }
        decoded
    };

    let tmp_dir = TempDirGuard::create()
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to stage document for preview"))?;
    let file_path = tmp_dir.path().join(format!("source.{ext}"));
    std::fs::write(&file_path, &bytes)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to write staged preview file"))?;

    let mut cmd = Command::new(&py_bin);
    cmd.args(["-I", "-c", EXTRACTOR_SCRIPT, &ext]);
    cmd.arg(&file_path);
    configure_sanitized_env(&mut cmd, false);
    let (ok, out, err, trunc) =
        run_bounded(cmd, MAX_EXTRACT_STDOUT_BYTES, 4096, EXTRACT_TIMEOUT).await?;
    if !ok || trunc {
        let detail = combine_output(&[], &err, trunc);
        return Err(
            RpcError::new(wire::NOT_READY, "failed to extract document preview").with_data(json!({
                "code": "webui_venv_extract_failed",
                "detail": detail.chars().take(400).collect::<String>(),
            })),
        );
    }
    serde_json::from_slice::<Value>(&out)
        .map_err(|_| RpcError::new(-32603, "invalid extractor JSON output"))
}

pub(crate) async fn handle<F, Fut>(request: Value, has_scope: bool, mut forward: F) -> Value
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let Some(id) = request.get("id").filter(|id| wire::valid_id(id)).cloned() else {
        // Ignore notifications without invoking mutations.
        return Value::Null;
    };
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let dir = resolve_venv_dir();
    let result = match method {
        "webui.venv.status" => match serde_json::from_value::<EmptyParams>(params) {
            Ok(_) => Ok(status_for(&dir).await),
            Err(_) => Err(RpcError::invalid_params(
                "invalid webui.venv.status parameters",
            )),
        },
        "webui.venv.install" => install_group(&dir, params).await,
        "webui.venv.uninstall" => uninstall_group(&dir, params).await,
        "webui.venv.extract_preview" => {
            extract_preview(&dir, params, has_scope, &mut forward).await
        }
        _ => Err(RpcError::new(-32601, "unknown webui.venv method")),
    };
    match result {
        Ok(val) => wire::success(id, val),
        Err(err) => wire::failure(id, err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_is_readonly_and_never_creates_missing_venv() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("does-not-exist-venv");
        let st = status_for(&target).await;
        assert_eq!(st["exists"], false);
        assert!(!target.exists(), "status must never auto-create venv");
        let groups = st["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|g| g["installed"] == false));
    }

    #[tokio::test]
    async fn mutations_require_confirm_and_curated_allowlist() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("venv");

        let no_confirm = install_group(&target, json!({"group": "pdf", "confirm": false}))
            .await
            .unwrap_err();
        assert_eq!(no_confirm.data.unwrap()["code"], "confirm_required");

        let bad_pkg = install_group(&target, json!({"group": "arbitrary-pkg", "confirm": true}))
            .await
            .unwrap_err();
        assert_eq!(bad_pkg.data.unwrap()["code"], "invalid_venv_group");

        // Refuse removing a directory without pyvenv.cfg
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), "important").unwrap();
        let guard_err = uninstall_group(&target, json!({"group": "all", "confirm": true}))
            .await
            .unwrap_err();
        assert_eq!(
            guard_err.data.unwrap()["code"],
            "webui_venv_unrecognized_dir"
        );
        assert!(target.join("keep.txt").exists());
    }

    #[tokio::test]
    async fn extract_preview_reports_missing_group_without_installing() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("absent-venv");
        let err = extract_preview(
            &target,
            json!({"filename": "sample.pdf", "content_base64": BASE64.encode(b"%PDF-1.7")}),
            false,
            &mut |_| async { Ok(json!({})) },
        )
        .await
        .unwrap_err();
        let data = err.data.unwrap();
        assert_eq!(data["code"], "webui_venv_missing_group");
        assert_eq!(data["group"], "pdf");
        assert!(!target.exists());
    }
}
