use super::kb_tests::dispatch;
use super::*;

#[tokio::test]
async fn workspace_roots_rpc_is_explicit_private_and_cleared_by_session_and_client_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let attached = root.path().join("attached");
    let data = root.path().join("data");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&attached).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    let mut tools = ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap();
    tools.protect(&data).unwrap();
    core.configure_runtime(Arc::new(tools), None, None, RuntimeSettings::default())
        .await
        .unwrap();
    core.initialized();
    let consumer = core
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "root reader")
        .unwrap()
        .id;
    let instance = Uuid::new_v4();
    let client: Uuid = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"root"}))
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
            .contains(&json!("grant.workspace_roots"))
    );
    let params = json!({"target":"workspace_root","scopes":["read"],"consumer_session_id":consumer,"root_path":attached});
    for extra in [
        json!({"created_by":other}),
        json!({"subject":other}),
        json!({"document_read":null}),
        json!({"document_read":"true"}),
        json!({"scopes":["write"]}),
        json!({"scopes":["read","job.start"]}),
        json!({"root_path":data}),
        json!({"root_path":workspace}),
        json!({"root_path":"/"}),
        json!({"image_read":null}),
        json!({"image_read":"true"}),
        json!({"consumer_session_id":Uuid::new_v4()}),
    ] {
        let mut invalid = params.clone();
        for (k, v) in extra.as_object().unwrap() {
            invalid[k] = v.clone();
        }
        assert!(
            dispatch(&core, instance, client, "grant.grant", invalid)
                .await
                .is_err()
        );
    }
    assert!(core.business("grant.grant", params.clone()).await.is_err());
    for (scopes, expected) in [
        (json!(["read", "write"]), "read_write"),
        (json!(["execute", "read"]), "read_execute"),
        (json!(["read", "write", "execute"]), "read_write_execute"),
    ] {
        let mut request = params.clone();
        request["scopes"] = scopes;
        let response = dispatch(&core, instance, client, "grant.grant", request)
            .await
            .unwrap();
        assert_eq!(response["grants"][0]["scope"], expected);
        let list = dispatch(&core, instance, client, "grant.list", json!({}))
            .await
            .unwrap();
        assert_eq!(list["workspace_roots"]["version"], 4);
        assert_eq!(list["workspace_roots"]["grants"][0]["image_read"], false);
        assert_eq!(
            list["workspace_roots"]["history"]["events"][0]["grant"]["image_read"],
            false
        );
        assert_eq!(list["workspace_roots"]["grants"][0]["document_read"], false);
        assert_eq!(
            list["workspace_roots"]["history"]["events"][0]["grant"]["document_read"],
            false
        );
        assert_eq!(list["workspace_roots"]["scope"], "explicit");
        dispatch(
            &core,
            instance,
            client,
            "grant.revoke",
            json!({"grant_id":response["grants"][0]["grant_id"]}),
        )
        .await
        .unwrap();
    }
    let granted = dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    assert_eq!(granted["grants"][0]["created_by"], json!(client));
    assert_eq!(granted["grants"][0]["scope"], "read");
    assert_eq!(granted["grants"][0]["document_read"], false);
    let mut doc_request = params.clone();
    doc_request["document_read"] = json!(true);
    let document = dispatch(&core, instance, client, "grant.grant", doc_request.clone())
        .await
        .unwrap();
    assert_eq!(document["grants"][0]["document_read"], true);
    assert_eq!(
        document["grants"][0]["root_id"],
        granted["grants"][0]["root_id"]
    );
    assert_ne!(
        document["grants"][0]["grant_id"],
        granted["grants"][0]["grant_id"]
    );
    assert_eq!(
        dispatch(&core, instance, client, "grant.grant", doc_request)
            .await
            .unwrap(),
        document
    );
    let revoked = dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":document["grants"][0]["grant_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(revoked["grant"], document["grants"][0]);
    let mut image_request = params.clone();
    image_request["image_read"] = json!(true);
    let image = dispatch(&core, instance, client, "grant.grant", image_request)
        .await
        .unwrap();
    assert_eq!(image["grants"][0]["image_read"], true);
    assert_eq!(image["grants"][0]["document_read"], false);
    assert_eq!(
        image["grants"][0]["root_id"],
        granted["grants"][0]["root_id"]
    );
    assert_ne!(
        image["grants"][0]["grant_id"],
        granted["grants"][0]["grant_id"]
    );
    let image_revoked = dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":image["grants"][0]["grant_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(image_revoked["grant"], image["grants"][0]);
    assert!(
        !core
            .history_access
            .roots()
            .unwrap()
            .document_available(consumer)
    );
    assert!(core.history_access.roots_available(consumer));
    assert_eq!(
        dispatch(&core, instance, client, "grant.grant", params.clone())
            .await
            .unwrap(),
        granted
    );
    assert_eq!(
        dispatch(&core, instance, other, "grant.list", json!({}))
            .await
            .unwrap()["workspace_roots"]["grants"],
        json!([])
    );
    assert!(
        dispatch(
            &core,
            instance,
            other,
            "grant.revoke",
            json!({"grant_id":granted["grants"][0]["grant_id"]})
        )
        .await
        .is_err()
    );
    let mut notifications = core.client_events.subscribe();
    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":granted["grants"][0]["grant_id"]}),
    )
    .await
    .unwrap();
    let event = notifications.try_recv().unwrap();
    assert_eq!(event.client_ref, client);
    assert_eq!(event.event["params"]["target"], "workspace_root");
    dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    core.runtime()
        .unwrap()
        .lifecycle(
            consumer,
            Uuid::new_v4(),
            crate::journal::SessionAction::Archive,
        )
        .await
        .unwrap();
    assert!(!core.history_access.roots_available(consumer));
    assert!(
        dispatch(&core, instance, client, "grant.grant", params.clone())
            .await
            .is_err()
    );
    let snapshot = dispatch(&core, instance, client, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(
        snapshot["workspace_roots"]["history"]["events"][0]["actor"],
        "core:session_lifecycle"
    );
    core.runtime()
        .unwrap()
        .lifecycle(
            consumer,
            Uuid::new_v4(),
            crate::journal::SessionAction::Restore,
        )
        .await
        .unwrap();
    dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    core.handle(instance, "client.close", json!({"client_ref":client}))
        .await
        .unwrap();
    assert!(!core.history_access.roots_available(consumer));
    assert!(
        dispatch(&core, instance, client, "grant.grant", params)
            .await
            .is_err()
    );
}
