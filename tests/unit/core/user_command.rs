use super::*;
async fn rpc(core: &Core, owner: Uuid, client: &Value, method: &str, params: Value) -> Value {
    core.handle(
        owner,
        "rpc.dispatch",
        json!({"client_ref":client,"request":wire::request(1,method,params)}),
    )
    .await
    .unwrap()["response"]
        .clone()
}
#[tokio::test]
async fn slash_stop_is_control_only_and_does_not_consume_or_wake_queued_input() {
    let temp = tempfile::tempdir().unwrap();
    let store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        Default::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"commands"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let created = rpc(
        &core,
        owner,
        &client,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":"controls"}),
    )
    .await;
    let session = Uuid::parse_str(created["result"]["id"].as_str().unwrap()).unwrap();
    core.storage
        .lock()
        .unwrap()
        .enqueue_input(session, Uuid::new_v4(), "  pending original\n")
        .unwrap();
    let stopped = rpc(
        &core,
        owner,
        &client,
        "session.command",
        json!({"session_id":session,"command":" /stop\n"}),
    )
    .await;
    assert_eq!(stopped["result"]["control_only"], true);
    assert_eq!(stopped["result"]["queued"], false);
    assert_eq!(stopped["result"]["state"]["controls"]["user_stopped"], true);
    let before = core
        .storage
        .lock()
        .unwrap()
        .events(session, 0, 100)
        .unwrap()
        .len();
    for text in ["/stop", "/compact", "/stop now"] {
        let response = rpc(
            &core,
            owner,
            &client,
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":text}),
        )
        .await;
        assert!(response.get("error").is_some());
    }
    let unknown = rpc(
        &core,
        owner,
        &client,
        "session.command",
        json!({"session_id":session,"command":"/unknown"}),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32601);
    {
        let store = core.storage.lock().unwrap();
        let pending = store.pending_inputs(session).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].content, "  pending original\n");
        let history = store.events(session, 0, 100).unwrap();
        assert_eq!(history.len(), before);
        assert!(
            history
                .iter()
                .all(|event| !matches!(event.kind.as_str(), "user.message" | "request.snapshot"))
        );
    }
    core.shutdown();
    core.drain_runtime(std::time::Duration::from_secs(1)).await;
}

#[tokio::test]
async fn slash_compact_skips_empty_history_without_consuming_queued_input() {
    let temp = tempfile::tempdir().unwrap();
    let store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        Default::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"compact"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let created = rpc(
        &core,
        owner,
        &client,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":"compact"}),
    )
    .await;
    let session = Uuid::parse_str(created["result"]["id"].as_str().unwrap()).unwrap();
    let input = Uuid::new_v4();
    core.storage
        .lock()
        .unwrap()
        .enqueue_input(session, input, "pending input")
        .unwrap();
    let first = rpc(
        &core,
        owner,
        &client,
        "session.command",
        json!({"session_id":session,"command":" /compact\n"}),
    )
    .await;
    assert_eq!(first["result"]["command"], "/compact");
    assert_eq!(first["result"]["control_only"], true);
    assert_eq!(first["result"]["running"], true);
    assert_eq!(first["result"]["queued"], false);
    assert_eq!(first["result"]["pending"], true);
    assert_eq!(first["result"]["already_queued"], false);
    core.runtime()
        .unwrap()
        .drain(std::time::Duration::from_secs(3))
        .await;
    let after_first = core
        .storage
        .lock()
        .unwrap()
        .events(session, 0, 100)
        .unwrap();
    assert_eq!(
        after_first
            .iter()
            .filter(|event| event.kind == "audit.note"
                && event.payload["action"] == "manual_compact_requested")
            .count(),
        1
    );
    assert!(
        after_first
            .iter()
            .any(|e| e.payload["action"] == "manual_compact_failed"
                && e.payload["reason"] == "l2_no_legal_coverage")
    );
    {
        let store = core.storage.lock().unwrap();
        let history = store.events(session, 0, 100).unwrap();
        assert_eq!(history.len(), after_first.len());
        assert!(
            history
                .iter()
                .all(|event| !matches!(event.kind.as_str(), "request.snapshot" | "model.response"))
        );
        let pending = store.pending_inputs(session).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].content, "pending input");
    }
    core.shutdown();
    core.drain_runtime(std::time::Duration::from_secs(1)).await;
}

#[tokio::test]
async fn slash_compact_fails_closed_for_archived_or_missing_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        Default::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"compact-closed"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let created = rpc(
        &core,
        owner,
        &client,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":"compact-closed"}),
    )
    .await;
    let session = Uuid::parse_str(created["result"]["id"].as_str().unwrap()).unwrap();
    let archived = rpc(
        &core,
        owner,
        &client,
        "session.archive",
        json!({"session_id":session,"operation_id":Uuid::new_v4()}),
    )
    .await;
    assert!(archived.get("error").is_none(), "{archived}");
    let closed = rpc(
        &core,
        owner,
        &client,
        "session.command",
        json!({"session_id":session,"command":"/compact"}),
    )
    .await;
    assert!(closed.get("error").is_some());
    let missing = rpc(
        &core,
        owner,
        &client,
        "session.command",
        json!({"session_id":Uuid::new_v4(),"command":"/compact"}),
    )
    .await;
    assert!(missing.get("error").is_some());
    {
        let store = core.storage.lock().unwrap();
        assert!(
            store
                .events(session, 0, 100)
                .unwrap()
                .iter()
                .all(|event| event.payload["action"] != "manual_compact_requested")
        );
    }
    core.shutdown();
    core.drain_runtime(std::time::Duration::from_secs(1)).await;
}
