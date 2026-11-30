use super::*;

fn core(max_clients: usize) -> (tempfile::TempDir, Arc<Core>) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&root.path().join("data"), &workspace).unwrap();
    (root, Core::new(storage, max_clients))
}

fn ready(endpoint: &str, authentication: &str) -> wire::PluginReady {
    wire::PluginReady {
        plugin_type: "access".into(),
        endpoint: endpoint.into(),
        authentication: authentication.into(),
    }
}

#[tokio::test]
async fn plugin_status_tracks_real_handshake_capacity_and_restart() {
    let (_root, core) = core(2);
    assert_eq!(
        core.business("plugin.status", json!({}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );
    core.configure_plugin_status("python-ui".into()).unwrap();
    let info = core.business("system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("plugin.status"))
    );

    let initial = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(initial["state"], "starting");
    assert_eq!(initial["plugins"].as_array().unwrap().len(), 0);
    assert_eq!(initial["capacity"]["limit"], 2);
    assert_eq!(initial["read_only"], true);
    assert_eq!(initial["restart_supported"], true);
    assert_eq!(initial["restart_reason"], Value::Null);

    let instance = Uuid::new_v4();
    let ready = ready("http://127.0.0.1:54003", "configured_token");
    core.plugin_running(instance, &ready);
    core.initialized();
    let client = core
        .handle(instance, "client.open", json!({"key":"browser-tab"}))
        .await
        .unwrap();
    assert!(client["client_ref"].is_string());

    let running = core.business("plugin.status", json!({})).await.unwrap();
    let plugin = &running["plugins"][0];
    assert_eq!(plugin["instance_id"], instance.to_string());
    assert_eq!(plugin["name"], "python-ui");
    assert_eq!(plugin["type"], "access");
    assert!(plugin.get("protocol").is_none());
    assert_eq!(plugin["endpoint"], "http://127.0.0.1:54003");
    assert_eq!(plugin["authentication"], "configured_token");
    assert_eq!(plugin["state"], "running");
    assert_eq!(plugin["capacity"]["used"], 1);
    assert_eq!(plugin["capacity"]["available"], 1);
    assert_eq!(plugin["restart_reason"], Value::Null);
    assert_eq!(running["read_only"], true);
    assert_eq!(running["restart_supported"], true);
    assert_eq!(running["restart_reason"], Value::Null);

    core.plugin_restarting(2);
    let restarting = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(restarting["plugins"][0]["state"], "restarting");
    assert_eq!(restarting["plugins"][0]["restart_attempt"], 2);
    assert_eq!(restarting["plugins"][0]["restart_reason"], "unexpected");
    core.plugin_stopped(instance);
    let stopped = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(stopped["plugins"][0]["state"], "stopped");
    assert_eq!(stopped["plugins"][0]["restart_attempt"], 0);
    assert_eq!(stopped["plugins"][0]["restart_reason"], "unexpected");

    core.plugin_restarting(3);
    core.plugin_failed(3);
    let failed = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["restart_attempt"], 3);
    assert_eq!(failed["restart_reason"], "unexpected");
    assert_eq!(failed["plugins"].as_array().unwrap().len(), 0);
    assert_eq!(failed["capacity"]["limit"], 2);
}

#[tokio::test]
async fn plugin_status_never_exposes_private_endpoint_or_authentication_values() {
    let (_root, core) = core(1);
    core.configure_plugin_status("third-party".into()).unwrap();
    core.plugin_running(
        Uuid::new_v4(),
        &ready(
            "http://user:ENDPOINT_SECRET@example.invalid/path?token=QUERY_SECRET",
            "AUTH_SECRET with spaces",
        ),
    );
    let status = core.business("plugin.status", json!({})).await.unwrap();
    let rendered = status.to_string();
    assert!(!rendered.contains("ENDPOINT_SECRET"));
    assert!(!rendered.contains("QUERY_SECRET"));
    assert!(!rendered.contains("AUTH_SECRET"));
    assert_eq!(
        status["plugins"][0]["endpoint"],
        "<endpoint contains private or invalid components>"
    );
    assert_eq!(
        status["plugins"][0]["authentication"],
        "<authentication label unavailable>"
    );
}

#[tokio::test]
async fn plugin_restart_requires_exact_confirmation_configured_status_and_readiness() {
    let (_root, core) = core(1);

    // Nothing is wired yet: the method is not ready even with the exact shape.
    assert_eq!(
        core.business("plugin.restart", json!({"confirm":true}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );
    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(!capabilities.contains(&json!("plugin.status")));
    assert!(!capabilities.contains(&json!("plugin.restart")));

    // The capability is advertised together with plugin.status, but acceptance
    // still waits for Core initialization.
    core.configure_plugin_status("python-ui".into()).unwrap();
    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("plugin.status")));
    assert!(capabilities.contains(&json!("plugin.restart")));
    assert_eq!(
        core.business("plugin.restart", json!({"confirm":true}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );

    core.initialized();
    let accepted = core
        .business("plugin.restart", json!({"confirm":true}))
        .await
        .unwrap();
    assert_eq!(accepted, json!({"accepted":true}));

    for rejected in [
        json!({}),
        json!({"confirm":false}),
        json!({"confirm":true,"extra":1}),
        json!({"confirm":"true"}),
        json!({"confirm":1}),
        json!(null),
        json!([]),
    ] {
        assert_eq!(
            core.business("plugin.restart", rejected)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }

    core.begin_shutdown();
    assert_eq!(
        core.business("plugin.restart", json!({"confirm":true}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );
}

#[tokio::test]
async fn explicit_restart_state_is_distinct_from_unexpected_exit() {
    let (_root, core) = core(1);
    core.configure_plugin_status("python-ui".into()).unwrap();
    let instance = Uuid::new_v4();
    let ready = ready("http://127.0.0.1:54003", "configured_token");
    core.plugin_running(instance, &ready);
    core.initialized();

    core.plugin_stopped_explicit(instance);
    let explicit = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(explicit["state"], "restarting");
    assert_eq!(explicit["restart_attempt"], 0);
    assert_eq!(explicit["restart_reason"], "explicit");
    assert_eq!(explicit["plugins"][0]["restart_reason"], "explicit");
    assert_eq!(explicit["read_only"], true);
    assert_eq!(explicit["restart_supported"], true);

    core.plugin_running(instance, &ready);
    let running = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(running["state"], "running");
    assert_eq!(running["restart_reason"], Value::Null);

    core.plugin_restarting(1);
    let unexpected = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(unexpected["state"], "restarting");
    assert_eq!(unexpected["restart_attempt"], 1);
    assert_eq!(unexpected["restart_reason"], "unexpected");

    core.plugin_stopped(instance);
    let stopped = core.business("plugin.status", json!({})).await.unwrap();
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["restart_reason"], "unexpected");
}
