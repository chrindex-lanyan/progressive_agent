#![forbid(unsafe_code)]
//! Workspace-confined remote `fs.glob` and `fs.search` for `pa-helper`.
//!
//! `fs.search` prefers remote `rg` (`--json --no-follow`) when available and
//! transparently falls back to a bounded pure-Rust walker/matcher when `rg` is
//! not installed. Never spawns a shell and never follows escaping symlinks.

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::Path,
    process::{Command, Stdio},
};

use pa_plugin_protocol::{
    RpcError,
    workspace::{
        FsGlobEntry, FsGlobParams, FsGlobResult, FsSearchMatch, FsSearchParams, FsSearchResult,
    },
};
use regex::{Regex, RegexBuilder};
use serde_json::Value;

use crate::fs_ops::{normalize_rel_path, resolve_existing_confined};

const DEFAULT_GLOB_LIMIT: usize = 200;
const MAX_GLOB_LIMIT: usize = 2_000;
const DEFAULT_SEARCH_LIMIT: usize = 200;
const MAX_SEARCH_LIMIT: usize = 2_000;
const MAX_SEARCH_CONTEXT: usize = 3;
const MAX_SEARCH_EXCLUDES: usize = 8;
const SEARCH_REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
const SEARCH_REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
const MAX_WALK_NODES: usize = 20_000;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINE_PREVIEW_CHARS: usize = 1_024;
const MAX_RG_STDOUT_BYTES: usize = 4 * 1024 * 1024;

const SENSITIVE_RG_EXCLUDES: &[&str] = &[
    "!.git/**",
    "!*.key",
    "!*.pem",
    "!*.p12",
    "!*.pfx",
    "!*.jks",
    "!id_rsa",
    "!id_rsa.*",
    "!id_ed25519",
    "!id_ed25519.*",
    "!id_ecdsa",
    "!id_ecdsa.*",
    "!id_dsa",
    "!id_dsa.*",
];

fn is_hidden_or_sensitive_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa" | "credentials.json" | "secrets.json"
    ) || lower.ends_with(".key")
        || lower.ends_with(".pem")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || lower.ends_with(".jks")
        || lower.starts_with("id_rsa.")
        || lower.starts_with("id_ed25519.")
        || lower.starts_with("id_ecdsa.")
        || lower.starts_with("id_dsa.")
}

fn is_sensitive_rel_path(rel: &str) -> bool {
    rel.split('/').any(is_hidden_or_sensitive_name)
}

fn matches_glob_rule(raw_glob: &str, re: &Regex, rel_under_base: &str) -> bool {
    let file_name = rel_under_base.rsplit('/').next().unwrap_or(rel_under_base);
    if !raw_glob.contains('/') {
        re.is_match(file_name) || re.is_match(rel_under_base)
    } else {
        re.is_match(rel_under_base)
    }
}

fn dir_pruned_by_excludes(excludes: &[(String, Regex)], rel_dir: &str) -> bool {
    let probe = format!("{rel_dir}/__probe__");
    excludes.iter().any(|(raw, re)| {
        let trimmed = raw.trim_end_matches('/');
        if let Some(prefix) = trimmed.strip_suffix("/**") {
            rel_dir == prefix || rel_dir.starts_with(&format!("{prefix}/"))
        } else {
            matches_glob_rule(raw, re, rel_dir) && matches_glob_rule(raw, re, &probe)
        }
    })
}

fn compile_glob(pattern: &str) -> Result<Regex, RpcError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.contains('\0') {
        return Err(RpcError::invalid_params("invalid glob pattern"));
    }
    let mut re = String::with_capacity(trimmed.len() * 2 + 4);
    re.push('^');
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // `**/` matches zero or more directories.
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        re.push_str(".*");
                        i += 2;
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                re.push_str("[^/]");
                i += 1;
            }
            '[' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let end = i + 1 + rel_end;
                    re.push('[');
                    let mut j = i + 1;
                    if j < end && (chars[j] == '!' || chars[j] == '^') {
                        re.push('^');
                        j += 1;
                    }
                    while j < end {
                        let ch = chars[j];
                        if ch == '\\' || ch == '[' {
                            re.push('\\');
                        }
                        re.push(ch);
                        j += 1;
                    }
                    re.push(']');
                    i = end + 1;
                } else {
                    re.push_str("\\[");
                    i += 1;
                }
            }
            ch => {
                re.push_str(&regex::escape(&ch.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    Regex::new(&re).map_err(|_| RpcError::invalid_params("invalid glob pattern"))
}

fn truncate_preview(line: &str) -> String {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= MAX_LINE_PREVIEW_CHARS {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

pub fn glob(root_canon: &Path, params: FsGlobParams) -> Result<FsGlobResult, RpcError> {
    let (rel, norm) = normalize_rel_path(params.path.as_deref().unwrap_or(""), true)?;
    let base_canon = resolve_existing_confined(root_canon, &rel)?;
    if !base_canon.is_dir() {
        return Err(RpcError::invalid_params(
            "search base path is not a directory",
        ));
    }

    let pattern = params.pattern.trim().to_string();
    let regex = compile_glob(&pattern)?;
    let match_basename_only = !pattern.contains('/');
    let allow_git = pattern.contains(".git");
    let limit = params
        .limit
        .unwrap_or(DEFAULT_GLOB_LIMIT)
        .clamp(1, MAX_GLOB_LIMIT);

    let mut matches = Vec::new();
    let mut truncated = false;
    let mut visited = 0usize;
    let mut stack: Vec<(std::path::PathBuf, String)> = vec![(base_canon, String::new())];

    while let Some((dir, rel_dir)) = stack.pop() {
        if visited >= MAX_WALK_NODES {
            truncated = true;
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<(String, std::path::PathBuf)> = Vec::new();
        for item in rd {
            let Ok(entry) = item else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            if name == ".git" && !allow_git {
                continue;
            }
            if !params.include_hidden && name.starts_with('.') && name != ".git" {
                continue;
            }
            children.push((name, entry.path()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs = Vec::new();

        for (name, full) in children {
            visited += 1;
            if visited > MAX_WALK_NODES {
                truncated = true;
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                // Never traverse symlinks during recursive glob to prevent loops/escapes.
                continue;
            }
            let rel_under_base = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let rel_under_root = if norm.is_empty() {
                rel_under_base.clone()
            } else {
                format!("{norm}/{rel_under_base}")
            };
            let is_dir = meta.is_dir();
            if is_dir {
                subdirs.push((full, rel_under_base.clone()));
            }
            if !is_dir && !meta.is_file() {
                continue;
            }
            let matched = if match_basename_only {
                regex.is_match(&name) || regex.is_match(&rel_under_base)
            } else {
                regex.is_match(&rel_under_base)
            };
            if matched {
                if matches.len() >= MAX_GLOB_LIMIT {
                    truncated = true;
                    break;
                }
                matches.push(FsGlobEntry {
                    path: rel_under_root,
                    kind: if is_dir { "dir" } else { "file" }.to_string(),
                    bytes: if is_dir { 0 } else { meta.len() },
                });
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
        if truncated {
            break;
        }
    }

    // Core requests growing prefixes. Sorting page-sized batches would move
    // earlier files behind newly discovered entries in nested directories.
    matches.sort_by(|a, b| a.path.cmp(&b.path));
    truncated |= matches.len() > limit;
    matches.truncate(limit);
    Ok(FsGlobResult {
        path: norm,
        pattern,
        matches,
        truncated,
    })
}

pub fn search(root_canon: &Path, params: FsSearchParams) -> Result<FsSearchResult, RpcError> {
    if params.query.is_empty() || params.query.len() > 1024 || params.query.contains('\0') {
        return Err(RpcError::invalid_params("invalid search query"));
    }
    let (rel, norm) = normalize_rel_path(params.path.as_deref().unwrap_or(""), true)?;
    let base_canon = resolve_existing_confined(root_canon, &rel)?;
    if !base_canon.is_dir() && !base_canon.is_file() {
        return Err(RpcError::invalid_params(
            "search path must be a regular file or directory",
        ));
    }
    let limit = params
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let context_lines = params.context_lines.unwrap_or(0).min(MAX_SEARCH_CONTEXT);
    if params.exclude_globs.len() > MAX_SEARCH_EXCLUDES {
        return Err(RpcError::invalid_params("too many exclude_globs")
            .with_data(serde_json::json!({"code": "invalid_exclude_glob"})));
    }

    // Pre-validate regex & globs upfront so both engines fail identically on bad input.
    let matcher = build_search_regex(&params.query, params.regex, params.case_sensitive)?;
    let glob_filter = match params.glob.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some((raw.trim().to_string(), compile_glob(raw)?)),
        _ => None,
    };
    let mut exclude_filters = Vec::with_capacity(params.exclude_globs.len());
    for raw in &params.exclude_globs {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('!')
            || trimmed.contains('\0')
            || trimmed.contains("..")
        {
            return Err(RpcError::invalid_params("invalid exclude_glob pattern")
                .with_data(serde_json::json!({"code": "invalid_exclude_glob"})));
        }
        let re = compile_glob(trimmed).map_err(|_| {
            RpcError::invalid_params("invalid exclude_glob pattern")
                .with_data(serde_json::json!({"code": "invalid_exclude_glob"}))
        })?;
        exclude_filters.push((trimmed.to_string(), re));
    }

    // When context_lines is requested, use builtin scanner so before/after context
    // lines are extracted deterministically without complex rg JSON state stitching.
    let mut result = if context_lines == 0
        && let Some(rg_res) = try_rg_search(
            root_canon,
            &base_canon,
            &norm,
            &params,
            glob_filter.as_ref().map(|(raw, _)| raw.as_str()),
            &exclude_filters,
            MAX_SEARCH_LIMIT,
        )? {
        rg_res
    } else {
        search_builtin(
            root_canon,
            &base_canon,
            &norm,
            &params.query,
            &matcher,
            glob_filter.as_ref().map(|(raw, re)| (raw.as_str(), re)),
            &exclude_filters,
            context_lines,
            MAX_SEARCH_LIMIT,
        )?
    };
    // Keep the bounded scan independent of page size, but transmit only the
    // requested prefix (context lines can be much larger than the match).
    result
        .matches
        .sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    result.truncated |= result.matches.len() > limit;
    result.matches.truncate(limit);
    Ok(result)
}

fn build_search_regex(
    query: &str,
    is_regex: bool,
    case_sensitive: bool,
) -> Result<Regex, RpcError> {
    let pattern = if is_regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .size_limit(SEARCH_REGEX_SIZE_LIMIT)
        .dfa_size_limit(SEARCH_REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|err| match err {
            regex::Error::CompiledTooBig(_) => {
                RpcError::invalid_params("search regular expression is too complex")
                    .with_data(serde_json::json!({"code": "regex_too_complex"}))
            }
            _ => RpcError::invalid_params("invalid search regular expression")
                .with_data(serde_json::json!({"code": "invalid_regex"})),
        })
}

fn try_rg_search(
    root_canon: &Path,
    base_canon: &Path,
    norm_base: &str,
    params: &FsSearchParams,
    glob_raw: Option<&str>,
    exclude_filters: &[(String, Regex)],
    limit: usize,
) -> Result<Option<FsSearchResult>, RpcError> {
    if let Some(g) = glob_raw
        && (g.starts_with('-') || g.contains('\0') || g.contains(".."))
    {
        return Err(RpcError::invalid_params("invalid search glob filter"));
    }

    let mut cmd = Command::new("rg");
    cmd.arg("--json")
        // A parallel traversal can select a different subset at the scan cap.
        .arg("--sort")
        .arg("path")
        .arg("--no-follow")
        .arg("--color")
        .arg("never")
        .arg("--max-filesize")
        .arg("2M");
    for pat in SENSITIVE_RG_EXCLUDES {
        cmd.arg("--glob").arg(pat);
    }
    if !params.regex {
        cmd.arg("--fixed-strings");
    }
    if !params.case_sensitive {
        cmd.arg("--ignore-case");
    }
    if let Some(g) = glob_raw {
        cmd.arg("--glob").arg(g);
    }
    for (ex, _) in exclude_filters {
        cmd.arg("--glob").arg(format!("!{ex}"));
    }
    cmd.arg("--").arg(&params.query);

    let is_single_file = base_canon.is_file();
    if is_single_file {
        let Some(parent) = base_canon.parent() else {
            return Ok(None);
        };
        let Some(name) = base_canon.file_name() else {
            return Ok(None);
        };
        cmd.current_dir(parent).arg(name);
    } else {
        cmd.current_dir(base_canon).arg(".");
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Ok(None),
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    };

    let mut reader = BufReader::new(stdout.take(MAX_RG_STDOUT_BYTES as u64));
    let mut line = String::new();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut total_bytes = 0usize;

    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        total_bytes = total_bytes.saturating_add(n);
        if total_bytes >= MAX_RG_STDOUT_BYTES {
            truncated = true;
            break;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("match") {
            continue;
        }
        let Some(data) = val.get("data") else {
            continue;
        };
        let Some(raw_path) = data
            .get("path")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let cleaned = raw_path.strip_prefix("./").unwrap_or(raw_path);
        let rel_path = if is_single_file {
            norm_base.to_string()
        } else if norm_base.is_empty() {
            cleaned.to_string()
        } else {
            format!("{norm_base}/{cleaned}")
        };
        if is_sensitive_rel_path(&rel_path) {
            continue;
        }
        if !is_single_file
            && exclude_filters
                .iter()
                .any(|(raw, re)| matches_glob_rule(raw, re, cleaned))
        {
            continue;
        }
        // Defense-in-depth: ensure matched file resolves inside canonical_root.
        let full = root_canon.join(&rel_path);
        let Ok(canon) = full.canonicalize() else {
            continue;
        };
        if !canon.starts_with(root_canon) {
            continue;
        }

        let line_no = data.get("line_number").and_then(Value::as_u64).unwrap_or(0);
        let col = data
            .get("submatches")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|m| m.get("start"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        let text = data
            .get("lines")
            .and_then(|l| l.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");

        if matches.len() >= limit {
            truncated = true;
            break;
        }
        matches.push(FsSearchMatch {
            path: rel_path,
            line: line_no,
            column: col,
            text: truncate_preview(text),
            context_before: Vec::new(),
            context_after: Vec::new(),
        });
    }

    if truncated {
        let _ = child.kill();
    }
    let status = child.wait().ok();
    if !truncated && matches.is_empty() && !matches!(status.and_then(|st| st.code()), Some(0 | 1)) {
        return Ok(None);
    }

    Ok(Some(FsSearchResult {
        path: norm_base.to_string(),
        query: params.query.clone(),
        engine: "rg".to_string(),
        matches,
        truncated,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_builtin(
    root_canon: &Path,
    base_canon: &Path,
    norm_base: &str,
    query: &str,
    matcher: &Regex,
    glob_filter: Option<(&str, &Regex)>,
    exclude_filters: &[(String, Regex)],
    context_lines: usize,
    limit: usize,
) -> Result<FsSearchResult, RpcError> {
    let mut matches = Vec::new();
    let mut truncated = false;

    if base_canon.is_file() {
        if !is_sensitive_rel_path(norm_base) {
            scan_file(
                base_canon,
                norm_base,
                matcher,
                context_lines,
                limit,
                &mut matches,
                &mut truncated,
            );
        }
        return Ok(FsSearchResult {
            path: norm_base.to_string(),
            query: query.to_string(),
            engine: "builtin".to_string(),
            matches,
            truncated,
        });
    }

    let mut visited = 0usize;
    let mut stack: Vec<(std::path::PathBuf, String)> =
        vec![(base_canon.to_path_buf(), String::new())];
    while let Some((dir, rel_dir)) = stack.pop() {
        if visited >= MAX_WALK_NODES || truncated {
            truncated = true;
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<(String, std::path::PathBuf)> = Vec::new();
        for item in rd {
            let Ok(entry) = item else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if is_hidden_or_sensitive_name(&name) {
                continue;
            }
            children.push((name, entry.path()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs = Vec::new();

        for (name, full) in children {
            visited += 1;
            if visited > MAX_WALK_NODES {
                truncated = true;
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let rel_under_base = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            if meta.is_dir() {
                if !dir_pruned_by_excludes(exclude_filters, &rel_under_base) {
                    subdirs.push((full, rel_under_base));
                }
                continue;
            }
            if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }
            if let Some((raw_glob, re)) = glob_filter
                && !matches_glob_rule(raw_glob, re, &rel_under_base)
            {
                continue;
            }
            if exclude_filters
                .iter()
                .any(|(raw, re)| matches_glob_rule(raw, re, &rel_under_base))
            {
                continue;
            }
            let Ok(canon) = full.canonicalize() else {
                continue;
            };
            if !canon.starts_with(root_canon) {
                continue;
            }
            let rel_under_root = if norm_base.is_empty() {
                rel_under_base
            } else {
                format!("{norm_base}/{rel_under_base}")
            };
            scan_file(
                &canon,
                &rel_under_root,
                matcher,
                context_lines,
                limit,
                &mut matches,
                &mut truncated,
            );
            if truncated {
                break;
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(FsSearchResult {
        path: norm_base.to_string(),
        query: query.to_string(),
        engine: "builtin".to_string(),
        matches,
        truncated,
    })
}

fn scan_file(
    path: &Path,
    rel_path: &str,
    matcher: &Regex,
    context_lines: usize,
    limit: usize,
    matches: &mut Vec<FsSearchMatch>,
    truncated: &mut bool,
) {
    let Ok(mut file) = File::open(path) else {
        return;
    };
    let mut bytes = Vec::new();
    if file
        .by_ref()
        .take(MAX_SEARCH_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return;
    }
    if bytes.len() as u64 > MAX_SEARCH_FILE_BYTES || bytes.contains(&0) {
        return;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return;
    };
    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(found) = matcher.find(line) {
            if matches.len() >= limit {
                *truncated = true;
                return;
            }
            let context_before = if context_lines > 0 {
                let start = idx.saturating_sub(context_lines);
                lines[start..idx]
                    .iter()
                    .map(|l| truncate_preview(l))
                    .collect()
            } else {
                Vec::new()
            };
            let context_after = if context_lines > 0 {
                let end = (idx + 1 + context_lines).min(lines.len());
                lines[(idx + 1)..end]
                    .iter()
                    .map(|l| truncate_preview(l))
                    .collect()
            } else {
                Vec::new()
            };
            matches.push(FsSearchMatch {
                path: rel_path.to_string(),
                line: (idx + 1) as u64,
                column: (found.start() + 1) as u64,
                text: truncate_preview(line),
                context_before,
                context_after,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_growing_prefixes_page_nested_files_without_gaps_or_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("a")).unwrap();
        let mut expected = vec!["a/a.txt".to_string()];
        expected.extend((1..=256).map(|n| format!("z{n:03}.txt")));
        for path in &expected {
            fs::write(root.join(path), "text").unwrap();
        }
        let mut actual = Vec::new();
        for offset in (0..=256).step_by(64) {
            let result = glob(
                &root,
                FsGlobParams {
                    pattern: "*.txt".into(),
                    path: None,
                    limit: Some((offset + 64) * 4),
                    include_hidden: false,
                },
            )
            .unwrap();
            assert_eq!(result.truncated, offset == 0);
            actual.extend(
                result
                    .matches
                    .into_iter()
                    .skip(offset)
                    .take(64)
                    .map(|m| m.path),
            );
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn search_prefixes_keep_path_and_line_order_with_or_without_context() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/a.txt"), "hit\nother\nhit\n").unwrap();
        fs::write(root.join("z.txt"), "hit\n").unwrap();
        let expected = [("a/a.txt", 1), ("a/a.txt", 3), ("z.txt", 1)];
        for context in [0, 1] {
            for limit in 1..=3 {
                let result = search(
                    &root,
                    FsSearchParams {
                        query: "hit".into(),
                        path: None,
                        regex: false,
                        case_sensitive: true,
                        glob: None,
                        exclude_globs: vec![],
                        context_lines: Some(context),
                        limit: Some(limit),
                    },
                )
                .unwrap();
                let actual: Vec<_> = result
                    .matches
                    .iter()
                    .map(|m| (m.path.as_str(), m.line))
                    .collect();
                assert_eq!(actual, expected[..limit]);
                assert_eq!(result.truncated, limit < expected.len());
            }
        }
    }

    #[test]
    fn glob_and_search_respect_confinement_and_builtin_fallback() {
        let root_tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root_tmp.path()).unwrap();

        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn needle_alpha() {}\n").unwrap();
        fs::write(root.join("src/nested/mod.rs"), "// NEEDLE_BETA here\n").unwrap();
        fs::write(root.join("src/bin.dat"), b"needle\0binary").unwrap();
        fs::write(root.join(".git/config"), "needle_git_ignored\n").unwrap();
        fs::write(outside.path().join("ext.rs"), "needle_outside\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("ext.rs"), root.join("src/esc.rs")).unwrap();

        let globbed = glob(
            &root,
            FsGlobParams {
                pattern: "**/*.rs".into(),
                path: None,
                limit: None,
                include_hidden: false,
            },
        )
        .unwrap();
        let paths: Vec<&str> = globbed.matches.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, vec!["src/lib.rs", "src/nested/mod.rs"]);

        fs::write(
            root.join(".env"),
            "API_KEY=needle_secret_env
",
        )
        .unwrap();
        fs::write(
            root.join("server.key"),
            "needle_private_key
",
        )
        .unwrap();

        let searched = search(
            &root,
            FsSearchParams {
                query: "needle".into(),
                path: None,
                regex: false,
                case_sensitive: false,
                glob: Some("*.rs".into()),
                exclude_globs: Vec::new(),
                context_lines: None,
                limit: None,
            },
        )
        .unwrap();
        assert_eq!(searched.matches.len(), 2);
        assert!(searched.matches.iter().all(|m| !m.path.contains(".git")));
        assert!(searched.matches.iter().all(|m| !m.path.contains("esc.rs")));

        // Explicitly exercise builtin fallback path too, including hidden/secret filtering & context.
        let re_all = build_search_regex("needle", false, false).unwrap();
        let builtin_all =
            search_builtin(&root, &root, "", "needle", &re_all, None, &[], 0, 50).unwrap();
        assert_eq!(builtin_all.engine, "builtin");
        assert!(
            builtin_all
                .matches
                .iter()
                .all(|m| !m.path.ends_with(".env") && !m.path.ends_with(".key")),
            "builtin search must exclude dotfiles and secret files: {:?}",
            builtin_all.matches
        );

        let re = build_search_regex("needle_beta", false, false).unwrap();
        let builtin =
            search_builtin(&root, &root, "", "needle_beta", &re, None, &[], 0, 50).unwrap();
        assert_eq!(builtin.engine, "builtin");
        assert_eq!(builtin.matches.len(), 1);
        assert_eq!(builtin.matches[0].path, "src/nested/mod.rs");

        // Glob limit=1 deterministically picks lexicographically earliest match.
        let limited = glob(
            &root,
            FsGlobParams {
                pattern: "**/*.rs".into(),
                path: None,
                limit: Some(1),
                include_hidden: false,
            },
        )
        .unwrap();
        assert!(limited.truncated);
        assert_eq!(limited.matches.len(), 1);
        assert_eq!(limited.matches[0].path, "src/lib.rs");
    }
}
