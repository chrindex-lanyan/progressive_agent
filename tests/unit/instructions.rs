use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use tempfile::TempDir;

fn write_bytes(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn write_text(root: &Path, relative: &str, text: &str) {
    write_bytes(root, relative, text.as_bytes());
}

fn scope_set(paths: &[&str]) -> BTreeSet<PathBuf> {
    paths.iter().map(PathBuf::from).collect()
}

fn evaluate(
    workspace: &Path,
    scopes: &BTreeSet<PathBuf>,
    user: Option<UserInstructionSource>,
) -> InstructionLoad {
    load(workspace, scopes, user)
}

fn codes(load: &InstructionLoad) -> Vec<&'static str> {
    load.snapshot()
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

fn paths(load: &InstructionLoad) -> Vec<String> {
    load.snapshot()
        .sources
        .iter()
        .map(|source| source.path.clone())
        .collect()
}

#[test]
fn two_projects_are_isolated_and_nested_sources_are_ordered_and_deduped() {
    let first = TempDir::new().unwrap();
    write_text(first.path(), "AGENTS.md", "project-alpha");
    write_text(first.path(), "a/AGENTS.md", "directory-a");
    write_text(first.path(), "a/b/AGENTS.md", "directory-b");
    let scopes = scope_set(&[".", "a", "a/b"]);

    let load = evaluate(first.path(), &scopes, None);
    assert!(load.snapshot().valid);
    assert!(load.snapshot().diagnostics.is_empty());
    assert_eq!(
        paths(&load),
        vec!["AGENTS.md", "a/AGENTS.md", "a/b/AGENTS.md"]
    );
    assert_eq!(load.snapshot().budget.scope_dir_count, 2);
    assert_eq!(load.shown, load.snapshot.shown);
    let root_only = evaluate(first.path(), &scope_set(&["."]), None);
    assert!(root_only.snapshot().valid);
    assert_eq!(paths(&root_only), vec!["AGENTS.md"]);
    assert_eq!(root_only.snapshot().budget.scope_dir_count, 0);
    let prompt = load.prompt_suffix();
    assert!(prompt.contains("current explicit user message has highest priority"));
    assert!(prompt.contains("more specific directory sections appear later"));
    assert!(prompt.contains("never tool permission"));
    let alpha = prompt.find("project-alpha").unwrap();
    let a = prompt.find("directory-a").unwrap();
    let b = prompt.find("directory-b").unwrap();
    assert!(alpha < a && a < b);
    assert_eq!(load.snapshot().budget.source_count, 3);
    assert_eq!(load.snapshot().shown.len(), 3);

    let second = TempDir::new().unwrap();
    write_text(second.path(), "AGENTS.md", "project-beta");
    write_text(second.path(), "a/b/AGENTS.md", "directory-beta");
    let other = evaluate(second.path(), &scope_set(&["a/b"]), None);
    assert!(other.snapshot().valid);
    assert_eq!(paths(&other), vec!["AGENTS.md", "a/b/AGENTS.md"]);
    assert!(!other.prompt_suffix().contains("project-alpha"));
    assert!(!other.prompt_suffix().contains("directory-a"));
    assert!(other.prompt_suffix().contains("project-beta"));
}

#[test]
fn user_file_is_first_labeled_and_does_not_leak_its_absolute_path() {
    let workspace = TempDir::new().unwrap();
    let user_dir = TempDir::new().unwrap();
    let user_path = user_dir.path().join("private-AGENTS.md");
    fs::write(&user_path, "user-rule-text").unwrap();
    write_text(workspace.path(), "AGENTS.md", "project-rule-text");

    let load = evaluate(
        workspace.path(),
        &BTreeSet::new(),
        Some(UserInstructionSource::new(&user_path, "user-home-rules")),
    );
    assert!(load.snapshot().valid);
    assert_eq!(paths(&load), vec!["user-home-rules", "AGENTS.md"]);
    assert_eq!(load.snapshot().sources[0].scope, InstructionScope::User);
    assert_eq!(load.snapshot().sources[1].scope, InstructionScope::Project);
    assert!(load.prompt_suffix().contains("user-rule-text"));
    assert!(load.prompt_suffix().contains("project-rule-text"));
    assert!(load.snapshot().shown.contains_key("user-home-rules"));
    let snapshot = load.snapshot_json().to_string();
    assert!(!snapshot.contains(user_path.to_str().unwrap()));
    assert!(!snapshot.contains("user-rule-text"));
    let view = load.view_json().to_string();
    assert!(view.contains("user-rule-text"));
    assert!(!view.contains(user_path.to_str().unwrap()));
}

#[test]
fn user_file_errors_are_labeled_and_atomic() {
    let workspace = TempDir::new().unwrap();
    let user_dir = TempDir::new().unwrap();
    let real = user_dir.path().join("real.md");
    let link = user_dir.path().join("link.md");
    fs::write(&real, "user-rule").unwrap();
    symlink(&real, &link).unwrap();
    let load = evaluate(
        workspace.path(),
        &BTreeSet::new(),
        Some(UserInstructionSource::new(&link, "user-link-label")),
    );
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"not_regular_file"));
    assert_eq!(
        load.snapshot().diagnostics[0].source.as_deref(),
        Some("user-link-label")
    );
    assert!(load.prompt_suffix().is_empty());
    assert!(
        !load
            .snapshot_json()
            .to_string()
            .contains(link.to_str().unwrap())
    );

    let real_parent = user_dir.path().join("real-parent");
    let link_parent = user_dir.path().join("link-parent");
    fs::create_dir(&real_parent).unwrap();
    fs::write(real_parent.join("rule.md"), "parent-symlink-rule").unwrap();
    symlink(&real_parent, &link_parent).unwrap();
    let linked_path = link_parent.join("rule.md");
    let load = evaluate(
        workspace.path(),
        &BTreeSet::new(),
        Some(UserInstructionSource::new(
            &linked_path,
            "parent-link-label",
        )),
    );
    assert!(!load.snapshot().valid);
    assert!(
        codes(&load).contains(&"path_escape"),
        "parent symlink must be rejected: {:?}",
        codes(&load)
    );
    assert!(load.prompt_suffix().is_empty());
    assert!(
        !load
            .snapshot_json()
            .to_string()
            .contains("parent-symlink-rule")
    );

    for relative in [
        PathBuf::from("relative.md"),
        real_parent.join("..").join("real-parent").join("rule.md"),
    ] {
        let load = evaluate(
            workspace.path(),
            &BTreeSet::new(),
            Some(UserInstructionSource::new(relative, "relative-label")),
        );
        assert!(!load.snapshot().valid);
        assert!(codes(&load).contains(&"invalid_user_path"));
        assert!(load.prompt_suffix().is_empty());
    }

    let load = evaluate(
        workspace.path(),
        &BTreeSet::new(),
        Some(UserInstructionSource::new(&real, "/absolute-label")),
    );
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"invalid_user_label"));
    assert!(load.prompt_suffix().is_empty());

    let missing = user_dir.path().join("missing.md");
    let load = evaluate(
        workspace.path(),
        &BTreeSet::new(),
        Some(UserInstructionSource::new(&missing, "user-missing-label")),
    );
    assert!(load.snapshot().valid);
    assert!(load.snapshot().sources.is_empty());
    assert!(load.prompt_suffix().is_empty());
}

#[test]
fn sha_changes_and_old_view_is_an_immutable_replay_version() {
    let workspace = TempDir::new().unwrap();
    write_text(workspace.path(), "AGENTS.md", "old-rule-text");
    let old = evaluate(workspace.path(), &BTreeSet::new(), None);
    assert!(old.snapshot().valid);
    let old_sha = old.snapshot().sources[0].sha256.clone();
    assert!(old.view().effective_prompt.contains("old-rule-text"));

    write_text(workspace.path(), "AGENTS.md", "new-rule-text");
    let new = evaluate(workspace.path(), &BTreeSet::new(), None);
    assert!(new.snapshot().valid);
    assert_ne!(old_sha, new.snapshot().sources[0].sha256);
    assert_eq!(old.snapshot().shown.get("AGENTS.md"), Some(&old_sha));
    assert!(old.view().effective_prompt.contains("old-rule-text"));
    assert!(!old.view().effective_prompt.contains("new-rule-text"));
    assert!(new.view().effective_prompt.contains("new-rule-text"));
    assert!(!old.snapshot_json().to_string().contains("old-rule-text"));
    assert!(!format!("{old:?}").contains("old-rule-text"));
    assert!(old.view_json().to_string().contains("old-rule-text"));
}

#[test]
fn limits_and_file_errors_are_atomic() {
    let too_large = TempDir::new().unwrap();
    write_bytes(
        too_large.path(),
        "AGENTS.md",
        "x".repeat(MAX_INSTRUCTION_FILE_BYTES + 1).as_bytes(),
    );
    let load = evaluate(too_large.path(), &BTreeSet::new(), None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"file_too_large"));
    assert!(load.snapshot().sources.is_empty());
    assert!(load.prompt_suffix().is_empty());

    let aggregate = TempDir::new().unwrap();
    write_bytes(
        aggregate.path(),
        "AGENTS.md",
        "x".repeat(MAX_INSTRUCTION_FILE_BYTES).as_bytes(),
    );
    write_bytes(
        aggregate.path(),
        "a/AGENTS.md",
        "x".repeat(MAX_INSTRUCTION_FILE_BYTES).as_bytes(),
    );
    write_text(aggregate.path(), "a/b/AGENTS.md", "y");
    let load = evaluate(aggregate.path(), &scope_set(&["a/b"]), None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"aggregate_budget_exceeded"));
    assert!(load.snapshot().sources.is_empty());
    assert!(load.prompt_suffix().is_empty());

    let exact = TempDir::new().unwrap();
    write_bytes(
        exact.path(),
        "AGENTS.md",
        "x".repeat(MAX_INSTRUCTION_FILE_BYTES).as_bytes(),
    );
    write_bytes(
        exact.path(),
        "a/AGENTS.md",
        "x".repeat(MAX_INSTRUCTION_FILE_BYTES).as_bytes(),
    );
    let load = evaluate(exact.path(), &scope_set(&["a"]), None);
    assert!(load.snapshot().valid);
    assert_eq!(
        load.snapshot().budget.total_bytes,
        MAX_INSTRUCTION_TOTAL_BYTES
    );

    for (name, bytes) in [
        ("non-UTF8", vec![0xffu8, 0xfe]),
        ("NUL", b"hello\0world".to_vec()),
    ] {
        let workspace = TempDir::new().unwrap();
        write_bytes(workspace.path(), "AGENTS.md", &bytes);
        let load = evaluate(workspace.path(), &BTreeSet::new(), None);
        assert!(!load.snapshot().valid, "{name}");
        assert!(load.snapshot().sources.is_empty(), "{name}");
        assert!(load.prompt_suffix().is_empty(), "{name}");
    }

    let symlinked = TempDir::new().unwrap();
    write_text(symlinked.path(), "real.md", "symlink-target");
    symlink("real.md", symlinked.path().join("AGENTS.md")).unwrap();
    let load = evaluate(symlinked.path(), &BTreeSet::new(), None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"not_regular_file"));

    let hardlinked = TempDir::new().unwrap();
    write_text(hardlinked.path(), "AGENTS.md", "hardlink-target");
    fs::hard_link(
        hardlinked.path().join("AGENTS.md"),
        hardlinked.path().join("other.md"),
    )
    .unwrap();
    let load = evaluate(hardlinked.path(), &BTreeSet::new(), None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"not_regular_file"));

    let unreadable = TempDir::new().unwrap();
    let path = unreadable.path().join("AGENTS.md");
    write_text(unreadable.path(), "AGENTS.md", "unreadable");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let load = evaluate(unreadable.path(), &BTreeSet::new(), None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"unreadable"));
}

#[test]
fn scope_paths_cannot_escape_or_be_empty() {
    let workspace = TempDir::new().unwrap();
    write_text(workspace.path(), "AGENTS.md", "root");

    for scopes in [
        BTreeSet::from([workspace.path().to_path_buf()]),
        scope_set(&["../outside"]),
        scope_set(&["line\nbreak"]),
        scope_set(&["back\\slash"]),
        BTreeSet::from([PathBuf::new()]),
    ] {
        let load = evaluate(workspace.path(), &scopes, None);
        assert!(!load.snapshot().valid);
        assert!(codes(&load).contains(&"invalid_scope_path"));
        assert!(load.prompt_suffix().is_empty());
    }

    let outside = TempDir::new().unwrap();
    write_text(outside.path(), "AGENTS.md", "outside-rule");
    symlink(outside.path(), workspace.path().join("escape")).unwrap();
    let load = evaluate(workspace.path(), &scope_set(&["escape"]), None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"path_escape"));
    assert!(load.snapshot().sources.is_empty());
    assert!(!load.snapshot_json().to_string().contains("outside-rule"));
}

#[test]
fn missing_files_and_missing_scope_directories_are_empty_not_errors() {
    let empty = TempDir::new().unwrap();
    let load = evaluate(empty.path(), &BTreeSet::new(), None);
    assert!(load.snapshot().valid);
    assert!(load.snapshot().sources.is_empty());
    assert!(load.prompt_suffix().is_empty());
    assert!(load.snapshot().diagnostics.is_empty());

    write_text(empty.path(), "a/AGENTS.md", "ancestor-rule");
    let load = evaluate(empty.path(), &scope_set(&["a/missing"]), None);
    assert!(load.snapshot().valid);
    assert!(load.snapshot().sources.is_empty());
    assert!(load.prompt_suffix().is_empty());

    fs::create_dir_all(empty.path().join("no-file")).unwrap();
    let load = evaluate(empty.path(), &scope_set(&["no-file"]), None);
    assert!(load.snapshot().valid);
    assert!(load.snapshot().sources.is_empty());
}

#[test]
fn scope_and_source_limits_are_enforced_without_partial_success() {
    let workspace = TempDir::new().unwrap();
    write_text(workspace.path(), "AGENTS.md", "root");
    let mut nine = BTreeSet::new();
    for index in 0..9 {
        let name = format!("d{index}");
        fs::create_dir_all(workspace.path().join(&name)).unwrap();
        nine.insert(PathBuf::from(name));
    }
    let load = evaluate(workspace.path(), &nine, None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"too_many_scope_dirs"));
    assert!(load.prompt_suffix().is_empty());

    let sources = TempDir::new().unwrap();
    write_text(sources.path(), "AGENTS.md", "root");
    let mut eight = BTreeSet::new();
    for index in 0..8 {
        let name = format!("d{index}");
        write_text(sources.path(), &format!("{name}/AGENTS.md"), &name);
        eight.insert(PathBuf::from(name));
    }
    let load = evaluate(sources.path(), &eight, None);
    assert!(!load.snapshot().valid);
    assert!(codes(&load).contains(&"too_many_sources"));
    assert!(load.snapshot().sources.is_empty());
    assert!(load.prompt_suffix().is_empty());
}

#[test]
fn sibling_prefixes_replay_in_directory_order() {
    let workspace = TempDir::new().unwrap();
    write_text(workspace.path(), "src/AGENTS.md", "first");
    write_text(workspace.path(), "src-old/AGENTS.md", "second");
    let load = evaluate(workspace.path(), &scope_set(&["src-old", "src"]), None);
    assert_eq!(paths(&load), ["src/AGENTS.md", "src-old/AGENTS.md"]);
    let mut metadata = load.snapshot_json();
    metadata["scope_dirs"] = serde_json::json!(["src", "src-old"]);
    validate_frozen_asset(&metadata, load.prompt_suffix()).unwrap();
}

#[test]
fn frozen_asset_verifies_each_source_and_rejects_metadata_or_body_tampering() {
    let workspace = TempDir::new().unwrap();
    write_text(workspace.path(), "AGENTS.md", "root-π\n---\n[not a source]");
    write_text(workspace.path(), "a/AGENTS.md", "nested-rule");
    let load = evaluate(workspace.path(), &scope_set(&["a"]), None);
    assert!(load.snapshot().valid);
    let mut metadata = load.snapshot_json();
    metadata["scope_dirs"] = serde_json::json!(["a"]);
    validate_frozen_asset(&metadata, load.prompt_suffix()).unwrap();

    let empty = evaluate(&workspace.path().join("missing"), &BTreeSet::new(), None);
    assert!(!empty.snapshot().valid); // Missing workspace itself is not an empty snapshot.
    let empty_workspace = TempDir::new().unwrap();
    let empty = evaluate(empty_workspace.path(), &BTreeSet::new(), None);
    let mut empty_metadata = empty.snapshot_json();
    empty_metadata["scope_dirs"] = serde_json::json!([]);
    validate_frozen_asset(&empty_metadata, "").unwrap();
    assert!(validate_frozen_asset(&empty_metadata, "unexpected").is_err());

    let mut bad_sha = metadata.clone();
    bad_sha["sources"][0]["sha256"] = serde_json::json!("0".repeat(64));
    assert!(validate_frozen_asset(&bad_sha, load.prompt_suffix()).is_err());
    let mut bad_shown = metadata.clone();
    bad_shown["shown"]["AGENTS.md"] = serde_json::json!("0".repeat(64));
    assert!(validate_frozen_asset(&bad_shown, load.prompt_suffix()).is_err());
    let mut bad_budget = metadata.clone();
    bad_budget["budget"]["total_bytes"] = serde_json::json!(1);
    assert!(validate_frozen_asset(&bad_budget, load.prompt_suffix()).is_err());
    let mut bad_scope = metadata.clone();
    bad_scope["scope_dirs"] = serde_json::json!(["."]);
    assert!(validate_frozen_asset(&bad_scope, load.prompt_suffix()).is_err());
    let mut unrelated_scope = metadata.clone();
    unrelated_scope["scope_dirs"] = serde_json::json!(["unrelated"]);
    assert!(validate_frozen_asset(&unrelated_scope, load.prompt_suffix()).is_err());
    let mut bad_order = metadata.clone();
    bad_order["sources"].as_array_mut().unwrap().reverse();
    assert!(validate_frozen_asset(&bad_order, load.prompt_suffix()).is_err());
    assert!(
        validate_frozen_asset(
            &metadata,
            &load.prompt_suffix().replace("nested-rule", "nested-RULE")
        )
        .is_err()
    );
    assert!(validate_frozen_asset(&metadata, &format!("{}extra", load.prompt_suffix())).is_err());
}
