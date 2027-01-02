//! Paged, read-only Git evidence for model tools. Each call runs on the
//! repository host and retains no patch or index between calls.
use super::{
    Diff, Entry, FAILED, INVALID_PATH, Output, Repository, Window, diff_output, review, run,
    run_window, valid_path, worktree_patch,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

const PAGE_BYTES: usize = 32 * 1024;
const PAGE_FILES: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffQuery {
    pub base: Option<String>,
    pub head: Option<String>,
    pub path: Option<String>,
    pub group: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hunk: Option<usize>,
}

impl DiffQuery {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.path.as_deref().is_some_and(|path| !valid_path(path)) {
            return Err(INVALID_PATH);
        }
        if self
            .hunk
            .is_some_and(|n| n == 0 || self.path.is_none() || self.offset != 0)
        {
            return Err("invalid_range");
        }
        if let Some(group) = self.group.as_deref()
            && (self.base.is_some() || !matches!(group, "staged" | "unstaged" | "untracked"))
        {
            return Err("git_invalid_group");
        }
        if self.head.is_some() && self.base.is_none() {
            return Err("git_invalid_revision");
        }
        for revision in self.base.iter().chain(&self.head) {
            if revision.is_empty()
                || revision.len() > 1024
                || revision.starts_with('-')
                || revision.contains([':', '\0'])
                || revision.contains(char::is_whitespace)
            {
                return Err("git_invalid_revision");
            }
        }
        Ok(())
    }
}

impl Repository<'_> {
    fn resolve_commit(&self, revision: &str) -> Result<String, &'static str> {
        let output = run(
            self.git()
                .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
                .arg(format!("{revision}^{{commit}}")),
            true,
        )?;
        let id = std::str::from_utf8(&output.data)
            .map_err(|_| "git_invalid_revision")?
            .trim();
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("git_invalid_revision");
        }
        Ok(id.to_owned())
    }
}

/// With a path, offset counts UTF-8 bytes of the selected file's patch.
/// Without one it counts visible change entries, after group filtering.
pub fn query_diff(
    root: &Path,
    query: &DiffQuery,
    visible: impl Fn(&str) -> bool,
) -> Result<Value, &'static str> {
    query.validate()?;
    let path = query.path.as_deref();
    if path.is_some_and(|p| !visible(p)) {
        return Err(INVALID_PATH);
    }
    let repo = Repository::open(root)?;
    let window = Window {
        offset: query.offset,
        limit: PAGE_BYTES,
        hunk: query.hunk,
    };
    let group = query.group.as_deref();
    let mut data = json!({});
    let (mut files, truncated) = if let Some(base) = &query.base {
        let base = repo.resolve_commit(base)?;
        let head = repo.resolve_commit(query.head.as_deref().unwrap_or("HEAD"))?;
        data["base"] = json!(base);
        data["head"] = json!(head);
        if let Some(path) = path {
            let mut target = repo.patch_command(&base, &head, path, None);
            // Usually the destination alone looks like an addition. A file
            // renamed to its parent directory's name selects both paths, so
            // the single-path check rejects it until we supply the exact pair.
            if matches!(target, Ok((_, b'A' | b'D')) | Err(INVALID_PATH)) {
                let (changes, _) = repo.committed_files(&base, &head, false)?;
                let entry = changes
                    .into_iter()
                    .find(|e| e.path == path)
                    .ok_or(INVALID_PATH)?;
                if let Some(old) = entry.old_path {
                    if !visible(&old) {
                        return Err(INVALID_PATH);
                    }
                    target = repo.patch_command(&base, &head, path, Some(&old));
                    data["old_path"] = Value::String(old);
                }
            }
            let (mut cmd, _) = target?;
            let patch = diff_output(run_window(&mut cmd, false, window)?, "committed", path)?;
            return Ok(patch_page(data, patch, query.offset));
        }
        repo.committed_files(&base, &head, true)?
    } else if let Some(path) = path {
        let patch = worktree_patch(&repo, path, group, visible, Some(window))?;
        return Ok(patch_page(data, patch, query.offset));
    } else {
        let status = repo.status(".")?;
        (status.files, status.truncated)
    };
    files.retain(|f| {
        group.is_none_or(|g| g == f.group)
            && visible(&f.path)
            && f.old_path.as_deref().is_none_or(&visible)
    });
    if query.offset > files.len() {
        return Err("invalid_range");
    }
    if query.base.is_none() {
        review::worktree_stats(&repo, &mut files);
    }
    Ok(file_page(data, files, query.offset, truncated))
}

fn file_page(mut data: Value, files: Vec<Entry>, offset: usize, truncated: bool) -> Value {
    let count = files.len();
    let mut rows = Vec::new();
    let mut bytes = 0;
    for file in files.into_iter().skip(offset).take(PAGE_FILES) {
        let mut row = json!({"path":file.path, "status":file.status});
        if file.group != "committed" {
            row["group"] = Value::String(file.group);
        }
        if let Some(old) = file.old_path {
            row["old_path"] = Value::String(old);
        }
        if let Some(lines) = file.lines {
            row["lines"] = json!(lines);
        }
        bytes += row.to_string().len();
        if bytes > PAGE_BYTES {
            break;
        }
        rows.push(row);
    }
    let next = offset + rows.len();
    data["files"] = Value::Array(rows);
    data["truncated"] = json!(truncated || next < count);
    if next < count {
        data["next_offset"] = json!(next);
    }
    if truncated {
        data["list_truncated"] = Value::Bool(true);
    }
    data
}

#[derive(Debug)]
pub(super) struct Hunk {
    number: usize,
    offset: usize,
    next: bool,
}

/// The first hunk owns the file header, including binary and rename-only
/// patches. Discard preceding lines while reading Git's single stdout stream.
pub(super) fn read_hunk(source: impl Read, number: usize) -> Result<Output, &'static str> {
    let mut reader = BufReader::new(source);
    let mut hunk = Hunk {
        number,
        offset: 0,
        next: false,
    };
    let mut current = 0;
    let mut data = Vec::new();
    let truncated = loop {
        let start = data.len();
        // Always see enough to distinguish an @@ header at the page edge.
        let budget = (PAGE_BYTES + 1 - start).max(3);
        let n = reader
            .by_ref()
            .take(budget as u64)
            .read_until(b'\n', &mut data)
            .map_err(|_| FAILED)?;
        if n == 0 {
            if number > 1 && current < number {
                return Err("invalid_range");
            }
            break false;
        }
        if data[start..].starts_with(b"@@ ") {
            current += 1;
            if current > number {
                data.truncate(start);
                hunk.next = true;
                break true;
            }
        }
        if number > 1 && current < number {
            hunk.offset += n;
            if !data.ends_with(b"\n") {
                hunk.offset += reader.skip_until(b'\n').map_err(|_| FAILED)?;
            }
            data.clear();
        } else if data.len() > PAGE_BYTES {
            // The ordinary byte cursor resumes even inside a single long line.
            data.truncate(PAGE_BYTES);
            break true;
        }
    };
    Ok(Output {
        data,
        truncated,
        hunk: Some(hunk),
    })
}

fn patch_page(mut data: Value, mut diff: Diff, offset: usize) -> Value {
    data["path"] = Value::String(diff.path);
    if diff.group != "committed" {
        data["group"] = Value::String(diff.group);
    }
    if let Some(old) = diff.old_path {
        data["old_path"] = Value::String(old);
    }
    let offset = if let Some(hunk) = diff.hunk {
        data["hunk"] = json!(hunk.number);
        if hunk.next {
            data["next_hunk"] = json!(hunk.number + 1);
        }
        hunk.offset
    } else {
        offset
    };
    data["offset"] = json!(offset);
    data["binary"] = json!(diff.binary);
    data["truncated"] = json!(diff.truncated);
    if diff.truncated {
        if let Some(last) = diff.patch.rfind('\n')
            && last >= PAGE_BYTES / 2
        {
            diff.patch.truncate(last + 1);
        }
        data["next_offset"] = json!(offset + diff.patch.len());
    }
    data["patch"] = Value::String(diff.patch);
    data
}

#[cfg(test)]
#[test]
fn hunk_headers_at_the_byte_limit_and_after_oversized_lines() {
    let mut first = String::from("diff --git a/a b/a\n@@ -1 +1 @@\n+");
    first.push_str(&"a".repeat(PAGE_BYTES - first.len() - 1));
    first.push('\n');
    let second = format!("@@ -12 +12 @@\n+{}\n", "b".repeat(PAGE_BYTES * 2));
    let third = "@@ -42 +42 @@\n+tail";
    let raw = format!("{first}{second}{third}");
    let page = read_hunk(raw.as_bytes(), 1).unwrap();
    assert_eq!(page.data, first.as_bytes());
    assert!(page.truncated && page.hunk.unwrap().next);
    let page = read_hunk(raw.as_bytes(), 2).unwrap();
    assert_eq!(page.data, &second.as_bytes()[..PAGE_BYTES]);
    assert!(page.truncated && !page.hunk.unwrap().next);
    let page = read_hunk(raw.as_bytes(), 3).unwrap();
    assert_eq!(page.hunk.unwrap().offset, first.len() + second.len());
    assert_eq!(page.data, third.as_bytes());
    assert!(!page.truncated);
}
