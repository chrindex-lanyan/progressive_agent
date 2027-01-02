#![forbid(unsafe_code)]
//! Workspace-confined remote filesystem operations for `pa-helper`.
//!
//! Enforces strict `canonical_root` confinement on every operation: rejects
//! absolute paths, `..` traversal, NUL/backslash bytes, root-escaping symlinks,
//! `.git` mutations, and oversized inline payloads.

use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use pa_plugin_protocol::{
    CONFLICT, NOT_FOUND, NOT_READY, RpcError,
    workspace::{
        FsEntry, FsInstructionsParams, FsInstructionsResult, FsListParams, FsListResult,
        FsMkdirParams, FsMkdirResult, FsReadEncoding, FsReadParams, FsReadResult, FsRemoveParams,
        FsRemoveResult, FsRenameParams, FsRenameResult, FsStatParams, FsStatResult, FsTextParams,
        FsTextResult, FsTextSelection, FsTextSlice, FsWriteEncoding, FsWriteParams, FsWriteResult,
        MAX_EDIT_FILE_BYTES, MAX_TEXT_FILE_BYTES, MAX_TEXT_SLICE_BYTES, RemoteEffect,
        text_line_page,
    },
};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const MAX_REL_PATH_BYTES: usize = 1024;
const MAX_LIST_LIMIT: usize = 500;
const MAX_TEXT_READ_BYTES: usize = 256 * 1024;
const MAX_BINARY_CHUNK_BYTES: usize = 384 * 1024;
const MAX_WRITE_BYTES: usize = 512 * 1024;
const MAX_HASH_BYTES: u64 = MAX_TEXT_FILE_BYTES as u64;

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

pub fn coded_error(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message).with_data(json!({
        "code": reason,
        "effect": RemoteEffect::None,
    }))
}

pub fn normalize_rel_path(raw: &str, allow_empty: bool) -> Result<(PathBuf, String), RpcError> {
    if raw.len() > MAX_REL_PATH_BYTES || raw.contains('\0') || raw.contains('\\') {
        return Err(coded_error(
            -32602,
            "invalid_workspace_path",
            "invalid workspace relative path",
        ));
    }
    // Spaces are significant in Linux path components, including the approved cwd.
    if raw.is_empty() || raw == "." {
        if allow_empty {
            return Ok((PathBuf::new(), String::new()));
        }
        return Err(coded_error(
            -32602,
            "invalid_workspace_path",
            "file path must not be empty",
        ));
    }
    if raw.starts_with('/') {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "absolute paths are not allowed",
        ));
    }
    let mut clean = PathBuf::new();
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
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

pub fn touches_git_dir(rel: &Path) -> bool {
    rel.components()
        .any(|c| matches!(c, Component::Normal(seg) if seg == ".git"))
}

pub fn resolve_existing_confined(root_canon: &Path, rel: &Path) -> Result<PathBuf, RpcError> {
    let joined = if rel.as_os_str().is_empty() {
        root_canon.to_path_buf()
    } else {
        root_canon.join(rel)
    };
    let canon = joined.canonicalize().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            coded_error(NOT_FOUND, "not_found", "path not found in workspace")
        } else {
            coded_error(
                NOT_READY,
                "fs_unavailable",
                "unable to access workspace path",
            )
        }
    })?;
    if !canon.starts_with(root_canon) {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "path escapes workspace root",
        ));
    }
    Ok(canon)
}

fn sensitive(path: &Path) -> bool {
    path.iter().any(|part| {
        part.to_str()
            .is_none_or(pa_linux_sandbox::workspace::secret_component)
    })
}

fn nearby_files(root: &Path, rel: &Path) -> Option<Vec<String>> {
    use pa_plugin_protocol::workspace::{SUGGESTION_SCAN_LIMIT, similar_file_names};
    use std::os::unix::fs::MetadataExt;

    let name = rel.file_name()?.to_str()?;
    if name.starts_with('.') || sensitive(rel) {
        return None;
    }
    let parent = resolve_existing_confined(root, rel.parent()?).ok()?;
    if sensitive(parent.strip_prefix(root).ok()?) {
        return None;
    }
    // fs.list would sort the entire directory, even for a one-entry page.
    let mut files = Vec::new();
    for entry in fs::read_dir(parent).ok()?.take(SUGGESTION_SCAN_LIMIT) {
        let Ok(entry) = entry else { continue };
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        if !file.starts_with('.')
            && !pa_linux_sandbox::workspace::secret_component(&file)
            && let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta.nlink() == 1
        {
            files.push(file);
        }
    }
    Some(similar_file_names(name, files.into_iter()))
}

pub(crate) fn file_error(root: &Path, rel: &Path, mut error: RpcError) -> RpcError {
    if error.code == NOT_FOUND
        && let Some(data) = &mut error.data
        && let Some(names) = nearby_files(root, rel)
        && !names.is_empty()
    {
        data["same_directory_candidates"] = json!(names);
    }
    error
}

/// A tool can observe a file, a directory, or a path about to be created.
/// Resolve the deepest existing directory without probing outside this workspace.
fn instruction_directory(root: &Path, raw: &str) -> Result<Option<String>, RpcError> {
    // Core may retain the path of a read rejected by the helper's shorter path limit.
    if raw.len() > MAX_REL_PATH_BYTES {
        return Ok(None);
    }
    let (rel, _) = normalize_rel_path(raw, true)?;
    if sensitive(&rel) {
        return Ok(None);
    }
    let mut dir = root.to_path_buf();
    for part in &rel {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(meta) if meta.is_symlink() => {
                let Ok(target) = dir.canonicalize() else {
                    return Ok(None);
                };
                if !target.starts_with(root) {
                    return Ok(None);
                }
                dir = target;
                if dir.is_dir() {
                    continue;
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(None),
        }
        dir.pop();
        break;
    }
    let Ok(dir) = dir.strip_prefix(root) else {
        return Ok(None);
    };
    Ok(dir
        .to_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= MAX_REL_PATH_BYTES
                && !s.contains('\\')
                && !s.chars().any(char::is_control)
                && !sensitive(dir)
        })
        .map(str::to_owned))
}

pub fn instructions(
    root: &Path,
    params: FsInstructionsParams,
) -> Result<FsInstructionsResult, RpcError> {
    let mut scope_dirs = Vec::new();
    for raw in &params.scope_dirs {
        if let Some(dir) = instruction_directory(root, raw)?
            && !scope_dirs.contains(&dir)
        {
            scope_dirs.push(dir);
        }
    }
    let files = pa_linux_sandbox::instructions::read_project(root, &scope_dirs).map_err(
        |(code, source)| {
            RpcError::new(NOT_READY, "project instructions unavailable")
                .with_data(json!({ "code": code, "source": source }))
        },
    )?;
    Ok(FsInstructionsResult { scope_dirs, files })
}

fn ensure_parent_dir_confined(
    root_canon: &Path,
    parent_rel: &Path,
    create_missing: bool,
) -> Result<PathBuf, RpcError> {
    let mut cur = root_canon.to_path_buf();
    for comp in parent_rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(coded_error(
                -32602,
                "outside_workspace",
                "invalid parent directory component",
            ));
        };
        if seg == ".git" {
            return Err(coded_error(
                CONFLICT,
                "workspace_file_protected",
                "writing inside .git is forbidden",
            ));
        }
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(coded_error(
                        CONFLICT,
                        "workspace_file_symlink_rejected",
                        "mutating through symlinks is not allowed",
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
                    return Err(coded_error(
                        NOT_FOUND,
                        "not_found",
                        "parent directory not found in workspace",
                    ));
                }
                fs::create_dir(&cur).map_err(|_| {
                    coded_error(
                        NOT_READY,
                        "fs_io_error",
                        "unable to create parent directory",
                    )
                })?;
            }
            Err(_) => {
                return Err(coded_error(
                    NOT_READY,
                    "fs_io_error",
                    "unable to inspect parent directory",
                ));
            }
        }
    }
    let canon = cur.canonicalize().map_err(|_| {
        coded_error(
            NOT_READY,
            "fs_io_error",
            "unable to resolve parent directory",
        )
    })?;
    if !canon.starts_with(root_canon) {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "parent directory escapes workspace root",
        ));
    }
    Ok(canon)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_file_hex(path: &Path) -> Result<String, RpcError> {
    let mut file = File::open(path)
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to read workspace file"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to hash workspace file"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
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

pub fn list(root_canon: &Path, params: FsListParams) -> Result<FsListResult, RpcError> {
    let (rel, norm) = normalize_rel_path(params.path.as_deref().unwrap_or(""), true)?;
    let dir_canon = resolve_existing_confined(root_canon, &rel)?;
    if !dir_canon.is_dir() {
        return Err(RpcError::invalid_params("target path is not a directory"));
    }

    let read_dir = fs::read_dir(&dir_canon).map_err(|_| {
        coded_error(
            NOT_READY,
            "fs_io_error",
            "unable to read workspace directory",
        )
    })?;

    struct SortEntry {
        sort_key: String,
        is_dir: bool,
        entry: FsEntry,
    }

    let mut items = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let child_raw = dir_canon.join(&name);
        let Ok(sym_meta) = fs::symlink_metadata(&child_raw) else {
            continue;
        };
        let is_symlink = sym_meta.file_type().is_symlink();
        let meta = if is_symlink {
            let Ok(target_canon) = child_raw.canonicalize() else {
                continue;
            };
            if !target_canon.starts_with(root_canon) {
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
        items.push(SortEntry {
            sort_key: name.to_ascii_lowercase(),
            is_dir,
            entry: FsEntry {
                name,
                path: rel_path,
                kind: if is_dir { "dir" } else { "file" }.to_string(),
                bytes: if is_dir { 0 } else { meta.len() },
                symlink: is_symlink,
            },
        });
    }

    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.sort_key.cmp(&b.sort_key))
            .then_with(|| a.entry.name.cmp(&b.entry.name))
    });

    let total_seen = items.len();
    let offset = params.offset.unwrap_or(0).min(total_seen);
    let limit = params
        .limit
        .unwrap_or(MAX_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let entries: Vec<FsEntry> = items
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|it| it.entry)
        .collect();
    let next_offset = offset.saturating_add(entries.len());
    let truncated = next_offset < total_seen;

    Ok(FsListResult {
        path: norm,
        entries,
        offset,
        next_offset,
        truncated,
        total_seen,
    })
}

pub fn stat(root_canon: &Path, params: FsStatParams) -> Result<FsStatResult, RpcError> {
    let (rel, norm) = normalize_rel_path(&params.path, true)?;
    let raw = if rel.as_os_str().is_empty() {
        root_canon.to_path_buf()
    } else {
        // Verify parent chain stays inside workspace before checking leaf.
        let mut cur = root_canon.to_path_buf();
        if let Some(parent) = rel.parent() {
            for comp in parent.components() {
                if let Component::Normal(seg) = comp {
                    cur.push(seg);
                    if let Ok(canon) = cur.canonicalize()
                        && !canon.starts_with(root_canon)
                    {
                        return Err(coded_error(
                            -32602,
                            "outside_workspace",
                            "path escapes workspace root",
                        ));
                    }
                }
            }
        }
        root_canon.join(&rel)
    };

    let sym_meta = match fs::symlink_metadata(&raw) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FsStatResult {
                path: norm,
                exists: false,
                kind: None,
                bytes: 0,
                symlink: false,
                mtime_unix_ms: None,
                sha256: None,
            });
        }
        Err(_) => {
            return Err(coded_error(
                NOT_READY,
                "fs_io_error",
                "unable to stat workspace path",
            ));
        }
    };

    let is_symlink = sym_meta.file_type().is_symlink();
    let canon = match raw.canonicalize() {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Dangling symlink inside workspace: report as broken symlink without leaking target.
            return Ok(FsStatResult {
                path: norm,
                exists: false,
                kind: Some("broken_symlink".to_string()),
                bytes: 0,
                symlink: true,
                mtime_unix_ms: None,
                sha256: None,
            });
        }
        Err(_) => {
            return Err(coded_error(
                NOT_READY,
                "fs_io_error",
                "unable to resolve workspace path",
            ));
        }
    };
    if !canon.starts_with(root_canon) {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "path escapes workspace root",
        ));
    }

    let meta = fs::metadata(&canon)
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to stat workspace path"))?;
    let kind = if meta.is_dir() {
        "dir"
    } else if meta.is_file() {
        "file"
    } else {
        "other"
    };
    let bytes = if meta.is_file() { meta.len() } else { 0 };
    let mtime_unix_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64);
    let sha256 = if meta.is_file() && bytes <= MAX_HASH_BYTES {
        Some(sha256_file_hex(&canon)?)
    } else {
        None
    };

    Ok(FsStatResult {
        path: norm,
        exists: true,
        kind: Some(kind.to_string()),
        bytes,
        symlink: is_symlink,
        mtime_unix_ms,
        sha256,
    })
}

/// Model reads need the whole-file digest and line count, but only the
/// selected text should cross SSH. Bound a growing file as well as its stat.
pub fn read_text(root_canon: &Path, params: FsTextParams) -> Result<FsTextResult, RpcError> {
    let (rel, _) = normalize_rel_path(&params.path, false)?;
    let path =
        resolve_existing_confined(root_canon, &rel).map_err(|e| file_error(root_canon, &rel, e))?;
    let limit = if matches!(params.selection, FsTextSelection::Edit) {
        MAX_EDIT_FILE_BYTES
    } else {
        MAX_TEXT_FILE_BYTES
    };
    let io_error = |_| coded_error(NOT_READY, "fs_io_error", "unable to read workspace file");
    let meta = fs::metadata(&path).map_err(io_error)?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "target path is not a regular file",
        ));
    }
    let too_large = |bytes: u64| {
        RpcError::new(-32602, "file exceeds read limit")
            .with_data(json!({"code":"file_too_large","bytes":bytes,"effect":"read"}))
    };
    if meta.len() > limit as u64 {
        return Err(too_large(meta.len()));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    File::open(path)
        .map_err(io_error)?
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(io_error)?;
    if buf.len() > limit {
        return Err(too_large(buf.len() as u64));
    }
    let read_error = |code, message| {
        RpcError::new(-32602, message).with_data(json!({"code":code,"effect":"read"}))
    };
    let text = std::str::from_utf8(&buf)
        .ok()
        .filter(|s| !s.contains('\0'))
        .ok_or_else(|| read_error("binary_file", "file is binary or not UTF-8"))?;
    let mut lines = None;
    let slice = match params.selection {
        FsTextSelection::Metadata => FsTextSlice::Metadata,
        FsTextSelection::Edit => FsTextSlice::Edit {
            base64: BASE64.encode(&buf),
        },
        FsTextSelection::Bytes { offset, limit } => {
            if offset > text.len() {
                return Err(read_error(
                    "invalid_range",
                    "offset is past the end of the file",
                ));
            }
            if !text.is_char_boundary(offset) {
                return Err(read_error(
                    "invalid_utf8_boundary",
                    "offset splits a character",
                ));
            }
            // The requested range and a transport page have separate ends.
            // Finishing a range mid-file must not invite a read past it.
            let end = offset + text[offset..].floor_char_boundary(limit);
            if end == offset && offset < text.len() {
                return Err(read_error(
                    "limit_too_small_for_utf8",
                    "increase limit to fit the next UTF-8 character",
                ));
            }
            let next_offset = text.floor_char_boundary(end.min(offset + MAX_TEXT_SLICE_BYTES));
            FsTextSlice::Bytes {
                offset,
                end,
                next_offset,
                truncated: next_offset < end,
                content: text[offset..next_offset].to_owned(),
            }
        }
        FsTextSelection::Lines { start, end } => {
            let page = text_line_page(text, start, end, MAX_TEXT_SLICE_BYTES)
                .ok_or_else(|| read_error("invalid_range", "invalid line range"))?;
            lines = Some(page.lines);
            let truncated = page.visible.len() < page.selected.len();
            FsTextSlice::Lines {
                start_line: start,
                end_line: page.end_line,
                end: page.offset + page.selected.len(),
                truncated,
                next_offset: truncated.then_some(page.offset + page.visible.len()),
                content: page.visible.to_owned(),
            }
        }
    };
    Ok(FsTextResult {
        bytes: buf.len(),
        lines: lines.unwrap_or_else(|| text.lines().count()),
        sha256: sha256_hex(&buf),
        slice,
    })
}

pub fn read(root_canon: &Path, params: FsReadParams) -> Result<FsReadResult, RpcError> {
    let (rel, norm) = normalize_rel_path(&params.path, false)?;
    let raw_target = root_canon.join(&rel);
    let is_symlink = fs::symlink_metadata(&raw_target)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let file_canon = resolve_existing_confined(root_canon, &rel)?;
    let meta = fs::metadata(&file_canon)
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to stat workspace file"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "target path is not a regular file",
        ));
    }

    let file_len = meta.len();
    let in_git = touches_git_dir(&rel);
    let sha256 = if !params.omit_sha256 && file_len <= MAX_HASH_BYTES {
        Some(sha256_file_hex(&file_canon)?)
    } else {
        None
    };

    let offset = params.offset.min(file_len);
    let cap = match params.encoding {
        FsReadEncoding::Base64 => params
            .max_bytes
            .unwrap_or(MAX_BINARY_CHUNK_BYTES)
            .clamp(1, MAX_BINARY_CHUNK_BYTES),
        FsReadEncoding::Auto | FsReadEncoding::Utf8 => params
            .max_bytes
            .unwrap_or(MAX_TEXT_READ_BYTES)
            .clamp(1, MAX_TEXT_READ_BYTES),
    };

    let mut file = File::open(&file_canon)
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to open workspace file"))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to seek workspace file"))?;
    let mut buf = Vec::new();
    file.take(cap as u64)
        .read_to_end(&mut buf)
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "unable to read workspace file"))?;

    if params.encoding == FsReadEncoding::Base64 {
        let chunk_bytes = buf.len();
        let next_offset = offset.saturating_add(chunk_bytes as u64);
        let has_more = next_offset < file_len;
        return Ok(FsReadResult {
            path: norm,
            bytes: file_len,
            offset,
            chunk_bytes,
            next_offset,
            has_more,
            sha256,
            encoding: "base64".to_string(),
            content: Some(BASE64.encode(&buf)),
            binary: true,
            truncated: offset > 0 || has_more,
            symlink: is_symlink,
            in_git,
        });
    }

    let has_nul = buf.contains(&0);
    let may_split_tail = offset.saturating_add(buf.len() as u64) < file_len;
    if !has_nul && let Some((text, valid_len)) = decode_utf8_prefix(&buf, may_split_tail) {
        let next_offset = offset.saturating_add(valid_len as u64);
        let has_more = next_offset < file_len;
        let truncated = offset > 0 || has_more;
        return Ok(FsReadResult {
            path: norm,
            bytes: file_len,
            offset,
            chunk_bytes: valid_len,
            next_offset,
            has_more,
            sha256,
            encoding: "utf8".to_string(),
            content: Some(text),
            binary: false,
            truncated,
            symlink: is_symlink,
            in_git,
        });
    }

    if params.encoding == FsReadEncoding::Utf8 {
        return Err(coded_error(
            -32602,
            "workspace_file_not_utf8",
            "file is binary or not valid UTF-8",
        ));
    }

    Ok(FsReadResult {
        path: norm,
        bytes: file_len,
        offset: 0,
        chunk_bytes: 0,
        next_offset: 0,
        has_more: file_len > 0,
        sha256,
        encoding: "omitted".to_string(),
        content: None,
        binary: true,
        truncated: false,
        symlink: is_symlink,
        in_git,
    })
}

pub fn write(root_canon: &Path, params: FsWriteParams) -> Result<FsWriteResult, RpcError> {
    let (rel, norm) = normalize_rel_path(&params.path, false)?;
    if touches_git_dir(&rel) {
        return Err(coded_error(
            CONFLICT,
            "workspace_file_protected",
            "writing inside .git is forbidden",
        ));
    }

    let raw_bytes: Vec<u8> = match params.encoding {
        FsWriteEncoding::Utf8 => {
            if params.content.len() > MAX_WRITE_BYTES {
                return Err(coded_error(
                    -32602,
                    "workspace_file_too_large",
                    "file exceeds maximum inline edit size (512 KiB)",
                ));
            }
            if params.content.contains('\0') {
                return Err(coded_error(
                    -32602,
                    "workspace_file_not_utf8",
                    "NUL bytes are not allowed in UTF-8 writes",
                ));
            }
            params.content.into_bytes()
        }
        FsWriteEncoding::Base64 => {
            if params.content.len() > MAX_WRITE_BYTES * 2 {
                return Err(coded_error(
                    -32602,
                    "workspace_file_too_large",
                    "encoded payload exceeds maximum inline write size",
                ));
            }
            let decoded = BASE64
                .decode(params.content.as_bytes())
                .map_err(|_| RpcError::invalid_params("invalid base64 content"))?;
            if decoded.len() > MAX_WRITE_BYTES {
                return Err(coded_error(
                    -32602,
                    "workspace_file_too_large",
                    "decoded payload exceeds maximum inline write size (512 KiB)",
                ));
            }
            decoded
        }
    };

    if params.create && params.expected_sha256.is_some() {
        return Err(RpcError::invalid_params(
            "expected_sha256 cannot be combined with create=true",
        ));
    }
    if !params.create {
        let Some(ref expected) = params.expected_sha256 else {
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
    let parent_canon = ensure_parent_dir_confined(root_canon, parent_rel, params.create)?;
    let target = parent_canon.join(file_name);

    let existing_perms = match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if params.create {
                return Err(coded_error(
                    CONFLICT,
                    "workspace_file_exists",
                    "file already exists",
                ));
            }
            if meta.file_type().is_symlink() {
                return Err(coded_error(
                    CONFLICT,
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
            let expected = params.expected_sha256.as_deref().unwrap_or("");
            if !current.eq_ignore_ascii_case(expected) {
                return Err(
                    RpcError::new(CONFLICT, "file changed on disk since last read").with_data(
                        json!({
                            "code": "workspace_file_conflict",
                            "current_sha256": current,
                            "effect": RemoteEffect::None,
                        }),
                    ),
                );
            }
            Some(meta.permissions())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !params.create {
                let error = coded_error(NOT_FOUND, "not_found", "file not found in workspace");
                return Err(file_error(root_canon, &rel, error));
            }
            None
        }
        Err(_) => {
            return Err(coded_error(
                NOT_READY,
                "fs_io_error",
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
        .map_err(|_| {
            coded_error(
                NOT_READY,
                "fs_io_error",
                "unable to stage workspace file write",
            )
        })?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp_path, perms);
    }
    tmp.write_all(&raw_bytes)
        .and_then(|()| tmp.sync_data())
        .map_err(|_| {
            coded_error(
                NOT_READY,
                "fs_io_error",
                "failed to write staged workspace file",
            )
        })?;
    drop(tmp);

    if params.create {
        match fs::hard_link(&tmp_path, &target) {
            Ok(()) => {
                // Keep guard armed so temp file link is removed on drop.
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(coded_error(
                    CONFLICT,
                    "workspace_file_exists",
                    "file already exists",
                ));
            }
            Err(_) => {
                return Err(coded_error(
                    NOT_READY,
                    "fs_io_error",
                    "failed to commit created workspace file",
                ));
            }
        }
    } else {
        fs::rename(&tmp_path, &target).map_err(|_| {
            coded_error(NOT_READY, "fs_io_error", "failed to replace workspace file")
        })?;
        guard.disarm();
    }

    if let Ok(dir) = File::open(&parent_canon) {
        let _ = dir.sync_all();
    }

    let new_sha = sha256_hex(&raw_bytes);
    Ok(FsWriteResult {
        path: norm,
        bytes: raw_bytes.len() as u64,
        sha256: new_sha,
        created: params.create,
        effect: RemoteEffect::Applied,
    })
}

pub fn mkdir(root_canon: &Path, params: FsMkdirParams) -> Result<FsMkdirResult, RpcError> {
    let (rel, norm) = normalize_rel_path(&params.path, false)?;
    if touches_git_dir(&rel) {
        return Err(coded_error(
            CONFLICT,
            "workspace_file_protected",
            "writing inside .git is forbidden",
        ));
    }

    let mut cur = root_canon.to_path_buf();
    let mut created_any = false;
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(coded_error(
                -32602,
                "outside_workspace",
                "invalid directory component",
            ));
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(coded_error(
                        CONFLICT,
                        "workspace_file_symlink_rejected",
                        "creating directories through symlinks is not allowed",
                    ));
                }
                if !meta.is_dir() {
                    return Err(coded_error(
                        CONFLICT,
                        "workspace_file_exists",
                        "path exists and is not a directory",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|_| {
                    coded_error(NOT_READY, "fs_io_error", "unable to create directory")
                })?;
                created_any = true;
            }
            Err(_) => {
                return Err(coded_error(
                    NOT_READY,
                    "fs_io_error",
                    "unable to inspect directory path",
                ));
            }
        }
    }

    let canon = cur.canonicalize().map_err(|_| {
        coded_error(
            NOT_READY,
            "fs_io_error",
            "unable to resolve created directory",
        )
    })?;
    if !canon.starts_with(root_canon) {
        return Err(coded_error(
            -32602,
            "outside_workspace",
            "directory escapes workspace root",
        ));
    }

    Ok(FsMkdirResult {
        path: norm,
        created: created_any,
        effect: if created_any {
            RemoteEffect::Applied
        } else {
            RemoteEffect::None
        },
    })
}

pub fn remove(root_canon: &Path, params: FsRemoveParams) -> Result<FsRemoveResult, RpcError> {
    let (rel, norm) = normalize_rel_path(&params.path, false)?;
    if touches_git_dir(&rel) {
        return Err(coded_error(
            CONFLICT,
            "workspace_file_protected",
            "removing inside .git is forbidden",
        ));
    }
    let file_name = rel
        .file_name()
        .ok_or_else(|| RpcError::invalid_params("invalid target path"))?;
    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
    let parent_canon = ensure_parent_dir_confined(root_canon, parent_rel, false)?;
    let target = parent_canon.join(file_name);

    let sym_meta = match fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(coded_error(
                NOT_FOUND,
                "not_found",
                "path not found in workspace",
            ));
        }
        Err(_) => {
            return Err(coded_error(
                NOT_READY,
                "fs_io_error",
                "unable to inspect target path",
            ));
        }
    };

    if sym_meta.file_type().is_symlink() || sym_meta.is_file() {
        fs::remove_file(&target)
            .map_err(|_| coded_error(NOT_READY, "fs_io_error", "failed to remove file"))?;
    } else if sym_meta.is_dir() {
        if params.recursive {
            fs::remove_dir_all(&target)
                .map_err(|_| coded_error(NOT_READY, "fs_io_error", "failed to remove directory"))?;
        } else {
            fs::remove_dir(&target).map_err(|_| {
                coded_error(
                    CONFLICT,
                    "directory_not_empty",
                    "directory is not empty (pass recursive=true to remove recursively)",
                )
            })?;
        }
    } else {
        return Err(RpcError::invalid_params(
            "unsupported filesystem entry type",
        ));
    }

    Ok(FsRemoveResult {
        path: norm,
        removed: true,
        effect: RemoteEffect::Applied,
    })
}

pub fn rename(root_canon: &Path, params: FsRenameParams) -> Result<FsRenameResult, RpcError> {
    let (from_rel, from_norm) = normalize_rel_path(&params.from, false)?;
    let (to_rel, to_norm) = normalize_rel_path(&params.to, false)?;
    if touches_git_dir(&from_rel) || touches_git_dir(&to_rel) {
        return Err(coded_error(
            CONFLICT,
            "workspace_file_protected",
            "renaming inside .git is forbidden",
        ));
    }

    let from_name = from_rel
        .file_name()
        .ok_or_else(|| RpcError::invalid_params("invalid source path"))?;
    let to_name = to_rel
        .file_name()
        .ok_or_else(|| RpcError::invalid_params("invalid destination path"))?;

    let from_parent = ensure_parent_dir_confined(
        root_canon,
        from_rel.parent().unwrap_or_else(|| Path::new("")),
        false,
    )?;
    let to_parent = ensure_parent_dir_confined(
        root_canon,
        to_rel.parent().unwrap_or_else(|| Path::new("")),
        false,
    )?;
    let from_path = from_parent.join(from_name);
    let to_path = to_parent.join(to_name);

    let from_meta = match fs::symlink_metadata(&from_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(coded_error(
                NOT_FOUND,
                "not_found",
                "source path not found in workspace",
            ));
        }
        Err(_) => {
            return Err(coded_error(
                NOT_READY,
                "fs_io_error",
                "unable to inspect source path",
            ));
        }
    };
    if from_meta.file_type().is_symlink() {
        return Err(coded_error(
            CONFLICT,
            "workspace_file_symlink_rejected",
            "renaming symlinks is not allowed",
        ));
    }

    match fs::symlink_metadata(&to_path) {
        Ok(dest_meta) => {
            if dest_meta.file_type().is_symlink() {
                return Err(coded_error(
                    CONFLICT,
                    "workspace_file_symlink_rejected",
                    "overwriting symlinks is not allowed",
                ));
            }
            if !params.overwrite {
                return Err(coded_error(
                    CONFLICT,
                    "workspace_file_exists",
                    "destination path already exists",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(coded_error(
                NOT_READY,
                "fs_io_error",
                "unable to inspect destination path",
            ));
        }
    }

    fs::rename(&from_path, &to_path)
        .map_err(|_| coded_error(NOT_READY, "fs_io_error", "failed to rename workspace path"))?;

    Ok(FsRenameResult {
        from: from_norm,
        to: to_norm,
        effect: RemoteEffect::Applied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_scopes_use_existing_ancestors_and_ignore_unsafe_observations() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/old"), b"ordinary file").unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(".git", root.join("hidden")).unwrap();
        std::os::unix::fs::symlink("..", root.join("outside")).unwrap();
        let resolve = |path: &str| instruction_directory(&root, path).unwrap();
        assert_eq!(resolve("src/new/deep"), Some("src".into()));
        assert_eq!(resolve("src/old/deep"), Some("src".into()));
        assert_eq!(resolve("deleted"), None);
        assert_eq!(resolve(&"x".repeat(MAX_REL_PATH_BYTES + 1)), None);
        assert_eq!(resolve(".git"), None);
        assert_eq!(resolve("hidden"), None);
        assert_eq!(resolve("outside"), None);
        assert!(instruction_directory(&root, "../outside").is_err());
    }

    #[test]
    fn missing_file_suggestions_keep_matches_at_the_scan_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for i in 0..=pa_plugin_protocol::workspace::SUGGESTION_SCAN_LIMIT {
            fs::write(root.join(format!("module_{i:03}.rs")), "").unwrap();
        }
        let names = nearby_files(&root, Path::new("module_xyz.rs")).unwrap();
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn missing_file_suggestions_stay_in_the_ordinary_parent_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/test_ipc_peer.cpp"), "private content").unwrap();
        fs::write(root.join("src/test_ipc_rpc_peer.key"), "secret").unwrap();
        std::os::unix::fs::symlink("test_ipc_peer.cpp", root.join("src/test_ipc_rpc_peek.cpp"))
            .unwrap();
        let path = "src/test_ipc_rpc_peer.cpp";
        let error = read_text(
            &root,
            FsTextParams {
                path: path.into(),
                selection: FsTextSelection::Edit,
            },
        )
        .unwrap_err();
        assert_eq!(
            error.data.as_ref().unwrap()["same_directory_candidates"],
            json!(["test_ipc_peer.cpp"])
        );
        let write_error = write(
            &root,
            FsWriteParams {
                path: path.into(),
                content: "update".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: Some("a".repeat(64)),
                create: false,
            },
        )
        .unwrap_err();
        assert_eq!(write_error.data, error.data);
        assert!(!root.join(path).exists());
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/test_ipc_peer.cpp"), "protected").unwrap();
        std::os::unix::fs::symlink(".git", root.join("alias")).unwrap();
        assert!(nearby_files(&root, Path::new("alias/test_ipc_rpc_peer.cpp")).is_none());
    }

    #[test]
    fn selected_text_uses_one_file_digest_and_obeys_utf8_and_size_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.join("data");
        let select = |selection| {
            read_text(
                &root,
                FsTextParams {
                    path: "data".into(),
                    selection,
                },
            )
        };
        let data = "ab\r\n第2行\n".to_owned() + &"x".repeat(1024 * 1024);
        fs::write(&path, &data).unwrap();
        let meta = select(FsTextSelection::Metadata).unwrap();
        assert_eq!(meta.lines, 3);
        assert_eq!(meta.sha256, sha256_hex(data.as_bytes()));
        assert!(serde_json::to_vec(&meta).unwrap().len() < 256);
        let lines = select(FsTextSelection::Lines { start: 1, end: 2 }).unwrap();
        assert!(serde_json::to_vec(&lines).unwrap().len() < 256);
        assert_eq!(lines.sha256, meta.sha256);
        assert!(
            matches!(lines.slice,FsTextSlice::Lines {content,truncated:false,end_line:2,..} if content=="ab\r\n第2行\n")
        );
        let first = select(FsTextSelection::Lines { start: 2, end: 3 }).unwrap();
        let offset = "ab\r\n第2行\n".len();
        assert!(matches!(first.slice,
            FsTextSlice::Lines { content, truncated: true, end_line: 2, next_offset: Some(n), end, .. }
            if n == offset && end == data.len() && content == "第2行\n"
        ));
        let long = select(FsTextSelection::Lines { start: 3, end: 3 }).unwrap();
        assert!(matches!(long.slice,
            FsTextSlice::Lines { content, truncated: true, end_line: 2, next_offset: Some(n), .. }
            if content.len() == MAX_TEXT_SLICE_BYTES && n == offset + content.len()
        ));
        let bytes = select(FsTextSelection::Bytes {
            offset: 0,
            limit: 5,
        })
        .unwrap();
        assert!(matches!(
            bytes.slice,
            FsTextSlice::Bytes {
                end: 4,
                next_offset: 4,
                truncated: false,
                ..
            }
        ));
        let large = select(FsTextSelection::Bytes {
            offset,
            limit: MAX_TEXT_SLICE_BYTES + 7,
        })
        .unwrap();
        assert!(matches!(large.slice,
            FsTextSlice::Bytes { end, next_offset, truncated: true, .. }
            if next_offset == offset + MAX_TEXT_SLICE_BYTES && end == next_offset + 7
        ));
        assert_eq!(
            select(FsTextSelection::Bytes {
                offset: 5,
                limit: 2
            })
            .unwrap_err()
            .data
            .unwrap()["code"],
            "invalid_utf8_boundary"
        );
        assert_eq!(
            select(FsTextSelection::Bytes {
                offset: 4,
                limit: 2
            })
            .unwrap_err()
            .data
            .unwrap()["code"],
            "limit_too_small_for_utf8"
        );
        let eof = select(FsTextSelection::Bytes {
            offset: data.len(),
            limit: 1,
        })
        .unwrap();
        assert!(matches!(eof.slice,
            FsTextSlice::Bytes { next_offset, truncated: false, content, .. }
            if next_offset == data.len() && content.is_empty()
        ));
        assert_eq!(
            select(FsTextSelection::Bytes {
                offset: data.len() + 1,
                limit: 1,
            })
            .unwrap_err()
            .data
            .unwrap()["code"],
            "invalid_range"
        );
        assert_eq!(
            select(FsTextSelection::Edit).unwrap_err().data.unwrap()["code"],
            "file_too_large"
        );
        fs::write(&path, b"text\n\0").unwrap();
        assert_eq!(
            select(FsTextSelection::Lines { start: 1, end: 1 })
                .unwrap_err()
                .data
                .unwrap()["code"],
            "binary_file"
        );
        fs::write(&path, vec![1; MAX_EDIT_FILE_BYTES]).unwrap();
        let edit = select(FsTextSelection::Edit).unwrap();
        assert!(serde_json::to_vec(&edit).unwrap().len() < pa_plugin_protocol::MAX_FRAME_BYTES);
        assert!(
            matches!(edit.slice,FsTextSlice::Edit{base64} if BASE64.decode(&base64).unwrap().len()==MAX_EDIT_FILE_BYTES)
        );
        fs::write(&path, "").unwrap();
        let empty = select(FsTextSelection::Lines { start: 1, end: 2 }).unwrap();
        assert_eq!(empty.lines, 0);
        assert!(
            matches!(empty.slice,FsTextSlice::Lines{end_line:0,content,..} if content.is_empty())
        );
    }

    #[test]
    fn fs_crud_cas_pagination_symlink_escape_and_git_protection() {
        let root_tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root_tmp.path()).unwrap();

        // mkdir + create write
        let mk = mkdir(
            &root,
            FsMkdirParams {
                path: "src/sub".into(),
            },
        )
        .unwrap();
        assert!(mk.created);
        assert_eq!(mk.effect, RemoteEffect::Applied);

        let wr = write(
            &root,
            FsWriteParams {
                path: "src/sub/hello.txt".into(),
                content: "hello\n".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        )
        .unwrap();
        assert!(wr.created);
        assert_eq!(wr.effect, RemoteEffect::Applied);

        // Duplicate create fails
        let dup = write(
            &root,
            FsWriteParams {
                path: "src/sub/hello.txt".into(),
                content: "dup".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        )
        .unwrap_err();
        assert_eq!(dup.data.unwrap()["code"], "workspace_file_exists");

        // CAS overwrite succeeds, stale SHA conflicts
        let wr2 = write(
            &root,
            FsWriteParams {
                path: "src/sub/hello.txt".into(),
                content: "hello world\n".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: Some(wr.sha256.clone()),
                create: false,
            },
        )
        .unwrap();
        assert!(!wr2.created);

        let conflict = write(
            &root,
            FsWriteParams {
                path: "src/sub/hello.txt".into(),
                content: "stale".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: Some(wr.sha256.clone()),
                create: false,
            },
        )
        .unwrap_err();
        let data = conflict.data.unwrap();
        assert_eq!(data["code"], "workspace_file_conflict");
        assert_eq!(data["current_sha256"], wr2.sha256);

        // Read UTF-8 & base64
        let rd = read(
            &root,
            FsReadParams {
                path: "src/sub/hello.txt".into(),
                offset: 0,
                max_bytes: None,
                encoding: FsReadEncoding::Auto,
                omit_sha256: false,
            },
        )
        .unwrap();
        assert_eq!(rd.content.as_deref(), Some("hello world\n"));
        assert!(!rd.binary);
        assert_eq!(rd.sha256.as_deref(), Some(wr2.sha256.as_str()));

        let rd_b64 = read(
            &root,
            FsReadParams {
                path: "src/sub/hello.txt".into(),
                offset: 6,
                max_bytes: Some(5),
                encoding: FsReadEncoding::Base64,
                omit_sha256: true,
            },
        )
        .unwrap();
        assert_eq!(rd_b64.encoding, "base64");
        assert!(rd_b64.sha256.is_none());
        assert_eq!(BASE64.decode(rd_b64.content.unwrap()).unwrap(), b"world");
        assert!(rd_b64.has_more);

        // Stat existing & missing
        let st = stat(
            &root,
            FsStatParams {
                path: "src/sub/hello.txt".into(),
            },
        )
        .unwrap();
        assert!(st.exists);
        assert_eq!(st.sha256.as_deref(), Some(wr2.sha256.as_str()));
        let missing = stat(
            &root,
            FsStatParams {
                path: "src/sub/nope.txt".into(),
            },
        )
        .unwrap();
        assert!(!missing.exists);

        // Rename + remove
        let rn = rename(
            &root,
            FsRenameParams {
                from: "src/sub/hello.txt".into(),
                to: "src/sub/renamed.txt".into(),
                overwrite: false,
            },
        )
        .unwrap();
        assert_eq!(rn.effect, RemoteEffect::Applied);

        // List pagination
        write(
            &root,
            FsWriteParams {
                path: "src/sub/a.txt".into(),
                content: "a".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        )
        .unwrap();
        let page1 = list(
            &root,
            FsListParams {
                path: Some("src/sub".into()),
                offset: Some(0),
                limit: Some(1),
            },
        )
        .unwrap();
        assert_eq!(page1.entries.len(), 1);
        assert_eq!(page1.entries[0].name, "a.txt");
        assert!(page1.truncated);
        assert_eq!(page1.next_offset, 1);

        // Traversal and .git rejected
        let trav = read(
            &root,
            FsReadParams {
                path: "../etc/passwd".into(),
                offset: 0,
                max_bytes: None,
                encoding: FsReadEncoding::Auto,
                omit_sha256: false,
            },
        )
        .unwrap_err();
        assert_eq!(trav.data.unwrap()["code"], "outside_workspace");

        let git_err = write(
            &root,
            FsWriteParams {
                path: ".git/config".into(),
                content: "bad".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        )
        .unwrap_err();
        assert_eq!(git_err.data.unwrap()["code"], "workspace_file_protected");

        // Symlink escape rejected on read/stat/list
        #[cfg(unix)]
        {
            fs::write(outside.path().join("ext.txt"), "secret").unwrap();
            std::os::unix::fs::symlink(outside.path().join("ext.txt"), root.join("esc.txt"))
                .unwrap();
            let esc_read = read(
                &root,
                FsReadParams {
                    path: "esc.txt".into(),
                    offset: 0,
                    max_bytes: None,
                    encoding: FsReadEncoding::Auto,
                    omit_sha256: false,
                },
            )
            .unwrap_err();
            assert_eq!(esc_read.data.unwrap()["code"], "outside_workspace");

            let esc_stat = stat(
                &root,
                FsStatParams {
                    path: "esc.txt".into(),
                },
            )
            .unwrap_err();
            assert_eq!(esc_stat.data.unwrap()["code"], "outside_workspace");

            let listed = list(&root, FsListParams::default()).unwrap();
            assert!(listed.entries.iter().all(|e| e.name != "esc.txt"));

            // Removing symlink deletes only the link, NOT the external target!
            remove(
                &root,
                FsRemoveParams {
                    path: "esc.txt".into(),
                    recursive: false,
                },
            )
            .unwrap();
            assert!(outside.path().join("ext.txt").is_file());
        }
    }
}
