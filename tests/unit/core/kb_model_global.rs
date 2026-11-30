use super::*;

#[tokio::test]
async fn global_kb_model_rpc_keeps_client_and_session_permissions_separate() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    core.configure_kb(
        workspace.clone(),
        crate::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.configure_runtime(
        Arc::new(ToolHost::new(&workspace, Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let consumer = core
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "main reader")
        .unwrap()
        .id;
    let instance = Uuid::new_v4();
    let client: Uuid = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"reader"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    let other: Uuid = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"other"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("kb.model_global.implicit_read"))
    );
    dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    assert!(core.history_access.model_global_kb_available(consumer));
    let params =
        json!({"target":"model_global_kb","scopes":["write"],"consumer_session_id":consumer});
    for scopes in [
        json!(["read"]),
        json!(["read", "write"]),
        json!([]),
        json!(["write", "write"]),
    ] {
        let mut invalid = params.clone();
        invalid["scopes"] = scopes;
        let error = dispatch(&core, instance, client, "grant.grant", invalid)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32602);
    }
    for extra in [
        json!({"subject":client}),
        json!({"created_by":other}),
        json!({"workspace_id":Uuid::new_v4()}),
        json!({"source":{"global_scope_id":Uuid::new_v4()}}),
        json!({"consumer_session_id":Uuid::nil()}),
        json!({"consumer_session_id":Uuid::new_v4()}),
        json!({"confirm":true}),
    ] {
        let mut invalid = params.clone();
        for (key, value) in extra.as_object().unwrap() {
            invalid[key] = value.clone();
        }
        assert!(
            dispatch(&core, instance, client, "grant.grant", invalid)
                .await
                .is_err()
        );
    }
    assert!(
        core.grant_rpc("grant.grant", params.clone(), "operator")
            .await
            .is_err()
    );
    let listed = dispatch(&core, instance, client, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["grants"].as_array().unwrap().len(), 2);
    assert_eq!(listed["model_global_kb"]["grants"], json!([]));
    assert_eq!(listed["model_global_kb"]["history"]["events"], json!([]));
    assert!(
        !core
            .history_access
            .model_global_kb_write_available(consumer)
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("grant.model_global_kb.write"))
    );
    let write = dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    assert_eq!(write["target"], "model_global_kb");
    assert_eq!(write["grants"][0]["scope"], "write");
    assert_eq!(write["grants"][0]["created_by"], json!(client));
    assert_eq!(write["grants"][0]["consumer_session_id"], json!(consumer));
    assert_eq!(
        dispatch(&core, instance, client, "grant.grant", params.clone())
            .await
            .unwrap(),
        write
    );
    assert!(
        core.history_access
            .model_global_kb_write_available(consumer)
    );
    let id = &write["grants"][0]["grant_id"];
    assert_eq!(
        dispatch(&core, instance, other, "grant.list", json!({}))
            .await
            .unwrap()["model_global_kb"]["grants"],
        json!([])
    );
    assert!(
        dispatch(
            &core,
            instance,
            other,
            "grant.revoke",
            json!({"grant_id":id})
        )
        .await
        .is_err()
    );
    let mut events = core.client_events();
    let revoked = dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":id}),
    )
    .await
    .unwrap();
    assert_eq!(revoked["grant"]["scope"], "write");
    let event = events.try_recv().unwrap();
    assert_eq!(event.client_ref, client);
    assert_eq!(event.event["params"]["target"], "model_global_kb");
    assert_eq!(event.event["params"]["scope"], "write");
    assert!(core.history_access.model_global_kb_available(consumer));
    assert!(
        !core
            .history_access
            .model_global_kb_write_available(consumer)
    );
    let listed = dispatch(&core, instance, client, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["grants"].as_array().unwrap().len(), 2);
    assert_eq!(listed["model_global_kb"]["grants"], json!([]));
    let history = listed["model_global_kb"]["history"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["action"], "revoked");
    assert_eq!(history[1]["action"], "granted");
    dispatch(&core, instance, client, "grant.grant", params)
        .await
        .unwrap();
    core.handle(instance, "client.close", json!({"client_ref":client}))
        .await
        .unwrap();
    assert!(core.history_access.model_global_kb_available(consumer));
    assert!(
        !core
            .history_access
            .model_global_kb_write_available(consumer)
    );
    assert_eq!(
        core.history_access
            .snapshot_model_global_kb(client)
            .unwrap()["history"]["events"],
        json!([])
    );
    core.shutdown();
}
