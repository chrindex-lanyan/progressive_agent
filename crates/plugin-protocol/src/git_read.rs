//! Read-only Git views shared by the desktop host and Linux SSH helper.
//! Callers apply their workspace's protected-path checks before returning data.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
mod query;
mod review;
pub use query::{DiffQuery, query_diff};
pub use review::{Review, ReviewParams, review};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

// Leave room for JSON escaping and the RPC envelope on the helper channel.
const OUTPUT_LIMIT: usize = 128 * 1024;
const FILE_LIMIT: usize = 1000;
const FAILED: &str = "git_failed";
const INVALID_PATH: &str = "git_invalid_path";

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub branch: String,
    pub files: Vec<Entry>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_token: Option<String>,
    #[serde(skip)]
    pub(crate) head: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    pub group: String,
    pub path: String,
    pub status: String,
    pub old_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Lines>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Lines {
    pub added: u64,
    pub removed: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffParams {
    pub path: String,
    pub group: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Diff {
    pub group: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub patch: String,
    pub binary: bool,
    pub truncated: bool,
    #[serde(skip)]
    hunk: Option<query::Hunk>,
}

pub(crate) struct Output {
    pub(crate) data: Vec<u8>,
    pub(crate) truncated: bool,
    hunk: Option<query::Hunk>,
}

#[derive(Clone, Copy)]
struct Window {
    offset: usize,
    limit: usize,
    hunk: Option<usize>,
}

const PREVIEW: Window = Window {
    offset: 0,
    limit: OUTPUT_LIMIT,
    hunk: None,
};

impl Window {
    // Keep both the skip and read inside the command's existing timeout.
    // Earlier patch pages pass through the pipe without accumulating in memory.
    fn read(self, mut source: impl Read) -> Result<Output, &'static str> {
        if let Some(hunk) = self.hunk {
            return query::read_hunk(source, hunk);
        }
        let skip = self.offset as u64;
        if skip > 0
            && io::copy(&mut source.by_ref().take(skip), &mut io::sink()).map_err(|_| FAILED)?
                < skip
        {
            return Err("invalid_range");
        }
        let mut data = Vec::new();
        source
            .take((self.limit + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|_| FAILED)?;
        let truncated = data.len() > self.limit;
        data.truncate(self.limit);
        Ok(Output {
            data,
            truncated,
            hunk: None,
        })
    }
}

pub(crate) fn run(cmd: &mut Command, allow_one: bool) -> Result<Output, &'static str> {
    run_window(cmd, allow_one, PREVIEW)
}

fn run_window(cmd: &mut Command, allow_one: bool, window: Window) -> Result<Output, &'static str> {
    let mut child = cmd.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => "git_unavailable",
        _ => FAILED,
    })?;
    let stdout = child.stdout.take().ok_or(FAILED)?;
    let (send, recv) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(window.read(stdout));
    });
    let result = recv.recv_timeout(Duration::from_secs(5));
    if !matches!(&result, Ok(Ok(output)) if !output.truncated) {
        let _ = child.kill();
    }
    let exit = child.wait().map_err(|_| FAILED)?;
    let output = result.map_err(|_| "git_timeout")??;
    if !(output.truncated || exit.success() || allow_one && exit.code() == Some(1)) {
        return Err(FAILED);
    }
    Ok(output)
}

fn command(executable: &Path, root: &Path) -> Command {
    let mut cmd = Command::new(executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    // Never inherit the launching shell's repository, index, or pathspec mode.
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(key);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("LC_ALL", "C")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(root)
        .args([
            "--git-dir=.git",
            "--work-tree=.",
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.bigFileThreshold=4m",
        ]);
    cmd
}

pub(crate) struct Repository<'a> {
    pub(crate) root: &'a Path,
    executable: PathBuf,
    overrides: Vec<String>,
}

impl<'a> Repository<'a> {
    pub(crate) fn open(root: &'a Path) -> Result<Self, &'static str> {
        // Do not discover a parent repository or follow a linked worktree.
        let git = root.join(".git");
        if !fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir() && !is_link(&m))
            || !git.join("HEAD").is_file()
            || git.join("commondir").exists()
        {
            return Err("git_not_repository");
        }
        // Never resolve Git from the workspace, even with "." on PATH.
        let canonical = root.canonicalize().map_err(|_| FAILED)?;
        let executable = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| {
                dir.join(if cfg!(windows) { "git.exe" } else { "git" })
                    .canonicalize()
                    .ok()
            })
            .find(|file| file.is_file() && !file.starts_with(&canonical))
            .ok_or("git_unavailable")?;
        // Even status may invoke a clean/process filter. Override configured
        // drivers without suppressing regular Git settings such as autocrlf.
        let keys = run(
            command(&executable, root).args([
                "config",
                "--includes",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process|required)$",
            ]),
            true,
        )?;
        if keys.truncated {
            return Err(FAILED);
        }
        let overrides = std::str::from_utf8(&keys.data)
            .map_err(|_| FAILED)?
            .split_terminator('\0')
            .map(|key| {
                if key.contains('=') {
                    return Err(FAILED);
                }
                let value = if key.ends_with(".required") {
                    "false"
                } else {
                    ""
                };
                Ok(format!("{key}={value}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            root,
            executable,
            overrides,
        })
    }

    pub(crate) fn git(&self) -> Command {
        let mut cmd = command(&self.executable, self.root);
        cmd.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
        ]);
        for option in &self.overrides {
            cmd.arg("-c").arg(option);
        }
        cmd
    }

    pub(crate) fn hooks_path(&self) -> Result<PathBuf, &'static str> {
        let out = run(
            command(&self.executable, self.root).args(["rev-parse", "--git-path", "hooks"]),
            false,
        )?;
        let path = std::str::from_utf8(&out.data)
            .map_err(|_| FAILED)?
            .trim_end_matches(['\r', '\n']);
        Ok(self.root.join(path))
    }

    pub(crate) fn status(&self, path: &str) -> Result<Status, &'static str> {
        self.status_for(&[path], true)
    }

    fn status_for(&self, paths: &[&str], untracked: bool) -> Result<Status, &'static str> {
        let output = run(
            self.git()
                .args([
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "-z",
                    "--no-ahead-behind",
                    if untracked {
                        "--untracked-files=all"
                    } else {
                        "--untracked-files=no"
                    },
                    "--find-renames",
                    "--ignore-submodules=all",
                    "--",
                ])
                .args(paths),
            false,
        )?;
        parse_status(output)
    }
}

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

pub(crate) fn valid_path(path: &str) -> bool {
    path.len() <= 1024
        && path.trim() == path
        && !path.contains(['\0', '\\'])
        && !path
            .split('/')
            .any(|p| matches!(p, "" | "." | "..") || p.eq_ignore_ascii_case(".git"))
        && Path::new(path)
            .components()
            .all(|p| matches!(p, std::path::Component::Normal(_)))
}

// Normalize renames to delete + add. Porcelain and diff-tree may detect
// different renames, but must agree on every staged path, mode and blob.
#[derive(Default)]
pub(crate) struct IndexChanges(BTreeMap<String, String>);

impl IndexChanges {
    pub(crate) fn deleted(&mut self, path: &str) {
        self.0.insert(path.into(), String::new());
    }

    pub(crate) fn record(&mut self, path: &str, mode: &str, oid: &str) {
        if mode == "000000" {
            self.deleted(path);
        } else {
            self.0.insert(path.into(), format!("{mode} {oid}"));
        }
    }

    pub(crate) fn token(self, branch: &str, head: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(branch);
        hash.update([0]);
        hash.update(head);
        hash.update([0]);
        for (path, entry) in self.0 {
            hash.update(path);
            hash.update([0]);
            hash.update(entry);
            hash.update([0]);
        }
        format!("{:x}", hash.finalize())
    }
}

fn parse_status(output: Output) -> Result<Status, &'static str> {
    let mut status = Status {
        branch: String::new(),
        files: Vec::new(),
        truncated: output.truncated,
        head: String::new(),
        index_token: None,
    };
    let mut index = IndexChanges::default();
    let mut records = output.data.split(|b| *b == 0);
    // Drop the final empty field, or a partial record at the byte limit.
    records.next_back();
    while let Some(record) = records.next() {
        // A v2 rename is followed by a separate NUL-delimited source path.
        let old = if record.starts_with(b"2 ") {
            let Some(old) = records.next() else { break };
            Some(old)
        } else {
            None
        };
        let (Ok(line), Ok(old_path)) = (
            std::str::from_utf8(record),
            old.map(std::str::from_utf8).transpose(),
        ) else {
            status.truncated = true;
            continue;
        };
        if let Some(value) = line.strip_prefix("# branch.oid ") {
            status.head = value.into();
            continue;
        }
        if let Some(value) = line.strip_prefix("# branch.head ") {
            status.branch = if value == "(detached)" {
                status.head.chars().take(8).collect()
            } else {
                value.into()
            };
            continue;
        }
        let (x, y, path) = if let Some(path) = line.strip_prefix("? ") {
            (b'?', b'.', path)
        } else {
            let fields = match line.as_bytes().first() {
                Some(b'1') => 9,
                Some(b'2') => 10,
                Some(b'u') => 11,
                _ => continue,
            };
            let path = line.splitn(fields, ' ').nth(fields - 1).ok_or(FAILED)?;
            if fields == 11 {
                (b'.', b'U', path)
            } else {
                (
                    *record.get(2).ok_or(FAILED)?,
                    *record.get(3).ok_or(FAILED)?,
                    path,
                )
            }
        };
        if !valid_path(path) || old_path.is_some_and(|old| !valid_path(old)) {
            status.truncated = true;
            continue;
        }
        // Porcelain v2 columns mI and hI describe the index, independently
        // of further edits in the working tree.
        if !matches!(x, b'.' | b'?') {
            let mut columns = line.split(' ');
            let mode = columns.nth(4).ok_or(FAILED)?;
            let object = columns.nth(2).ok_or(FAILED)?;
            index.record(path, mode, object);
            if x == b'R' {
                index.deleted(old_path.ok_or(FAILED)?);
            }
        }
        let first_group = if x == b'?' { "untracked" } else { "staged" };
        for (group, code) in [(first_group, x), ("unstaged", y)] {
            if code == b'.' {
                continue;
            }
            if status.files.len() >= FILE_LIMIT {
                status.truncated = true;
                return Ok(status);
            }
            status.files.push(Entry {
                lines: None,
                group: group.into(),
                path: path.into(),
                status: char::from(code).into(),
                old_path: old_path
                    .filter(|_| matches!(code, b'R' | b'C'))
                    .map(str::to_owned),
            });
        }
    }
    if !status.truncated && !status.head.is_empty() && !status.files.iter().any(|f| f.status == "U")
    {
        status.index_token = Some(index.token(&status.branch, &status.head));
    }
    Ok(status)
}

pub fn status(root: &Path) -> Result<Status, &'static str> {
    let repo = Repository::open(root)?;
    let mut status = repo.status(".")?;
    review::worktree_stats(&repo, &mut status.files);
    Ok(status)
}

pub fn diff(root: &Path, path: &str, group: &str) -> Result<Diff, &'static str> {
    diff_with_rename_check(root, path, group, |_| true)
}

/// The caller has checked the requested path. Check any rename source
/// discovered by Git against the same workspace policy before reading it.
pub fn diff_with_rename_check(
    root: &Path,
    path: &str,
    group: &str,
    source_visible: impl Fn(&str) -> bool,
) -> Result<Diff, &'static str> {
    if !matches!(group, "staged" | "unstaged" | "untracked") {
        return Err("git_invalid_group");
    }
    if !valid_path(path) {
        return Err(INVALID_PATH);
    }
    worktree_patch(
        &Repository::open(root)?,
        path,
        Some(group),
        source_visible,
        None,
    )
}

fn worktree_patch(
    repo: &Repository<'_>,
    path: &str,
    group: Option<&str>,
    source_visible: impl Fn(&str) -> bool,
    model_page: Option<Window>,
) -> Result<Diff, &'static str> {
    let mut target = repo.root.to_path_buf();
    let mut oversized = false;
    for part in path.split('/') {
        target.push(part);
        match fs::symlink_metadata(&target) {
            Ok(meta) if is_link(&meta) => return Err(INVALID_PATH),
            Ok(meta) => oversized = meta.is_file() && meta.len() > 4 * 1024 * 1024,
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err(INVALID_PATH),
        }
    }
    // A literal path may still match a directory. Require the exact entry,
    // including for deleted files and newly ignored untracked paths.
    let list = repo.status(path)?;
    let mut selected = list
        .files
        .iter()
        .filter(|f| group.is_none_or(|g| f.group == g));
    let entry = selected.next().ok_or(INVALID_PATH)?;
    if list.truncated || entry.path != path {
        return Err(INVALID_PATH);
    }
    if selected.next().is_some() {
        return Err(if group.is_none() {
            "git_group_required"
        } else {
            INVALID_PATH
        });
    }
    let group = entry.group.as_str();
    // A staged patch reads the index, even when the group was inferred.
    if group != "staged" && oversized {
        return Err("git_file_too_large");
    }
    // A single-path query makes Git report the destination of a rename as
    // an addition. Resolve its source on the Git host, never from user input.
    let old_path = if group == "staged"
        && (entry.status == "A" || model_page.is_some() && entry.status == "D")
    {
        let tracked = repo
            .status_for(&["."], false)?
            .files
            .into_iter()
            .find(|f| f.group == group && f.path == path);
        // If the name is absent (a rename source or a capped list), the
        // model cannot establish that both names are visible.
        if model_page.is_some() && tracked.is_none() {
            return Err(INVALID_PATH);
        }
        tracked.filter(|f| f.status == "R").and_then(|f| f.old_path)
    } else {
        entry.old_path.clone()
    };
    if let Some(old) = old_path.as_deref() {
        if !source_visible(old) {
            return Err(INVALID_PATH);
        }
        // Check the pair together: neither side may select another change.
        let pair = repo.status_for(&[old, path], false)?;
        let mut selected = pair.files.iter().filter(|f| f.group == group);
        if pair.truncated
            || selected
                .next()
                .is_none_or(|f| f.path != path || f.old_path != old_path)
            || selected.next().is_some()
        {
            return Err(INVALID_PATH);
        }
    }
    let mut cmd = repo.git();
    // The patch reader counts context lines by their leading space.
    cmd.args(["-c", "diff.suppressBlankEmpty=false", "diff"]);
    if group == "staged" {
        cmd.arg("--cached");
    } else if group == "untracked" {
        cmd.arg("--no-index");
    }
    cmd.args([
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        if old_path.is_some() {
            "--find-renames"
        } else {
            "--no-renames"
        },
        "--ignore-submodules=all",
        "-U3",
        "--",
    ]);
    if group == "untracked" {
        cmd.arg("/dev/null");
    }
    let output = run_window(
        cmd.args(old_path.as_deref()).arg(path),
        group == "untracked",
        model_page.unwrap_or(PREVIEW),
    )?;
    let mut result = diff_output(output, group, path)?;
    result.old_path = old_path;
    Ok(result)
}

fn diff_output(output: Output, group: &str, path: &str) -> Result<Diff, &'static str> {
    let patch = patch_text(output.data, output.truncated)?;
    let binary = patch.lines().any(|line| line.starts_with("Binary files "));
    Ok(Diff {
        group: group.into(),
        path: path.into(),
        old_path: None,
        patch,
        binary,
        truncated: output.truncated,
        hunk: output.hunk,
    })
}

fn patch_text(data: Vec<u8>, truncated: bool) -> Result<String, &'static str> {
    String::from_utf8(data).or_else(|error| {
        // The byte cap may split the very last UTF-8 character.
        let utf8 = error.utf8_error();
        if !truncated || utf8.error_len().is_some() {
            return Err("git_unsupported_encoding");
        }
        let mut prefix = error.into_bytes();
        prefix.truncate(utf8.valid_up_to());
        String::from_utf8(prefix).map_err(|_| "git_unsupported_encoding")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn git(root: &Path, args: &[&str]) {
        // Use the same repository/environment isolation when this suite is
        // launched by a Git hook that exported its own GIT_DIR and index.
        let output = command(Path::new("git"), root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=PA Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        git(tmp.path(), &["init", "--initial-branch=main"]);
        tmp
    }

    fn model_diff(root: &Path, request: Value) -> Result<Value, &'static str> {
        query_diff(root, &serde_json::from_value(request).unwrap(), |path| {
            !path.starts_with("hidden")
        })
    }

    #[test]
    fn model_diff_paginates_filtered_files_and_requires_an_unambiguous_group() {
        let tmp = fixture();
        let root = tmp.path();
        fs::write(root.join("hidden"), "private").unwrap();
        for i in 0..101 {
            fs::write(root.join(format!("sample-{i:03}")), "new").unwrap();
        }
        let first = model_diff(root, json!({})).unwrap();
        assert_eq!(first["files"].as_array().unwrap().len(), 100);
        assert_eq!(first["files"][0]["path"], "sample-000");
        assert_eq!(first["next_offset"], 100);
        assert!(!first.to_string().contains("hidden"));
        let last = model_diff(root, json!({"offset":first["next_offset"]})).unwrap();
        assert_eq!(
            last["files"],
            json!([{"path":"sample-100","status":"?","group":"untracked"}])
        );
        assert!(last["next_offset"].is_null());
        assert_eq!(last["truncated"], false);
        for path in ["hidden", "..", ".git/config", "missing"] {
            assert_eq!(
                model_diff(root, json!({"path":path})).unwrap_err(),
                INVALID_PATH
            );
        }
        git(root, &["add", "sample-100"]);
        fs::write(root.join("sample-100"), "worktree\n").unwrap();
        let before = fs::read(root.join(".git/index")).unwrap();
        assert_eq!(
            model_diff(root, json!({"path":"sample-100"})).unwrap_err(),
            "git_group_required"
        );
        for (group, expected) in [("staged", "+new"), ("unstaged", "+worktree")] {
            let entries = model_diff(root, json!({"group":group})).unwrap();
            assert_eq!(entries["files"].as_array().unwrap().len(), 1);
            assert_eq!(entries["files"][0]["lines"]["added"], 1);
            let patch = model_diff(root, json!({"path":"sample-100","group":group})).unwrap();
            assert!(patch["patch"].as_str().unwrap().contains(expected));
        }
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
    }

    #[test]
    fn model_diff_infers_staged_before_checking_the_worktree_size_limit() {
        let tmp = fixture();
        let root = tmp.path();
        fs::File::create(root.join("large.bin"))
            .unwrap()
            .set_len(4 * 1024 * 1024 + 1)
            .unwrap();
        git(root, &["add", "large.bin"]);
        let explicit = model_diff(root, json!({"path":"large.bin","group":"staged"})).unwrap();
        assert_eq!(explicit["binary"], true);
        assert_eq!(
            model_diff(root, json!({"path":"large.bin"})).unwrap(),
            explicit
        );
        fs::File::options()
            .write(true)
            .open(root.join("large.bin"))
            .unwrap()
            .set_len(4 * 1024 * 1024 + 2)
            .unwrap();
        assert_eq!(
            model_diff(root, json!({"path":"large.bin"})).unwrap_err(),
            "git_group_required"
        );
        assert_eq!(
            model_diff(root, json!({"path":"large.bin","group":"unstaged"})).unwrap_err(),
            "git_file_too_large"
        );
    }

    #[test]
    fn model_diff_reads_a_rename_to_the_former_directory_name() {
        let tmp = fixture();
        let root = tmp.path();
        fs::create_dir(root.join("item")).unwrap();
        fs::write(root.join("item/source"), "unchanged\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "before"]);
        fs::rename(root.join("item"), root.join("former")).unwrap();
        fs::rename(root.join("former/source"), root.join("item")).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-m", "after"]);
        let args = json!({"base":"HEAD~1","path":"item"});
        let patch = model_diff(root, args.clone()).unwrap();
        assert_eq!(patch["old_path"], "item/source");
        assert!(patch["patch"].as_str().unwrap().contains("rename to item"));
        let request = serde_json::from_value(args).unwrap();
        assert_eq!(
            query_diff(root, &request, |path| path != "item/source").unwrap_err(),
            INVALID_PATH
        );
    }

    #[test]
    fn model_diff_uses_exact_commits_and_filters_both_rename_paths() {
        let tmp = fixture();
        let root = tmp.path();
        fs::write(root.join("hidden"), "private\n").unwrap();
        fs::write(root.join("was-public"), "moved to private\n").unwrap();
        fs::write(root.join("first"), "move and keep\n").unwrap();
        fs::write(root.join("deleted"), "delete this\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        git(root, &["tag", "release"]);
        git(root, &["mv", "hidden", "renamed"]);
        git(root, &["mv", "was-public", "hidden-target"]);
        git(root, &["mv", "first", "second"]);
        git(root, &["rm", "deleted"]);
        let staged = model_diff(root, json!({"group":"staged"})).unwrap();
        assert_eq!(staged["files"].as_array().unwrap().len(), 2);
        assert_eq!(
            model_diff(root, json!({"path":"second"})).unwrap()["old_path"],
            "first"
        );
        for path in ["renamed", "was-public"] {
            assert_eq!(
                model_diff(root, json!({"path":path})).unwrap_err(),
                INVALID_PATH
            );
        }
        fs::write(root.join("binary"), [0, 1, 2]).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "changes"]);
        let list = model_diff(root, json!({"base":"release"})).unwrap();
        assert_eq!(list["files"].as_array().unwrap().len(), 3);
        assert!(!list.to_string().contains("renamed"));
        assert!(!list.to_string().contains("hidden"));
        let base = &list["base"].as_str().unwrap()[..8];
        git(root, &["rm", "second"]);
        git(root, &["commit", "-m", "advance"]);
        let read =
            |path: &str| model_diff(root, json!({"base":base,"head":list["head"],"path":path}));
        assert_eq!(read("renamed").unwrap_err(), INVALID_PATH);
        assert_eq!(read("was-public").unwrap_err(), INVALID_PATH);
        let moved = read("second").unwrap();
        assert_eq!(moved["base"], list["base"]);
        assert_eq!(moved["old_path"], "first");
        assert!(
            moved["patch"]
                .as_str()
                .unwrap()
                .contains("rename from first")
        );
        assert!(
            read("deleted").unwrap()["patch"]
                .as_str()
                .unwrap()
                .contains("-delete this")
        );
        assert_eq!(read("binary").unwrap()["binary"], true);
        let select = |path| {
            model_diff(
                root,
                json!({"path":path,"base":base,"head":list["head"],"hunk":1}),
            )
        };
        assert_eq!(select("renamed").unwrap_err(), INVALID_PATH);
        assert_eq!(select("second").unwrap()["patch"], moved["patch"]);
        assert_eq!(select("binary").unwrap()["binary"], true);
        for bad in [
            json!({"head":"HEAD"}),
            json!({"base":"--help"}),
            json!({"base":"no-such-ref"}),
        ] {
            assert_eq!(model_diff(root, bad).unwrap_err(), "git_invalid_revision");
        }
        assert_eq!(
            model_diff(root, json!({"base":"release","group":"staged"})).unwrap_err(),
            "git_invalid_group"
        );
    }

    #[test]
    fn model_diff_hunks_round_trip_worktree_and_commit_patches() {
        let tmp = fixture();
        let root = tmp.path();
        let path = "sample.txt";
        let original = (0..60).map(|n| format!("line {n}\n")).collect::<String>();
        fs::write(root.join(path), &original).unwrap();
        git(root, &["add", path]);
        git(root, &["commit", "-m", "original"]);
        let changed = original
            .replace("line 4\n", "@@ looks like a header\n")
            .replace("line 24\n", "中间\n")
            .replace("line 44\n", "last change\n");
        fs::write(root.join(path), changed).unwrap();

        for committed in [false, true] {
            let mut args = json!({"path":path});
            if committed {
                git(root, &["add", path]);
                git(root, &["commit", "-m", "three hunks"]);
                args["base"] = json!("HEAD~1");
            }
            let ordinary = model_diff(root, args.clone()).unwrap();
            assert!(ordinary.get("hunk").is_none());
            let mut full = String::new();
            for i in 1..=3 {
                args["hunk"] = json!(i);
                let page = model_diff(root, args.clone()).unwrap();
                assert_eq!(page["hunk"], i);
                assert_eq!(page["offset"], full.len());
                let part = page["patch"].as_str().unwrap();
                assert_eq!(part.starts_with("diff --git "), i == 1);
                assert_eq!(
                    part.lines().filter(|line| line.starts_with("@@ ")).count(),
                    1
                );
                full.push_str(part);
                assert_eq!(page["truncated"], i < 3);
                if i < 3 {
                    assert_eq!(page["next_hunk"], i + 1);
                    assert_eq!(page["next_offset"], full.len());
                } else {
                    assert!(page.get("next_hunk").is_none() && page.get("next_offset").is_none());
                }
            }
            assert_eq!(full, ordinary["patch"].as_str().unwrap());
            args["hunk"] = json!(4);
            assert_eq!(model_diff(root, args).unwrap_err(), "invalid_range");
        }
    }

    #[test]
    fn model_diff_reassembles_utf8_patches_larger_than_the_ui_preview() {
        let tmp = fixture();
        let root = tmp.path();
        git(root, &["commit", "--allow-empty", "-m", "start"]);
        let path = "large.txt";
        fs::write(root.join(path), format!("{}\nlast\n", "大".repeat(46_000))).unwrap();
        let first = model_diff(root, json!({"path":path})).unwrap();
        assert_eq!(first["group"], "untracked");
        assert_eq!(first["truncated"], true);
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "big"]);
        let original = command(Path::new("git"), root)
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD~1",
                "HEAD",
                "--",
                path,
            ])
            .output()
            .unwrap()
            .stdout;
        assert!(original.len() > OUTPUT_LIMIT);
        let mut found = String::new();
        loop {
            let mut args = json!({"base":"HEAD~1","path":path});
            if found.is_empty() {
                args["hunk"] = json!(1);
            } else {
                args["offset"] = json!(found.len());
            }
            let page = model_diff(root, args).unwrap();
            assert!(page.get("next_hunk").is_none());
            let fragment = page["patch"].as_str().unwrap();
            assert!(!fragment.is_empty() && fragment.len() <= 32 * 1024);
            found.push_str(fragment);
            if page["truncated"] == false {
                assert!(page["next_offset"].is_null());
                break;
            }
            assert_eq!(page["next_offset"], found.len());
        }
        assert_eq!(found.as_bytes(), original);
        assert_eq!(
            model_diff(
                root,
                json!({"base":"HEAD~1","path":path,"offset":found.len()+1})
            )
            .unwrap_err(),
            "invalid_range"
        );
    }

    #[test]
    fn preserves_blank_context_and_rejects_lossy_patches() {
        let tmp = fixture();
        let root = tmp.path();
        git(root, &["config", "diff.suppressBlankEmpty", "true"]);
        fs::write(root.join("a"), "one\n\nbefore\n").unwrap();
        git(root, &["add", "a"]);
        fs::write(root.join("a"), "one\n\nafter\n").unwrap();
        let patch = diff(root, "a", "unstaged").unwrap().patch;
        assert!(patch.contains(" one\n \n-before\n+after"));
        fs::write(root.join("gbk"), [0xd6, 0xd0, 0xce, 0xc4]).unwrap();
        assert_eq!(
            diff(root, "gbk", "untracked").unwrap_err(),
            "git_unsupported_encoding"
        );
        let partial = vec![b'+', 0xe4, 0xb8];
        assert!(patch_text(partial.clone(), false).is_err());
        assert_eq!(patch_text(partial, true).unwrap(), "+");
        assert!(patch_text(vec![0xff, b'x'], true).is_err());
    }

    #[test]
    fn separates_index_and_worktree_without_refreshing_index() {
        let tmp = fixture();
        let root = tmp.path().canonicalize().unwrap();
        assert_eq!(status(&root).unwrap().branch, "main");
        let path = "目录/单 文件[1].txt";
        fs::create_dir(root.join("目录")).unwrap();
        fs::write(root.join(path), "first\n").unwrap();
        git(&root, &["add", "."]);
        assert!(
            diff(&root, path, "staged")
                .unwrap()
                .patch
                .contains("+first")
        );
        git(&root, &["commit", "-m", "fixture"]);
        fs::write(root.join(path), "index\n").unwrap();
        git(&root, &["add", "."]);
        fs::write(root.join(path), "current\n").unwrap();
        let before = fs::read(root.join(".git/index")).unwrap();
        let list = status(&root).unwrap();
        assert!(!list.truncated);
        assert_eq!(list.files.len(), 2);
        assert!(list.files.iter().all(|f| f.lines
            == Some(Lines {
                added: 1,
                removed: 1
            })));
        assert!(list.files.iter().all(|f| f.status == "M" && f.path == path));
        let cached = diff(&root, path, "staged").unwrap();
        assert!(cached.patch.contains("-first") && cached.patch.contains("+index"));
        let worktree = diff(&root, path, "unstaged").unwrap();
        assert!(worktree.patch.contains("-index") && worktree.patch.contains("+current"));
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
        fs::remove_file(root.join(path)).unwrap();
        assert!(
            diff(&root, path, "unstaged")
                .unwrap()
                .patch
                .contains("-index")
        );
    }

    #[test]
    fn staged_rename_shows_the_edit_instead_of_an_entire_new_file() {
        let tmp = fixture();
        let root = tmp.path();
        let original = "unchanged text\n".repeat(14000) + "old ending\n";
        fs::write(root.join("before"), &original).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        git(root, &["mv", "before", "after"]);
        fs::write(
            root.join("after"),
            original.replace("old ending", "edited ending"),
        )
        .unwrap();
        git(root, &["add", "after"]);
        fs::write(root.join("after"), "not staged\n").unwrap();
        let listed = status(root).unwrap();
        let staged = listed.files.iter().find(|e| e.group == "staged").unwrap();
        assert_eq!(staged.old_path.as_deref(), Some("before"));
        assert_eq!(
            staged.lines,
            Some(Lines {
                added: 1,
                removed: 1
            })
        );
        let patch = diff(root, "after", "staged").unwrap();
        assert!(!patch.truncated, "a single changed line should fit");
        assert!(patch.patch.contains("-old ending") && patch.patch.contains("+edited ending"));
        assert!(!patch.patch.contains("not staged"));
    }

    #[test]
    fn rename_binary_untracked_and_limits() {
        let tmp = fixture();
        let root = tmp.path();
        fs::write(root.join("before"), "rename me\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "fixture"]);
        git(root, &["checkout", "--detach"]);
        git(root, &["mv", "before", "after"]);
        fs::write(root.join("binary"), [0u8, 1, 2]).unwrap();
        fs::write(root.join("-untracked"), "new file\n").unwrap();
        fs::write(root.join("large"), "line\n".repeat(OUTPUT_LIMIT / 4)).unwrap();
        let list = status(root).unwrap();
        assert_eq!(list.branch.len(), 8);
        assert!(list.files.iter().any(|f| f.path == "after"
            && f.status == "R"
            && f.old_path.as_deref() == Some("before")));
        let renamed = diff(root, "after", "staged").unwrap();
        assert_eq!(renamed.old_path.as_deref(), Some("before"));
        assert!(renamed.patch.contains("rename from before"));
        assert!(!renamed.patch.contains("+rename me"));
        assert_eq!(
            diff_with_rename_check(root, "after", "staged", |p| p != "before").unwrap_err(),
            INVALID_PATH
        );
        assert!(diff(root, "binary", "untracked").unwrap().binary);
        let added = diff(root, "-untracked", "untracked").unwrap();
        assert!(added.patch.contains("+new file"));
        let long = diff(root, "large", "untracked").unwrap();
        assert!(long.truncated);
        assert!(long.patch.len() <= OUTPUT_LIMIT);
    }

    #[test]
    fn requires_exact_visible_paths_in_an_independent_root() {
        let tmp = fixture();
        let root = tmp.path();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/file"), "text").unwrap();
        fs::write(root.join(".gitignore"), "ignored\n").unwrap();
        fs::write(root.join("ignored"), "not listed").unwrap();
        assert_eq!(status(&root.join("sub")).unwrap_err(), "git_not_repository");
        for path in [
            ".",
            ".git/config",
            "../file",
            "sub",
            "ignored",
            "sub/*",
            ":(glob)**",
        ] {
            assert_eq!(diff(root, path, "untracked").unwrap_err(), INVALID_PATH);
        }
        assert_eq!(diff(root, "sub/file", "staged").unwrap_err(), INVALID_PATH);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("ignored", root.join("link")).unwrap();
            assert_eq!(diff(root, "link", "untracked").unwrap_err(), INVALID_PATH);
        }
    }

    fn query(root: &Path, request: serde_json::Value) -> Result<serde_json::Value, &'static str> {
        review(root, serde_json::from_value(request).unwrap()).map(|value| serde_json::json!(value))
    }

    #[test]
    fn history_reviews_root_renames_and_merge_against_first_parent() {
        use serde_json::json;
        let tmp = fixture();
        let root = tmp.path();
        assert_eq!(
            query(root, json!({"action":"history"})).unwrap()["commits"],
            json!([])
        );
        fs::write(root.join("a"), "first\nsecond\nthird\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "初始"]);
        git(root, &["checkout", "-b", "topic"]);
        git(root, &["mv", "a", "new name"]);
        fs::write(root.join("new name"), "first\nsecond\nnew\n").unwrap();
        git(root, &["commit", "-am", "rename"]);
        git(root, &["checkout", "main"]);
        git(root, &["merge", "--no-ff", "topic", "-m", "merge"]);
        let history = query(root, json!({"action":"history"})).unwrap();
        let commits = &history["commits"];
        assert_eq!(commits[2]["subject"], "初始");
        assert_eq!(
            query(root, json!({"action":"history","skip":2})).unwrap()["commits"][0],
            commits[2]
        );
        for (index, path, old, added) in [(2, "a", None, 3), (0, "new name", Some("a"), 1)] {
            let target = json!({"commit":commits[index]["id"]});
            let data = query(root, json!({"action":"changes","target":target})).unwrap();
            let file = &data["files"][0];
            assert_eq!(file["path"], path);
            assert_eq!(file["old_path"], json!(old));
            assert_eq!(file["lines"]["added"], added);
            let patch = query(
                root,
                json!({"action":"changes","target":target,
                "file":{"path":path,"old_path":old,"range":data["range"]}}),
            )
            .unwrap();
            assert!(patch["patch"].as_str().unwrap().contains(if index == 2 {
                "+first"
            } else {
                "-third"
            }));
        }
    }

    #[test]
    fn file_history_uses_literal_paths_and_includes_deleted_files() {
        use serde_json::json;
        let tmp = fixture();
        let root = tmp.path();
        fs::create_dir(root.join("src")).unwrap();
        let path = "src/测试 [1].rs";
        fs::write(root.join(path), "first\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "add"]);
        fs::write(root.join("src/测试 1.rs"), "other\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "other"]);
        fs::remove_file(root.join(path)).unwrap();
        git(root, &["commit", "-am", "delete"]);
        let history =
            |p: &str, skip: u32| query(root, json!({"action":"history","path":p,"skip":skip}));
        let result = history(path, 0).unwrap();
        assert_eq!(result["commits"].as_array().unwrap().len(), 2);
        assert_eq!(result["commits"][0]["subject"], "delete");
        assert_eq!(history(path, 1).unwrap()["commits"][0]["subject"], "add");
        fs::write(root.join(path), "recreated\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "recreate"]);
        let page = query(
            root,
            json!({"action":"history","path":path,"skip":1,"head":result["head"]}),
        )
        .unwrap();
        assert_eq!(page["commits"][0]["subject"], "add");
        assert_eq!(history(path, 1).unwrap()["commits"][0]["subject"], "delete");
        assert_eq!(
            query(root, json!({"action":"history","head":"HEAD~1"})).unwrap_err(),
            "git_invalid_revision"
        );
        for invalid in ["", "src", ".git/config", "../x"] {
            assert_eq!(history(invalid, 0).unwrap_err(), INVALID_PATH);
        }
    }

    #[test]
    fn compares_from_common_ancestor_excluding_worktree_and_detects_stale_selection() {
        use serde_json::json;
        let tmp = fixture();
        let root = tmp.path();
        git(root, &["commit", "--allow-empty", "-m", "base"]);
        git(root, &["branch", "topic"]);
        fs::write(root.join("main-only"), "main\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "main only"]);
        git(root, &["checkout", "topic"]);
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/a"), "committed\n").unwrap();
        fs::write(root.join("binary"), [0, 1, 2]).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "topic"]);
        fs::write(root.join("src/a"), "local\n").unwrap();
        git(root, &["add", "."]);
        let index = fs::read(root.join(".git/index")).unwrap();
        assert_eq!(
            query(root, json!({"action":"branches"})).unwrap()["branches"],
            json!(["refs/heads/main"])
        );
        let target = json!({"branch":"refs/heads/main"});
        let data = query(root, json!({"action":"changes","target":target})).unwrap();
        assert_eq!(data["files"].as_array().unwrap().len(), 2);
        assert_eq!(data["files"][0]["path"], "binary");
        assert!(data["files"][0]["lines"].is_null());
        assert_eq!(data["files"][1]["lines"], json!({"added":1,"removed":0}));
        let patch = |path: &str| {
            query(
                root,
                json!({"action":"changes","target":target,"file":{"path":path,"range":data["range"]}}),
            )
        };
        assert!(
            patch("src/a").unwrap()["patch"]
                .as_str()
                .unwrap()
                .contains("+committed")
        );
        assert_eq!(patch("src").unwrap_err(), INVALID_PATH);
        assert_eq!(patch("../src/a").unwrap_err(), INVALID_PATH);
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        git(root, &["commit", "-m", "advanced"]);
        assert_eq!(patch("src/a").unwrap_err(), "git_revision_changed");
        for target in [json!({"commit":"HEAD~1"}), json!({"branch":"--help"})] {
            assert_eq!(
                query(root, json!({"action":"changes","target":target})).unwrap_err(),
                "git_invalid_revision"
            );
        }
    }

    #[test]
    fn reads_do_not_run_configured_helpers() {
        let tmp = fixture();
        let root = tmp.path();
        fs::write(root.join("file"), "first\n").unwrap();
        git(root, &["add", "."]);
        fs::write(
            root.join(".gitattributes"),
            "file filter=check diff=check\n",
        )
        .unwrap();
        for name in [
            "filter.check.clean",
            "diff.check.command",
            "diff.check.textconv",
            "core.fsmonitor",
        ] {
            git(root, &["config", name, "echo unexpected > marker"]);
        }
        git(root, &["config", "filter.check.required", "true"]);
        fs::write(root.join("file"), "second\n").unwrap();
        let patch = diff(root, "file", "unstaged").unwrap().patch;
        assert!(patch.contains("-first") && patch.contains("+second"));
        assert!(!root.join("marker").exists());
    }
}
