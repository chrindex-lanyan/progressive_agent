//! Explicit operator actions on an already opened workspace. No free-form Git
//! arguments, working-tree writes, network operations or automatic retries.
use crate::git_read::{IndexChanges, Repository, Status, is_link, run, valid_path};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

const CHANGED: &str = "git_index_changed";
const INVALID: &str = "git_invalid_path";
const UNSUPPORTED: &str = "git_manual_required";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum WriteParams {
    Stage {
        path: String,
        index_token: String,
    },
    Unstage {
        path: String,
        index_token: String,
    },
    Commit {
        message: String,
        index_token: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WriteResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

pub fn apply(
    root: &Path,
    params: WriteParams,
    visible: impl Fn(&str) -> bool,
) -> Result<WriteResult> {
    use WriteParams::*;
    let repo = Repository::open(root)?;
    let git = root.join(".git");
    if [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "SQUASH_MSG",
    ]
    .iter()
    .any(|name| git.join(name).exists())
    {
        return Err(UNSUPPORTED);
    }
    for name in ["HEAD", "index", "objects", "refs", "logs"] {
        check_path(&git, name, false)?;
    }
    let status = repo.status(".")?;
    let expected = match &params {
        Stage { index_token, .. } | Unstage { index_token, .. } | Commit { index_token, .. } => {
            index_token
        }
    };
    if status.index_token.as_ref().ok_or("git_incomplete")? != expected {
        return Err(CHANGED);
    }

    let stage = matches!(params, Stage { .. });
    let commit = match params {
        Stage { path, .. } | Unstage { path, .. } => {
            repo.update_index(&status, &path, stage, visible)?;
            None
        }
        Commit {
            message,
            index_token,
        } => {
            let message = message.trim();
            if message.is_empty() || message.len() > 4096 || message.contains('\0') {
                return Err("git_invalid_message");
            }
            let mut files = status
                .files
                .iter()
                .filter(|e| e.group == "staged")
                .peekable();
            if files.peek().is_none() {
                return Err("git_nothing_staged");
            }
            for file in files {
                if !visible(&file.path) || file.old_path.as_deref().is_some_and(|p| !visible(p)) {
                    return Err(INVALID);
                }
            }
            Some(repo.commit_index(&status, &index_token, message)?)
        }
    };
    Ok(WriteResult { commit })
}

fn overlaps(a: &str, b: &str) -> bool {
    let (parent, child) = if a.len() < b.len() { (a, b) } else { (b, a) };
    child
        .strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

fn check_path(root: &Path, name: &str, file: bool) -> Result<()> {
    let mut path = root.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if is_link(&meta) || (file && parts.peek().is_none() && !meta.is_file()) => {
                return Err(INVALID);
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => break, // deletion/new ref
            Err(_) => return Err(INVALID),
        }
    }
    Ok(())
}

impl Repository<'_> {
    fn update_index(
        &self,
        status: &Status,
        path: &str,
        stage: bool,
        visible: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let entry = status
            .files
            .iter()
            .find(|e| {
                e.path == path
                    && if stage {
                        matches!(e.group.as_str(), "unstaged" | "untracked")
                    } else {
                        e.group == "staged"
                    }
            })
            .ok_or(INVALID)?;
        let mut paths = vec![path];
        if entry.status == "R" {
            paths.push(entry.old_path.as_deref().ok_or(INVALID)?);
        }
        for &name in &paths {
            if !visible(name) || !valid_path(name) {
                return Err(INVALID);
            }
            // A directory pathspec would also select its descendants.
            check_path(self.root, name, true)?;
            // A file can replace a tracked directory (and vice versa).
            // Git may stage or reset the whole replacement for one path.
            if status
                .files
                .iter()
                .flat_map(|f| std::iter::once(f.path.as_str()).chain(f.old_path.as_deref()))
                .any(|other| overlaps(name, other))
            {
                return Err("git_path_overlap");
            }
            if stage && entry.status != "D" {
                let attr = run(
                    self.git().args(["check-attr", "-z", "filter", "--", name]),
                    false,
                )?;
                if !matches!(
                    attr.data.split(|b| *b == 0).nth(2),
                    Some(b"unspecified" | b"unset")
                ) {
                    return Err("git_filter_required");
                }
            }
        }
        let mut cmd = self.git();
        if stage {
            cmd.args(["add", "--"]);
        } else {
            // Path-only reset works before the first commit, too. It never
            // switches branches or restores the working-tree contents.
            cmd.args(["reset", "--quiet", "--"]);
        }
        run(cmd.args(paths), false)?;
        Ok(())
    }

    fn output(&self, args: &[&str]) -> Result<String> {
        let out = run(self.git().args(args), false)?;
        String::from_utf8(out.data)
            .map(|s| s.trim_end().to_owned())
            .map_err(|_| UNSUPPORTED)
    }

    fn check_commit_policy(&self) -> Result<()> {
        let signing = run(
            self.git()
                .args(["config", "--bool", "--get", "commit.gpgsign"]),
            true,
        )?;
        if signing.data.starts_with(b"true") {
            return Err("git_signing_required");
        }
        let hooks = self.hooks_path()?;
        for name in [
            "pre-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-commit",
            "reference-transaction",
        ] {
            if let Ok(meta) = fs::metadata(hooks.join(name)) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o111 == 0 {
                        continue;
                    }
                }
                if meta.is_file() {
                    return Err("git_hooks_required");
                }
            }
        }
        for who in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
            self.output(&["-c", "user.useConfigOnly=true", "var", who])
                .map_err(|_| "git_identity_missing")?;
        }
        Ok(())
    }

    fn commit_index(&self, status: &Status, token: &str, message: &str) -> Result<String> {
        let branch = format!("refs/heads/{}", status.branch);
        if self
            .output(&["symbolic-ref", "--no-recurse", "HEAD"])
            .as_deref()
            != Ok(&branch)
        {
            return Err(UNSUPPORTED);
        }
        self.check_commit_policy()?;
        let git = self.root.join(".git");
        check_path(&git, &branch, true)?;
        check_path(&git, &format!("logs/{branch}"), true)?;
        check_path(&git, "logs/HEAD", true)?;

        // Freeze the exact tree, then compare *that tree* with the operator's
        // preview. Never run commit on a live, possibly changed index.
        let tree = self.output(&["write-tree"])?;
        let initial = status.head == "(initial)";
        let base = if initial {
            self.output(&["hash-object", "-w", "-t", "tree", "--stdin"])?
        } else {
            status.head.clone()
        };
        let diff = run(
            self.git().args([
                "diff-tree",
                "-r",
                "--no-commit-id",
                "--raw",
                "-z",
                "--no-abbrev",
                "--no-renames",
                "--ignore-submodules=none",
                "--no-ext-diff",
                "--no-textconv",
                &base,
                &tree,
                "--",
            ]),
            false,
        )?;
        if diff.truncated {
            return Err("git_incomplete");
        }
        let mut index = IndexChanges::default();
        let mut records = std::str::from_utf8(&diff.data)
            .map_err(|_| CHANGED)?
            .split_terminator('\0');
        while let Some(header) = records.next() {
            let mut fields = header.split(' ');
            let mode = fields.nth(1).ok_or(CHANGED)?;
            // Status deliberately omits submodules. Refreshing cannot make
            // this staged change reviewable in the lightweight view.
            if header.starts_with(":160000 ") || mode == "160000" {
                return Err("git_incomplete");
            }
            let oid = fields.nth(1).ok_or(CHANGED)?;
            index.record(records.next().ok_or(CHANGED)?, mode, oid);
        }
        if index.token(&status.branch, &status.head) != token {
            return Err(CHANGED);
        }
        let mut args = vec!["-c", "user.useConfigOnly=true", "commit-tree", &tree];
        if !initial {
            args.extend(["-p", &status.head]);
        }
        args.extend(["-m", message]);
        let id = self.output(&args)?;
        let old = if initial { "0".repeat(id.len()) } else { base };
        if self
            .output(&["symbolic-ref", "--no-recurse", "HEAD"])
            .as_deref()
            != Ok(&branch)
        {
            return Err(CHANGED);
        }
        // Compare-and-swap the reviewed branch. A concurrent commit wins.
        run(
            self.git()
                .args(["update-ref", "-m", "commit: PA", &branch, &id, &old]),
            false,
        )?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests;
