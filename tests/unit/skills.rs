use super::*;
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use tempfile::TempDir;

fn write_skill(root: &std::path::Path, name: &str, contents: &str) {
    let directory = root.join(name);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join(MANIFEST_PATH), contents).unwrap();
}

fn project_skills(workspace: &TempDir) -> std::path::PathBuf {
    workspace.path().join(".agents/skills")
}

fn settings_with(alias: &str, path: &std::path::Path) -> SkillSettings {
    let mut settings = SkillSettings::default();
    settings
        .extra_dirs
        .insert(alias.to_owned(), path.to_path_buf());
    settings
}

fn load_ok(
    workspace: &TempDir,
    user: Option<&std::path::Path>,
    settings: &SkillSettings,
) -> SkillCatalog {
    load(workspace.path(), user, settings)
}

#[test]
fn settings_are_absolute_bounded_and_alias_stable() {
    let root = TempDir::new().unwrap();
    let mut settings = SkillSettings::default();
    assert!(settings.validate().is_ok());
    settings
        .extra_dirs
        .insert("tools".into(), root.path().to_path_buf());
    assert!(settings.validate().is_ok());

    settings
        .extra_dirs
        .insert("bad alias".into(), root.path().to_path_buf());
    assert_eq!(settings.validate(), Err("invalid_extra_alias"));
    settings.extra_dirs.remove("bad alias");
    settings
        .extra_dirs
        .insert("relative".into(), PathBuf::from("relative"));
    assert_eq!(settings.validate(), Err("invalid_extra_path"));
    settings.extra_dirs.remove("relative");
    let mut too_many = SkillSettings::default();
    for index in 0..=MAX_EXTRA_ROOTS {
        too_many
            .extra_dirs
            .insert(format!("x{index}"), root.path().to_path_buf());
    }
    assert_eq!(too_many.validate(), Err("too_many_extra_dirs"));
    let mut disabled = SkillSettings::default();
    disabled.disabled.insert("not-an-id".into());
    assert_eq!(disabled.validate(), Err("invalid_disabled_id"));
    disabled.disabled.clear();
    disabled.disabled.insert("project:valid".into());
    assert!(disabled.validate().is_ok());
}

#[test]
fn dot_path_components_are_not_skill_names() {
    let workspace = TempDir::new().unwrap();
    let manifest = "---\nname: release.notes\n---\nSynthetic skill notes.\n";
    write_skill(&project_skills(&workspace), "release.notes", manifest);
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    let body = catalog.body("release.notes").unwrap();
    assert_eq!(body.id, "project:release.notes");
    assert_eq!(body.content, manifest);

    for name in [".", ".."] {
        let qualified = format!("project:{name}");
        for selector in [name, qualified.as_str()] {
            assert_eq!(
                catalog.resolve(selector).unwrap_err().code,
                "invalid_selector"
            );
        }
        let settings = SkillSettings {
            disabled: [qualified].into(),
            ..SkillSettings::default()
        };
        assert_eq!(settings.validate(), Err("invalid_disabled_id"));
    }
}

#[test]
fn loads_user_project_extra_frontmatter_and_frozen_index() {
    let workspace = TempDir::new().unwrap();
    let user = TempDir::new().unwrap();
    let extra = TempDir::new().unwrap();
    write_skill(
        &project_skills(&workspace),
        "alpha",
        "---\nname: alpha\ndescription: 'Project alpha quoted'\n---\nALPHA BODY\n",
    );
    write_skill(
        &project_skills(&workspace),
        "disabled",
        "---\nname: disabled\ndescription: hidden\n---\nDISABLED BODY\n",
    );
    write_skill(
        user.path(),
        "beta",
        "---\nname: beta\ndescription: >\n  Folded user\n  description\nunknown: ignored\n---\nBETA BODY\n",
    );
    write_skill(
        extra.path(),
        "gamma",
        "---\nname: gamma\ndescription: |\n  Literal extra\n  description\n---\nGAMMA BODY\n",
    );
    let mut settings = settings_with("tools", extra.path());
    settings.disabled.insert("project:disabled".into());
    let catalog = load_ok(&workspace, Some(user.path()), &settings);

    assert_eq!(catalog.resolve("alpha").unwrap(), "project:alpha");
    assert_eq!(catalog.resolve("beta").unwrap(), "user:beta");
    assert_eq!(catalog.resolve("gamma").unwrap(), "extra.tools:gamma");
    assert_eq!(catalog.resolve("project:alpha").unwrap(), "project:alpha");
    assert_eq!(catalog.resolve("disabled").unwrap_err().code, "disabled");

    let body = catalog.body("project:alpha").unwrap();
    assert_eq!(body.id, "project:alpha");
    assert_eq!(body.source, "project");
    assert_eq!(body.name, "alpha");
    assert_eq!(body.path, MANIFEST_PATH);
    assert_eq!(
        body.content,
        "---\nname: alpha\ndescription: 'Project alpha quoted'\n---\nALPHA BODY\n"
    );
    assert_eq!(body.bytes, body.content.len());
    assert_eq!(body.sha256, sha256(body.content.as_bytes()));
    assert_eq!(body.manifest_sha256.len(), 64);

    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    let entries = metadata["entries"].as_array().unwrap();
    let ids: Vec<&str> = entries
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "user:beta",
            "project:alpha",
            "extra.tools:gamma",
            "builtin:office"
        ]
    );
    assert_eq!(metadata["disabled"], json!(["project:disabled"]));
    assert_eq!(entries[0]["description"], "Folded user description");
    assert_eq!(entries[1]["description"], "Project alpha quoted");
    assert_eq!(entries[2]["description"], "Literal extra\ndescription");
    assert!(rendered.contains("user:beta"));
    assert!(rendered.contains("project:alpha"));
    assert!(rendered.contains("extra.tools:gamma"));
    assert!(!rendered.contains("ALPHA BODY"));
    assert!(!rendered.contains("BETA BODY"));
    assert_eq!(metadata["selection"], Value::Null);
    assert!(metadata.get("selection_error").is_none());

    let (selected_metadata, selected_rendered) = catalog.frozen(Some("gamma"));
    validate_frozen_asset(&selected_metadata, &selected_rendered).unwrap();
    assert_eq!(selected_metadata["selection"]["id"], "extra.tools:gamma");
    assert_eq!(selected_metadata["selection"]["path"], MANIFEST_PATH);
    assert!(selected_rendered.contains("GAMMA BODY"));
    assert!(selected_rendered.contains("Literal extra description"));

    let (bad_metadata, bad_rendered) = catalog.frozen(Some("missing"));
    assert_eq!(bad_metadata["selection"], Value::Null);
    assert_eq!(bad_metadata["selection_error"]["code"], "not_found");
    assert!(!bad_rendered.contains("GAMMA BODY"));
    validate_frozen_asset(&bad_metadata, &bad_rendered).unwrap();
}

#[test]
fn frontmatter_name_mismatch_and_unknown_keys() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "good",
        "---\nname: good\ndescription: \"line one\\nline two\"\nunknown:\n  nested: permission\n---\nGOOD BODY\n",
    );
    write_skill(
        &root,
        "wrong-dir",
        "---\nname: different\ndescription: bad\n---\nWRONG BODY\n",
    );
    write_skill(
        &root,
        "unterminated",
        "---\nname: unterminated\ndescription: bad\nUNTERMINATED BODY\n",
    );
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    assert_eq!(catalog.resolve("good").unwrap(), "project:good");
    assert_eq!(
        catalog.body("good").unwrap().content,
        "---\nname: good\ndescription: \"line one\\nline two\"\nunknown:\n  nested: permission\n---\nGOOD BODY\n"
    );
    assert_eq!(catalog.resolve("wrong-dir").unwrap_err().code, "not_found");
    assert_eq!(
        catalog.resolve("unterminated").unwrap_err().code,
        "not_found"
    );
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    assert_eq!(metadata["entries"][0]["description"], "line one\nline two");
    let diagnostics: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(diagnostics.contains(&"invalid_skill_name"));
    assert!(diagnostics.contains(&"invalid_manifest"));
}

#[test]
fn offline_frozen_validation_rejects_tampering() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "alpha",
        "---\nname: alpha\ndescription: alpha description\n---\nALPHA BODY\n",
    );
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    let (metadata, rendered) = catalog.frozen(Some("alpha"));
    validate_frozen_asset(&metadata, &rendered).unwrap();

    let mut changed = metadata.clone();
    changed["entries"][0]["description"] = json!("tampered");
    assert!(validate_frozen_asset(&changed, &rendered).is_err());

    let mut changed = metadata.clone();
    changed["entries"][0]["sha256"] = json!("0".repeat(64));
    assert!(validate_frozen_asset(&changed, &rendered).is_err());

    let mut changed = metadata.clone();
    changed["selection"]["sha256"] = json!("0".repeat(64));
    assert!(validate_frozen_asset(&changed, &rendered).is_err());

    let mut changed = metadata.clone();
    changed["index"]["bytes"] = json!(1);
    assert!(validate_frozen_asset(&changed, &rendered).is_err());

    let mut changed = metadata.clone();
    changed["rendered"]["sha256"] = json!("0".repeat(64));
    assert!(validate_frozen_asset(&changed, &rendered).is_err());

    let mut tampered_rendered = rendered.clone();
    tampered_rendered.push_str("extra");
    assert!(validate_frozen_asset(&metadata, &tampered_rendered).is_err());

    let body = catalog.body("alpha").unwrap();
    let content = serde_json::to_value(&body).unwrap();
    validate_content(&content).unwrap();
    let mut changed = content.clone();
    changed["content"] = json!("changed");
    assert!(validate_content(&changed).is_err());
    let mut changed = content.clone();
    changed["bytes"] = json!(1);
    assert!(validate_content(&changed).is_err());
    let mut changed = content.clone();
    changed["path"] = json!("../SKILL.md");
    assert!(validate_content(&changed).is_err());
}

#[test]
fn resources_validate_paths_manifest_and_cache() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "alpha",
        "---\nname: alpha\ndescription: alpha\n---\nALPHA BODY\n",
    );
    fs::create_dir_all(root.join("alpha/docs")).unwrap();
    fs::write(root.join("alpha/docs/note.txt"), "first resource\n").unwrap();
    let catalog = load_ok(&workspace, None, &SkillSettings::default());

    let resource = catalog.resource("project:alpha", "docs/note.txt").unwrap();
    assert_eq!(resource.id, "project:alpha");
    assert_eq!(resource.path, "docs/note.txt");
    assert_eq!(resource.content, "first resource\n");
    assert_eq!(resource.bytes, resource.content.len());
    assert_eq!(resource.sha256, sha256(resource.content.as_bytes()));
    validate_content(&serde_json::to_value(&resource).unwrap()).unwrap();

    fs::write(root.join("alpha/docs/note.txt"), "changed resource\n").unwrap();
    assert_eq!(
        catalog
            .resource("project:alpha", "docs/note.txt")
            .unwrap()
            .content,
        "first resource\n"
    );

    for path in [
        "../note.txt",
        "/etc/passwd",
        "docs//note.txt",
        "docs/../note.txt",
        "docs//x",
        ".git/config",
        ".ssh/id_rsa",
        ".env",
        "docs\\note.txt",
    ] {
        assert!(
            catalog.resource("project:alpha", path).is_err(),
            "resource path must be rejected: {path}"
        );
    }

    fs::remove_file(root.join("alpha/SKILL.md")).unwrap();
    assert_eq!(
        catalog
            .resource("project:alpha", "docs/new.txt")
            .unwrap_err()
            .code,
        "skill_changed"
    );
    assert!(
        catalog
            .body("alpha")
            .unwrap()
            .content
            .contains("ALPHA BODY")
    );
}

#[tokio::test]
async fn skill_resource_and_file_read_share_sensitive_names() {
    const DENIED: [&str; 2] = ["guides/MANUAL.KEY", "SeCrEtS.example/note.txt"];
    const ALLOWED: &str = "guides/MANUAL.KEY.txt";
    const TEXT: &str = "fixture only\n";

    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "alpha",
        "---\nname: alpha\ndescription: alpha\n---\nbody\n",
    );
    let directory = root.join("alpha");
    for path in DENIED.into_iter().chain([ALLOWED]) {
        let file = directory.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, TEXT).unwrap();
    }
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    let host = crate::tools::ToolHost::new(&directory, Default::default()).unwrap();
    let read = |path: &str| host.prepare(uuid::Uuid::new_v4(), "file.read", json!({"path":path}));
    for path in DENIED {
        assert_eq!(
            read(path).unwrap_err().code,
            "sensitive_path_denied",
            "{path}"
        );
        assert_eq!(
            catalog.resource("project:alpha", path).unwrap_err().code,
            "sensitive_resource",
            "{path}"
        );
    }
    let resource = catalog.resource("project:alpha", ALLOWED).unwrap();
    assert_eq!(resource.content, TEXT);
    let normal = host
        .execute(
            read(ALLOWED).unwrap(),
            tokio_util::sync::CancellationToken::new(),
            Box::new(|| Ok(())),
        )
        .await;
    assert_eq!(normal.result["preview"], TEXT);

    // Even a populated step cache cannot authorize a new resource request.
    let path = DENIED[0];
    catalog.inner.resource_cache.lock().unwrap().insert(
        ("project:alpha".into(), path.into()),
        SkillContent {
            path: path.into(),
            ..resource
        },
    );
    assert_eq!(
        catalog.resource("project:alpha", path).unwrap_err().code,
        "sensitive_resource"
    );
}

#[test]
fn resource_symlink_and_manifest_change_fail_closed() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "alpha",
        "---\nname: alpha\ndescription: alpha\n---\nALPHA BODY\n",
    );
    fs::create_dir_all(root.join("alpha/docs")).unwrap();
    fs::write(root.join("alpha/docs/real.txt"), "real\n").unwrap();
    symlink("real.txt", root.join("alpha/docs/link.txt")).unwrap();
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    let error = catalog
        .resource("project:alpha", "docs/link.txt")
        .unwrap_err();
    assert_eq!(error.code, "not_regular_file");

    fs::write(
        root.join("alpha/SKILL.md"),
        "---\nname: alpha\ndescription: changed\n---\nCHANGED\n",
    )
    .unwrap();
    let error = catalog
        .resource("project:alpha", "docs/real.txt")
        .unwrap_err();
    assert_eq!(error.code, "skill_changed");
}

#[test]
fn symlinked_skill_and_root_overlap_are_diagnostics_not_entries() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "real",
        "---\nname: real\ndescription: real\n---\nREAL\n",
    );
    symlink(root.join("real"), root.join("linked")).unwrap();
    let mut settings = SkillSettings::default();
    let mut alias = std::collections::BTreeMap::new();
    alias.insert("duplicate".into(), root.clone());
    settings.extra_dirs = alias;
    let catalog = load_ok(&workspace, None, &settings);
    assert_eq!(catalog.resolve("real").unwrap(), "project:real");
    assert!(catalog.resolve("linked").is_err());
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    let diagnostics: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(diagnostics.contains(&"root_overlap"));
    assert!(diagnostics.contains(&"skill_symlink"));
    let entries = metadata["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
}

#[test]
fn ambiguous_names_require_source_and_disabled_does_not_enter_entries() {
    let workspace = TempDir::new().unwrap();
    let user = TempDir::new().unwrap();
    write_skill(
        &project_skills(&workspace),
        "same",
        "---\nname: same\ndescription: project\n---\nPROJECT\n",
    );
    write_skill(
        user.path(),
        "same",
        "---\nname: same\ndescription: user\n---\nUSER\n",
    );
    let mut settings = SkillSettings::default();
    settings.disabled.insert("project:same".into());
    let catalog = load_ok(&workspace, Some(user.path()), &settings);
    assert_eq!(catalog.resolve("same").unwrap(), "user:same");
    assert_eq!(
        catalog.resolve("project:same").unwrap_err().code,
        "disabled"
    );
    assert_eq!(
        catalog
            .resource("project:same", "docs/note.txt")
            .unwrap_err()
            .code,
        "disabled"
    );
    assert_eq!(catalog.body("project:same").unwrap_err().code, "disabled");
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    assert_eq!(metadata["entries"].as_array().unwrap().len(), 2);
    assert_eq!(metadata["disabled"], json!(["project:same"]));

    let user_disabled = SkillSettings {
        disabled: ["user:same".to_owned()].into_iter().collect(),
        ..SkillSettings::default()
    };
    let catalog = load_ok(&workspace, Some(user.path()), &user_disabled);
    assert_eq!(catalog.resolve("same").unwrap(), "project:same");
    assert_eq!(catalog.resolve("user:same").unwrap_err().code, "disabled");
}

#[test]
fn limits_and_bad_manifests_are_diagnostics() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    write_skill(
        &root,
        "too-large",
        &"---\nname: too-large\ndescription: large\n---\n"
            .to_owned()
            .chars()
            .chain(std::iter::repeat_n('x', MAX_MANIFEST_BYTES))
            .collect::<String>(),
    );
    write_skill(
        &root,
        "not-utf8",
        "---\nname: not-utf8\ndescription: bad\n---\nBODY\n",
    );
    fs::write(root.join("not-utf8/SKILL.md"), [0xff, 0xfe, 0xfd]).unwrap();
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    assert!(catalog.resolve("too-large").is_err());
    assert!(catalog.resolve("not-utf8").is_err());
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    let diagnostics: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(diagnostics.contains(&"manifest_too_large"));
    assert!(diagnostics.contains(&"invalid_manifest"));
}

#[test]
fn ambiguous_enabled_names_return_sorted_candidates() {
    let workspace = TempDir::new().unwrap();
    let user = TempDir::new().unwrap();
    write_skill(
        &project_skills(&workspace),
        "same",
        "---\nname: same\ndescription: project\n---\nPROJECT\n",
    );
    write_skill(
        user.path(),
        "same",
        "---\nname: same\ndescription: user\n---\nUSER\n",
    );
    let catalog = load_ok(&workspace, Some(user.path()), &SkillSettings::default());
    let error = catalog.resolve("same").unwrap_err();
    assert_eq!(error.code, "ambiguous");
    assert_eq!(error.candidates, vec!["project:same", "user:same"]);
    assert_eq!(catalog.resolve("project:same").unwrap(), "project:same");
    assert_eq!(catalog.resolve("user:same").unwrap(), "user:same");
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    assert_eq!(metadata["entries"].as_array().unwrap().len(), 3);
}

#[test]
fn root_manifest_symlinks_and_hardlinks_fail_closed() {
    let workspace = TempDir::new().unwrap();
    let user = TempDir::new().unwrap();
    let real_user = TempDir::new().unwrap();
    write_skill(
        &project_skills(&workspace),
        "alpha",
        "---\nname: alpha\ndescription: alpha\n---\nALPHA\n",
    );
    let linked_root = user.path().join("linked-root");
    symlink(real_user.path(), &linked_root).unwrap();
    let catalog = load_ok(&workspace, Some(&linked_root), &SkillSettings::default());
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    let diagnostics: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(diagnostics.contains(&"root_symlink"));

    let root = project_skills(&workspace);
    let sibling = TempDir::new().unwrap();
    write_skill(
        sibling.path(),
        "outside",
        "---\nname: outside\ndescription: outside\n---\nOUTSIDE\n",
    );
    symlink(sibling.path().join("outside"), root.join("linked-skill")).unwrap();
    let skill = root.join("manifest-link");
    fs::create_dir_all(&skill).unwrap();
    symlink(
        sibling.path().join("outside/SKILL.md"),
        skill.join("SKILL.md"),
    )
    .unwrap();
    let hard = root.join("manifest-hard");
    fs::create_dir_all(&hard).unwrap();
    fs::write(
        hard.join("SKILL.md"),
        "---\nname: manifest-hard\ndescription: hard\n---\nHARD\n",
    )
    .unwrap();
    fs::hard_link(hard.join("SKILL.md"), hard.join("SKILL.copy")).unwrap();
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    let diagnostics: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(diagnostics.contains(&"skill_symlink"));
    assert!(diagnostics.contains(&"not_regular_file"));
    assert!(catalog.resolve("linked-skill").is_err());
    assert!(catalog.resolve("manifest-link").is_err());
    assert!(catalog.resolve("manifest-hard").is_err());
}

#[test]
fn skill_count_is_bounded_and_root_missing_is_diagnostic() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    for index in 0..MAX_SKILLS + 1 {
        write_skill(
            &root,
            &format!("s{index:02}"),
            &format!("---\nname: s{index:02}\ndescription: bounded\n---\nBODY\n"),
        );
    }
    let missing = TempDir::new().unwrap().path().join("missing");
    let mut settings = SkillSettings::default();
    settings.extra_dirs.insert("missing".into(), missing);
    let catalog = load_ok(&workspace, None, &settings);
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();
    assert_eq!(metadata["entries"].as_array().unwrap().len(), MAX_SKILLS);
    let diagnostics: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(diagnostics.contains(&"too_many_skills"));
    assert!(diagnostics.contains(&"root_missing"));
    assert!(rendered.len() <= MAX_INDEX_BYTES);
}

#[test]
fn frozen_entry_order_tamper_is_rejected() {
    let workspace = TempDir::new().unwrap();
    let user = TempDir::new().unwrap();
    write_skill(
        &project_skills(&workspace),
        "zeta",
        "---\nname: zeta\ndescription: zeta\n---\nZETA\n",
    );
    write_skill(
        user.path(),
        "alpha",
        "---\nname: alpha\ndescription: alpha\n---\nALPHA\n",
    );
    let catalog = load_ok(&workspace, Some(user.path()), &SkillSettings::default());
    let (metadata, rendered) = catalog.frozen(None);
    let mut changed = metadata.clone();
    let entries = changed["entries"].as_array_mut().unwrap();
    entries.swap(0, 1);
    assert!(validate_frozen_asset(&changed, &rendered).is_err());
}

#[test]
fn frozen_limits_are_bounded_and_diagnostics_truncate_deterministically() {
    let workspace = TempDir::new().unwrap();
    let root = project_skills(&workspace);
    // Exactly the per-root entry cap, each with an unterminated frontmatter so
    // every child contributes one bad-input diagnostic without becoming an entry.
    for index in 0..MAX_ENTRIES_PER_ROOT {
        write_skill(
            &root,
            &format!("bad{index:03}"),
            &format!("---\nname: bad{index:03}\n"),
        );
    }
    let mut settings = SkillSettings::default();
    for alias in ["missing-a", "missing-b"] {
        settings.extra_dirs.insert(
            alias.to_owned(),
            workspace.path().join(format!("absent-{alias}")),
        );
    }
    let catalog = load_ok(&workspace, None, &settings);
    let (metadata, rendered) = catalog.frozen(None);
    validate_frozen_asset(&metadata, &rendered).unwrap();

    let diagnostics = metadata["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), MAX_FROZEN_DIAGNOSTICS);
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "too_many_diagnostics")
    );
    let (again, again_rendered) = catalog.frozen(None);
    assert_eq!(metadata, again, "frozen diagnostics must be deterministic");
    assert_eq!(rendered, again_rendered);
}
#[test]
fn frozen_validation_rejects_oversized_fixed_arrays_early() {
    let workspace = TempDir::new().unwrap();
    let (base, rendered) = load_ok(&workspace, None, &SkillSettings::default()).frozen(None);
    validate_frozen_asset(&base, &rendered).unwrap();
    assert_eq!(MAX_FROZEN_DIAGNOSTICS, 256);
    assert_eq!(MAX_FROZEN_CANDIDATES, 256);

    let mut settings = SkillSettings::default();
    for index in 0..=MAX_SKILLS * 8 {
        settings.disabled.insert(format!("project:d{index:03}"));
    }
    assert_eq!(settings.validate(), Err("too_many_disabled"));

    let mut disabled = base.clone();
    disabled["disabled"] = json!(
        (0..=MAX_SKILLS * 8)
            .map(|index| format!("project:d{index:03}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        validate_frozen_asset(&disabled, &rendered),
        Err("invalid_frozen_disabled")
    );

    let mut diagnostics = base.clone();
    diagnostics["diagnostics"] = json!(
        (0..=MAX_FROZEN_DIAGNOSTICS)
            .map(|_| json!({"code":"x"}))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        validate_frozen_asset(&diagnostics, &rendered),
        Err("invalid_frozen_diagnostics")
    );

    let mut candidates = base.clone();
    candidates["selection_error"] = json!({
        "code":"ambiguous",
        "candidates":(0..=MAX_FROZEN_CANDIDATES)
            .map(|index| format!("project:c{index:03}"))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        validate_frozen_asset(&candidates, &rendered),
        Err("invalid_frozen_selection")
    );
}

#[test]
fn sources_report_available_missing_and_invalid_roots_in_order() {
    let workspace = TempDir::new().unwrap();
    let user = TempDir::new().unwrap();
    write_skill(user.path(), "alpha", "---\nname: alpha\n---\nALPHA\n");
    write_skill(
        &project_skills(&workspace),
        "beta",
        "---\nname: beta\n---\nBETA\n",
    );
    let extra = TempDir::new().unwrap();
    let missing = TempDir::new().unwrap().path().join("missing");
    let link_parent = TempDir::new().unwrap();
    let linked = link_parent.path().join("linked-skills");
    symlink(extra.path(), &linked).unwrap();
    let mut settings = SkillSettings::default();
    settings
        .extra_dirs
        .insert("a-missing".into(), missing.clone());
    settings.extra_dirs.insert("b-link".into(), linked.clone());
    settings
        .extra_dirs
        .insert("z-extra".into(), extra.path().to_path_buf());
    let catalog = load_ok(&workspace, Some(user.path()), &settings);

    let sources = catalog.sources();
    assert_eq!(sources.len(), 6);
    assert_eq!(sources[0]["source"], "user");
    assert_eq!(sources[0]["label"], "user");
    assert_eq!(sources[0]["state"], "available");
    assert_eq!(
        sources[0]["path"],
        json!(fs::canonicalize(user.path()).unwrap().to_string_lossy())
    );
    assert_eq!(sources[1]["source"], "project");
    assert_eq!(sources[1]["state"], "available");
    assert_eq!(
        sources[1]["path"],
        json!(
            fs::canonicalize(project_skills(&workspace))
                .unwrap()
                .to_string_lossy()
        )
    );
    assert_eq!(sources[2]["source"], "extra.a-missing");
    assert_eq!(sources[2]["state"], "missing");
    assert_eq!(
        sources[2]["path"],
        json!(missing.to_string_lossy().into_owned())
    );
    assert_eq!(sources[3]["source"], "extra.b-link");
    assert_eq!(sources[3]["state"], "invalid");
    assert_eq!(
        sources[3]["path"],
        json!(linked.to_string_lossy().into_owned())
    );
    assert_eq!(sources[4]["source"], "extra.z-extra");
    assert_eq!(sources[4]["state"], "available");
    assert_eq!(sources[5]["source"], "builtin");
    assert_eq!(sources[5]["state"], "available");

    let (metadata, _) = catalog.frozen(None);
    let codes: Vec<&str> = metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"root_symlink"));
    assert!(codes.contains(&"root_missing"));
}

#[test]
fn builtin_office_skill_loads_reads_script_shadows_and_disables() {
    let workspace = TempDir::new().unwrap();
    let catalog = load_ok(&workspace, None, &SkillSettings::default());
    assert_eq!(catalog.resolve("office").unwrap(), "builtin:office");
    assert_eq!(catalog.resolve("builtin:office").unwrap(), "builtin:office");

    let body = catalog.body("builtin:office").unwrap();
    assert_eq!(body.source, "builtin");
    assert_eq!(body.path, MANIFEST_PATH);
    assert!(body.content.contains("scripts/inspect_office.py"));

    let script = catalog
        .resource("builtin:office", "scripts/inspect_office.py")
        .unwrap();
    assert_eq!(script.source, "builtin");
    assert_eq!(script.path, "scripts/inspect_office.py");
    assert!(script.content.contains("def inspect_docx"));

    // Invalid/sensitive/missing resource paths fail closed on builtin skills too.
    assert_eq!(
        catalog
            .resource("builtin:office", "../SKILL.md")
            .unwrap_err()
            .code,
        "invalid_resource"
    );
    assert_eq!(
        catalog.resource("builtin:office", ".env").unwrap_err().code,
        "sensitive_resource"
    );
    assert_eq!(
        catalog
            .resource("builtin:office", "scripts/missing.py")
            .unwrap_err()
            .code,
        "resource_not_found"
    );

    // Offline frozen validation accepts builtin:office.
    let (metadata, rendered) = catalog.frozen(Some("builtin:office"));
    validate_frozen_asset(&metadata, &rendered).unwrap();
    assert_eq!(metadata["selection"]["id"], "builtin:office");

    // Project skill named "office" cleanly shadows bare "office" without ambiguity.
    write_skill(
        &project_skills(&workspace),
        "office",
        "---\nname: office\ndescription: custom project office\n---\nCUSTOM\n",
    );
    let shadowed = load_ok(&workspace, None, &SkillSettings::default());
    assert_eq!(shadowed.resolve("office").unwrap(), "project:office");
    assert_eq!(
        shadowed.resolve("builtin:office").unwrap(),
        "builtin:office"
    );

    // Disabling builtin:office removes it from entries and blocks body/resource reads.
    let mut settings = SkillSettings::default();
    settings.disabled.insert("builtin:office".into());
    let disabled_cat = load_ok(&workspace, None, &settings);
    assert_eq!(
        disabled_cat.resolve("builtin:office").unwrap_err().code,
        "disabled"
    );
    assert_eq!(
        disabled_cat.body("builtin:office").unwrap_err().code,
        "disabled"
    );
    assert_eq!(
        disabled_cat
            .resource("builtin:office", "scripts/inspect_office.py")
            .unwrap_err()
            .code,
        "disabled"
    );
    let (dmeta, drendered) = disabled_cat.frozen(None);
    validate_frozen_asset(&dmeta, &drendered).unwrap();
    assert!(
        dmeta["disabled"]
            .as_array()
            .unwrap()
            .contains(&json!("builtin:office"))
    );
}
