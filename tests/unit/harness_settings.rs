use super::*;
use crate::tools::{ExecutorSpec, ToolSettings};
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn editable() -> EditableSettings {
    EditableSettings {
        runtime: RuntimeSettings::default(),
        prompts: PromptSettings::default(),
        tools: ToolSettings::default(),
    }
}

fn file(revision: u64) -> HarnessSettingsFile {
    let editable = editable();
    HarnessSettingsFile {
        version: SETTINGS_VERSION,
        revision,
        runtime: editable.runtime,
        prompts: editable.prompts,
        tools: editable.tools,
    }
}

fn owner(root: &tempfile::TempDir) -> HarnessSettings {
    HarnessSettings::new(root.path().join("data"), editable())
}

fn write_raw(root: &tempfile::TempDir, bytes: &[u8]) {
    let data = root.path().join("data");
    fs::create_dir_all(&data).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    let path = data.join(SETTINGS_FILE);
    fs::write(&path, bytes).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn roundtrip_revision_and_private_permissions() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    assert!(owner.load().unwrap().is_none());
    assert!(!owner.path().exists());

    owner.save(&file(7)).unwrap();
    #[cfg(unix)]
    {
        assert_eq!(
            fs::metadata(owner.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(root.path().join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let loaded = owner.load().unwrap().unwrap();
    assert_eq!(loaded.version, SETTINGS_VERSION);
    assert_eq!(loaded.revision, 7);
    let value: Value = serde_json::from_slice(&fs::read(owner.path()).unwrap()).unwrap();
    let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        vec![
            "prompts".to_owned(),
            "revision".to_owned(),
            "runtime".to_owned(),
            "tools".to_owned(),
            "version".to_owned()
        ]
    );
    // The file never carries the non-editable host scopes.
    for forbidden in [
        "provider",
        "catalog",
        "data_dir",
        "workspace_dir",
        "ingress",
        "max_clients",
        "api_key",
    ] {
        assert!(!value.to_string().contains(forbidden));
    }
}

#[test]
fn absent_reset_removes_and_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    owner.reset().unwrap();
    owner.save(&file(1)).unwrap();
    assert!(owner.path().exists());
    owner.reset().unwrap();
    assert!(!owner.path().exists());
    owner.reset().unwrap();
    assert!(owner.load().unwrap().is_none());
}

#[test]
fn rejects_invalid_json_version_and_unknown_fields() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    write_raw(&root, b"not json");
    assert_eq!(owner.load().err().unwrap().kind(), "invalid");

    let mut value = serde_json::to_value(file(1)).unwrap();
    value["version"] = serde_json::json!(2);
    write_raw(&root, serde_json::to_vec(&value).unwrap().as_slice());
    assert_eq!(owner.load().err().unwrap().kind(), "invalid");

    let mut value = serde_json::to_value(file(1)).unwrap();
    value["secret"] = serde_json::json!("must be rejected");
    write_raw(&root, serde_json::to_vec(&value).unwrap().as_slice());
    assert_eq!(owner.load().err().unwrap().kind(), "invalid");

    let mut value = serde_json::to_value(file(1)).unwrap();
    value["runtime"]["unknown_runtime_field"] = serde_json::json!(1);
    write_raw(&root, serde_json::to_vec(&value).unwrap().as_slice());
    assert_eq!(owner.load().err().unwrap().kind(), "invalid");

    write_raw(&root, &[0xff, 0xfe, 0xfd]);
    assert_eq!(owner.load().err().unwrap().kind(), "invalid");
}

#[test]
fn rejects_oversized_insecure_and_symlinked_files() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    write_raw(&root, &vec![b'{'; MAX_SETTINGS_BYTES + 1]);
    assert_eq!(owner.load().err().unwrap().kind(), "oversized");

    owner.save(&file(1)).unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(owner.path(), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(owner.load().err().unwrap().kind(), "insecure");

        let target = owner.path();
        fs::remove_file(&target).unwrap();
        let elsewhere = root.path().join("elsewhere.json");
        fs::write(&elsewhere, serde_json::to_vec(&file(1)).unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        assert_eq!(owner.load().err().unwrap().kind(), "insecure");
    }
}

#[cfg(unix)]
#[test]
fn save_rejects_insecure_data_directory() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
    let owner = HarnessSettings::new(&data, editable());
    assert_eq!(owner.save(&file(1)).unwrap_err().kind(), "insecure");
    assert!(!owner.path().exists());
}

#[test]
fn invalid_save_never_replaces_the_previous_file() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    owner.save(&file(3)).unwrap();
    let before = fs::read(owner.path()).unwrap();
    let mut invalid = file(4);
    invalid.runtime.empty_reply_limit = 0;
    assert_eq!(owner.save(&invalid).unwrap_err().kind(), "invalid");
    assert_eq!(fs::read(owner.path()).unwrap(), before);
    assert_eq!(owner.load().unwrap().unwrap().revision, 3);
}

#[test]
fn runtime_and_prompt_validation_bounds() {
    let mut settings = editable();
    settings.runtime.max_steps = 10_001;
    settings.runtime.max_turn_seconds = 0;
    assert!(settings.validate().is_ok());
    settings.runtime.empty_reply_limit = 0;
    assert!(settings.validate().is_err());
    settings.runtime.empty_reply_limit = 3;
    settings.runtime.compaction.l1_preview_bytes = 512;
    settings.runtime.compaction.l1_min_result_bytes = 256;
    assert!(settings.validate().is_err());
    settings.runtime.compaction = Default::default();

    let mut settings = editable();
    settings.prompts.global = Some("x".repeat(128 * 1024 + 1));
    assert!(settings.validate().is_err());
    settings.prompts.global = Some("valid prompt".into());
    assert!(settings.validate().is_ok());
}

#[test]
fn tool_validation_bounds_and_executors() {
    let mut tools = ToolSettings::default();
    assert!(tools.validate().is_ok());
    tools.timeout_ms = 0;
    assert!(tools.validate().is_err());
    tools.timeout_ms = 300_001;
    assert!(tools.validate().is_err());
    let tools = ToolSettings {
        preview_bytes: 0,
        ..ToolSettings::default()
    };
    assert!(tools.validate().is_err());
    let mut tools = ToolSettings {
        preview_bytes: 1,
        ..ToolSettings::default()
    };
    tools.preview_bytes = tools.max_output_bytes + 1;
    assert!(tools.validate().is_err());
    let mut tools = ToolSettings {
        max_file_bytes: 0,
        ..ToolSettings::default()
    };
    assert!(tools.validate().is_err());
    tools.max_file_bytes = 64 * 1024 * 1024 + 1;
    assert!(tools.validate().is_err());

    #[cfg(unix)]
    let shell_program = "/bin/sh";
    #[cfg(windows)]
    let shell_program = r"C:\Windows\System32\cmd.exe";
    let valid = ExecutorSpec {
        program: std::path::PathBuf::from(shell_program),
        env_allowlist: vec!["PATH".into(), "LANG".into()],
    };
    let mut executors = BTreeMap::new();
    executors.insert("shell".into(), valid.clone());
    let mut tools = ToolSettings {
        executors,
        ..ToolSettings::default()
    };
    assert!(tools.validate().is_ok());
    tools.executors.insert("bad name!".into(), valid.clone());
    assert!(tools.validate().is_err());
    tools.executors.remove("bad name!");

    for (name, spec) in [
        (
            "relative",
            ExecutorSpec {
                program: "sh".into(),
                env_allowlist: vec![],
            },
        ),
        (
            "nul",
            ExecutorSpec {
                program: std::path::PathBuf::from("/bin/with\0nul"),
                env_allowlist: vec![],
            },
        ),
        (
            "empty",
            ExecutorSpec {
                program: std::path::PathBuf::new(),
                env_allowlist: vec![],
            },
        ),
        (
            "env",
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec!["BAD-NAME".into()],
            },
        ),
        (
            "python",
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec!["PYTHONPATH".into()],
            },
        ),
        (
            "provider",
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec!["PA_PROVIDER_API_KEY".into()],
            },
        ),
        (
            "java",
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec!["JAVA_TOOL_OPTIONS".into()],
            },
        ),
    ] {
        tools.executors.insert(name.into(), spec);
        assert!(tools.validate().is_err(), "{name}");
        tools.executors.remove(name);
    }
    tools.executors.insert(
        "cwd".into(),
        ExecutorSpec {
            program: std::path::PathBuf::from(shell_program),
            env_allowlist: vec![],
        },
    );
    assert!(tools.validate().is_ok());
    assert!(same_tools(&tools, &tools.clone()));
    let mut different = tools.clone();
    different.timeout_ms += 1;
    assert!(!same_tools(&tools, &different));
}

#[test]
fn read_only_projection_is_explicit_and_value_free_on_errors() {
    let read_only = HarnessReadOnly {
        data_dir: "/srv/data".into(),
        workspace_dir: "/srv/work".into(),
        max_clients: 4,
        ingress_name: "webui".into(),
    };
    let value = read_only.to_value();
    assert_eq!(value["data_dir"], "/srv/data");
    assert_eq!(value["workspace_dir"], "/srv/work");
    assert_eq!(value["max_clients"], 4);
    assert_eq!(value["ingress"]["name"], "webui");

    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    write_raw(&root, b"{}");
    let error = owner.load().err().unwrap();
    let text = error.to_string();
    assert!(!text.contains(root.path().to_str().unwrap()));
    assert_eq!(error.warning_code(), "settings_file_invalid");
}

#[test]
fn legacy_v1_approval_fields_are_discarded_only_on_disk() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    let mut saved = file(17);
    saved.runtime.max_steps = 27;
    saved.prompts.workspace = Some("fixture".into());
    saved.tools.timeout_ms = 1234;
    let current = serde_json::to_value(&saved).unwrap();
    for retired in [
        serde_json::json!({"auto_approve": true}),
        serde_json::json!({"approval_model": null}),
        serde_json::json!({"auto_approve": false, "approval_model": {"provider_id":"p","model_id":"m"}}),
    ] {
        let mut old = current.clone();
        old["runtime"]
            .as_object_mut()
            .unwrap()
            .extend(retired.as_object().unwrap().clone());
        let original = serde_json::to_vec(&old).unwrap();
        write_raw(&root, &original);
        let loaded = owner.load().unwrap().unwrap();
        assert_eq!(fs::read(owner.path()).unwrap(), original);
        assert_eq!(serde_json::to_value(&loaded).unwrap(), current);
        owner.save(&loaded).unwrap();
        let written: Value = serde_json::from_slice(&fs::read(owner.path()).unwrap()).unwrap();
        assert_eq!(written, current);
        assert_eq!(
            serde_json::to_value(owner.load().unwrap().unwrap()).unwrap(),
            current
        );
    }
}

#[test]
fn legacy_fields_do_not_mask_malformed_or_unsupported_settings() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    // Raw JSON, not Value: a map would silently erase duplicate keys.
    for (version, fields) in [
        (2, r#""auto_approve":true"#),
        (1, r#""auto_approve":true,"unknown":0"#),
        (1, r#""auto_approve":true,"max_steps":"1""#),
        (1, r#""auto_approve":null"#),
        (1, r#""approval_model":false"#),
        (1, r#""approval_model":{"provider_id":"p"}"#),
        (
            1,
            r#""approval_model":{"provider_id":"p","model_id":"m","unknown":false}"#,
        ),
        (1, r#""auto_approve":true,"auto_approve":false"#),
        (1, r#""approval_model":null,"approval_model":null"#),
        (1, r#""auto_approve":true,"max_steps":1,"max_steps":2"#),
        (
            1,
            r#""auto_approve":true,"compaction":{"enabled":true,"enabled":false}"#,
        ),
    ] {
        let raw = format!(
            r#"{{"version":{version},"revision":1,"prompts":{{}},"tools":{{}},"runtime":{{{fields}}}}}"#
        );
        write_raw(&root, raw.as_bytes());
        assert_eq!(owner.load().err().expect("must reject").kind(), "invalid");
    }
}

#[test]
fn source_and_file_shape_are_stable() {
    assert_eq!(HarnessSource::Settings.as_str(), "settings");
    assert_eq!(HarnessSource::Config.as_str(), "config");
    let serialized = serde_json::to_value(file(0)).unwrap();
    assert_eq!(serialized["version"], 1);
    assert_eq!(serialized["revision"], 0);
    assert!(serialized["runtime"]["compaction"].is_object());
    assert!(serialized["tools"]["timeout_ms"].is_u64());
}

#[test]
fn same_tools_ignores_env_allowlist_order_but_not_multiplicity() {
    let mut tools = ToolSettings::default();
    tools.executors.insert(
        "sh".into(),
        ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec!["PATH".into(), "LANG".into()],
        },
    );
    let mut reordered = tools.clone();
    reordered
        .executors
        .get_mut("sh")
        .unwrap()
        .env_allowlist
        .reverse();
    assert!(same_tools(&tools, &reordered));
    let mut duplicate = tools.clone();
    duplicate
        .executors
        .get_mut("sh")
        .unwrap()
        .env_allowlist
        .push("PATH".into());
    assert!(!same_tools(&tools, &duplicate));
    let mut changed_program = tools.clone();
    changed_program.executors.get_mut("sh").unwrap().program = "/bin/echo".into();
    assert!(!same_tools(&tools, &changed_program));
}

#[test]
fn schema_exposes_l2_enabled_and_old_overlay_defaults_true() {
    let schema = schema();
    assert_eq!(
        schema["fields"]["runtime.compaction.l2_enabled"]["type"],
        "boolean"
    );
    let mut raw = serde_json::to_value(file(1)).unwrap();
    raw["runtime"]["compaction"]
        .as_object_mut()
        .unwrap()
        .remove("l2_enabled");
    let decoded: HarnessSettingsFile = serde_json::from_value(raw).unwrap();
    assert!(decoded.runtime.compaction.l2_enabled);
}

#[test]
fn l2_enabled_roundtrips_through_the_overlay() {
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    let mut saved = file(3);
    saved.runtime.compaction.l2_enabled = false;
    owner.save(&saved).unwrap();
    let loaded = owner.load().unwrap().unwrap();
    assert!(!loaded.runtime.compaction.l2_enabled);
    assert_eq!(loaded.revision, 3);
}

#[test]
fn soft_trigger_pct_schema_validation_and_overlay_compat() {
    let schema = schema();
    let spec = &schema["fields"]["runtime.compaction.soft_trigger_pct"];
    assert_eq!(spec["type"], "integer");
    assert_eq!(spec["nullable"], true);
    assert_eq!(spec["min"], 25);
    assert_eq!(spec["max"], 72);
    assert_eq!(spec["unit"], "percent");

    // Older overlays omitting soft_trigger_pct deserialize as None (auto).
    let mut raw = serde_json::to_value(file(1)).unwrap();
    raw["runtime"]["compaction"]
        .as_object_mut()
        .unwrap()
        .remove("soft_trigger_pct");
    let decoded: HarnessSettingsFile = serde_json::from_value(raw).unwrap();
    assert_eq!(decoded.runtime.compaction.soft_trigger_pct, None);

    // Out-of-range values fail validation cleanly.
    let mut bad = editable();
    bad.runtime.compaction.soft_trigger_pct = Some(24);
    assert!(bad.validate_rpc().is_err());
    bad.runtime.compaction.soft_trigger_pct = Some(73);
    assert!(bad.validate_rpc().is_err());
    bad.runtime.compaction.soft_trigger_pct = Some(38);
    assert!(bad.validate_rpc().is_ok());

    // Roundtrip through overlay storage.
    let root = tempfile::tempdir().unwrap();
    let owner = owner(&root);
    let mut saved = file(4);
    saved.runtime.compaction.soft_trigger_pct = Some(38);
    owner.save(&saved).unwrap();
    let loaded = owner.load().unwrap().unwrap();
    assert_eq!(loaded.runtime.compaction.soft_trigger_pct, Some(38));
}
