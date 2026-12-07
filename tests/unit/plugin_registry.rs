use super::*;
use serde_json::json;
use tempfile::tempdir;

fn write_manifest(dir: &Path, manifest: Value) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

fn sample_manifest(id: &str, version: &str) -> Value {
    json!({
        "id": id,
        "name": id,
        "title": "Sample Plugin",
        "version": version,
        "kind": "tool",
        "description": "Test local plugin",
        "command": "python3",
        "args": ["run.py"],
        "env_allowlist": ["PATH", "PATH", "SAMPLE_TOKEN"],
        "capabilities": ["sample.echo"],
        "config_schema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["endpoint"],
            "properties": {
                "endpoint": {
                    "type": "string",
                    "title": "Endpoint",
                    "minLength": 1,
                    "maxLength": 200,
                    "default": "https://example.invalid"
                },
                "retries": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 10,
                    "default": 2
                },
                "timeout": {
                    "type": "number",
                    "minimum": 0.5,
                    "maximum": 60.0
                },
                "enabled_cache": {
                    "type": "boolean",
                    "default": true
                },
                "mode": {
                    "type": "string",
                    "enum": ["fast", "accurate"],
                    "default": "fast"
                },
                "tags": {
                    "type": "array",
                    "items": {"type": "string"}
                },
                "api_key": {
                    "type": "string",
                    "title": "API Key",
                    "secret": true
                }
            }
        }
    })
}

#[test]
fn plugin_registry_crud_lifecycle_and_builtin_protection() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let plugin_dir = src.path().join("demo-tool");
    write_manifest(&plugin_dir, sample_manifest("demo-tool", "1.0.0"));
    fs::write(plugin_dir.join("run.py"), "print('ok')\n").unwrap();

    let registry = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot {
        ingress_name: Some("webui".into()),
        ingress_command: Some("webui".into()),
        ingress_state: Some("running".into()),
        restart_supported: true,
        bundled_dir: Some(src.path().to_path_buf()),
        ..RuntimeSnapshot::default()
    };

    // Initial list contains protected built-in webui and discovers bundled demo-tool.
    let list = registry
        .dispatch_rpc("plugin.list", json!({}), &snap)
        .unwrap();
    assert_eq!(list["revision"], 0);
    assert_eq!(list["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(list["plugins"][0]["id"], "webui");
    assert_eq!(list["plugins"][0]["protected"], true);
    assert_eq!(list["plugins"][0]["runtime_state"], "running");
    assert_eq!(list["bundled"].as_array().unwrap().len(), 1);
    assert_eq!(list["bundled"][0]["id"], "demo-tool");

    // Inspect directory and direct manifest path.
    let inspected = registry
        .dispatch_rpc(
            "plugin.inspect",
            json!({"path": plugin_dir.to_str().unwrap()}),
            &snap,
        )
        .unwrap();
    assert_eq!(inspected["can_install"], true);
    assert_eq!(inspected["can_update"], false);
    assert_eq!(
        inspected["manifest"]["env_allowlist"],
        json!(["PATH", "SAMPLE_TOKEN"])
    );

    // Install with CAS revision check.
    let installed = registry
        .dispatch_rpc(
            "plugin.install",
            json!({"path": plugin_dir.to_str().unwrap(), "expected_revision": 0}),
            &snap,
        )
        .unwrap();
    assert_eq!(installed["revision"], 1);
    assert_eq!(installed["restart_required"], true);
    assert_eq!(installed["plugin"]["enabled"], true);
    assert_eq!(installed["plugin"]["runtime_state"], "stopped");

    // Duplicate install is rejected.
    let dup = registry
        .dispatch_rpc(
            "plugin.install",
            json!({"path": plugin_dir.to_str().unwrap()}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(dup.data.unwrap()["code"], "plugin_already_installed");

    // Stale expected_revision fails with *_revision_mismatch.
    let stale = registry
        .dispatch_rpc(
            "plugin.disable",
            json!({"id": "demo-tool", "expected_revision": 0}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(stale.data.unwrap()["code"], "plugin_revision_mismatch");

    // Disable -> enable.
    let disabled = registry
        .dispatch_rpc(
            "plugin.disable",
            json!({"id": "demo-tool", "expected_revision": 1}),
            &snap,
        )
        .unwrap();
    assert_eq!(disabled["revision"], 2);
    assert_eq!(disabled["plugin"]["enabled"], false);
    let enabled = registry
        .dispatch_rpc(
            "plugin.enable",
            json!({"id": "demo-tool", "expected_revision": 2}),
            &snap,
        )
        .unwrap();
    assert_eq!(enabled["revision"], 3);
    assert_eq!(enabled["plugin"]["enabled"], true);

    // Built-in webui cannot be disabled, uninstalled, overwritten, or written via config.set.
    for (method, params, code) in [
        ("plugin.disable", json!({"id": "webui"}), "plugin_protected"),
        (
            "plugin.uninstall",
            json!({"id": "webui", "confirm": true}),
            "plugin_protected",
        ),
        (
            "plugin.config.set",
            json!({"id": "webui", "values": {}}),
            "plugin_managed_by_ingress_settings",
        ),
    ] {
        let err = registry.dispatch_rpc(method, params, &snap).unwrap_err();
        assert_eq!(err.data.unwrap()["code"], code, "{method}");
    }

    // Update bumps version and records digest change.
    write_manifest(&plugin_dir, sample_manifest("demo-tool", "1.1.0"));
    let updated = registry
        .dispatch_rpc("plugin.update", json!({"id": "demo-tool"}), &snap)
        .unwrap();
    assert_eq!(updated["changed"], true);
    assert_eq!(updated["plugin"]["version"], "1.1.0");

    // Uninstall removes registry entry and config directory.
    let removed = registry
        .dispatch_rpc(
            "plugin.uninstall",
            json!({"id": "demo-tool", "confirm": true}),
            &snap,
        )
        .unwrap();
    assert_eq!(removed["removed_id"], "demo-tool");
    assert!(!data.path().join("plugins/demo-tool").exists());
}

#[test]
fn config_schema_validation_and_secret_redaction() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let plugin_dir = src.path().join("cfg-tool");
    write_manifest(&plugin_dir, sample_manifest("cfg-tool", "1.0.0"));
    let registry = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    registry
        .dispatch_rpc(
            "plugin.install",
            json!({"path": plugin_dir.to_str().unwrap()}),
            &snap,
        )
        .unwrap();

    // Reject float for integer field.
    let err = registry
        .dispatch_rpc(
            "plugin.config.set",
            json!({"id": "cfg-tool", "values": {"retries": 1.5}}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "invalid_config_value");

    // Reject unknown property when additionalProperties is false.
    let err = registry
        .dispatch_rpc(
            "plugin.config.set",
            json!({"id": "cfg-tool", "values": {"bogus": true}}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "unknown_config_property");

    // Reject invalid enum value.
    let err = registry
        .dispatch_rpc(
            "plugin.config.set",
            json!({"id": "cfg-tool", "values": {"mode": "turbo"}}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "invalid_config_value");

    // Save valid config including secret; read back must redact secret value.
    let saved = registry
        .dispatch_rpc(
            "plugin.config.set",
            json!({
                "id": "cfg-tool",
                "expected_revision": 0,
                "values": {
                    "endpoint": "https://api.example.test",
                    "retries": 4,
                    "timeout": 12.5,
                    "enabled_cache": false,
                    "mode": "accurate",
                    "tags": ["a", "b"],
                    "api_key": "sk-top-secret"
                }
            }),
            &snap,
        )
        .unwrap();
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["values"]["api_key"], Value::Null);
    assert_eq!(saved["configured_secrets"], json!(["api_key"]));
    assert_eq!(saved["values"]["retries"], 4);

    // Updating another field while omitting api_key preserves the stored secret.
    let updated = registry
        .dispatch_rpc(
            "plugin.config.set",
            json!({
                "id": "cfg-tool",
                "expected_revision": 1,
                "values": {"endpoint": "https://api.example.test", "retries": 5}
            }),
            &snap,
        )
        .unwrap();
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["configured_secrets"], json!(["api_key"]));
    let raw = fs::read_to_string(data.path().join("plugins/cfg-tool/config.json")).unwrap();
    assert!(raw.contains("sk-top-secret"));

    // Explicit clear_secrets removes the stored secret.
    let cleared = registry
        .dispatch_rpc(
            "plugin.config.set",
            json!({
                "id": "cfg-tool",
                "expected_revision": 2,
                "values": {"endpoint": "https://api.example.test"},
                "clear_secrets": ["api_key"]
            }),
            &snap,
        )
        .unwrap();
    assert_eq!(cleared["configured_secrets"], json!([]));
    let raw_after = fs::read_to_string(data.path().join("plugins/cfg-tool/config.json")).unwrap();
    assert!(!raw_after.contains("sk-top-secret"));
}

#[test]
fn rejects_path_traversal_and_handles_corrupt_registry_fail_closed() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let bad_dir = src.path().join("bad");
    write_manifest(&bad_dir, sample_manifest("../escape", "1.0.0"));
    let registry = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();

    let err = registry
        .dispatch_rpc(
            "plugin.inspect",
            json!({"path": bad_dir.to_str().unwrap()}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "invalid_plugin_id");

    // Relative path is rejected.
    let err = registry
        .dispatch_rpc("plugin.inspect", json!({"path": "relative/dir"}), &snap)
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "path_must_be_absolute");

    // Corrupt registry.json: list still exposes built-in webui with warning, mutations fail-closed.
    let plugins_dir = data.path().join("plugins");
    fs::create_dir_all(&plugins_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&plugins_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let reg_path = plugins_dir.join("registry.json");
    fs::write(&reg_path, "{not valid json").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&reg_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let list = registry
        .dispatch_rpc("plugin.list", json!({}), &snap)
        .unwrap();
    assert_eq!(list["plugins"][0]["id"], "webui");
    assert_eq!(list["warnings"], json!(["plugin_registry_corrupt"]));

    let good_dir = src.path().join("good");
    write_manifest(&good_dir, sample_manifest("good-tool", "1.0.0"));
    let err = registry
        .dispatch_rpc(
            "plugin.install",
            json!({"path": good_dir.to_str().unwrap()}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "plugin_registry_corrupt");
    assert_eq!(fs::read_to_string(&reg_path).unwrap(), "{not valid json");
}
