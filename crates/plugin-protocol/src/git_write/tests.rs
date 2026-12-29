use super::*;
use crate::git_read::status;
use WriteParams::*;

fn git(root: &Path, args: &[&str]) -> String {
    let mut cmd = std::process::Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(key);
        }
    }
    let output = cmd
        .current_dir(root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "--initial-branch=main"]);
    for (key, value) in [
        ("user.name", "PA Test"),
        ("user.email", "pa@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", ".git/hooks"),
        ("core.autocrlf", "false"),
    ] {
        git(root, &["config", key, value]);
    }
    tmp
}

fn token(root: &Path) -> String {
    status(root).unwrap().index_token.unwrap()
}

fn commit(root: &Path, message: &str) -> WriteParams {
    Commit {
        message: message.into(),
        index_token: token(root),
    }
}

#[test]
fn literal_paths_initial_commit_and_partial_staging() {
    let tmp = fixture();
    let root = tmp.path();
    let path = "-测试 [1].txt";
    fs::write(root.join(path), "first\n").unwrap();
    fs::write(root.join("-测试 1.txt"), "other\n").unwrap();
    let stage = || Stage {
        path: path.into(),
        index_token: token(root),
    };
    let unstage = || Unstage {
        path: path.into(),
        index_token: token(root),
    };
    apply(root, stage(), |_| true).unwrap();
    assert_eq!(git(root, &["ls-files", "-z"]), format!("{path}\0"));
    apply(root, unstage(), |_| true).unwrap();
    assert!(git(root, &["ls-files"]).is_empty());
    assert_eq!(fs::read_to_string(root.join(path)).unwrap(), "first\n");
    apply(root, stage(), |_| true).unwrap();
    let request = commit(root, "初始版本\n\n--main");
    fs::write(root.join(path), "still editing\n").unwrap();
    let result = apply(root, request, |_| true).unwrap();
    assert_eq!(
        result.commit.unwrap(),
        git(root, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(git(root, &["show", &format!("HEAD:{path}")]), "first\n");
    assert_eq!(
        git(root, &["log", "-1", "--format=%B"]).trim(),
        "初始版本\n\n--main"
    );
    assert_eq!(
        fs::read_to_string(root.join(path)).unwrap(),
        "still editing\n"
    );
    assert!(git(root, &["diff", "--cached", "--name-only"]).is_empty());
    apply(root, stage(), |_| true).unwrap();
    apply(root, unstage(), |_| true).unwrap();
    assert_eq!(git(root, &["show", &format!(":{path}")]), "first\n");
    assert_eq!(
        fs::read_to_string(root.join(path)).unwrap(),
        "still editing\n"
    );
}

#[test]
fn stale_blob_or_branch_and_protected_files_do_not_commit() {
    let tmp = fixture();
    let root = tmp.path();
    let file = root.join("a");
    fs::write(&file, "one").unwrap();
    git(root, &["add", "a"]);
    let request = commit(root, "old");
    fs::write(&file, "two").unwrap();
    git(root, &["add", "a"]);
    assert_eq!(apply(root, request, |_| true).unwrap_err(), CHANGED);
    assert_eq!(
        apply(root, commit(root, "hidden"), |_| false).unwrap_err(),
        INVALID
    );
    let request = commit(root, "old");
    git(root, &["symbolic-ref", "HEAD", "refs/heads/other"]);
    assert_eq!(apply(root, request, |_| true).unwrap_err(), CHANGED);
    assert_eq!(
        apply(root, commit(root, " \n"), |_| true).unwrap_err(),
        "git_invalid_message"
    );
    assert!(git(root, &["branch", "--list"]).is_empty());
    assert_eq!(git(root, &["show", ":a"]), "two");
}

#[test]
fn rename_pairs_can_be_unstaged_or_committed_without_moving_files() {
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("old"), "one").unwrap();
    git(root, &["add", "old"]);
    apply(root, commit(root, "base"), |_| true).unwrap();
    git(root, &["mv", "old", "new"]);
    let request = || Unstage {
        path: "new".into(),
        index_token: token(root),
    };
    assert_eq!(apply(root, request(), |p| p != "old").unwrap_err(), INVALID);
    apply(root, request(), |_| true).unwrap();
    assert_eq!(git(root, &["ls-files"]).trim(), "old");
    assert!(root.join("new").is_file() && !root.join("old").exists());
    for path in ["new", "old"] {
        apply(
            root,
            Stage {
                path: path.into(),
                index_token: token(root),
            },
            |_| true,
        )
        .unwrap();
    }
    apply(root, commit(root, "rename"), |_| true).unwrap();
    assert_eq!(git(root, &["ls-tree", "--name-only", "HEAD"]).trim(), "new");
    assert_eq!(git(root, &["rev-list", "--count", "HEAD"]).trim(), "2");
}

#[test]
fn replacing_a_directory_must_not_select_children_implicitly() {
    let tmp = fixture();
    let root = tmp.path();
    let dir = root.join("docs");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("keep.txt"), "keep").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    fs::rename(&dir, root.join("archive")).unwrap();
    fs::write(&dir, "now a regular file").unwrap();
    let request = Stage {
        path: "docs".into(),
        index_token: token(root),
    };
    assert_eq!(
        apply(root, request, |p| p != "docs/keep.txt").unwrap_err(),
        "git_path_overlap"
    );
    assert_eq!(git(root, &["ls-files"]).trim(), "docs/keep.txt");
    git(root, &["add", "docs"]);
    let request = Unstage {
        path: "docs".into(),
        index_token: token(root),
    };
    assert_eq!(
        apply(root, request, |p| p != "docs/keep.txt").unwrap_err(),
        "git_path_overlap"
    );
    assert_eq!(git(root, &["ls-files"]).trim(), "docs");
}

#[test]
fn a_staged_gitlink_omitted_from_status_cannot_enter_the_commit() {
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("a"), "base").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    fs::write(root.join("a"), "changed").unwrap();
    git(root, &["add", "a"]);
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            base.trim(),
            "linked",
        ],
    );
    let request = commit(root, "only a");
    assert_eq!(
        apply(root, request, |_| true).unwrap_err(),
        "git_incomplete"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]), base);
}

#[test]
fn refuses_broad_paths_filters_and_repository_workflows() {
    let tmp = fixture();
    let root = tmp.path();
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/asset"), "data").unwrap();
    fs::write(root.join(".gitattributes"), "dir/asset filter=lfs\n").unwrap();
    let index_token = token(root);
    let stage = |path: &str| Stage {
        path: path.into(),
        index_token: index_token.clone(),
    };
    for path in ["dir", ".", "..", ".git/config", "dir/*", "missing"] {
        assert_eq!(apply(root, stage(path), |_| true).unwrap_err(), INVALID);
    }
    assert_eq!(
        apply(root, stage("dir/asset"), |_| true).unwrap_err(),
        "git_filter_required"
    );
    assert!(git(root, &["ls-files"]).is_empty());
    apply(root, stage(".gitattributes"), |_| true).unwrap();
    git(root, &["config", "commit.gpgsign", "true"]);
    assert_eq!(
        apply(root, commit(root, "sign"), |_| true).unwrap_err(),
        "git_signing_required"
    );
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["config", "core.hooksPath", ".custom-hooks"]);
    let hook = root.join(".custom-hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(
        apply(root, commit(root, "hook"), |_| true).unwrap_err(),
        "git_hooks_required"
    );
    assert!(git(root, &["branch", "--list"]).is_empty());
}
