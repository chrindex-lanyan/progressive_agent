//! Display-agnostic, workspace-confined operator file listing, reading, and CAS writing.
//!
//! Security boundaries:
//! - Only invoked for authenticated operator clients on an open workspace.
//! - Rejects absolute paths, Windows drive prefixes, `..` traversal, NUL bytes, and oversized paths.
//! - Rejects symlink escapes outside canonical `workspace_root` on list, read, and write.
//! - Enforces `ToolHost` live protection snapshot fail-closed on list, read, and write.
//! - Forbids writes inside `.git` directories and forbids overwriting symlinks.
//! - Bounds text/binary payloads strictly below `wire::MAX_FRAME_BYTES` (1 MiB).
//! - Requires SHA-256 compare-and-swap (`expected_sha256`) on overwrites and atomic creation on `create`.
//! - Directory creation uses the same path confinement and protected-path checks as writes.

use crate::plugin_registry::classify_media_by_extension;
use crate::wire::{self, RpcError};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use pa_plugin_protocol::workspace::{FsReadEncoding as ReadEncoding, FsReadParams as ReadParams};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
#[cfg(not(windows))]
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const CAPABILITIES: &[&str] = &[
    "workspace.git.status",
    "workspace.git.diff",
    "workspace.git.review",
    "workspace.git.write",
    "workspace.files.list",
    "workspace.files.read",
    "workspace.files.write",
    "workspace.files.mkdir",
    "workspace.files.open_external",
    "workspace.files.inspect_document",
];

const MAX_REL_PATH_BYTES: usize = 1024;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_TEXT_READ_BYTES: usize = 256 * 1024;
const MAX_BINARY_CHUNK_BYTES: usize = 384 * 1024;
const MAX_EDIT_BYTES: usize = 256 * 1024;
const MAX_HASH_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ListParams {
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenExternalParams {
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectDocumentParams {
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) sheet: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteParams {
    path: String,
    content: String,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default)]
    create: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MkdirParams {
    path: String,
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn coded_error(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message).with_data(json!({ "code": reason }))
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    let value = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(value)
        .map_err(|_| RpcError::invalid_params("invalid workspace.files parameters"))
}

fn normalize_rel_path(raw: &str, allow_empty: bool) -> Result<(PathBuf, String), RpcError> {
    if raw.len() > MAX_REL_PATH_BYTES || raw.contains('\0') || raw.contains('\\') {
        return Err(coded_error(
            -32602,
            "invalid_workspace_path",
            "invalid workspace relative path",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        if allow_empty {
            return Ok((PathBuf::new(), String::new()));
        }
        return Err(coded_error(
            -32602,
            "invalid_workspace_path",
            "file path must not be empty",
        ));
    }
    if trimmed.starts_with('/') {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "absolute paths are not allowed",
        ));
    }
    let mut clean = PathBuf::new();
    let mut parts = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let text = seg.to_str().ok_or_else(|| {
                    coded_error(-32602, "invalid_workspace_path", "path must be valid UTF-8")
                })?;
                clean.push(seg);
                parts.push(text.to_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(coded_error(
                    -32602,
                    "outside_workspace",
                    "path escapes workspace root",
                ));
            }
        }
    }
    if parts.is_empty() && !allow_empty {
        return Err(coded_error(
            -32602,
            "invalid_workspace_path",
            "file path must not be empty",
        ));
    }
    Ok((clean, parts.join("/")))
}

fn is_git_dir_component(seg: &std::ffi::OsStr) -> bool {
    seg.to_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
}

fn touches_git_dir(rel: &Path) -> bool {
    rel.components().any(|c| match c {
        Component::Normal(seg) => is_git_dir_component(seg),
        _ => false,
    })
}

fn canonical_root(workspace_root: &Path) -> Result<PathBuf, RpcError> {
    workspace_root
        .canonicalize()
        .map_err(|_| RpcError::new(wire::NOT_READY, "workspace root directory is unavailable"))
}

fn ensure_not_protected<F>(path: &Path, is_protected: &F) -> Result<(), RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    match is_protected(path) {
        Ok(false) => Ok(()),
        Ok(true) => Err(coded_error(
            wire::CONFLICT,
            "harness_path_protected",
            "path is protected by the harness",
        )),
        Err(_) => Err(coded_error(
            wire::NOT_READY,
            "harness_path_protected",
            "unable to verify path protection",
        )),
    }
}

fn resolve_existing_confined<F>(
    root_canon: &Path,
    rel: &Path,
    is_protected: &F,
) -> Result<PathBuf, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let joined = if rel.as_os_str().is_empty() {
        root_canon.to_path_buf()
    } else {
        root_canon.join(rel)
    };
    ensure_not_protected(&joined, is_protected)?;
    let canon = joined.canonicalize().map_err(|err| {
        // A file replacing an ancestor also means this path no longer exists.
        if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) {
            RpcError::new(wire::NOT_FOUND, "path not found in workspace")
        } else {
            RpcError::new(wire::NOT_READY, "unable to access workspace path")
        }
    })?;
    if !canon.starts_with(root_canon) {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "path escapes workspace root",
        ));
    }
    ensure_not_protected(&canon, is_protected)?;
    Ok(canon)
}

/// Deleted files and rename sources can have no current directory entry.
/// Apply the same live protection checks to their logical paths, and verify
/// canonical targets for any files that do still exist.
pub(crate) fn check_git_path<F>(root: &Path, path: &str, is_protected: &F) -> Result<(), RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let (rel, clean) = normalize_rel_path(path, false)?;
    if clean != path || touches_git_dir(&rel) {
        return Err(coded_error(-32602, "git_invalid_path", "invalid Git path"));
    }
    match resolve_existing_confined(root, &rel, is_protected) {
        Ok(_) => Ok(()),
        Err(e) if e.code == wire::NOT_FOUND => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn git_status<F>(
    root: &Path,
    writable: bool,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    use pa_plugin_protocol::{git_read, workspace};

    parse_params::<workspace::GitStatusParams>(params)?;
    let root = canonical_root(root)?;
    ensure_not_protected(&root.join(".git"), &is_protected)?;
    let mut status = git_read::status(&root).map_err(workspace::git_error)?;
    let visible = |path: &str| check_git_path(&root, path, &is_protected).is_ok();
    let mut complete = writable;
    status.files.retain(|entry| {
        let show = visible(&entry.path) && entry.old_path.as_deref().is_none_or(visible);
        if !show && entry.group == "staged" {
            complete = false;
        }
        show
    });
    if !complete {
        status.index_token = None;
    }
    Ok(json!(status))
}

pub(crate) fn git_write<F>(root: &Path, params: Value, is_protected: F) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    use pa_plugin_protocol::{git_write, workspace};

    let request = parse_params(params)?;
    let root = canonical_root(root)?;
    ensure_not_protected(&root.join(".git"), &is_protected)?;
    let result = git_write::apply(&root, request, |path| {
        check_git_path(&root, path, &is_protected).is_ok()
    })
    .map_err(workspace::git_error)?;
    Ok(json!(result))
}

pub(crate) fn git_review<F>(root: &Path, params: Value, is_protected: F) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    use pa_plugin_protocol::{git_read, workspace};
    let request = parse_params(params)?;
    let root = canonical_root(root)?;
    ensure_not_protected(&root.join(".git"), &is_protected)?;
    if let git_read::ReviewParams::History {
        path: Some(path), ..
    } = &request
    {
        check_git_path(&root, path, &is_protected)?;
    }
    if let git_read::ReviewParams::Changes {
        file: Some(file), ..
    } = &request
    {
        check_git_path(&root, &file.path, &is_protected)?;
        if let Some(old) = &file.old_path {
            check_git_path(&root, old, &is_protected)?;
        }
    }
    let mut result = git_read::review(&root, request).map_err(workspace::git_error)?;
    if let git_read::Review::Changes { files, .. } = &mut result {
        let visible = |path: &str| check_git_path(&root, path, &is_protected).is_ok();
        files.retain(|entry| visible(&entry.path) && entry.old_path.as_deref().is_none_or(visible));
    }
    Ok(json!(result))
}

pub(crate) fn git_diff<F>(root: &Path, params: Value, is_protected: F) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    use pa_plugin_protocol::{git_read, workspace};

    let request: git_read::DiffParams = parse_params(params)?;
    let root = canonical_root(root)?;
    ensure_not_protected(&root.join(".git"), &is_protected)?;
    check_git_path(&root, &request.path, &is_protected)?;
    let diff = git_read::diff_with_rename_check(&root, &request.path, &request.group, |path| {
        check_git_path(&root, path, &is_protected).is_ok()
    })
    .map_err(workspace::git_error)?;
    Ok(json!(diff))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
    }
    out
}

fn sha256_file_hex(path: &Path) -> Result<String, RpcError> {
    let mut file = File::open(path)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to read workspace file"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| RpcError::new(wire::NOT_READY, "unable to hash workspace file"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
    }
    Ok(out)
}

fn valid_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn decode_utf8_prefix(bytes: &[u8], may_split_tail: bool) -> Option<(String, usize)> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some((s.to_owned(), bytes.len())),
        Err(err) => {
            if may_split_tail && err.error_len().is_none() && err.valid_up_to() > 0 {
                let valid = err.valid_up_to();
                let s = std::str::from_utf8(&bytes[..valid]).ok()?;
                Some((s.to_owned(), valid))
            } else {
                None
            }
        }
    }
}

pub(crate) fn list<F>(
    workspace_root: &Path,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let args: ListParams = parse_params(params)?;
    let (rel, norm) = normalize_rel_path(args.path.as_deref().unwrap_or(""), true)?;
    let root_canon = canonical_root(workspace_root)?;
    let dir_canon = resolve_existing_confined(&root_canon, &rel, &is_protected)?;
    if !dir_canon.is_dir() {
        return Err(RpcError::invalid_params("target path is not a directory"));
    }

    let read_dir = fs::read_dir(&dir_canon)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to read workspace directory"))?;

    struct Entry {
        name: String,
        sort_key: String,
        rel_path: String,
        is_dir: bool,
        bytes: u64,
        symlink: bool,
        extension: &'static str,
        media_kind: &'static str,
        mime: &'static str,
    }

    let mut entries = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let child_raw = dir_canon.join(&name);
        if is_protected(&child_raw).unwrap_or(true) {
            continue;
        }
        let Ok(sym_meta) = fs::symlink_metadata(&child_raw) else {
            continue;
        };
        let is_symlink = crate::platform::is_reparse_point(&sym_meta);
        let meta = if is_symlink {
            let Ok(target_canon) = child_raw.canonicalize() else {
                continue;
            };
            if !target_canon.starts_with(&root_canon) || is_protected(&target_canon).unwrap_or(true)
            {
                continue;
            }
            let Ok(target_meta) = fs::metadata(&target_canon) else {
                continue;
            };
            target_meta
        } else {
            sym_meta
        };
        let is_dir = meta.is_dir();
        if !is_dir && !meta.is_file() {
            continue;
        }
        let rel_path = if norm.is_empty() {
            name.clone()
        } else {
            format!("{norm}/{name}")
        };
        let media = if is_dir {
            None
        } else {
            Some(classify_media_by_extension(&name))
        };
        entries.push(Entry {
            sort_key: name.to_ascii_lowercase(),
            name,
            rel_path,
            is_dir,
            bytes: if is_dir { 0 } else { meta.len() },
            symlink: is_symlink,
            extension: media.map_or("", |m| m.extension),
            media_kind: media.map_or("directory", |m| m.kind),
            mime: media.map_or("", |m| m.mime),
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.sort_key.cmp(&b.sort_key))
            .then_with(|| a.name.cmp(&b.name))
    });

    let total_seen = entries.len();
    let truncated = total_seen > MAX_LIST_ENTRIES;
    entries.truncate(MAX_LIST_ENTRIES);

    let projected: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            json!({
                "name": e.name,
                "path": e.rel_path,
                "kind": if e.is_dir { "dir" } else { "file" },
                "bytes": e.bytes,
                "extension": e.extension,
                "media_kind": e.media_kind,
                "mime": e.mime,
                "symlink": e.symlink,
            })
        })
        .collect();

    Ok(json!({
        "path": norm,
        "entries": projected,
        "truncated": truncated,
        "total_seen": total_seen,
    }))
}

pub(crate) fn read<F>(
    workspace_root: &Path,
    workspace_writable: bool,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let args: ReadParams = parse_params(params)?;
    let (rel, norm) = normalize_rel_path(&args.path, false)?;
    let root_canon = canonical_root(workspace_root)?;
    let raw_target = root_canon.join(&rel);
    let is_symlink = fs::symlink_metadata(&raw_target)
        .map(|m| crate::platform::is_reparse_point(&m))
        .unwrap_or(false);
    let file_canon = resolve_existing_confined(&root_canon, &rel, &is_protected)?;
    let meta = fs::metadata(&file_canon)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to stat workspace file"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "target path is not a regular file",
        ));
    }

    let file_len = meta.len();
    let media = classify_media_by_extension(&norm);
    let media_json = json!({
        "extension": media.extension,
        "kind": media.kind,
        "mime": media.mime,
        "display_aware": media.display_aware,
    });
    let sha256 = if !args.omit_sha256 && file_len <= MAX_HASH_BYTES {
        Some(sha256_file_hex(&file_canon)?)
    } else {
        None
    };

    let offset = args.offset.min(file_len);
    let is_svg = media.extension == "svg";
    let auto_omit_binary = args.encoding == ReadEncoding::Auto
        && ((media.kind == "image" && !is_svg) || media.kind == "document");

    if auto_omit_binary {
        return Ok(json!({
            "path": norm,
            "bytes": file_len,
            "offset": 0,
            "chunk_bytes": 0,
            "next_offset": 0,
            "has_more": file_len > 0,
            "sha256": sha256,
            "encoding": "omitted",
            "content": Value::Null,
            "binary": true,
            "truncated": false,
            "writable": false,
            "media": media_json,
        }));
    }

    let cap = match args.encoding {
        ReadEncoding::Base64 => args
            .max_bytes
            .unwrap_or(MAX_BINARY_CHUNK_BYTES)
            .clamp(1, MAX_BINARY_CHUNK_BYTES),
        ReadEncoding::Auto | ReadEncoding::Utf8 => args
            .max_bytes
            .unwrap_or(MAX_TEXT_READ_BYTES)
            .clamp(1, MAX_TEXT_READ_BYTES),
    };

    let mut file = File::open(&file_canon)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to open workspace file"))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to seek workspace file"))?;
    let mut buf = Vec::new();
    file.take(cap as u64)
        .read_to_end(&mut buf)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to read workspace file"))?;

    if args.encoding == ReadEncoding::Base64 {
        let chunk_bytes = buf.len();
        let next_offset = offset.saturating_add(chunk_bytes as u64);
        let has_more = next_offset < file_len;
        return Ok(json!({
            "path": norm,
            "bytes": file_len,
            "offset": offset,
            "chunk_bytes": chunk_bytes,
            "next_offset": next_offset,
            "has_more": has_more,
            "sha256": sha256,
            "encoding": "base64",
            "content": BASE64.encode(&buf),
            "binary": true,
            "truncated": offset > 0 || has_more,
            "writable": false,
            "media": media_json,
        }));
    }

    let has_nul = buf.contains(&0);
    let may_split_tail = offset.saturating_add(buf.len() as u64) < file_len;
    if !has_nul && let Some((text, valid_len)) = decode_utf8_prefix(&buf, may_split_tail) {
        let next_offset = offset.saturating_add(valid_len as u64);
        let has_more = next_offset < file_len;
        let truncated = offset > 0 || has_more;
        let canonical_touches_git = file_canon
            .strip_prefix(&root_canon)
            .is_ok_and(touches_git_dir);
        let writable = workspace_writable
            && !args.omit_sha256
            && !is_symlink
            && !touches_git_dir(&rel)
            && !canonical_touches_git
            && file_len <= MAX_EDIT_BYTES as u64
            && !truncated;
        return Ok(json!({
            "path": norm,
            "bytes": file_len,
            "offset": offset,
            "chunk_bytes": valid_len,
            "next_offset": next_offset,
            "has_more": has_more,
            "sha256": sha256,
            "encoding": "utf8",
            "content": text,
            "binary": false,
            "truncated": truncated,
            "writable": writable,
            "media": media_json,
        }));
    }

    if args.encoding == ReadEncoding::Utf8 {
        return Err(coded_error(
            -32602,
            "workspace_file_not_utf8",
            "file is binary or not valid UTF-8",
        ));
    }

    Ok(json!({
        "path": norm,
        "bytes": file_len,
        "offset": 0,
        "chunk_bytes": 0,
        "next_offset": 0,
        "has_more": file_len > 0,
        "sha256": sha256,
        "encoding": "omitted",
        "content": Value::Null,
        "binary": true,
        "truncated": false,
        "writable": false,
        "media": media_json,
    }))
}

fn ensure_parent_dir_confined<F>(
    root_canon: &Path,
    parent_rel: &Path,
    create_missing: bool,
    is_protected: &F,
) -> Result<PathBuf, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let mut cur = root_canon.to_path_buf();
    for comp in parent_rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(coded_error(
                -32602,
                "outside_workspace",
                "invalid parent directory component",
            ));
        };
        if is_git_dir_component(seg) {
            return Err(coded_error(
                wire::CONFLICT,
                "workspace_file_protected",
                "writing inside .git is forbidden",
            ));
        }
        cur.push(seg);
        ensure_not_protected(&cur, is_protected)?;
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if crate::platform::is_reparse_point(&meta) {
                    return Err(coded_error(
                        wire::CONFLICT,
                        "workspace_file_symlink_rejected",
                        "writing through symlinks is not allowed",
                    ));
                }
                if !meta.is_dir() {
                    return Err(RpcError::invalid_params(
                        "parent path exists and is not a directory",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !create_missing {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "parent directory not found in workspace",
                    ));
                }
                fs::create_dir(&cur).map_err(|_| {
                    RpcError::new(wire::NOT_READY, "unable to create parent directory")
                })?;
            }
            Err(_) => {
                return Err(RpcError::new(
                    wire::NOT_READY,
                    "unable to inspect parent directory",
                ));
            }
        }
    }
    let canon = cur
        .canonicalize()
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to resolve parent directory"))?;
    if !canon.starts_with(root_canon) {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "parent directory escapes workspace root",
        ));
    }
    if canon.strip_prefix(root_canon).is_ok_and(touches_git_dir) {
        return Err(coded_error(
            -32602,
            "workspace_file_protected",
            ".git directory cannot be modified",
        ));
    }
    ensure_not_protected(&canon, is_protected)?;
    Ok(canon)
}

#[cfg(target_os = "linux")]
fn desktop_session_available() -> bool {
    desktop_session_available_in(|key| std::env::var_os(key))
}

#[cfg(target_os = "linux")]
fn desktop_session_available_in(
    mut lookup: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> bool {
    ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|key| lookup(key).is_some_and(|value| !value.is_empty()))
}

#[cfg(not(windows))]
fn system_open_command(path: &Path) -> Result<Command, RpcError> {
    #[cfg(target_os = "linux")]
    {
        if !desktop_session_available() {
            return Err(coded_error(
                wire::NOT_READY,
                "desktop_session_unavailable",
                "no graphical desktop session is available to open the file",
            ));
        }
        let mut command = Command::new("xdg-open");
        command.arg(path);
        Ok(command)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Err(RpcError::new(
            wire::NOT_READY,
            "system default opening is unavailable on this platform",
        ))
    }
}

pub(crate) fn open_external<F>(
    workspace_root: &Path,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let args: OpenExternalParams = parse_params(params)?;
    let (rel, norm) = normalize_rel_path(&args.path, false)?;
    let root_canon = canonical_root(workspace_root)?;
    let file_canon = resolve_existing_confined(&root_canon, &rel, &is_protected)?;
    let meta = fs::metadata(&file_canon)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to stat workspace file"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "target path is not a regular file",
        ));
    }
    #[cfg(windows)]
    {
        crate::platform::open_external_path(&file_canon).map_err(|_| {
            coded_error(
                wire::NOT_READY,
                "system_open_failed",
                "the system default application could not open the file",
            )
        })?;
        Ok(json!({"opened": true, "path": norm}))
    }
    #[cfg(not(windows))]
    {
        let mut command = system_open_command(&file_canon)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|_| {
            coded_error(
                wire::NOT_READY,
                "system_open_unavailable",
                "unable to launch the system default application",
            )
        })?;
        // `xdg-open` exits once the desktop handler receives the file, and exits
        // non-zero when no handler can be used. Wait briefly so the RPC reports the
        // real outcome; if a launcher outlives the grace window (for example, it
        // hands off to a registered application that stays in the foreground),
        // detach a reaper so the worker does not accumulate zombie children.
        let deadline = Instant::now() + Duration::from_millis(1000);
        let mut reaped = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return Err(coded_error(
                            wire::NOT_READY,
                            "system_open_failed",
                            "the system default application could not open the file",
                        ));
                    }
                    reaped = true;
                    break;
                }
                Ok(None) if Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => {
                    let _ = std::thread::Builder::new()
                        .name("open-external-reaper".into())
                        .spawn(move || {
                            let _ = child.wait();
                        });
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "unable to confirm the system default application launch",
                    ));
                }
            }
        }
        if !reaped {
            let _ = std::thread::Builder::new()
                .name("open-external-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Ok(json!({"opened": true, "path": norm}))
    }
}

pub(crate) fn document_sha256(bytes: &[u8]) -> Option<String> {
    (bytes.len() as u64 <= MAX_HASH_BYTES).then(|| sha256_hex(bytes))
}

pub(crate) fn inspect_document<F>(
    workspace_root: &Path,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let args: InspectDocumentParams = parse_params(params)?;
    let (rel, norm) = normalize_rel_path(&args.path, false)?;
    let root_canon = canonical_root(workspace_root)?;
    let file_canon = resolve_existing_confined(&root_canon, &rel, &is_protected)?;
    let meta = fs::metadata(&file_canon)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to stat workspace file"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "target path is not a regular file",
        ));
    }
    let media = classify_media_by_extension(&norm);
    if !crate::office_inspect::is_supported_extension(media.extension) {
        return Err(coded_error(
            -32602,
            "unsupported_document_format",
            "unsupported Office document format",
        ));
    }
    let file_len = meta.len();
    if file_len > crate::office_inspect::MAX_OFFICE_INSPECT_BYTES as u64 {
        return Err(coded_error(
            wire::NOT_READY,
            "document_too_large",
            format!(
                "document exceeds {} MiB preview limit",
                crate::office_inspect::MAX_OFFICE_INSPECT_BYTES / (1024 * 1024)
            ),
        ));
    }
    let mut file = File::open(&file_canon)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to read workspace file"))?;
    let mut bytes = Vec::with_capacity(file_len as usize);
    std::io::Read::by_ref(&mut file)
        .take((crate::office_inspect::MAX_OFFICE_INSPECT_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to read workspace file"))?;
    if bytes.len() > crate::office_inspect::MAX_OFFICE_INSPECT_BYTES {
        return Err(coded_error(
            wire::NOT_READY,
            "document_too_large",
            "document exceeds preview size limit",
        ));
    }
    let sha256 = document_sha256(&bytes);
    let inspected =
        crate::office_inspect::inspect_document(media.extension, &bytes, args.sheet.as_deref())
            .map_err(|err| coded_error(wire::NOT_READY, err.code, err.message))?;
    Ok(json!({
        "path": norm,
        "bytes": bytes.len(),
        "sha256": sha256,
        "document": inspected,
    }))
}

pub(crate) fn write<F>(
    workspace_root: &Path,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let args: WriteParams = parse_params(params)?;
    let (rel, norm) = normalize_rel_path(&args.path, false)?;
    if touches_git_dir(&rel) {
        return Err(coded_error(
            wire::CONFLICT,
            "workspace_file_protected",
            "writing inside .git is forbidden",
        ));
    }
    if args.content.len() > MAX_EDIT_BYTES {
        return Err(coded_error(
            -32602,
            "workspace_file_too_large",
            "file exceeds maximum inline edit size (256 KiB)",
        ));
    }
    if args.content.contains('\0') {
        return Err(coded_error(
            -32602,
            "workspace_file_not_utf8",
            "NUL bytes are not allowed in text editor writes",
        ));
    }
    if args.create && args.expected_sha256.is_some() {
        return Err(RpcError::invalid_params(
            "expected_sha256 cannot be combined with create=true",
        ));
    }
    if !args.create {
        let Some(ref expected) = args.expected_sha256 else {
            return Err(RpcError::invalid_params(
                "expected_sha256 is required when overwriting a file",
            ));
        };
        if !valid_sha256_hex(expected) {
            return Err(RpcError::invalid_params(
                "expected_sha256 must be a 64-character hex digest",
            ));
        }
    }

    let file_name = rel
        .file_name()
        .ok_or_else(|| RpcError::invalid_params("invalid target filename"))?;
    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
    let root_canon = canonical_root(workspace_root)?;
    let parent_canon =
        ensure_parent_dir_confined(&root_canon, parent_rel, args.create, &is_protected)?;
    let target = parent_canon.join(file_name);
    ensure_not_protected(&target, &is_protected)?;

    let existing_perms = match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if args.create {
                return Err(coded_error(
                    wire::CONFLICT,
                    "workspace_file_exists",
                    "file already exists",
                ));
            }
            if crate::platform::is_reparse_point(&meta) {
                return Err(coded_error(
                    wire::CONFLICT,
                    "workspace_file_symlink_rejected",
                    "overwriting symlinks is not allowed",
                ));
            }
            if !meta.is_file() {
                return Err(RpcError::invalid_params(
                    "target path is not a regular file",
                ));
            }
            let current = sha256_file_hex(&target)?;
            let expected = args.expected_sha256.as_deref().unwrap_or("");
            if !current.eq_ignore_ascii_case(expected) {
                return Err(
                    RpcError::new(wire::CONFLICT, "file changed on disk since last read")
                        .with_data(json!({
                            "code": "workspace_file_conflict",
                            "current_sha256": current,
                        })),
                );
            }
            Some(meta.permissions())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !args.create {
                return Err(RpcError::new(
                    wire::NOT_FOUND,
                    "file not found in workspace",
                ));
            }
            None
        }
        Err(_) => {
            return Err(RpcError::new(
                wire::NOT_READY,
                "unable to inspect target workspace file",
            ));
        }
    };

    let tmp_name = format!(".pa-edit-{}.tmp", Uuid::new_v4().simple());
    let tmp_path = parent_canon.join(tmp_name);
    let mut guard = TempFileGuard::new(tmp_path.clone());
    let mut tmp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|_| RpcError::new(wire::NOT_READY, "unable to stage workspace file write"))?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp_path, perms);
    }
    let raw = args.content.as_bytes();
    tmp.write_all(raw)
        .and_then(|()| tmp.sync_data())
        .map_err(|_| RpcError::new(wire::NOT_READY, "failed to write staged workspace file"))?;
    drop(tmp);

    if args.create {
        match fs::hard_link(&tmp_path, &target) {
            Ok(()) => {
                // Keep guard armed so temp file link is removed.
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(coded_error(
                    wire::CONFLICT,
                    "workspace_file_exists",
                    "file already exists",
                ));
            }
            Err(_) => {
                return Err(RpcError::new(
                    wire::NOT_READY,
                    "failed to finalize new workspace file",
                ));
            }
        }
    } else {
        // Re-check target is not a symlink or reparse point right before atomic replace.
        if let Ok(meta) = fs::symlink_metadata(&target)
            && crate::platform::is_reparse_point(&meta)
        {
            return Err(coded_error(
                wire::CONFLICT,
                "workspace_file_symlink_rejected",
                "overwriting symlinks is not allowed",
            ));
        }
        crate::platform::replace_file(&tmp_path, &target)
            .map_err(|_| RpcError::new(wire::NOT_READY, "failed to replace workspace file"))?;
        guard.disarm();
    }

    Ok(json!({
        "path": norm,
        "bytes": raw.len(),
        "sha256": sha256_hex(raw),
        "created": args.create,
    }))
}

pub(crate) fn mkdir<F>(
    workspace_root: &Path,
    params: Value,
    is_protected: F,
) -> Result<Value, RpcError>
where
    F: Fn(&Path) -> Result<bool, String>,
{
    let args: MkdirParams = parse_params(params)?;
    let (rel, norm) = normalize_rel_path(&args.path, false)?;
    if touches_git_dir(&rel) {
        return Err(coded_error(
            wire::CONFLICT,
            "workspace_file_protected",
            "creating directories inside .git is forbidden",
        ));
    }
    let name = rel
        .file_name()
        .ok_or_else(|| RpcError::invalid_params("invalid target directory name"))?;
    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
    let root_canon = canonical_root(workspace_root)?;
    let parent_canon = ensure_parent_dir_confined(&root_canon, parent_rel, true, &is_protected)?;
    let target = parent_canon.join(name);
    ensure_not_protected(&target, &is_protected)?;
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if crate::platform::is_reparse_point(&meta) {
                return Err(coded_error(
                    wire::CONFLICT,
                    "workspace_file_symlink_rejected",
                    "creating through symlinks is not allowed",
                ));
            }
            return Err(coded_error(
                wire::CONFLICT,
                "workspace_file_exists",
                "path already exists",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(RpcError::new(
                wire::NOT_READY,
                "unable to inspect target workspace path",
            ));
        }
    }
    fs::create_dir(&target).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            coded_error(
                wire::CONFLICT,
                "workspace_file_exists",
                "path already exists",
            )
        } else {
            RpcError::new(wire::NOT_READY, "unable to create workspace directory")
        }
    })?;
    Ok(json!({"path": norm, "kind": "directory", "created": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unprotected(_: &Path) -> Result<bool, String> {
        Ok(false)
    }

    #[test]
    fn git_rename_source_stays_visible_when_a_file_replaces_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("item"), "moved from item/source").unwrap();
        check_git_path(&root, "item/source", &unprotected).unwrap();
        let source = root.join("item/source");
        assert!(check_git_path(&root, "item/source", &|p| Ok(p == source)).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_session_detection_requires_a_wayland_or_x11_display() {
        use std::ffi::OsString;

        assert!(!desktop_session_available_in(|_| None));
        assert!(!desktop_session_available_in(|_| Some(OsString::new())));
        assert!(desktop_session_available_in(
            |key| (key == "DISPLAY").then(|| OsString::from(":0"))
        ));
        assert!(desktop_session_available_in(|key| {
            (key == "WAYLAND_DISPLAY").then(|| OsString::from("wayland-0"))
        }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_external_refuses_without_a_graphical_session() {
        if desktop_session_available() {
            // A graphical host would launch the real handler; this test only
            // covers the headless branch.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doc.pdf"), b"%PDF-1.4\n").unwrap();
        let err = open_external(dir.path(), json!({"path": "doc.pdf"}), unprotected).unwrap_err();
        assert_eq!(err.code, wire::NOT_READY);
        assert_eq!(err.data.unwrap()["code"], "desktop_session_unavailable");
    }

    #[test]
    fn list_sorts_dirs_first_and_skips_protected_and_escaping_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "nope").unwrap();
        fs::create_dir(dir.path().join("zeta_dir")).unwrap();
        fs::create_dir(dir.path().join("alpha_dir")).unwrap();
        fs::write(dir.path().join("b.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("a.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let secret_inside = dir.path().join("cred.key");
        fs::write(&secret_inside, "top-secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            dir.path().join("escape.txt"),
        )
        .unwrap();

        let protected = secret_inside.canonicalize().unwrap();
        let out = list(dir.path(), json!({}), |p| {
            Ok(p == protected || p == secret_inside)
        })
        .unwrap();
        let names: Vec<&str> = out["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["alpha_dir", "zeta_dir", "a.png", "b.rs"]);
        assert_eq!(out["entries"][2]["media_kind"], "image");
        assert_eq!(out["entries"][2]["mime"], "image/png");
        assert_eq!(out["truncated"], false);
    }

    #[test]
    fn read_handles_utf8_boundary_binary_omission_and_base64_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let text = "你好世界!abc";
        fs::write(dir.path().join("note.md"), text).unwrap();
        let chunk1 = read(
            dir.path(),
            true,
            json!({"path": "note.md", "offset": 0, "max_bytes": 5}),
            unprotected,
        )
        .unwrap();
        // "你" = 3 bytes, "好" starts at byte 3 (bytes 3..6), split at 5 trims to 3 bytes.
        assert_eq!(chunk1["content"], "你");
        assert_eq!(chunk1["chunk_bytes"], 3);
        assert_eq!(chunk1["has_more"], true);
        assert_eq!(chunk1["writable"], false);

        let full = read(dir.path(), true, json!({"path": "note.md"}), unprotected).unwrap();
        assert_eq!(full["content"], text);
        assert_eq!(full["sha256"], sha256_hex(text.as_bytes()));
        let preview = read(
            dir.path(),
            true,
            json!({"path": "note.md", "omit_sha256": true}),
            unprotected,
        )
        .unwrap();
        assert_eq!(preview["writable"], false);
        assert!(preview["sha256"].is_null());
        assert_eq!(full["writable"], true);
        assert_eq!(full["media"]["display_aware"], false);

        fs::write(dir.path().join("doc.pdf"), b"%PDF-1.7\x00body").unwrap();
        let auto = read(dir.path(), true, json!({"path": "doc.pdf"}), unprotected).unwrap();
        assert_eq!(auto["encoding"], "omitted");
        assert!(auto["sha256"].is_string());
        assert_eq!(auto["binary"], true);
        assert_eq!(auto["writable"], false);

        let b64 = read(
            dir.path(),
            true,
            json!({"path": "doc.pdf", "encoding": "base64", "max_bytes": 4, "omit_sha256": true}),
            unprotected,
        )
        .unwrap();
        assert_eq!(b64["encoding"], "base64");
        assert!(b64["sha256"].is_null());
        assert_eq!(b64["content"], BASE64.encode(b"%PDF"));
        assert_eq!(b64["has_more"], true);
    }

    #[test]
    fn mkdir_creates_confined_directories_and_rejects_existing_or_protected_paths() {
        let dir = tempfile::tempdir().unwrap();
        let created = mkdir(dir.path(), json!({"path": "notes/today"}), unprotected).unwrap();
        assert_eq!(created["kind"], "directory");
        assert_eq!(created["path"], "notes/today");
        assert!(dir.path().join("notes/today").is_dir());

        let duplicate = mkdir(dir.path(), json!({"path": "notes/today"}), unprotected).unwrap_err();
        assert_eq!(duplicate.data.unwrap()["code"], "workspace_file_exists");

        let traversal = mkdir(dir.path(), json!({"path": "../outside"}), unprotected).unwrap_err();
        assert_eq!(traversal.data.unwrap()["code"], "outside_workspace");

        let git = mkdir(dir.path(), json!({"path": ".git/hooks"}), unprotected).unwrap_err();
        assert_eq!(git.data.unwrap()["code"], "workspace_file_protected");
    }

    #[test]
    fn write_enforces_cas_create_git_protection_traversal_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let outside = tempfile::tempdir().unwrap();

        // Create nested file
        let created = write(
            dir.path(),
            json!({"path": "notes/todo.md", "content": "v1\n", "create": true}),
            unprotected,
        )
        .unwrap();
        assert_eq!(created["created"], true);
        let sha1 = created["sha256"].as_str().unwrap().to_owned();

        // Duplicate create fails with workspace_file_exists
        let dup = write(
            dir.path(),
            json!({"path": "notes/todo.md", "content": "v2\n", "create": true}),
            unprotected,
        )
        .unwrap_err();
        assert_eq!(dup.data.unwrap()["code"], "workspace_file_exists");

        // Overwrite with matching SHA succeeds
        let updated = write(
            dir.path(),
            json!({"path": "notes/todo.md", "content": "v2\n", "expected_sha256": sha1}),
            unprotected,
        )
        .unwrap();
        assert_eq!(updated["created"], false);
        assert_eq!(
            fs::read_to_string(dir.path().join("notes/todo.md")).unwrap(),
            "v2\n"
        );

        // Stale SHA triggers CAS conflict with current digest
        let conflict = write(
            dir.path(),
            json!({"path": "notes/todo.md", "content": "v3\n", "expected_sha256": sha1}),
            unprotected,
        )
        .unwrap_err();
        let data = conflict.data.unwrap();
        assert_eq!(data["code"], "workspace_file_conflict");
        assert_eq!(data["current_sha256"], updated["sha256"]);

        // Traversal rejected
        let trav = read(
            dir.path(),
            true,
            json!({"path": "../etc/passwd"}),
            unprotected,
        )
        .unwrap_err();
        assert_eq!(trav.data.unwrap()["code"], "outside_workspace");

        // .git write rejected
        let git_err = write(
            dir.path(),
            json!({"path": ".git/config", "content": "bad", "create": true}),
            unprotected,
        )
        .unwrap_err();
        assert_eq!(git_err.data.unwrap()["code"], "workspace_file_protected");

        // Symlink read escape & overwrite rejected
        #[cfg(unix)]
        {
            fs::write(outside.path().join("ext.txt"), "ext").unwrap();
            std::os::unix::fs::symlink(
                outside.path().join("ext.txt"),
                dir.path().join("link_ext.txt"),
            )
            .unwrap();
            let esc = read(
                dir.path(),
                true,
                json!({"path": "link_ext.txt"}),
                unprotected,
            )
            .unwrap_err();
            assert_eq!(esc.data.unwrap()["code"], "outside_workspace");

            std::os::unix::fs::symlink(
                dir.path().join("notes/todo.md"),
                dir.path().join("link_in.md"),
            )
            .unwrap();
            let sym_w = write(
                dir.path(),
                json!({
                    "path": "link_in.md",
                    "content": "hack",
                    "expected_sha256": updated["sha256"]
                }),
                unprotected,
            )
            .unwrap_err();
            assert_eq!(
                sym_w.data.unwrap()["code"],
                "workspace_file_symlink_rejected"
            );
        }
    }

    #[test]
    fn open_external_rejects_traversal_directory_and_protected_targets_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("subdir")).unwrap();
        fs::write(dir.path().join("secret.txt"), "secret").unwrap();

        let traversal =
            open_external(dir.path(), json!({"path": "../outside.pdf"}), unprotected).unwrap_err();
        assert_eq!(traversal.data.unwrap()["code"], "outside_workspace");

        let directory =
            open_external(dir.path(), json!({"path": "subdir"}), unprotected).unwrap_err();
        assert_eq!(directory.code, -32602);

        let protected = dir.path().join("secret.txt").canonicalize().unwrap();
        let denied = open_external(dir.path(), json!({"path": "secret.txt"}), |path: &Path| {
            Ok(path == protected)
        })
        .unwrap_err();
        assert_eq!(denied.data.unwrap()["code"], "harness_path_protected");
    }

    #[test]
    fn git_dir_detection_is_case_insensitive_without_matching_similar_names() {
        for path in [
            ".git/config",
            ".GiT/config",
            ".Git/hooks/x",
            "sub/.GIT/index",
        ] {
            assert!(touches_git_dir(Path::new(path)), "{path}");
        }
        for path in ["gitignore", ".gitkeep", "docs/.gitignore", "git/config"] {
            assert!(!touches_git_dir(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn mixed_case_git_paths_are_protected_for_write_mkdir_parents_and_read_writable() {
        let dir = tempfile::tempdir().unwrap();

        let write_err = write(
            dir.path(),
            json!({"path": ".GiT/config", "content": "bad", "create": true}),
            unprotected,
        )
        .unwrap_err();
        assert_eq!(write_err.data.unwrap()["code"], "workspace_file_protected");

        let mkdir_err =
            mkdir(dir.path(), json!({"path": ".Git/hooks/x"}), unprotected).unwrap_err();
        assert_eq!(mkdir_err.data.unwrap()["code"], "workspace_file_protected");

        let root = dir.path().canonicalize().unwrap();
        let parent_err =
            ensure_parent_dir_confined(&root, Path::new(".GiT"), false, &unprotected).unwrap_err();
        assert_eq!(parent_err.data.unwrap()["code"], "workspace_file_protected");

        fs::create_dir_all(dir.path().join(".GiT")).unwrap();
        fs::write(dir.path().join(".GiT/config"), "value\n").unwrap();
        let protected = read(
            dir.path(),
            true,
            json!({"path": ".GiT/config"}),
            unprotected,
        )
        .unwrap();
        assert_eq!(protected["writable"], false);

        for ordinary in ["gitignore", ".gitkeep"] {
            fs::write(dir.path().join(ordinary), "content\n").unwrap();
            let result = read(dir.path(), true, json!({"path": ordinary}), unprotected).unwrap();
            assert_eq!(result["writable"], true, "{ordinary}");
        }
    }
}
