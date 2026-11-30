use super::*;
#[path = "kb_model_global.rs"]
mod model_global_tests;

#[tokio::test]
async fn session_history_rpc_without_kb_validates_scope_and_client_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(
        Storage::open(&root.path().join("data"), &workspace).unwrap(),
        4,
    );
    core.configure_runtime(
        Arc::new(ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let (consumer, source) = {
        let mut store = core.storage.lock().unwrap();
        (
            store.create_session(Uuid::new_v4(), "reader").unwrap().id,
            store.create_session(Uuid::new_v4(), "source").unwrap().id,
        )
    };
    let instance = Uuid::new_v4();
    let client: Uuid = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"history"}))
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
    let params = json!({"target":"session_history","scopes":["read"],"consumer_session_id":consumer,"source_session_id":source});
    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("grant.session_history"))
    );
    for extra in [
        json!({"created_by":other}),
        json!({"subject":other}),
        json!({"scopes":["write"]}),
        json!({"source_session_id":consumer}),
        json!({"source_session_id":Uuid::new_v4()}),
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
    let granted = dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    let id = granted["grants"][0]["grant_id"].clone();
    assert_eq!(granted["grants"][0]["created_by"], json!(client));
    assert_eq!(
        dispatch(&core, instance, client, "grant.grant", params.clone())
            .await
            .unwrap(),
        granted
    );
    assert_eq!(
        dispatch(&core, instance, other, "grant.list", json!({}))
            .await
            .unwrap()["session_history"]["grants"],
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
    let mut artifact_params = params.clone();
    artifact_params["target"] = json!("session_artifacts");
    let artifact = dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        artifact_params.clone(),
    )
    .await
    .unwrap();
    assert_eq!(artifact["target"], "session_artifacts");
    assert_ne!(artifact["grants"][0]["grant_id"], id);
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("grant.session_artifacts"))
    );
    let both = dispatch(&core, instance, client, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(
        both["session_history"]["grants"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        both["session_artifacts"]["grants"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        both["session_artifacts"]["history"]["events"][0]["grant"]["target"],
        "session_artifacts"
    );
    assert!(
        dispatch(
            &core,
            instance,
            other,
            "grant.revoke",
            json!({"grant_id":artifact["grants"][0]["grant_id"]})
        )
        .await
        .is_err()
    );
    let mut notifications = core.client_events.subscribe();
    core.runtime()
        .unwrap()
        .lifecycle(
            source,
            Uuid::new_v4(),
            crate::journal::SessionAction::Archive,
        )
        .await
        .unwrap();
    assert_eq!(
        dispatch(&core, instance, client, "grant.list", json!({}))
            .await
            .unwrap()["session_history"]["grants"],
        json!([])
    );
    let artifact_event = loop {
        let event = notifications.try_recv().unwrap();
        if event.event["params"]["target"] == "session_artifacts" {
            break event;
        }
    };
    assert_eq!(artifact_event.client_ref, client);
    assert_eq!(
        artifact_event.event["params"]["grant_id"],
        artifact["grants"][0]["grant_id"]
    );
    assert_eq!(
        dispatch(&core, instance, client, "grant.list", json!({}))
            .await
            .unwrap()["session_artifacts"]["grants"],
        json!([])
    );
    assert!(
        dispatch(&core, instance, client, "grant.grant", params.clone())
            .await
            .is_err()
    );
    core.runtime()
        .unwrap()
        .lifecycle(
            source,
            Uuid::new_v4(),
            crate::journal::SessionAction::Restore,
        )
        .await
        .unwrap();
    dispatch(&core, instance, client, "grant.grant", params)
        .await
        .unwrap();
    dispatch(&core, instance, client, "grant.grant", artifact_params)
        .await
        .unwrap();
    core.handle(instance, "client.close", json!({"client_ref":client}))
        .await
        .unwrap();
    assert!(!core.history_access.available(consumer));
    assert!(!core.history_access.available_for(
        consumer,
        crate::history_access::ReadTarget::SessionArtifacts
    ));
    assert_eq!(
        core.history_access.snapshot(client).unwrap()["history"]["events"],
        json!([])
    );
    core.shutdown();
}

#[tokio::test]
async fn grant_revocation_events_use_authenticated_client_and_removed_grant_only() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    core.configure_kb(workspace, crate::kb::KbLimits::default(), vec![data])
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let first: Uuid = core
        .handle(instance, "client.open", json!({"key":"first"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let other: Uuid = core
        .handle(instance, "client.open", json!({"key":"other"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut private = core.client_events();
    let mut public = core.events();
    let granted = dispatch(
        &core,
        instance,
        first,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    assert!(private.try_recv().is_err());
    for grant in granted["grants"].as_array().unwrap() {
        let id = grant["grant_id"].clone();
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
        assert!(
            dispatch(
                &core,
                instance,
                first,
                "grant.revoke",
                json!({"grant_id":id,"subject":other})
            )
            .await
            .is_err()
        );
        assert!(private.try_recv().is_err());
        let removed = dispatch(
            &core,
            instance,
            first,
            "grant.revoke",
            json!({"grant_id":id}),
        )
        .await
        .unwrap();
        assert_eq!(removed["grant"], *grant);
        let event = private.try_recv().unwrap();
        assert_eq!(event.client_ref, first);
        assert_eq!(
            event.event,
            wire::notification(
                "grant.revoked",
                json!({"grant_id":id,"scope":grant["scope"],"target":"global"})
            )
        );
        assert!(
            public.try_recv().is_err(),
            "private revocations must not enter public fan-out"
        );
        assert!(
            dispatch(
                &core,
                instance,
                first,
                "grant.revoke",
                json!({"grant_id":id})
            )
            .await
            .is_err()
        );
        assert!(
            private.try_recv().is_err(),
            "failed or repeated revokes must not notify"
        );
    }
}

pub(super) async fn dispatch(
    core: &Core,
    instance: Uuid,
    client_ref: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({
                "client_ref": client_ref,
                "request": wire::request("kb-test", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response["result"].clone())
}

#[tokio::test]
async fn kb_grants_follow_each_client_ref_through_real_rpc_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(workspace, crate::kb::KbLimits::default(), vec![data])
        .unwrap();
    core.initialized();
    let first_instance = Uuid::new_v4();
    let second_instance = Uuid::new_v4();
    let first = core
        .handle(first_instance, "client.open", json!({"key":"first"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let second = core
        .handle(second_instance, "client.open", json!({"key":"second"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    for (instance, client) in [(first_instance, first), (second_instance, second)] {
        let denied = dispatch(
            &core,
            instance,
            client,
            "kb.observe.summary",
            json!({"scope":"global"}),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.code, wire::CONFLICT);
        let granted = dispatch(
            &core,
            instance,
            client,
            "grant.grant",
            json!({"scopes":["read"]}),
        )
        .await
        .unwrap();
        assert_eq!(granted["grants"].as_array().unwrap().len(), 1);
        let summary = dispatch(
            &core,
            instance,
            client,
            "kb.observe.summary",
            json!({"scope":"global"}),
        )
        .await
        .unwrap();
        assert_eq!(summary["scope"], "global");
        let snapshot = dispatch(&core, instance, client, "grant.list", json!({}))
            .await
            .unwrap();
        let events = snapshot["history"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["actor"], client.to_string());
        assert_eq!(events[0]["grant"]["subject"], client.to_string());
        assert_eq!(events[0]["grant"]["created_by"], client.to_string());
        assert!(
            dispatch(
                &core,
                instance,
                client,
                "grant.list",
                json!({"subject":"other"})
            )
            .await
            .is_err()
        );
    }

    assert_eq!(core.clear_instance(first_instance), 1);
    assert_eq!(
        dispatch(
            &core,
            first_instance,
            first,
            "kb.observe.summary",
            json!({"scope":"global"}),
        )
        .await
        .unwrap_err()
        .code,
        wire::CLIENT_CLOSED
    );
    let surviving = dispatch(&core, second_instance, second, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(surviving["grants"].as_array().unwrap().len(), 1);
    assert_eq!(surviving["history"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(
        core.kb
            .get()
            .unwrap()
            .grants()
            .snapshot(&first.to_string())
            .unwrap()["history"]["events"],
        json!([])
    );
    dispatch(
        &core,
        second_instance,
        second,
        "kb.observe.summary",
        json!({"scope":"global"}),
    )
    .await
    .unwrap();
}

#[derive(Clone, Copy)]
enum GrantClientEnd {
    Close,
    IngressExit,
    Shutdown,
}

async fn end_grant_client(core: &Core, instance: Uuid, client_ref: Uuid, end: GrantClientEnd) {
    match end {
        GrantClientEnd::Close => {
            core.handle(instance, "client.close", json!({"client_ref":client_ref}))
                .await
                .unwrap();
        }
        GrantClientEnd::IngressExit => {
            assert_eq!(core.clear_instance(instance), 1);
        }
        GrantClientEnd::Shutdown => core.shutdown(),
    }
}

fn queued_grant_is_refused_after(end: GrantClientEnd) {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    let executor = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let data = root.path().join("data");
        let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
        core.configure_kb(workspace, crate::kb::KbLimits::default(), vec![data])
            .unwrap();
        core.initialized();
        let instance = Uuid::new_v4();
        let client_ref: Uuid = core
            .handle(instance, "client.open", json!({"key":"queued"}))
            .await
            .unwrap()["client_ref"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        // Occupy the one blocking worker. Polling dispatch to Pending proves it
        // passed the ingress check and entered the queue; no sleeps or timing.
        let (release, wait) = std::sync::mpsc::channel();
        let (entered, ready) = tokio::sync::oneshot::channel();
        let occupied = tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap();
        });
        ready.await.unwrap();
        let pending = dispatch(
            &core,
            instance,
            client_ref,
            "grant.grant",
            json!({"scopes":["read","write"]}),
        );
        tokio::pin!(pending);
        poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        end_grant_client(&core, instance, client_ref, end).await;
        release.send(()).unwrap();
        occupied.await.unwrap();
        let result = pending.await;
        assert!(
            result.is_err(),
            "a queued request created authority after its client ended: {result:?}"
        );
        assert_eq!(
            result.unwrap_err().code,
            match end {
                GrantClientEnd::Shutdown => wire::NOT_READY,
                _ => wire::CLIENT_CLOSED,
            }
        );
        assert!(core.kb.get().unwrap().grants().is_empty());
    });
}

#[test]
fn queued_grant_cannot_reappear_after_client_close() {
    queued_grant_is_refused_after(GrantClientEnd::Close);
}

#[test]
fn queued_grant_cannot_reappear_after_ingress_exit() {
    queued_grant_is_refused_after(GrantClientEnd::IngressExit);
}

#[test]
fn queued_grant_cannot_reappear_after_core_shutdown() {
    queued_grant_is_refused_after(GrantClientEnd::Shutdown);
}

#[tokio::test]
async fn grant_completed_before_client_end_is_removed_by_each_lifecycle_path() {
    for end in [
        GrantClientEnd::Close,
        GrantClientEnd::IngressExit,
        GrantClientEnd::Shutdown,
    ] {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let data = root.path().join("data");
        let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
        core.configure_kb(workspace, crate::kb::KbLimits::default(), vec![data])
            .unwrap();
        core.initialized();
        let instance = Uuid::new_v4();
        let client_ref = core
            .handle(instance, "client.open", json!({"key":"granted"}))
            .await
            .unwrap()["client_ref"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        dispatch(
            &core,
            instance,
            client_ref,
            "grant.grant",
            json!({"scopes":["read","write"]}),
        )
        .await
        .unwrap();
        assert_eq!(core.kb.get().unwrap().grants().len(), 2);
        end_grant_client(&core, instance, client_ref, end).await;
        assert!(core.kb.get().unwrap().grants().is_empty());
    }
}

#[tokio::test]
async fn cross_workspace_grant_rpc_requires_manual_scope_and_never_widens_public_history() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let source_path = root.path().join("source");
    let consumer_path = root.path().join("consumer");
    std::fs::create_dir(&source_path).unwrap();
    std::fs::create_dir(&consumer_path).unwrap();
    let mut origin = Storage::open(&data, &source_path).unwrap();
    let source_workspace = origin.workspace_info().unwrap()["workspace_id"].clone();
    let source = origin
        .create_session(Uuid::new_v4(), "foreign source")
        .unwrap()
        .id;
    let event = Uuid::new_v4();
    assert!(matches!(origin.append(crate::journal::EventDraft{
        event_id:event,session_id:source,kind:"user.message".into(),created_at:chrono::Utc::now().to_rfc3339(),
        payload:json!({"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"injected_at":chrono::Utc::now().to_rfc3339(),"message":{"role":"user","content":"foreign secret"}})
    }),crate::storage::AppendOutcome::Committed(_)));
    drop(origin);
    let mut store = Storage::open(&data, &consumer_path).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "reader").unwrap().id;
    let local = store
        .create_session(Uuid::new_v4(), "local source")
        .unwrap()
        .id;
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    let core = Core::new(store, 4);
    core.configure_runtime(
        Arc::new(ToolHost::new(&consumer_path, crate::tools::ToolSettings::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client: Uuid = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"cross"}))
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
            .contains(&json!("grant.cross_workspace"))
    );
    let operation = Uuid::new_v4();
    let params = json!({"target":"session_history","scopes":["read"],"consumer_session_id":consumer,
        "source_session_id":source,"source_workspace_id":source_workspace,"confirm":true,"operation_id":operation});
    for extra in [
        json!({"confirm":false}),
        json!({"confirm":null}),
        json!({"operation_id":null}),
        json!({"operation_id":Uuid::nil()}),
        json!({"source_workspace_id":workspace}),
        json!({"source_workspace_id":Uuid::new_v4()}),
        json!({"source_session_id":local}),
        json!({"source_session_id":consumer}),
        json!({"created_by":other}),
        json!({"subject":other}),
        json!({"scopes":["write"]}),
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
    let mut implicit = params.clone();
    for key in ["source_workspace_id", "confirm", "operation_id"] {
        implicit.as_object_mut().unwrap().remove(key);
    }
    assert!(
        dispatch(&core, instance, client, "grant.grant", implicit)
            .await
            .is_err()
    );
    assert_eq!(
        dispatch(&core, instance, client, "grant.list", json!({}))
            .await
            .unwrap()["session_history"]["grants"],
        json!([])
    );
    let granted = dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    let grant_id = granted["grants"][0]["grant_id"].clone();
    assert_eq!(
        granted["grants"][0]["source_workspace_id"],
        source_workspace
    );
    assert_eq!(granted["grants"][0]["read_operation_id"], json!(operation));
    for (method, args) in [
        ("session.get", json!({"session_id":source})),
        ("session.metadata", json!({"session_id":source})),
        (
            "session.search",
            json!({"session_id":source,"query":"secret"}),
        ),
        (
            "session.event.get",
            json!({"session_id":source,"event_id":event}),
        ),
    ] {
        assert!(
            dispatch(&core, instance, client, method, args)
                .await
                .is_err()
        );
    }
    let current = dispatch(
        &core,
        instance,
        client,
        "session.search.page",
        json!({"query":"secret"}),
    )
    .await
    .unwrap();
    assert_eq!(current["matches"], json!([]));
    {
        let mut store = core.storage.lock().unwrap();
        core.history_access
            .load_dependencies(
                workspace,
                consumer,
                store.history_dependencies(consumer).unwrap(),
            )
            .unwrap();
        let query = crate::history_access::HistoryQuery::Search(
            serde_json::from_value(json!({"session_id":source,"query":"secret"})).unwrap(),
        );
        let (body, audit) = store
            .read_session_history(
                crate::history_access::ReadContext {
                    consumer,
                    run: Uuid::new_v4(),
                    step: Uuid::new_v4(),
                    call: Uuid::new_v4(),
                    query,
                },
                &core.history_access,
                &|| Ok(()),
            )
            .unwrap();
        assert!(
            body["matches"][0]["text"]
                .as_str()
                .unwrap()
                .contains("foreign secret")
        );
        assert_eq!(
            audit.payload["cross_read_authorizations"][0]["operation_id"],
            json!(operation)
        );
    }
    let repeated = dispatch(&core, instance, client, "grant.grant", params.clone())
        .await
        .unwrap();
    assert_eq!(repeated["grants"][0]["grant_id"], grant_id);
    assert!(repeated["grants"][0]["read_operation_id"].is_null());
    let mut renewed = params;
    let next = Uuid::new_v4();
    renewed["operation_id"] = json!(next);
    assert_eq!(
        dispatch(&core, instance, client, "grant.grant", renewed.clone())
            .await
            .unwrap()["grants"][0]["read_operation_id"],
        json!(next)
    );
    assert!(
        dispatch(
            &core,
            instance,
            other,
            "grant.revoke",
            json!({"grant_id":grant_id})
        )
        .await
        .is_err()
    );
    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":grant_id}),
    )
    .await
    .unwrap();
    assert!(
        dispatch(&core, instance, client, "grant.grant", renewed)
            .await
            .is_err()
    );
    assert!(
        core.history_access
            .check_consumer(workspace, consumer)
            .is_err()
    );
    core.clear_instance(instance);
    assert!(
        dispatch(&core, instance, client, "grant.list", json!({}))
            .await
            .is_err()
    );
}
