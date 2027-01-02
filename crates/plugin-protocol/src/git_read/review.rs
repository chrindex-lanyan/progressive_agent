//! Read-only review of committed changes. Resolve revisions on the Git host.
use super::{
    Diff, Entry, FAILED, FILE_LIMIT, INVALID_PATH, Lines, Output, Repository, diff_output, run,
    valid_path,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::Path, process::Command};

const PAGE: usize = 30;
const STALE: &str = "git_revision_changed";
const DIFF_OPTIONS: [&str; 5] = [
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=all",
    "--find-renames",
    "--no-color",
];

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewParams {
    History {
        #[serde(default)]
        skip: u32,
        path: Option<String>,
        head: Option<String>,
    },
    Branches {},
    Changes {
        target: Target,
        file: Option<File>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Commit(String),
    Branch(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub path: String,
    pub old_path: Option<String>,
    range: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Review {
    History {
        head: String,
        commits: Vec<Commit>,
        more: bool,
    },
    Branches {
        branches: Vec<String>,
        truncated: bool,
    },
    Changes {
        range: String,
        files: Vec<Entry>,
        truncated: bool,
    },
    Patch(Diff),
}

#[derive(Serialize)]
pub struct Commit {
    id: String,
    date: String,
    author: String,
    subject: String,
}

pub fn review(root: &Path, params: ReviewParams) -> Result<Review, &'static str> {
    let repo = Repository::open(root)?;
    match params {
        ReviewParams::History { skip, path, head } => repo.history(skip, path.as_deref(), head),
        ReviewParams::Branches {} => repo.branches(),
        ReviewParams::Changes { target, file } => repo.changes(target, file),
    }
}

fn complete_fields(output: &Output) -> impl Iterator<Item = &[u8]> {
    let mut fields = output.data.split(|b| *b == 0);
    fields.next_back();
    fields
}

impl Repository<'_> {
    fn head(&self) -> Result<String, &'static str> {
        let output = run(
            self.git()
                .args(["rev-parse", "--verify", "--quiet", "HEAD"]),
            true,
        )?;
        Ok(String::from_utf8_lossy(&output.data).trim().to_owned())
    }

    fn check_commit(&self, id: &str, head: &str) -> Result<(), &'static str> {
        if id.is_empty() || id.len() != head.len() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("git_invalid_revision");
        }
        if id != head {
            run(
                self.git().args(["merge-base", "--is-ancestor", id, head]),
                false,
            )
            .map_err(|_| STALE)?;
        }
        Ok(())
    }

    fn history(
        &self,
        skip: u32,
        path: Option<&str>,
        anchor: Option<String>,
    ) -> Result<Review, &'static str> {
        if path.is_some_and(|p| !valid_path(p) || self.root.join(p).is_dir()) {
            return Err(INVALID_PATH);
        }
        let mut head = self.head()?;
        if let Some(id) = anchor {
            self.check_commit(&id, &head)?;
            head = id;
        }
        let mut commits = Vec::new();
        if head.is_empty() {
            return Ok(Review::History {
                head,
                commits,
                more: false,
            });
        }
        let output = run(
            self.git()
                .args([
                    "log",
                    "--topo-order",
                    "--no-patch",
                    "--no-show-signature",
                    "--no-notes",
                    "-z",
                    "--format=%H%x00%cs%x00%an%x00%s",
                    &format!("--skip={skip}"),
                    &format!("-n{}", PAGE + 1),
                    &head,
                    "--",
                ])
                .args(path),
            false,
        )?;
        let mut fields = complete_fields(&output).map(|v| String::from_utf8_lossy(v).into_owned());
        while let (Some(id), Some(date), Some(author), Some(subject)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        {
            commits.push(Commit {
                id,
                date,
                author,
                subject,
            });
        }
        if output.truncated && commits.is_empty() {
            return Err("git_file_too_large");
        }
        let more = output.truncated || commits.len() > PAGE;
        commits.truncate(PAGE);
        Ok(Review::History {
            head,
            commits,
            more,
        })
    }

    fn branches(&self) -> Result<Review, &'static str> {
        let output = run(
            self.git().args([
                "for-each-ref",
                "--sort=refname",
                "--format=%(HEAD)%09%(refname)%09%(symref)",
                "refs/heads/",
                "refs/remotes/",
            ]),
            false,
        )?;
        let mut branches = Vec::new();
        let mut truncated = output.truncated;
        for record in output.data.split_inclusive(|b| *b == b'\n') {
            let Some(line) = record
                .strip_prefix(b" \t")
                .and_then(|r| r.strip_suffix(b"\t\n"))
            else {
                continue; // skip HEAD, symbolic refs and incomplete lines
            };
            if branches.len() == FILE_LIMIT {
                truncated = true;
                break;
            }
            match std::str::from_utf8(line) {
                Ok(name) => branches.push(name.to_owned()),
                Err(_) => truncated = true,
            }
        }
        Ok(Review::Branches {
            branches,
            truncated,
        })
    }

    fn revisions(&self, target: Target) -> Result<(String, String), &'static str> {
        let head = self.head()?;
        if head.is_empty() {
            return Err("git_no_commits");
        }
        match target {
            Target::Commit(id) => {
                self.check_commit(&id, &head)?;
                let parents = run(
                    self.git().args(["rev-list", "--parents", "-1", &id, "--"]),
                    false,
                )?;
                let text = std::str::from_utf8(&parents.data).map_err(|_| FAILED)?;
                let base = text.split_whitespace().nth(1).unwrap_or_default();
                if base.is_empty() && self.root.join(".git/shallow").exists() {
                    // Git treats the shallow boundary as a root. Don't show
                    // the entire tree as additions when its parent is absent.
                    let shallow = std::fs::read_to_string(self.root.join(".git/shallow"))
                        .map_err(|_| FAILED)?;
                    if shallow.lines().any(|line| line == id) {
                        return Err("git_shallow_boundary");
                    }
                }
                Ok((base.to_owned(), id))
            }
            Target::Branch(name) => {
                if !(name.starts_with("refs/heads/") || name.starts_with("refs/remotes/")) {
                    return Err("git_invalid_revision");
                }
                let reference = run(
                    self.git().args(["show-ref", "--verify", "--hash", &name]),
                    false,
                )
                .map_err(|_| STALE)?;
                let oid = std::str::from_utf8(&reference.data)
                    .map_err(|_| FAILED)?
                    .trim();
                let output = run(self.git().args(["merge-base", oid, &head]), true)?;
                let base = std::str::from_utf8(&output.data)
                    .map_err(|_| FAILED)?
                    .trim();
                if base.is_empty() {
                    return Err("git_no_merge_base");
                }
                Ok((base.to_owned(), head))
            }
        }
    }

    fn changes(&self, target: Target, file: Option<File>) -> Result<Review, &'static str> {
        let (base, head) = self.revisions(target)?;
        let range = format!("{base}..{head}");
        if let Some(file) = file {
            if file.range != range {
                return Err(STALE);
            }
            let (mut cmd, _) =
                self.patch_command(&base, &head, &file.path, file.old_path.as_deref())?;
            return diff_output(run(&mut cmd, false)?, "committed", &file.path).map(Review::Patch);
        }
        let (files, truncated) = self.committed_files(&base, &head, true)?;
        Ok(Review::Changes {
            range,
            files,
            truncated,
        })
    }

    fn diff_tree(&self, base: &str, head: &str) -> Command {
        let mut cmd = self.git();
        cmd.args([
            "-c",
            "diff.suppressBlankEmpty=false",
            "diff-tree",
            "--root",
            "--no-commit-id",
            "-r",
        ])
        .args(DIFF_OPTIONS);
        if !base.is_empty() {
            cmd.arg(base);
        }
        cmd.arg(head);
        cmd
    }

    pub(super) fn patch_command(
        &self,
        base: &str,
        head: &str,
        path: &str,
        old: Option<&str>,
    ) -> Result<(Command, u8), &'static str> {
        let paths = |cmd: &mut Command| {
            cmd.arg("--").args(old).arg(path);
        };
        if !valid_path(path) || old.is_some_and(|p| !valid_path(p)) {
            return Err(INVALID_PATH);
        }
        // Even a literal pathspec can select a whole directory. Require
        // one exact change, including both sides of a rename.
        let mut check = self.diff_tree(base, head);
        paths(check.args(["--name-status", "-z"]));
        let names = run(&mut check, false)?;
        let mut fields = complete_fields(&names);
        let kind = *fields.next().and_then(|s| s.first()).ok_or(INVALID_PATH)?;
        if names.truncated
            || (kind == b'R') != old.is_some()
            || !fields.eq(old.into_iter().chain([path]).map(str::as_bytes))
        {
            return Err(INVALID_PATH);
        }
        let mut cmd = self.diff_tree(base, head);
        paths(cmd.args(["-p", "-U3"]));
        Ok((cmd, kind))
    }

    pub(super) fn committed_files(
        &self,
        base: &str,
        head: &str,
        stats: bool,
    ) -> Result<(Vec<Entry>, bool), &'static str> {
        let mut tree = self.diff_tree(base, head);
        tree.args(["--raw", "--abbrev=8"]);
        if stats {
            tree.arg("--numstat");
        }
        let output = run(tree.args(["-z", "--"]), false)?;
        let mut fields = complete_fields(&output).peekable();
        let mut files = Vec::new();
        let mut truncated = output.truncated;
        while fields.peek().is_some_and(|s| s.starts_with(b":")) {
            if files.len() == FILE_LIMIT {
                truncated = true;
                break;
            }
            let header = fields.next().ok_or(FAILED)?;
            let kind = *header
                .rsplit(|b| *b == b' ')
                .next()
                .and_then(|s| s.first())
                .ok_or(FAILED)?;
            let Some(first) = fields.next() else { break };
            let (old, path) = if kind == b'R' {
                let Some(path) = fields.next() else { break };
                (Some(first), path)
            } else {
                (None, first)
            };
            let (Ok(path), Ok(old)) = (
                std::str::from_utf8(path),
                old.map(std::str::from_utf8).transpose(),
            ) else {
                truncated = true;
                continue;
            };
            if !valid_path(path) || old.is_some_and(|p| !valid_path(p)) {
                truncated = true;
                continue;
            }
            files.push(Entry {
                group: "committed".into(),
                path: path.into(),
                old_path: old.map(str::to_owned),
                status: char::from(kind).into(),
                lines: None,
            });
        }
        if stats {
            apply_stats(files.iter_mut(), fields);
        }
        Ok((files, truncated))
    }
}

// Match by path, never by position. A rename has an empty numstat path
// followed by two NUL-delimited paths. Binary files report "-" for both counts.
fn apply_stats<'a, 'b>(
    files: impl Iterator<Item = &'a mut Entry>,
    mut fields: impl Iterator<Item = &'b [u8]>,
) {
    let mut rows: HashMap<_, _> = files.map(|f| (f.path.as_bytes(), &mut f.lines)).collect();
    while let Some(field) = fields.next() {
        let mut parts = field.splitn(3, |b| *b == b'\t');
        let (Some(added), Some(removed), Some(mut path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            break;
        };
        if path.is_empty() {
            let (_, Some(new)) = (fields.next(), fields.next()) else {
                break;
            };
            path = new;
        }
        let count = |n: &[u8]| std::str::from_utf8(n).ok()?.parse().ok();
        if let (Some(lines), Some(added), Some(removed)) =
            (rows.get_mut(path), count(added), count(removed))
        {
            **lines = Some(Lines { added, removed });
        }
    }
}

pub(super) fn worktree_stats(repo: &Repository<'_>, files: &mut [Entry]) {
    for group in ["staged", "unstaged"] {
        if !files.iter().any(|f| f.group == group) {
            continue;
        }
        let mut cmd = repo.git();
        cmd.arg("diff").args(DIFF_OPTIONS).args(["--numstat", "-z"]);
        if group == "staged" {
            cmd.arg("--cached");
        }
        // Stats are optional. A failed count must not hide the status list.
        if let Ok(output) = run(cmd.arg("--"), false) {
            apply_stats(
                files
                    .iter_mut()
                    .filter(|f| f.group == group && f.status != "U"),
                complete_fields(&output),
            );
        }
    }
}
