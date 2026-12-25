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

#[test]
fn rejects_preview_kind_and_non_ui_display_aware_and_projects_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let reg = PluginRegistry::new(dir.path().to_path_buf());
    let snap = RuntimeSnapshot::default();

    // 1. `kind: "preview"` is rejected because UI preview belongs in ingress/WebUI.
    let preview_dir = dir.path().join("bad-preview");
    std::fs::create_dir_all(&preview_dir).unwrap();
    std::fs::write(
        preview_dir.join("plugin.json"),
        json!({
            "id": "bad-preview", "name": "bad-preview", "version": "0.1.0",
            "kind": "preview", "command": "python3", "args": ["run.py"]
        })
        .to_string(),
    )
    .unwrap();
    let err = reg
        .dispatch_rpc("plugin.inspect", json!({"path": preview_dir}), &snap)
        .unwrap_err();
    assert_eq!(err.data.as_ref().unwrap()["code"], "invalid_plugin_kind");

    // 2. Non-ingress plugin cannot set `provides.display_aware = true`.
    let ui_tool_dir = dir.path().join("ui-tool");
    std::fs::create_dir_all(&ui_tool_dir).unwrap();
    std::fs::write(
        ui_tool_dir.join("plugin.json"),
        json!({
            "id": "ui-tool", "name": "ui-tool", "version": "0.1.0",
            "kind": "tool", "lifecycle": "oneshot", "command": "python3",
            "provides": {"display_aware": true}
        })
        .to_string(),
    )
    .unwrap();
    let err2 = reg
        .dispatch_rpc("plugin.inspect", json!({"path": ui_tool_dir}), &snap)
        .unwrap_err();
    assert_eq!(
        err2.data.as_ref().unwrap()["code"],
        "display_in_non_ui_plugin"
    );

    // 3. Valid tool plugin with declarative `provides` populates capabilities.manifest & enabled_adaptor_tools.
    let tool_dir = dir.path().join("pdf-helper");
    std::fs::create_dir_all(&tool_dir).unwrap();
    std::fs::write(
        tool_dir.join("plugin.json"),
        json!({
            "id": "pdf-helper", "name": "pdf-helper", "version": "1.0.0",
            "kind": "tool", "lifecycle": "oneshot", "command": "python3", "args": ["run.py"],
            "provides": {
                "display_aware": false,
                "media_types": [".PDF", ".docx", ".pdf"],
                "tools": [
                    {
                        "name": "extract_tables",
                        "description": "Extract tables from a PDF file.",
                        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
                        "read_only": true,
                        "timeout_ms": 5000
                    },
                    {
                        "name": "native_alias",
                        "description": "Documents built-in tool without duplicating wire name.",
                        "builtin_backed": true
                    }
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    reg.dispatch_rpc(
        "plugin.install",
        json!({"path": tool_dir, "enabled": true}),
        &snap,
    )
    .unwrap();
    let manifest = reg
        .dispatch_rpc("capabilities.manifest", json!({}), &snap)
        .unwrap();
    assert_eq!(manifest["core_display_agnostic"], true);
    let active = manifest["active_adaptor_tools"].as_array().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["wire_name"], "plugin_pdf_helper__extract_tables");
    assert_eq!(active[0]["read_only"], true);

    let media = classify_media_by_extension("report/Quarterly.PDF");
    assert_eq!(media.kind, "document");
    assert_eq!(media.mime, "application/pdf");
    assert!(!media.display_aware);
    let img = classify_media_by_extension("photo.png");
    assert_eq!(img.kind, "image");
    assert_eq!(img.mime, "image/png");
}

#[test]
fn workspace_plugin_manifest_validation_and_capabilities_manifest() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();

    let write_ws = |dir: &Path, id: &str, extra: Value| {
        let mut manifest = json!({
            "id": id,
            "name": id,
            "version": "0.1.0",
            "kind": "workspace",
            "lifecycle": "daemon",
            "command": "pa-workspace-ssh",
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "exec", "fs", "sandbox"]
                }
            }
        });
        if let (Some(dst), Some(patch)) = (manifest.as_object_mut(), extra.as_object()) {
            for (k, v) in patch {
                dst.insert(k.clone(), v.clone());
            }
        }
        write_manifest(dir, manifest);
    };

    // Valid workspace plugin installs, deduplicates capabilities, and populates capabilities.manifest.
    let good_dir = src.path().join("ssh");
    write_ws(&good_dir, "ssh", json!({}));
    let installed = reg
        .dispatch_rpc(
            "plugin.install",
            json!({"path": good_dir.to_str().unwrap(), "enabled": true}),
            &snap,
        )
        .unwrap();
    assert_eq!(installed["plugin"]["kind"], "workspace");
    assert_eq!(
        installed["plugin"]["provides"]["workspace"]["capabilities"],
        json!(["fs", "exec", "sandbox"])
    );
    let resolved = reg.workspace_plugin_for_backend("ssh").unwrap();
    assert_eq!(resolved.plugin_id, "ssh");
    assert_eq!(resolved.protocol_version, 1);

    let cap_manifest = reg
        .dispatch_rpc("capabilities.manifest", json!({}), &snap)
        .unwrap();
    let active_ws = cap_manifest["active_workspace_backends"]
        .as_array()
        .unwrap();
    assert_eq!(active_ws.len(), 1);
    assert_eq!(active_ws[0]["plugin_id"], "ssh");
    assert_eq!(active_ws[0]["backend_id"], "ssh");

    // Duplicate enabled workspace backend id is rejected fail-closed.
    let dup_dir = src.path().join("ssh-alt");
    write_ws(&dup_dir, "ssh-alt", json!({}));
    let dup_err = reg
        .dispatch_rpc(
            "plugin.install",
            json!({"path": dup_dir.to_str().unwrap(), "enabled": true}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(
        dup_err.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("workspace_backend_already_enabled")
    );

    // Installing disabled succeeds, disabling first allows enabling second.
    reg.dispatch_rpc(
        "plugin.install",
        json!({"path": dup_dir.to_str().unwrap(), "enabled": false}),
        &snap,
    )
    .unwrap();
    reg.dispatch_rpc("plugin.disable", json!({"id": "ssh"}), &snap)
        .unwrap();
    assert!(reg.workspace_plugin_for_backend("ssh").is_none());
    reg.dispatch_rpc("plugin.enable", json!({"id": "ssh-alt"}), &snap)
        .unwrap();
    assert_eq!(
        reg.workspace_plugin_for_backend("ssh").unwrap().plugin_id,
        "ssh-alt"
    );

    // Invalid workspace manifests are rejected fail-closed.
    let oneshot_dir = src.path().join("bad-oneshot");
    write_ws(&oneshot_dir, "bad-oneshot", json!({"lifecycle": "oneshot"}));
    assert!(
        reg.dispatch_rpc(
            "plugin.inspect",
            json!({"path": oneshot_dir.to_str().unwrap()}),
            &snap
        )
        .is_err()
    );

    let local_id_dir = src.path().join("bad-local");
    write_ws(
        &local_id_dir,
        "bad-local",
        json!({"provides": {"workspace": {"id": "local", "protocol_version": 1, "capabilities": ["fs"]}}}),
    );
    assert!(
        reg.dispatch_rpc(
            "plugin.inspect",
            json!({"path": local_id_dir.to_str().unwrap()}),
            &snap
        )
        .is_err()
    );

    let bad_proto_dir = src.path().join("bad-proto");
    write_ws(
        &bad_proto_dir,
        "bad-proto",
        json!({"provides": {"workspace": {"id": "ssh2", "protocol_version": 99, "capabilities": ["fs"]}}}),
    );
    let proto_err = reg
        .dispatch_rpc(
            "plugin.inspect",
            json!({"path": bad_proto_dir.to_str().unwrap()}),
            &snap,
        )
        .unwrap_err();
    assert_eq!(
        proto_err.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("unsupported_workspace_protocol")
    );

    let bad_tools_dir = src.path().join("bad-tools");
    write_ws(
        &bad_tools_dir,
        "bad-tools",
        json!({"provides": {
            "workspace": {"id": "ssh3", "protocol_version": 1, "capabilities": ["fs"]},
            "tools": [{"name": "extra", "description": "not allowed"}]
        }}),
    );
    assert!(
        reg.dispatch_rpc(
            "plugin.inspect",
            json!({"path": bad_tools_dir.to_str().unwrap()}),
            &snap
        )
        .is_err()
    );

    let non_ws_dir = src.path().join("bad-non-ws");
    write_manifest(
        &non_ws_dir,
        json!({
            "id": "bad-non-ws",
            "name": "bad-non-ws",
            "version": "0.1.0",
            "kind": "tool",
            "command": "python3",
            "provides": {
                "workspace": {"id": "ssh", "protocol_version": 1, "capabilities": ["fs"]}
            }
        }),
    );
    assert!(
        reg.dispatch_rpc(
            "plugin.inspect",
            json!({"path": non_ws_dir.to_str().unwrap()}),
            &snap
        )
        .is_err()
    );
}

#[test]
fn preset_ssh_relocates_when_persisted_source_lacks_program() {
    let data = tempdir().unwrap();
    let stale = tempdir().unwrap();
    let bundled = tempdir().unwrap();
    let manifest = |version: &str| {
        json!({
            "id": "ssh",
            "name": "ssh",
            "title": "SSH 远程工作区插件",
            "version": version,
            "kind": "workspace",
            "lifecycle": "daemon",
            "command": "missing-pa-workspace-ssh",
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "exec"]
                }
            }
        })
    };
    // First startup runs from a checkout whose plugin directory has no built binary.
    write_manifest(&stale.path().join("ssh"), manifest("0.1.0"));
    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    assert!(reg.ensure_preset_plugins(Some(stale.path())).is_empty());
    reg.dispatch_rpc(
        "plugin.disable",
        json!({"id": "ssh", "expected_revision": 1}),
        &snap,
    )
    .unwrap();

    // AppImage startup finds the bundled directory with the real binary and must
    // relocate the still-existing but non-runnable source path while preserving
    // the user's enabled/config state.
    let bundled_ssh = bundled.path().join("ssh");
    write_manifest(&bundled_ssh, manifest("0.1.1"));
    std::fs::write(bundled_ssh.join("missing-pa-workspace-ssh"), b"#!/bin/sh\n").unwrap();
    assert!(reg.ensure_preset_plugins(Some(bundled.path())).is_empty());

    let listed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let ssh_row = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "ssh")
        .unwrap();
    assert_eq!(ssh_row["version"], "0.1.1");
    assert_eq!(ssh_row["enabled"], false);
    assert_eq!(ssh_row["protected"], false);
    assert_eq!(ssh_row["origin"], "preset");
    assert_eq!(
        std::fs::canonicalize(ssh_row["source_path"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&bundled_ssh).unwrap()
    );
}

#[test]
fn preset_ssh_refreshes_manifest_from_current_bundled_dir() {
    let data = tempdir().unwrap();
    let bundled = tempdir().unwrap();
    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    let manifest = |version: &str, description: &str| {
        json!({
            "id": "ssh",
            "name": "ssh",
            "title": "SSH 远程工作区插件",
            "version": version,
            "description": description,
            "kind": "workspace",
            "lifecycle": "daemon",
            "command": "pa-workspace-ssh",
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "exec"]
                }
            }
        })
    };
    let ssh_dir = bundled.path().join("ssh");
    write_manifest(&ssh_dir, manifest("0.1.0", "旧说明"));
    assert!(reg.ensure_preset_plugins(Some(bundled.path())).is_empty());
    let first = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    assert_eq!(first["revision"], 1);

    // Same bundled path with updated manifest (e.g. app upgrade from a checkout).
    write_manifest(
        &ssh_dir,
        manifest("0.1.2", "提供 SSH 远程 Linux 工作区后端。"),
    );
    assert!(reg.ensure_preset_plugins(Some(bundled.path())).is_empty());
    let refreshed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let ssh_row = refreshed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "ssh")
        .unwrap();
    assert_eq!(ssh_row["version"], "0.1.2");
    assert_eq!(ssh_row["description"], "提供 SSH 远程 Linux 工作区后端。");
    assert_eq!(ssh_row["origin"], "preset");
    assert_eq!(ssh_row["enabled"], true);
    assert_eq!(refreshed["revision"], 2);
    assert!(
        std::fs::canonicalize(ssh_row["source_path"].as_str().unwrap()).unwrap()
            == std::fs::canonicalize(&ssh_dir).unwrap()
    );
}

#[test]
fn preset_ssh_seeding_is_non_fatal_idempotent_and_respects_uninstall() {
    let data = tempdir().unwrap();
    let bundled = tempdir().unwrap();
    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();

    // Missing preset produces warning only and never fails.
    let warnings = reg.ensure_preset_plugins(Some(bundled.path()));
    assert_eq!(warnings, vec!["preset_missing:ssh"]);
    assert!(reg.workspace_plugin_for_backend("ssh").is_none());

    // Place real preset manifest shape under bundled/ssh/plugin.json.
    write_manifest(
        &bundled.path().join("ssh"),
        json!({
            "id": "ssh",
            "name": "ssh",
            "title": "SSH 远程工作区插件",
            "version": "0.1.0",
            "kind": "workspace",
            "lifecycle": "daemon",
            "command": "pa-workspace-ssh",
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"]
                }
            }
        }),
    );

    let warnings = reg.ensure_preset_plugins(Some(bundled.path()));
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    let listed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    assert_eq!(listed["revision"], 1);
    assert!(
        listed["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "ssh"
                && p["enabled"] == true
                && p["protected"] == false
                && p["origin"] == "preset")
    );

    // Second startup is idempotent (no revision bump).
    assert!(reg.ensure_preset_plugins(Some(bundled.path())).is_empty());
    let listed2 = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    assert_eq!(listed2["revision"], 1);

    // Disable preset, remove old ephemeral bundled mount, and re-run with a new
    // bundled directory (AppImage relaunch scenario): source_path refreshes while
    // preserving enabled=false.
    reg.dispatch_rpc(
        "plugin.disable",
        json!({"id": "ssh", "expected_revision": 1}),
        &snap,
    )
    .unwrap();
    let bundled_next = tempfile::tempdir().unwrap();
    write_manifest(
        &bundled_next.path().join("ssh"),
        json!({
            "id": "ssh",
            "name": "ssh",
            "title": "SSH 远程工作区插件",
            "version": "0.1.1",
            "kind": "workspace",
            "lifecycle": "daemon",
            "command": "pa-workspace-ssh",
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"]
                }
            }
        }),
    );
    drop(bundled);
    assert!(
        reg.ensure_preset_plugins(Some(bundled_next.path()))
            .is_empty()
    );
    let refreshed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let ssh_row = refreshed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "ssh")
        .unwrap();
    assert_eq!(
        ssh_row["enabled"], false,
        "must preserve user disabled state"
    );
    assert_eq!(ssh_row["version"], "0.1.1");
    assert!(
        Path::new(ssh_row["source_path"].as_str().unwrap()).ends_with("ssh"),
        "source_path should point to new bundled dir: {ssh_row}"
    );

    // User uninstall is respected on future startups (not re-added).
    reg.dispatch_rpc(
        "plugin.uninstall",
        json!({"id": "ssh", "confirm": true}),
        &snap,
    )
    .unwrap();
    assert!(
        reg.ensure_preset_plugins(Some(bundled_next.path()))
            .is_empty()
    );
    assert!(reg.workspace_plugin_for_backend("ssh").is_none());
}

#[test]
fn preset_upgrade_relocates_versioned_tarball_without_hijacking_local_plugin() {
    let data = tempdir().unwrap();
    let v1 = tempdir().unwrap();
    let v2 = tempdir().unwrap();
    let custom = tempdir().unwrap();
    let manifest = |version: &str| {
        json!({
            "id": "ssh",
            "name": "ssh",
            "title": "SSH",
            "version": version,
            "kind": "workspace",
            "lifecycle": "daemon",
            "command": "pa-workspace-ssh",
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "exec"]
                }
            }
        })
    };
    let v1_ssh = v1.path().join("ssh");
    let v2_ssh = v2.path().join("ssh");
    write_manifest(&v1_ssh, manifest("0.2.3"));
    std::fs::write(v1_ssh.join("pa-workspace-ssh"), b"#!/bin/sh\n").unwrap();
    write_manifest(&v2_ssh, manifest("0.2.4"));
    std::fs::write(v2_ssh.join("pa-workspace-ssh"), b"#!/bin/sh\n").unwrap();

    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    assert!(reg.ensure_preset_plugins(Some(v1.path())).is_empty());

    // Versioned tarball upgrade while old v1 directory still exists on disk:
    // preset-origin record must relocate to v2.
    assert!(reg.ensure_preset_plugins(Some(v2.path())).is_empty());
    let listed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let ssh_row = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "ssh")
        .unwrap();
    assert_eq!(ssh_row["version"], "0.2.4");
    assert_eq!(ssh_row["origin"], "preset");
    assert_eq!(
        std::fs::canonicalize(ssh_row["source_path"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&v2_ssh).unwrap()
    );

    // Updating with an operator override path converts origin to Local and
    // prevents subsequent preset seeding from hijacking it even if missing.
    let custom_ssh = custom.path().join("ssh");
    write_manifest(&custom_ssh, manifest("0.9.0-local"));
    let updated = reg
        .dispatch_rpc(
            "plugin.update",
            json!({"id": "ssh", "path": custom_ssh.to_str().unwrap()}),
            &snap,
        )
        .unwrap();
    assert_eq!(updated["plugin"]["origin"], "local");
    std::fs::remove_dir_all(&custom_ssh).unwrap();
    assert!(reg.ensure_preset_plugins(Some(v2.path())).is_empty());
    let after = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let after_row = after["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "ssh")
        .unwrap();
    assert_eq!(after_row["origin"], "local");
    assert_eq!(after_row["version"], "0.9.0-local");
}

#[test]
fn enabled_provider_plugin_ids_tracks_install_enable_disable_and_managed_by() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let std_dir = src.path().join("deepseek");
    write_manifest(
        &std_dir,
        json!({
            "id": "deepseek",
            "name": "deepseek",
            "title": "DeepSeek 预置插件",
            "version": "0.2.5",
            "kind": "provider",
            "lifecycle": "oneshot",
            "command": "pa-provider-deepseek",
            "args": [],
            "env_allowlist": [],
            "capabilities": ["provider.chat", "web.search"],
            "provides": {
                "providers": [{
                    "id": "deepseek",
                    "protocol": "deep_seek",
                    "default_base_url": "https://api.deepseek.com",
                    "supports_web_search": true
                }]
            }
        }),
    );
    let custom_dir = src.path().join("custom-proto");
    write_manifest(
        &custom_dir,
        json!({
            "id": "custom-proto",
            "name": "custom-proto",
            "version": "0.1.0",
            "kind": "provider",
            "lifecycle": "oneshot",
            "command": "python3",
            "args": ["run.py"],
            "config_schema": {
                "type": "object",
                "properties": {
                    "custom_endpoint": {"type": "string", "title": "自定义协议地址"},
                    "custom_token": {"type": "string", "title": "自定义令牌", "secret": true}
                }
            },
            "provides": {
                "providers": [{
                    "id": "custom-gw",
                    "protocol": "custom"
                }]
            }
        }),
    );

    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    assert!(reg.enabled_provider_plugin_ids().is_empty());

    reg.dispatch_rpc(
        "plugin.install",
        json!({"path": std_dir.to_str().unwrap()}),
        &snap,
    )
    .unwrap();
    reg.dispatch_rpc(
        "plugin.install",
        json!({"path": custom_dir.to_str().unwrap()}),
        &snap,
    )
    .unwrap();

    let enabled = reg.enabled_provider_plugin_ids();
    assert!(enabled.contains(&"deepseek".to_string()));
    // The custom plugin stays installed and configurable, without a callable model route.
    assert!(!enabled.contains(&"custom-gw".to_string()));

    let listed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let plugins = listed["plugins"].as_array().unwrap();
    let ds = plugins.iter().find(|p| p["id"] == "deepseek").unwrap();
    assert_eq!(ds["config_managed_by"], "provider.settings");
    let custom = plugins.iter().find(|p| p["id"] == "custom-proto").unwrap();
    assert!(custom.get("config_managed_by").is_none());

    let ds_cfg = reg
        .dispatch_rpc("plugin.config.get", json!({"id": "deepseek"}), &snap)
        .unwrap();
    assert_eq!(ds_cfg["managed_by"], "provider.settings");
    let custom_cfg = reg
        .dispatch_rpc("plugin.config.get", json!({"id": "custom-proto"}), &snap)
        .unwrap();
    assert!(custom_cfg.get("managed_by").is_none());

    reg.dispatch_rpc("plugin.disable", json!({"id": "deepseek"}), &snap)
        .unwrap();
    let after_disable = reg.enabled_provider_plugin_ids();
    assert!(!after_disable.contains(&"deepseek".to_string()));
    assert!(after_disable.is_empty());

    reg.dispatch_rpc("plugin.enable", json!({"id": "deepseek"}), &snap)
        .unwrap();
    assert!(
        reg.enabled_provider_plugin_ids()
            .contains(&"deepseek".to_string())
    );

    reg.dispatch_rpc(
        "plugin.uninstall",
        json!({"id": "deepseek", "confirm": true}),
        &snap,
    )
    .unwrap();
    assert!(
        !reg.enabled_provider_plugin_ids()
            .contains(&"deepseek".to_string())
    );
}

fn deepseek_manifest() -> Value {
    serde_json::from_str(include_str!("../../plugins/deepseek/plugin.json")).unwrap()
}

#[test]
fn provider_thinking_levels_preserve_explicit_empty_and_reject_invalid_ids() {
    let dir = tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    let mut manifest = deepseek_manifest();
    manifest["provides"]["providers"][0]["thinking_levels"] = json!([]);
    write_manifest(dir.path(), manifest.clone());
    let loaded = load_manifest_from_path(path).unwrap();
    assert_eq!(
        loaded.manifest.provides.providers[0].thinking_levels,
        Some(vec![])
    );

    let too_many: Vec<_> = (0..=crate::providers::catalog::MAX_LEVELS)
        .map(|id| id.to_string())
        .collect();
    for levels in [
        json!(["high", "high"]),
        json!(["not valid"]),
        json!(too_many),
    ] {
        manifest["provides"]["providers"][0]["thinking_levels"] = levels;
        write_manifest(dir.path(), manifest.clone());
        let err = load_manifest_from_path(path).unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "invalid_thinking_levels");
    }
}

#[test]
fn another_deepseek_adapter_does_not_activate_the_preset() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let mut other = deepseek_manifest();
    other["id"] = json!("python-deepseek");
    other["provides"]["providers"][0]["thinking_levels"] = json!(["low"]);
    let other_dir = src.path().join("python-deepseek");
    write_manifest(&other_dir, other);
    let registry = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    registry
        .dispatch_rpc("plugin.install", json!({"path": other_dir}), &snap)
        .unwrap();
    assert!(registry.enabled_provider_plugins().is_empty());

    write_manifest(&src.path().join("deepseek"), deepseek_manifest());
    let _ = registry.ensure_preset_plugins(Some(src.path()));
    let enabled = registry.enabled_provider_plugins();
    assert_eq!(enabled.len(), 1);
    assert_eq!(
        json!(enabled[0].thinking_levels),
        json!(pa_deepseek_projection::EFFORTS)
    );
    registry
        .dispatch_rpc("plugin.disable", json!({"id":"deepseek"}), &snap)
        .unwrap();
    assert!(registry.enabled_provider_plugins().is_empty());
    registry
        .dispatch_rpc("plugin.enable", json!({"id":"deepseek"}), &snap)
        .unwrap();
    assert_eq!(registry.enabled_provider_plugins(), enabled);
}

#[test]
fn bundled_browser_is_opt_in_and_remains_enabled_after_relocation() {
    let data = tempdir().unwrap();
    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    let manifest: Value =
        serde_json::from_str(include_str!("../../plugins/browser/plugin.json")).unwrap();
    let first = tempdir().unwrap();
    write_manifest(&first.path().join("browser"), manifest.clone());
    assert_eq!(
        reg.ensure_preset_plugins(Some(first.path())),
        vec!["preset_missing:ssh"]
    );
    let dependency = || {
        let list = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
        let browser = list["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "browser")
            .unwrap();
        browser["browser_dependency"].clone()
    };
    assert!(!reg.browser_enabled());
    assert!(dependency().is_null());
    assert!(reg.enabled_adaptor_tools().is_empty());
    reg.dispatch_rpc("plugin.enable", json!({"id":"browser"}), &snap)
        .unwrap();
    assert!(reg.browser_enabled());
    assert_eq!(dependency()["platform"], std::env::consts::OS);
    assert!(dependency().get("browser").is_some());
    assert!(dependency().get("verified").is_none());
    assert_eq!(
        reg.enabled_adaptor_tools()[0].wire_name,
        "plugin_browser__browser"
    );
    let relocated = tempdir().unwrap();
    write_manifest(&relocated.path().join("browser"), manifest);
    reg.ensure_preset_plugins(Some(relocated.path()));
    assert!(reg.browser_enabled());
    reg.dispatch_rpc("plugin.disable", json!({"id":"browser"}), &snap)
        .unwrap();
    assert!(!reg.browser_enabled());
}

#[test]
fn preset_deepseek_auto_seeds_and_relocates_when_bundled() {
    let data = tempdir().unwrap();
    let bundled_v1 = tempdir().unwrap();
    let bundled_v2 = tempdir().unwrap();
    let mut manifest = deepseek_manifest();
    manifest["version"] = json!("0.2.6");
    write_manifest(&bundled_v2.path().join("deepseek"), manifest.clone());
    manifest["version"] = json!("0.2.5");
    let declaration = manifest["provides"]["providers"][0]
        .as_object_mut()
        .unwrap();
    declaration.remove("thinking_levels");
    declaration.remove("supports_image_input");
    declaration.remove("supports_web_extract");
    write_manifest(&bundled_v1.path().join("deepseek"), manifest);

    let reg = PluginRegistry::new(data.path().to_path_buf());
    let snap = RuntimeSnapshot::default();
    let warnings = reg.ensure_preset_plugins(Some(bundled_v1.path()));
    // Only ssh warns when missing; deepseek auto-seeds cleanly.
    assert_eq!(warnings, vec!["preset_missing:ssh"]);
    assert!(
        reg.enabled_provider_plugin_ids()
            .contains(&"deepseek".to_string())
    );
    let old = reg.enabled_provider_plugins();
    assert_eq!(old[0].thinking_levels, None);
    assert_eq!(old[0].supports_image_input, None);
    assert!(old[0].supports_web_search);
    assert!(!old[0].supports_web_extract);

    // Upgrade bundled directory -> version and source_path refresh while preserving preset origin.
    let _ = reg.ensure_preset_plugins(Some(bundled_v2.path()));
    let listed = reg.dispatch_rpc("plugin.list", json!({}), &snap).unwrap();
    let row = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "deepseek")
        .unwrap();
    assert_eq!(row["origin"], "preset");
    assert_eq!(row["version"], "0.2.6");
    assert_eq!(row["enabled"], true);
    assert_eq!(
        row["provides"]["providers"],
        json!(reg.enabled_provider_plugins())
    );
    let declaration = &row["provides"]["providers"][0];
    assert_eq!(
        declaration["thinking_levels"],
        json!(["none", "low", "high", "max"])
    );
    assert_eq!(declaration["supports_image_input"], false);
    assert_eq!(declaration["supports_web_search"], true);
    assert_eq!(declaration["supports_web_extract"], true);

    // Respect user uninstall across subsequent restarts.
    reg.dispatch_rpc(
        "plugin.uninstall",
        json!({"id": "deepseek", "confirm": true}),
        &snap,
    )
    .unwrap();
    let _ = reg.ensure_preset_plugins(Some(bundled_v2.path()));
    assert!(
        !reg.enabled_provider_plugin_ids()
            .contains(&"deepseek".to_string())
    );
}
