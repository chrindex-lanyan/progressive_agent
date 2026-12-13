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
const MAX_GLOB_LIMIT: usize = 500;
const DEFAULT_SEARCH_LIMIT: usize = 200;
const MAX_SEARCH_LIMIT: usize = 500;
const MAX_WALK_NODES: usize = 20_000;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINE_PREVIEW_CHARS: usize = 512;
const MAX_RG_STDOUT_BYTES: usize = 2 * 1024 * 1024;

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
                if matches.len() >= limit {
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

    matches.sort_by(|a, b| a.path.cmp(&b.path));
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

    // Pre-validate regex & glob upfront so both engines fail identically on bad input.
    let matcher = build_search_regex(&params.query, params.regex, params.case_sensitive)?;
    let glob_filter = match params.glob.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some((raw.trim().to_string(), compile_glob(raw)?)),
        _ => None,
    };

    if let Some(rg_res) = try_rg_search(
        root_canon,
        &base_canon,
        &norm,
        &params,
        glob_filter.as_ref().map(|(raw, _)| raw.as_str()),
        limit,
    )? {
        return Ok(rg_res);
    }

    search_builtin(
        root_canon,
        &base_canon,
        &norm,
        &params.query,
        &matcher,
        glob_filter.as_ref().map(|(raw, re)| (raw.as_str(), re)),
        limit,
    )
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
        .size_limit(2 * 1024 * 1024)
        .build()
        .map_err(|_| RpcError::invalid_params("invalid search regular expression"))
}

fn try_rg_search(
    root_canon: &Path,
    base_canon: &Path,
    norm_base: &str,
    params: &FsSearchParams,
    glob_raw: Option<&str>,
    limit: usize,
) -> Result<Option<FsSearchResult>, RpcError> {
    if let Some(g) = glob_raw
        && (g.starts_with('-') || g.contains('\0') || g.contains(".."))
    {
        return Err(RpcError::invalid_params("invalid search glob filter"));
    }

    let mut cmd = Command::new("rg");
    cmd.arg("--json")
        .arg("--no-follow")
        .arg("--color")
        .arg("never")
        .arg("--max-filesize")
        .arg("2M")
        .arg("--glob")
        .arg("!.git/**");
    if !params.regex {
        cmd.arg("--fixed-strings");
    }
    if !params.case_sensitive {
        cmd.arg("--ignore-case");
    }
    if let Some(g) = glob_raw {
        cmd.arg("--glob").arg(g);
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

pub(crate) fn search_builtin(
    root_canon: &Path,
    base_canon: &Path,
    norm_base: &str,
    query: &str,
    matcher: &Regex,
    glob_filter: Option<(&str, &Regex)>,
    limit: usize,
) -> Result<FsSearchResult, RpcError> {
    let mut matches = Vec::new();
    let mut truncated = false;

    if base_canon.is_file() {
        scan_file(
            base_canon,
            norm_base,
            matcher,
            limit,
            &mut matches,
            &mut truncated,
        );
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
            if name.is_empty() || name == "." || name == ".." || name == ".git" {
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
                subdirs.push((full, rel_under_base));
                continue;
            }
            if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }
            if let Some((raw_glob, re)) = glob_filter {
                let matched_glob = if !raw_glob.contains('/') {
                    re.is_match(&name) || re.is_match(&rel_under_base)
                } else {
                    re.is_match(&rel_under_base)
                };
                if !matched_glob {
                    continue;
                }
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
    for (idx, line) in text.lines().enumerate() {
        if let Some(found) = matcher.find(line) {
            if matches.len() >= limit {
                *truncated = true;
                return;
            }
            matches.push(FsSearchMatch {
                path: rel_path.to_string(),
                line: (idx + 1) as u64,
                column: (found.start() + 1) as u64,
                text: truncate_preview(line),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let searched = search(
            &root,
            FsSearchParams {
                query: "needle".into(),
                path: None,
                regex: false,
                case_sensitive: false,
                glob: Some("*.rs".into()),
                limit: None,
            },
        )
        .unwrap();
        assert_eq!(searched.matches.len(), 2);
        assert!(searched.matches.iter().all(|m| !m.path.contains(".git")));
        assert!(searched.matches.iter().all(|m| !m.path.contains("esc.rs")));

        // Explicitly exercise builtin fallback path too.
        let re = build_search_regex("needle_beta", false, false).unwrap();
        let builtin = search_builtin(&root, &root, "", "needle_beta", &re, None, 50).unwrap();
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
