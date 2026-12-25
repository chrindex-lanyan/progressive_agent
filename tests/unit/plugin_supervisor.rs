use super::*;
use std::fs;
use tempfile::tempdir;

fn write_json(path: &std::path::Path, value: Value) {
    fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

#[cfg(unix)]
async fn wait_for_state(sup: &Arc<PluginSupervisor>, id: &str, wanted: &str) -> ManagedStatus {
    for _ in 0..80 {
        let mut snap = RuntimeSnapshot::default();
        sup.apply_snapshot(&mut snap);
        if let Some(st) = snap.managed.get(id)
            && st.runtime_state == wanted
        {
            return st.clone();
        }
        sleep(Duration::from_millis(50)).await;
    }
    let mut snap = RuntimeSnapshot::default();
    sup.apply_snapshot(&mut snap);
    panic!(
        "timed out waiting for '{id}' to reach '{wanted}', actual: {:?}",
        snap.managed.get(id)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_plugin_autostarts_hot_reloads_on_config_and_update_and_stops_cleanly() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let dir = src.path().join("echo-daemon");
    fs::create_dir_all(&dir).unwrap();

    // Cooperative stdio daemon: reads private bootstrap JSON on stdin, prints ready +
    // non-secret marker, then waits until stdin EOF or SIGTERM.
    let script = r#"import json, os, signal, sys
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
line = sys.stdin.readline()
boot = json.loads(line)
marker = os.path.join(boot["data_dir"], "boot.json")
with open(marker, "w", encoding="utf-8") as f:
    json.dump({"gen": boot["generation"], "cfg": boot["config"], "env_secret": os.environ.get("UNLISTED_SECRET")}, f)
print(json.dumps({"type": "plugin.ready"}), flush=True)
print(f"started gen={boot['generation']} mode={boot['config'].get('mode', 'default')}", flush=True)
sys.stdin.read()
"#;
    fs::write(dir.join("run.py"), script).unwrap();

    let manifest = |version: &str| {
        json!({
            "id": "echo-daemon",
            "name": "echo-daemon",
            "version": version,
            "kind": "tool",
            "lifecycle": "daemon",
            "autostart": true,
            "restart_policy": "on_failure",
            "max_restart_attempts": 1,
            "startup_grace_ms": 5000,
            "shutdown_timeout_ms": 1500,
            "command": "python3",
            "args": ["run.py"],
            "env_allowlist": ["PATH"],
            "config_schema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "mode": {"type": "string", "default": "alpha"},
                    "token": {"type": "string", "secret": true}
                }
            }
        })
    };
    write_json(&dir.join("plugin.json"), manifest("1.0.0"));

    let registry = Arc::new(PluginRegistry::new(data.path().to_path_buf()));
    let sup = PluginSupervisor::new(Arc::clone(&registry));

    // Install automatically hot-starts daemon and transitions via plugin.ready before 5s grace.
    let installed = sup
        .dispatch_rpc(
            "plugin.install",
            json!({"path": dir.to_str().unwrap()}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(installed["hot_reloaded"], true);
    assert_eq!(installed["hot_reload_action"], "started");
    assert_eq!(installed["restart_required"], false);

    let st1 = wait_for_state(&sup, "echo-daemon", "running").await;
    assert_eq!(st1.generation, 1);
    assert!(st1.ready_signaled);
    assert!(st1.pid.is_some());

    // Saving config hot-reloads into generation 2 with private secret delivered over stdin.
    let cfg_res = sup
        .dispatch_rpc(
            "plugin.config.set",
            json!({
                "id": "echo-daemon",
                "expected_revision": 0,
                "values": {"mode": "beta", "token": "sk-never-logged"}
            }),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_res["hot_reloaded"], true);
    assert_eq!(cfg_res["hot_reload_action"], "restarted");
    assert_eq!(cfg_res["restart_required"], false);
    assert_eq!(cfg_res["values"]["token"], Value::Null);

    let st2 = wait_for_state(&sup, "echo-daemon", "running").await;
    assert_eq!(st2.generation, 2);

    let boot_written: Value = serde_json::from_str(
        &fs::read_to_string(data.path().join("plugins/echo-daemon/boot.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(boot_written["gen"], 2);
    assert_eq!(boot_written["cfg"]["mode"], "beta");
    assert_eq!(boot_written["cfg"]["token"], "sk-never-logged");
    assert_eq!(boot_written["env_secret"], Value::Null);

    // Logs capture stdout without leaking secret bootstrap payload.
    let logs = sup
        .dispatch_rpc(
            "plugin.logs",
            json!({"id": "echo-daemon", "tail": 20}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    let joined = logs["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("started gen=2 mode=beta"), "logs: {joined}");
    assert!(!joined.contains("sk-never-logged"));

    // Updating manifest hot-reloads into generation 3.
    write_json(&dir.join("plugin.json"), manifest("1.1.0"));
    let upd = sup
        .dispatch_rpc(
            "plugin.update",
            json!({"id": "echo-daemon"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(upd["hot_reload_action"], "restarted");
    assert_eq!(upd["plugin"]["version"], "1.1.0");
    let st3 = wait_for_state(&sup, "echo-daemon", "running").await;
    assert_eq!(st3.generation, 3);

    // Manual stop -> start -> disable -> uninstall.
    let stopped = sup
        .dispatch_rpc(
            "plugin.stop",
            json!({"id": "echo-daemon"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["plugin"]["runtime_state"], "stopped");

    let restarted = sup
        .dispatch_rpc(
            "plugin.start",
            json!({"id": "echo-daemon"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(restarted["started"], true);
    let st4 = wait_for_state(&sup, "echo-daemon", "running").await;
    assert_eq!(st4.generation, 4);

    let disabled = sup
        .dispatch_rpc(
            "plugin.disable",
            json!({"id": "echo-daemon"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(disabled["hot_reload_action"], "stopped");
    assert_eq!(disabled["plugin"]["runtime_state"], "stopped");

    sup.dispatch_rpc(
        "plugin.uninstall",
        json!({"id": "echo-daemon", "confirm": true}),
        RuntimeSnapshot::default(),
    )
    .await
    .unwrap();
    sup.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn crashing_daemon_backs_off_and_reaches_failed_state() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let dir = src.path().join("crashy");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("run.py"),
        "import sys\nprint('boom', file=sys.stderr, flush=True)\nsys.exit(7)\n",
    )
    .unwrap();
    write_json(
        &dir.join("plugin.json"),
        json!({
            "id": "crashy",
            "name": "crashy",
            "version": "1.0.0",
            "kind": "tool",
            "lifecycle": "daemon",
            "restart_policy": "on_failure",
            "max_restart_attempts": 1,
            "startup_grace_ms": 1000,
            "command": "python3",
            "args": ["run.py"],
            "env_allowlist": ["PATH"]
        }),
    );

    let registry = Arc::new(PluginRegistry::new(data.path().to_path_buf()));
    let sup = PluginSupervisor::new(Arc::clone(&registry));
    sup.dispatch_rpc(
        "plugin.install",
        json!({"path": dir.to_str().unwrap()}),
        RuntimeSnapshot::default(),
    )
    .await
    .unwrap();

    let failed = wait_for_state(&sup, "crashy", "failed").await;
    assert_eq!(failed.restart_attempt, 1);
    assert_eq!(failed.last_exit_code, Some(7));
    assert_eq!(failed.last_error.as_deref(), Some("exited_with_code(7)"));
    assert_eq!(failed.generation, 2);

    let logs = sup
        .dispatch_rpc(
            "plugin.logs",
            json!({"id": "crashy"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert!(
        logs["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["stream"] == "stderr" && e["text"] == "boom")
    );
    sup.shutdown().await;
}

#[tokio::test]
async fn oneshot_plugin_is_ready_without_spawning_daemon_and_protects_webui() {
    let data = tempdir().unwrap();
    let src = tempdir().unwrap();
    let dir = src.path().join("one-shot");
    fs::create_dir_all(&dir).unwrap();
    write_json(
        &dir.join("plugin.json"),
        json!({
            "id": "one-shot",
            "name": "one-shot",
            "version": "1.0.0",
            "kind": "tool",
            "lifecycle": "oneshot",
            "command": "/nonexistent/never-spawned",
            "args": []
        }),
    );

    let registry = Arc::new(PluginRegistry::new(data.path().to_path_buf()));
    let sup = PluginSupervisor::new(Arc::clone(&registry));
    let installed = sup
        .dispatch_rpc(
            "plugin.install",
            json!({"path": dir.to_str().unwrap()}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    assert_eq!(installed["hot_reload_action"], "ready");
    assert_eq!(installed["plugin"]["runtime_state"], "ready");
    assert_eq!(installed["restart_required"], false);

    let err = sup
        .dispatch_rpc(
            "plugin.start",
            json!({"id": "one-shot"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "plugin_oneshot_not_daemon");

    let webui_err = sup
        .dispatch_rpc(
            "plugin.stop",
            json!({"id": "webui"}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        webui_err.data.unwrap()["code"],
        "plugin_managed_by_ingress_host"
    );
    sup.shutdown().await;
}

#[tokio::test]
async fn daemon_tools_reuse_one_process_import_large_png_and_recover_after_exit() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("probe");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("run.py"),
        r#"import json, os, sys, time
bootstrap=json.loads(sys.stdin.readline())
assert bootstrap["type"]=="plugin.bootstrap"
print(json.dumps({"type":"plugin.ready"}),flush=True)
for n,line in enumerate(sys.stdin,1):
    req=json.loads(line)
    p=req["params"]
    assert req["method"]=="tool.invoke" and p["tool"]=="probe"
    args=p["arguments"]
    if args.get("crash"): os._exit(3)
    if args.get("slow"):
        open(os.path.join(bootstrap["data_dir"],"running"),"w").close()
        time.sleep(12)
    result={"n":n,"generation":bootstrap["generation"],"session":p.get("session_id"),
            "workspace":p["workspace_dir"]}
    if args.get("image"): result["pa_image_artifacts"]=[args["image"]]
    print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}),flush=True)
"#,
    )
    .unwrap();
    write_json(
        &source.join(MANIFEST_FILE),
        json!({
            "id":"probe","name":"probe","version":"1.0.0","kind":"tool","lifecycle":"daemon",
            "autostart":false,"restart_policy":"never","shutdown_timeout_ms":200,
            "command":"python3","args":["run.py"],"env_allowlist":["PATH"],
            "provides":{"tools":[{"name":"probe","description":"Return process facts.",
                "read_only":true,"parameters":{"type":"object","properties":{}},"timeout_ms":5000}]}
        }),
    );
    let sup = PluginSupervisor::new(Arc::new(PluginRegistry::new(dir.path().to_path_buf())));
    sup.dispatch_rpc(
        "plugin.install",
        json!({"path":source,"enabled":true}),
        RuntimeSnapshot::default(),
    )
    .await
    .unwrap();
    let name = "plugin_probe__probe";
    let first = sup
        .invoke_tool(name, json!({}), Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(first["result"]["n"], 1);
    assert_eq!(
        first["result"]["workspace"],
        dir.path().to_string_lossy().as_ref()
    );

    let data = dir.path().join("plugins/probe");
    let spool = data.join("artifacts");
    fs::create_dir_all(&spool).unwrap();
    let filename = format!("{}.png", uuid::Uuid::new_v4());
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, 1024, 512);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_compression(png::Compression::NoCompression);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![113; 1024 * 512 * 3]).unwrap();
        writer.finish().unwrap();
    }
    assert!(png.len() > 1024 * 1024);
    fs::write(spool.join(&filename), &png).unwrap();
    let (second, artifacts) = sup
        .invoke_tool_with_context(
            name,
            json!({"image":filename}),
            None,
            json!({"session_id":"remote"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        first["result"]["generation"],
        second["result"]["generation"]
    );
    assert_eq!(second["result"]["n"], 2);
    assert!(second["result"]["workspace"].is_null());
    assert_eq!(second["result"]["session"], "remote");
    assert_eq!(second["images"][0]["bytes"], png.len());
    assert_eq!(second["images"][0]["width"], 1024);
    assert_eq!(artifacts[0].bytes, png);
    assert!(second.to_string().len() < 1024);
    assert!(!spool.join(&filename).exists());

    assert!(
        sup.invoke_tool(name, json!({"crash":true}), None)
            .await
            .is_err()
    );
    let third = sup.invoke_tool(name, json!({}), None).await.unwrap();
    assert_ne!(first["result"]["generation"], third["result"]["generation"]);
    let cancel = CancellationToken::new();
    let slow = {
        let sup = sup.clone();
        let token = cancel.clone();
        tokio::spawn(async move {
            sup.invoke_tool_with_context(name, json!({"slow":true}), None, json!({}), token)
                .await
        })
    };
    timeout(Duration::from_secs(3), async {
        while !data.join("running").is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let error = timeout(Duration::from_secs(3), slow)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.message.contains("cancelled"));
    let fourth = sup.invoke_tool(name, json!({}), None).await.unwrap();
    assert_ne!(
        third["result"]["generation"],
        fourth["result"]["generation"]
    );
    assert_eq!(fourth["result"]["n"], 1);
    assert!(sup.slots.lock().unwrap()["probe"].pending_rpc.is_empty());
    sup.shutdown().await;
}

#[test]
fn plugin_images_require_real_files_in_the_artifact_directory() {
    let dir = tempdir().unwrap();
    let spool = dir.path().join("artifacts");
    fs::create_dir(&spool).unwrap();
    let name = format!("{}.png", uuid::Uuid::new_v4());
    let outside = dir.path().join(&name);
    let alias = spool.join(&name);
    fs::write(&outside, crate::images::tests::png_bytes(1, 1, false)).unwrap();
    assert!(tool_images::import(dir.path(), json!([format!("../{name}")])).is_err());
    fs::hard_link(&outside, &alias).unwrap();
    assert!(tool_images::import(dir.path(), json!([name])).is_err());
    fs::remove_file(&alias).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &alias).unwrap();
        assert!(tool_images::import(dir.path(), json!([name])).is_err());
        fs::remove_file(&alias).unwrap();
    }
    fs::write(&alias, b"invalid").unwrap();
    assert!(tool_images::import(dir.path(), json!([name])).is_err());
    assert!(outside.is_file());
}

#[tokio::test]
async fn invoke_tool_runs_oneshot_jsonrpc_with_env_isolation_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("echo-tool");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("run.py"),
        r#"import json, os, sys, time
req = json.loads(sys.stdin.readline())
p = req["params"]
if p["tool"] == "slow":
    time.sleep(2.0)
reply = {
    "jsonrpc": "2.0",
    "id": req["id"],
    "result": {
        "echo": p["arguments"].get("msg"),
        "token_len": len(p["config"].get("api_token", "")),
        "plugin_id": os.environ.get("PA_PLUGIN_ID"),
        "has_workspace": bool(os.environ.get("PA_WORKSPACE_DIR")),
        "leaked_secret": os.environ.get("PA_SHOULD_NOT_LEAK"),
    }
}
sys.stdout.write(json.dumps(reply) + "\n")
sys.stdout.flush()
"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "echo-tool",
            "name": "echo-tool",
            "version": "0.1.0",
            "kind": "tool",
            "lifecycle": "oneshot",
            "command": "python3",
            "args": ["run.py"],
            "env_allowlist": ["PATH"],
            "config_schema": {
                "type": "object",
                "properties": {"api_token": {"type": "string", "secret": true}}
            },
            "provides": {
                "tools": [
                    {
                        "name": "echo",
                        "description": "Echo a message.",
                        "parameters": {"type": "object", "properties": {"msg": {"type": "string"}}},
                        "read_only": true,
                        "timeout_ms": 5000
                    },
                    {
                        "name": "slow",
                        "description": "Sleep past timeout.",
                        "parameters": {"type": "object", "properties": {}},
                        "read_only": true,
                        "timeout_ms": 200
                    }
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let reg = Arc::new(PluginRegistry::new(dir.path().to_path_buf()));
    let sup = PluginSupervisor::new(Arc::clone(&reg));
    let snap = RuntimeSnapshot::default();
    sup.dispatch_rpc(
        "plugin.install",
        json!({"path": plugin_dir, "enabled": true}),
        snap.clone(),
    )
    .await
    .unwrap();
    sup.dispatch_rpc(
        "plugin.config.set",
        json!({"id": "echo-tool", "values": {"api_token": "secret123"}}),
        snap,
    )
    .await
    .unwrap();

    let out = sup
        .invoke_tool(
            "plugin_echo_tool__echo",
            json!({"msg": "hello"}),
            Some(dir.path()),
        )
        .await
        .unwrap();
    assert_eq!(out["untrusted_plugin_output"], true);
    assert_eq!(out["result"]["echo"], "hello");
    assert_eq!(out["result"]["token_len"], 9);
    assert_eq!(out["result"]["plugin_id"], "echo-tool");
    assert_eq!(out["result"]["has_workspace"], true);
    assert!(out["result"]["leaked_secret"].is_null());

    let err = sup
        .invoke_tool("plugin_echo_tool__slow", json!({}), Some(dir.path()))
        .await
        .unwrap_err();
    assert!(
        err.message.contains("timed out"),
        "unexpected error: {}",
        err.message
    );
}

#[tokio::test]
async fn workspace_plugin_long_lived_rpc_handshake_and_failure_isolation() {
    let dir = tempdir().unwrap();
    let workspace_dir = dir.path().join("local-ws");
    fs::create_dir(&workspace_dir).unwrap();
    let plugins_src = dir.path().join("plugins-src");
    let ssh_dir = plugins_src.join("ssh");
    fs::create_dir_all(&ssh_dir).unwrap();

    // Minimal long-lived stdio JSON-RPC 2.0 workspace plugin mock (zero network).
    let mock_py = r#"import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("type") == "plugin.bootstrap":
        print(json.dumps({"type": "plugin.ready", "id": "ssh"}), flush=True)
        continue
    req_id = msg.get("id")
    method = msg.get("method")
    if method == "workspace.handshake":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocol": {"major": 1, "minor": 0},
                "backend_id": "ssh",
                "plugin_version": "0.1.0",
                "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"]
            }
        }), flush=True)
    elif method == "workspace.capabilities":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "backend_id": "ssh",
                "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"],
                "ready": False,
                "detail": "phase2-mock"
            }
        }), flush=True)
    else:
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": "method not found"}
        }), flush=True)
"#;
    fs::write(ssh_dir.join("server.py"), mock_py).unwrap();
    fs::write(
        ssh_dir.join(MANIFEST_FILE),
        json!({
            "id": "ssh",
            "name": "ssh",
            "version": "0.1.0",
            "kind": "workspace",
            "lifecycle": "daemon",
            "autostart": true,
            "command": "python3",
            "args": ["server.py"],
            "env_allowlist": ["PATH"],
            "provides": {
                "workspace": {
                    "id": "ssh",
                    "protocol_version": 1,
                    "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let reg = Arc::new(PluginRegistry::new(dir.path().to_path_buf()));
    assert!(reg.ensure_preset_plugins(Some(&plugins_src)).is_empty());
    let sup = PluginSupervisor::new(Arc::clone(&reg));

    let ssh_loc = crate::workspace_backend::WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
    let local_loc = crate::workspace_backend::WorkspaceLocation::local(&workspace_dir);

    // On-demand resolve starts daemon, verifies handshake, and returns PluginWorkspaceBackend.
    let remote_backend = crate::workspace_backend::BackendResolver::resolve_with_plugins(
        &ssh_loc,
        crate::tools::ToolSettings::default(),
        &sup,
    )
    .await
    .unwrap();
    assert_eq!(remote_backend.location().wire_location(), "remote");
    assert!(remote_backend.capabilities().sandbox);
    assert!(remote_backend.local_tool_host().is_none());
    // Unimplemented remote fs.list fails closed via the blocking workspace_file_op boundary.
    let remote_for_blocking = Arc::clone(&remote_backend);
    assert!(
        tokio::task::spawn_blocking(move || {
            remote_for_blocking.workspace_file_op(
                crate::workspace_backend::WorkspaceFileOp::List,
                false,
                json!({}),
            )
        })
        .await
        .unwrap()
        .is_err()
    );

    // Multiple long-lived RPC calls reuse the same daemon process (same PID).
    let pid_before = {
        let mut snap = RuntimeSnapshot::default();
        sup.apply_snapshot(&mut snap);
        let status = snap.managed.get("ssh").unwrap();
        assert_eq!(status.runtime_state, "running");
        assert_eq!(status.workspace_protocol.as_deref(), Some("1.0"));
        status.pid.unwrap()
    };
    let cap1 = sup
        .call_workspace_rpc(
            "ssh",
            pa_plugin_protocol::workspace::METHOD_CAPABILITIES,
            json!({}),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    let cap2 = sup
        .call_workspace_rpc(
            "ssh",
            pa_plugin_protocol::workspace::METHOD_CAPABILITIES,
            json!({}),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(cap1["backend_id"], "ssh");
    assert_eq!(cap2["detail"], "phase2-mock");
    let pid_after = {
        let mut snap = RuntimeSnapshot::default();
        sup.apply_snapshot(&mut snap);
        snap.managed.get("ssh").unwrap().pid.unwrap()
    };
    assert_eq!(pid_before, pid_after);

    // Disabling ssh plugin makes remote fail closed, while local workspace stays unaffected.
    sup.dispatch_rpc(
        "plugin.disable",
        json!({"id": "ssh"}),
        RuntimeSnapshot::default(),
    )
    .await
    .unwrap();
    let ssh_err = match crate::workspace_backend::BackendResolver::resolve_with_plugins(
        &ssh_loc,
        crate::tools::ToolSettings::default(),
        &sup,
    )
    .await
    {
        Ok(_) => panic!("disabled ssh plugin must not resolve"),
        Err(err) => err,
    };
    assert_eq!(ssh_err.code(), "workspace_plugin_unavailable");

    let local_backend = crate::workspace_backend::BackendResolver::resolve_with_plugins(
        &local_loc,
        crate::tools::ToolSettings::default(),
        &sup,
    )
    .await
    .unwrap();
    assert!(local_backend.location().is_local());
    assert!(local_backend.local_tool_host().is_some());

    // Incompatible handshake major version fails closed, kills child, and still leaves local intact.
    let bad_py = r#"import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("type") == "plugin.bootstrap":
        continue
    print(json.dumps({
        "jsonrpc": "2.0",
        "id": msg.get("id"),
        "result": {
            "protocol": {"major": 99, "minor": 0},
            "backend_id": "ssh",
            "plugin_version": "0.1.0",
            "capabilities": ["fs"]
        }
    }), flush=True)
"#;
    fs::write(ssh_dir.join("server.py"), bad_py).unwrap();
    sup.dispatch_rpc(
        "plugin.enable",
        json!({"id": "ssh"}),
        RuntimeSnapshot::default(),
    )
    .await
    .unwrap();

    let bad_err = match crate::workspace_backend::BackendResolver::resolve_with_plugins(
        &ssh_loc,
        crate::tools::ToolSettings::default(),
        &sup,
    )
    .await
    {
        Ok(_) => panic!("incompatible protocol major must fail handshake"),
        Err(err) => err,
    };
    assert_eq!(bad_err.code(), "workspace_plugin_unavailable");
    {
        let mut snap = RuntimeSnapshot::default();
        sup.apply_snapshot(&mut snap);
        let status = snap.managed.get("ssh").unwrap();
        assert_eq!(status.runtime_state, "failed");
        assert!(
            status
                .last_error
                .as_deref()
                .is_some_and(|m| m.contains("unsupported_workspace_protocol")),
            "unexpected last_error: {:?}",
            status.last_error
        );
    }

    // Local workspace remains completely unaffected after remote plugin failure.
    let local_still_ok = crate::workspace_backend::BackendResolver::resolve_with_plugins(
        &local_loc,
        crate::tools::ToolSettings::default(),
        &sup,
    )
    .await
    .unwrap();
    assert!(local_still_ok.location().is_local());

    sup.shutdown().await;
}

#[tokio::test]
async fn preset_ssh_binary_completes_real_handshake_when_built() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
    assert!(
        manifest_dir.join("ssh").join(MANIFEST_FILE).is_file(),
        "preset plugins/ssh/plugin.json must exist in repository"
    );
    let resolved_bin = resolve_plugin_program(&manifest_dir.join("ssh"), "pa-workspace-ssh");
    if !resolved_bin.is_file() {
        // Only skipped when running `cargo test --lib` before building workspace bins.
        return;
    }

    let data = tempdir().unwrap();
    let reg = Arc::new(PluginRegistry::new(data.path().to_path_buf()));
    assert!(reg.ensure_preset_plugins(Some(&manifest_dir)).is_empty());
    let sup = PluginSupervisor::new(reg);

    let (plugin_id, hs) = sup.ensure_workspace_backend("ssh").await.unwrap();
    assert_eq!(plugin_id, "ssh");
    assert_eq!(hs.backend_id, "ssh");
    assert_eq!(hs.protocol, workspace_proto::protocol_version());

    let caps = sup
        .call_workspace_rpc(
            "ssh",
            workspace_proto::METHOD_CAPABILITIES,
            json!({}),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(caps["backend_id"], "ssh");
    assert_eq!(caps["ready"], true);

    sup.shutdown().await;
}
