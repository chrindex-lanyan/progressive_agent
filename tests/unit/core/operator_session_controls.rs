use super::*;

#[tokio::test]
async fn queued_session_history_grant_cannot_cross_archive_and_restore() {
    use crate::journal::SessionAction;
    use std::{
        future::Future,
        task::{Context, Waker},
    };

    let dir = tempfile::tempdir().unwrap();
    let store = Storage::open(&dir.path().join("data"), dir.path()).unwrap();
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(dir.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let bridge = Uuid::new_v4();
    let opened = core
        .handle(bridge, "client.open", json!({"key":"operator"}))
        .await
        .unwrap();
    let subject = opened["client_ref"].as_str().unwrap();
    let (source, consumer) = {
        let mut store = core.storage.lock().unwrap();
        let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
        let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
        (source, consumer)
    };
    let params = json!({"target":"session_history","scopes":["read"],"lifetime":"session",
        "consumer_session_id":consumer,"source_session_id":source});
    let queued = core.grant_rpc_with_access("grant.grant", params.clone(), subject, true);
    tokio::pin!(queued);
    {
        // Keep the store locked across the first poll and the interleaved
        // lifecycle changes, then release it before awaiting the queued grant.
        let mut store = core.storage.lock().unwrap();
        assert!(
            queued
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        for action in [SessionAction::Archive, SessionAction::Restore] {
            let mut fence = core.history_access.fence(source).unwrap();
            store
                .apply_session_action(source, Uuid::new_v4(), action)
                .unwrap();
            fence.commit().unwrap();
        }
    }
    let err = queued.await.unwrap_err();
    assert_eq!(
        err.data.unwrap()["code"],
        "session_history_lifecycle_changed"
    );
    assert!(
        core.storage
            .lock()
            .unwrap()
            .session_history_grants(128)
            .unwrap()
            .is_empty()
    );
    let fresh = core
        .grant_rpc_with_access("grant.grant", params, subject, true)
        .await
        .unwrap();
    assert_eq!(fresh["grants"][0]["lifetime"], "session");
}

#[tokio::test]
async fn operator_document_grant_binds_one_consumed_document_and_audits_download_once() {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    use crate::journal::{AppendOutcome, EventDraft};
    use base64::Engine;

    let dir = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&dir.path().join("data"), dir.path()).unwrap();
    let source = store.create_session(Uuid::new_v4(), "origin").unwrap().id;
    let consumer = store
        .create_session(Uuid::new_v4(), "recipient")
        .unwrap()
        .id;
    let other = store
        .create_session(Uuid::new_v4(), "unrelated")
        .unwrap()
        .id;
    let bytes: Vec<u8> = (0..148_021).map(|n| (n % 251) as u8).collect();
    let docs = [bytes.as_slice(), b"separate document"].map(|body| LoadedDocument {
        upload_id: Uuid::new_v4(),
        format: DocumentFormat::Pdf,
        sha256: crate::compaction::digest(body),
        bytes: Arc::new(body.to_vec()),
    });
    let png = crate::images::tests::png_bytes(2, 3, false);
    let image = crate::images::LoadedImage {
        source: crate::images::InputImageSource::upload(Uuid::new_v4()),
        info: crate::images::inspect(&png).unwrap(),
        bytes: Arc::new(png.clone()),
    };
    let operation = Uuid::new_v4();
    let prepared = store
        .prepare_loaded_attachment_input(
            source,
            operation,
            "attachment",
            std::slice::from_ref(&image),
            &docs,
        )
        .unwrap();
    let input = store
        .persist_loaded_attachment_input(prepared, std::slice::from_ref(&image), &docs)
        .unwrap();
    let append = |store: &mut Storage, id, kind: &str, payload| {
        assert!(matches!(
            store.append(EventDraft {
                event_id: id,
                session_id: source,
                kind: kind.into(),
                created_at: chrono::Utc::now().to_rfc3339(),
                payload
            }),
            AppendOutcome::Committed(_)
        ));
    };
    let original = store.put_asset(input.content.as_bytes()).unwrap();
    append(
        &mut store,
        input.id,
        "user.message",
        json!({"input_id":input.id,"operation_id":operation,"step_id":Uuid::new_v4(),"origin":"user","rendering_version":1,"timezone":"UTC","created_at":input.created_at,"original_content_asset":original,"documents":input.documents,"images":input.images}),
    );
    let snapshot = Uuid::new_v4();
    append(
        &mut store,
        snapshot,
        "request.snapshot",
        json!({"purpose":"main","input_ids":[input.id],"step_id":Uuid::new_v4(),
               "request_body_asset": original, "tools_asset": input.documents[0].asset,
               "context_plan_summary":{"l2":{"summary_asset":null}}}),
    );
    store.consume_inputs(source, &[input.id], snapshot).unwrap();
    let document = &input.documents[0];
    let asset_reader = store.workspace_assets();
    let mut counted = 0;
    let partial = store
        .prepare_disk_usage(source)
        .unwrap()
        .measure(|| {
            counted += 1;
            counted > 1
        })
        .unwrap();
    assert_eq!(partial["referenced_assets_complete"], false);
    assert_eq!(partial["referenced_asset_count"], 1);
    assert_eq!(partial["runtime_assets_complete"], false);
    assert_eq!(partial["runtime_asset_bytes"], 0);
    assert_eq!(partial["scanned_journal_bytes"], 0);
    assert_eq!(
        partial["estimated_bytes"].as_u64().unwrap(),
        partial["journal_bytes"].as_u64().unwrap()
            + partial["referenced_asset_bytes"].as_u64().unwrap()
    );
    let core = Core::new(store, 2);
    core.configure_runtime(
        Arc::new(ToolHost::new(dir.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let operator = core
        .handle(instance, "client.open", json!({"key":"first"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let other_operator = core
        .handle(instance, "client.open", json!({"key":"second"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    async fn dispatch(
        core: &Core,
        instance: Uuid,
        client: &Value,
        method: &str,
        params: Value,
        operator: bool,
    ) -> Value {
        core.handle_from_ingress(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request(1,method,params)}),
            operator,
        )
        .await
        .unwrap()["response"]
            .clone()
    }
    let usage_method = "session.disk_usage";
    let params = json!({"session_id":source});
    let denied = dispatch(
        &core,
        instance,
        &operator,
        usage_method,
        params.clone(),
        false,
    )
    .await;
    assert_eq!(denied["error"]["code"], wire::NOT_FOUND);
    let usage = dispatch(&core, instance, &operator, usage_method, params, true).await;
    let journal = dir
        .path()
        .join("data/sessions")
        .join(source.to_string())
        .join("events.jsonl");
    let journal_bytes = std::fs::metadata(journal).unwrap().len();
    let asset_bytes = (png.len() + bytes.len() + b"separate document".len()) as u64;
    assert_eq!(
        usage["result"],
        json!({"session_id":source, "journal_bytes":journal_bytes,
        "referenced_asset_count":3, "referenced_asset_bytes":asset_bytes,
        "runtime_asset_bytes":original.bytes,"runtime_asset_count":1, "referenced_assets_complete":true, "runtime_assets_complete":true,
        "scanned_journal_bytes":journal_bytes,"estimated_bytes":journal_bytes + asset_bytes + original.bytes})
    );
    let create = json!({"source_session_id":source,"consumer_session_id":consumer,"document_id":document.document_id});
    let ordinary = dispatch(&core, instance, &operator, "system.info", json!({}), false).await;
    assert!(
        !ordinary["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session.document_grant"))
    );
    let info = dispatch(&core, instance, &operator, "system.info", json!({}), true).await;
    assert!(
        info["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session.document_grant"))
    );
    assert_eq!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.document_grant.create",
            create.clone(),
            false
        )
        .await["error"]["code"],
        wire::NOT_READY
    );
    let created = dispatch(
        &core,
        instance,
        &operator,
        "session.document_grant.create",
        create.clone(),
        true,
    )
    .await;
    let id = created["result"]["grant"]["grant_id"].clone();
    assert!(id.is_string(), "{created}");
    assert_eq!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.document_grant.create",
            create,
            true
        )
        .await["result"]["grant"]["grant_id"],
        id
    );
    assert_eq!(
        created["result"]["grant"]["reference"],
        json!(document.asset)
    );
    assert!(created["result"]["grant"].get("upload_id").is_none());
    let rejects = [
        (
            "session.document_grant.read",
            json!({"session_id":source,"grant_id":id}),
        ),
        (
            "session.document_grant.read",
            json!({"session_id":other,"grant_id":id}),
        ),
        (
            "session.document_grant.read",
            json!({"session_id":consumer,"grant_id":id,"offset":3}),
        ),
        (
            "session.document_grant.read",
            json!({"session_id":consumer,"grant_id":id,"document_id":input.documents[1].document_id}),
        ),
        (
            "session.asset",
            json!({"session_id":consumer,"reference":document.asset}),
        ),
    ];
    for (method, request) in rejects {
        assert!(
            dispatch(&core, instance, &operator, method, request, true)
                .await
                .get("error")
                .is_some(),
            "{method}"
        );
    }
    let first = dispatch(
        &core,
        instance,
        &operator,
        "session.document_grant.read",
        json!({"session_id":consumer,"grant_id":id,"limit":3}),
        true,
    )
    .await["result"]
        .clone();
    let download = first["download_id"].clone();
    assert!(download.is_string());
    let later = json!({"session_id":consumer,"grant_id":id,"download_id":download,"offset":3});
    assert!(
        dispatch(
            &core,
            instance,
            &other_operator,
            "session.document_grant.read",
            later.clone(),
            true
        )
        .await
        .get("error")
        .is_some()
    );
    let decode = |value: &Value| {
        base64::engine::general_purpose::STANDARD
            .decode(value["data_base64"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(first["next_offset"], 3);
    assert_eq!(first["eof"], false);
    let mut actual = decode(&first);
    while actual.len() < bytes.len() {
        let response = dispatch(
            &core,
            instance,
            &operator,
            "session.document_grant.read",
            json!({"session_id":consumer,"grant_id":id,"download_id":download,"offset":actual.len()}),
            true,
        ).await;
        assert!(response.get("error").is_none(), "{response}");
        let page = &response["result"];
        assert_eq!(page["download_id"], download);
        assert_eq!(page["bytes"], bytes.len());
        let chunk = decode(page);
        assert!(!chunk.is_empty());
        actual.extend(chunk);
        assert_eq!(page["next_offset"], actual.len());
        assert_eq!(page["eof"], actual.len() == bytes.len());
    }
    assert_eq!(actual, bytes);
    #[cfg(unix)]
    assert_eq!(asset_reader.page_full_reads(), 1);
    let history = core
        .storage
        .lock()
        .unwrap()
        .events(consumer, 0, 100)
        .unwrap();
    let audits = history
        .iter()
        .filter(|e| e.kind == "session.document_grant.access")
        .collect::<Vec<_>>();
    assert_eq!(audits.len(), 1);
    assert_eq!(json!(audits[0].event_id), download);
    assert_eq!(
        audits[0].payload["document_id"],
        json!(document.document_id)
    );
    let revoke = dispatch(
        &core,
        instance,
        &operator,
        "session.document_grant.revoke",
        json!({"session_id":consumer,"grant_id":id}),
        true,
    )
    .await;
    assert_eq!(revoke["result"]["revoked"], true);
    assert!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.document_grant.read",
            later,
            true
        )
        .await
        .get("error")
        .is_some()
    );
    assert_eq!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.document_grant.list",
            json!({"session_id":source}),
            true
        )
        .await["result"]["grants"],
        json!([])
    );

    let source_page = dispatch(
        &core,
        instance,
        &operator,
        "session.asset_grant.sources",
        json!({"session_id":source}),
        true,
    )
    .await;
    let original = &source_page["result"]["items"][0];
    assert_eq!(
        original["source"],
        json!({"kind":"input_image","source_id":input.id,"ordinal":0})
    );
    let create = json!({"source_session_id":source,"consumer_session_id":consumer,"source":original["source"],"expected_sha256":original["reference"]["sha256"]});
    assert!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.asset_grant.create",
            create.clone(),
            false
        )
        .await
        .get("error")
        .is_some()
    );
    let grant = dispatch(
        &core,
        instance,
        &operator,
        "session.asset_grant.create",
        create.clone(),
        true,
    )
    .await["result"]["grant"]
        .clone();
    assert_eq!(grant["source"], original["source"]);
    let id = &grant["grant_id"];
    assert_eq!(
        grant,
        dispatch(
            &core,
            instance,
            &operator,
            "session.asset_grant.create",
            create,
            true
        )
        .await["result"]["grant"]
    );
    let read = json!({"session_id":consumer,"grant_id":id,"limit":3});
    let part = dispatch(
        &core,
        instance,
        &operator,
        "session.asset_grant.read",
        read.clone(),
        true,
    )
    .await["result"]
        .clone();
    assert_eq!(decode(&part), png[..3]);
    assert!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.asset_grant.read",
            json!({"session_id":other,"grant_id":id}),
            true
        )
        .await
        .get("error")
        .is_some()
    );
    assert!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.asset",
            json!({"session_id":consumer,"reference":original["reference"]}),
            true
        )
        .await
        .get("error")
        .is_some()
    );
    let rest =
        json!({"session_id":consumer,"grant_id":id,"download_id":part["download_id"],"offset":3});
    assert_eq!(
        decode(
            &dispatch(
                &core,
                instance,
                &operator,
                "session.asset_grant.read",
                rest.clone(),
                true
            )
            .await["result"]
        ),
        png[3..]
    );
    assert_eq!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.asset_grant.revoke",
            json!({"session_id":source,"grant_id":id}),
            true
        )
        .await["result"]["revoked"],
        true
    );
    assert!(
        dispatch(
            &core,
            instance,
            &operator,
            "session.asset_grant.read",
            rest,
            true
        )
        .await
        .get("error")
        .is_some()
    );
    assert_eq!(
        core.storage
            .lock()
            .unwrap()
            .events(consumer, 0, 100)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "session.asset_grant.access")
            .count(),
        1
    );
}

#[test]
fn journal_window_cursors_do_not_relax_legacy_sequence_validation() {
    let session = Uuid::new_v4();
    for invalid in [
        json!({"session_id":session,"after_seq":null}),
        json!({"session_id":session,"after_seq":"02"}),
        json!({"session_id":session,"tail":true,"after_seq":"0"}),
        json!({"session_id":session,"before_seq":"20","after_seq":"0"}),
    ] {
        assert!(
            object::<ReadEvents>(invalid)
                .and_then(|query| query.cursor())
                .is_err()
        );
    }
    let default: ReadEvents = object(json!({"session_id":session})).unwrap();
    assert!(matches!(default.cursor().unwrap(), JournalCursor::After(0)));
    let before: ReadEvents = object(json!({"session_id":session,"before_seq":"20"})).unwrap();
    assert!(matches!(
        before.cursor().unwrap(),
        JournalCursor::Before(20)
    ));
}

#[tokio::test]
async fn new_session_controls_are_not_exposed_to_plain_plugin_clients() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(
        Storage::open(&dir.path().join("data"), dir.path()).unwrap(),
        1,
    );
    core.initialized();
    let bridge = Uuid::new_v4();
    let client = core
        .handle(bridge, "client.open", json!({"key":"test-client"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let dispatch =
        |method, params| json!({"client_ref": client, "request": wire::request(1, method, params)});
    let create = core
        .handle(
            bridge,
            "rpc.dispatch",
            dispatch(
                "session.create",
                json!({"title":"team","operation_id":Uuid::new_v4()}),
            ),
        )
        .await
        .unwrap();
    let session = &create["response"]["result"]["id"];
    assert!(session.is_string(), "{create}");

    let plain = core
        .handle(bridge, "rpc.dispatch", dispatch("system.info", json!({})))
        .await
        .unwrap();
    let operator = core
        .handle_from_ingress(
            bridge,
            "rpc.dispatch",
            dispatch("system.info", json!({})),
            true,
        )
        .await
        .unwrap();
    assert!(
        !plain["response"]["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.mode.set"))
    );
    assert!(
        operator["response"]["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.mode.set"))
    );

    let request = dispatch(
        "team.mode.set",
        json!({"session_id":session,"enabled":true}),
    );
    let rejected = core
        .handle(bridge, "rpc.dispatch", request.clone())
        .await
        .unwrap();
    assert_eq!(rejected["response"]["error"]["code"], wire::NOT_READY);
    let result = core
        .handle_from_ingress(bridge, "rpc.dispatch", request, true)
        .await
        .unwrap();
    assert_eq!(
        result["response"]["result"],
        json!({"session_id":session,"enabled":true,"changed":true,"notice_queued":false})
    );
    let status = core
        .handle(
            bridge,
            "rpc.dispatch",
            dispatch("team.get", json!({"session_id":session})),
        )
        .await
        .unwrap();
    assert_eq!(status["response"]["result"]["enabled"], true);

    let rejected = core.handle(bridge,"rpc.dispatch",dispatch("grant.grant", json!({
        "target":"session_history","scopes":["read"],"lifetime":"session","consumer_session_id":session,"source_session_id":Uuid::new_v4()
    }))).await.unwrap();
    assert_eq!(rejected["response"]["error"]["code"], wire::NOT_READY);
}
