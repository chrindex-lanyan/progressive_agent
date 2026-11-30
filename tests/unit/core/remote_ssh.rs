use super::kb_tests::dispatch;
use super::*;

#[tokio::test]
#[cfg(target_os = "linux")]
async fn ssh_rpc_requires_authenticated_explicit_confirmation_and_omits_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(
        Storage::open(&dir.path().join("data"), &workspace).unwrap(),
        4,
    );
    core.configure_remote_ssh(&crate::remote_ssh::test_settings())
        .unwrap();
    core.configure_runtime(
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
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
        .create_session(Uuid::new_v4(), "ssh reader")
        .unwrap()
        .id;
    let instance = Uuid::new_v4();
    let client: Uuid = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"ssh"}))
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
    assert!(
        core.business(
            "ssh.connections.list",
            json!({"consumer_session_id":consumer})
        )
        .await
        .is_err()
    );
    let listing = dispatch(
        &core,
        instance,
        client,
        "ssh.connections.list",
        json!({"consumer_session_id":consumer}),
    )
    .await
    .unwrap();
    assert_eq!(listing["connections"][0]["scope"], "account_readonly");
    assert!(!listing.to_string().contains("private-credential-reference"));
    let args = json!({"target":"remote_ssh","consumer_session_id":consumer,"connection_id":"fixture","scopes":["read"],"confirm":true,"expected_configuration_sha256":listing["connections"][0]["configuration_sha256"]});
    for extra in [
        json!({"confirm":false}),
        json!({"scopes":["write"]}),
        json!({"scopes":["execute"]}),
        json!({"scopes":["read","execute"]}),
        json!({"scopes":["read","write"]}),
        json!({"scopes":["read","execute","write"]}),
        json!({"scopes":["read","write","write"]}),
        json!({"scopes":["read","read"]}),
        json!({"identity_file":"/key"}),
        json!({"host":"other.invalid"}),
        json!({"expected_configuration_sha256":"00"}),
        json!({"consumer_session_id":Uuid::new_v4()}),
    ] {
        let mut invalid = args.clone();
        for (k, v) in extra.as_object().unwrap() {
            invalid[k] = v.clone();
        }
        assert!(
            dispatch(&core, instance, client, "grant.grant", invalid)
                .await
                .is_err()
        );
    }
    let grant = dispatch(&core, instance, client, "grant.grant", args)
        .await
        .unwrap();
    let id = grant["grants"][0]["grant_id"].clone();
    let snapshot = dispatch(&core, instance, client, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(snapshot["remote_ssh"]["grants"][0]["grant_id"], id);
    assert!(
        !snapshot
            .to_string()
            .contains("private-credential-reference")
    );
    let _ = dispatch(
        &core,
        instance,
        other,
        "grant.revoke",
        json!({"grant_id":id}),
    )
    .await;
    assert!(
        core.history_access
            .capture_remote_ssh(
                core.storage
                    .lock()
                    .unwrap()
                    .get_session(consumer)
                    .unwrap()
                    .workspace_id,
                consumer,
                "fixture"
            )
            .is_ok()
    );
    let revoked = dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":id}),
    )
    .await
    .unwrap();
    assert_eq!(revoked["revoked"], true);
}
