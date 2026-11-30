use super::*;
use axum::routing::post;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

async fn rpc(core: &Arc<Core>, owner: Uuid, client: &Value, method: &str, params: Value) -> Value {
    core.handle(
        owner,
        "rpc.dispatch",
        json!({"client_ref":client,"request":wire::request(1,method,params)}),
    )
    .await
    .unwrap()["response"]
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_asset_errors_do_not_cancel_a_live_request_but_real_corruption_fails_closed() {
    tokio::time::timeout(Duration::from_secs(15),async {
            let entered=Arc::new(Notify::new());let release=CancellationToken::new();
            let app=axum::Router::new().route("/chat/completions",post({let entered=entered.clone();let release=release.clone();move||{
                let entered=entered.clone();let release=release.clone();async move {
                    entered.notify_one();release.cancelled().await;
                    ([("content-type","text/event-stream")],format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"completed"},"finish_reason":"stop"}]})))
                }
            }}));
            let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();
            let server=tokio::spawn(async move {axum::serve(listener,app).await.unwrap()});
            let temp=tempfile::tempdir().unwrap();let data=temp.path().join("data");let workspace=temp.path().join("workspace");std::fs::create_dir(&workspace).unwrap();
            let mut store=Storage::open(&data,&workspace).unwrap();let reference=store.put_asset(b"asset fixture").unwrap();
            let core=Core::new(store,4);let config=ProviderConfig{profile:crate::providers::chat::Profile::OpenAi,base_url:format!("http://{address}"),..Default::default()};
            let provider=Arc::new(ChatClient::new(config.clone(),"fake-asset-test-key".into()).unwrap());
            core.configure_runtime(Arc::new(ToolHost::new(&workspace,Default::default()).unwrap()),Some(provider),Some(config),Default::default()).await.unwrap();core.initialized();
            let owner=Uuid::new_v4();let client=core.handle(owner,"client.open",json!({"key":"asset-test"})).await.unwrap()["client_ref"].clone();
            let created=rpc(&core,owner,&client,"session.create",json!({"operation_id":Uuid::new_v4(),"title":"asset-boundary"})).await["result"].clone();
            let session=Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
            let submitted=rpc(&core,owner,&client,"session.submit",json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"stay live"})).await;
            assert!(submitted.get("error").is_none());entered.notified().await;
            let active=core.runtime().unwrap().state(session).await.unwrap()["active_run_id"].clone();assert!(!active.is_null());
            let bad=[(json!({"sha256":"x","bytes":0}),-32602),
                (json!({"sha256":"a".repeat(64),"bytes":16*1024*1024+1}),-32602),
                (json!({"sha256":"a".repeat(64),"bytes":0}),wire::NOT_FOUND),
                (json!({"sha256":reference.sha256,"bytes":reference.bytes+1}),wire::CONFLICT)];
            for (reference,code) in bad {
                let response=rpc(&core,owner,&client,"session.asset",json!({"session_id":session,"reference":reference})).await;
                assert_eq!(response["error"]["code"],code);
                assert!(!core.storage.lock().unwrap().is_poisoned());
                assert_eq!(core.runtime().unwrap().configuration_status()["storage_poisoned"],false);
                assert_eq!(core.runtime().unwrap().state(session).await.unwrap()["active_run_id"],active);
            }
            release.cancel();
            tokio::time::timeout(Duration::from_secs(3),async {loop {
                let state=core.runtime().unwrap().state(session).await.unwrap();
                if state["active_run_id"].is_null() && state["runs"].as_array().unwrap().last().is_some_and(|run|run["status"]=="completed") {break;}
                tokio::time::sleep(Duration::from_millis(10)).await;
            }}).await.unwrap();
            // A real present-object digest failure remains a storage fault, even
            // when the corrupt object has a different length than the caller knew.
            let path=data.join("assets").join(created["workspace_id"].as_str().unwrap()).join(&reference.sha256);
            std::fs::write(path,b"corrupt").unwrap();
            let response=rpc(&core,owner,&client,"session.asset",json!({"session_id":session,"reference":reference})).await;
            assert_eq!(response["error"]["code"],wire::STORAGE_ERROR);
            assert!(core.storage.lock().unwrap().is_poisoned());
            assert_eq!(core.runtime().unwrap().configuration_status()["storage_poisoned"],true);
            core.shutdown();core.drain_runtime(Duration::from_secs(1)).await;server.abort();let _=server.await;
        }).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_asset_pages_verify_once_and_fail_closed_on_same_size_damage() {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    use base64::Engine;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut store = Storage::open(&data, dir.path()).unwrap();
    let session = store.create_session(Uuid::new_v4(), "paged asset").unwrap();
    let document_owner = store
        .create_session(Uuid::new_v4(), "document owner")
        .unwrap();
    let bytes: Vec<u8> = (0..(3 * 65_536 + 777)).map(|n| (n % 251) as u8).collect();
    let reference = store.put_asset(&bytes).unwrap();
    let reader = store.workspace_assets();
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
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"asset-pages"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let read = |session_id, offset: usize| {
        rpc(
            &core,
            owner,
            &client,
            "session.asset",
            json!({"session_id":session_id,"reference":reference,"offset":offset,"limit":49_151}),
        )
    };
    let mut downloaded = Vec::new();
    for offset in (0..bytes.len()).step_by(49_151) {
        let response = read(session.id, offset).await;
        assert!(response.get("error").is_none(), "{response}");
        let page = &response["result"];
        let end = (offset + 49_151).min(bytes.len());
        assert_eq!(page["next_offset"], end);
        assert_eq!(page["bytes"], bytes.len());
        assert_eq!(page["eof"], end == bytes.len());
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(page["data_base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, bytes[offset..end]);
        downloaded.extend(decoded);
    }
    assert_eq!(downloaded, bytes);
    let end = read(session.id, bytes.len()).await;
    assert_eq!(end["result"]["data_base64"], "");
    assert_eq!(end["result"]["eof"], true);
    assert_eq!(
        read(session.id, bytes.len() + 1).await["error"]["code"],
        -32602
    );
    assert_eq!(reader.page_full_reads(), 1);
    assert!(!core.storage.lock().unwrap().is_poisoned());

    // A warm byte proof is not authorization. If the same content gets
    // registered as a document, the ordinary hash reader applies its scope.
    {
        let mut store = core.storage.lock().unwrap();
        let documents = [LoadedDocument {
            upload_id: Uuid::new_v4(),
            format: DocumentFormat::Pdf,
            sha256: reference.sha256.clone(),
            bytes: Arc::new(bytes.clone()),
        }];
        let input = store
            .prepare_loaded_attachment_input(
                document_owner.id,
                Uuid::new_v4(),
                "document",
                &[],
                &documents,
            )
            .unwrap();
        store
            .persist_loaded_attachment_input(input, &[], &documents)
            .unwrap();
    }
    assert_eq!(read(session.id, 0).await["error"]["code"], wire::NOT_FOUND);
    assert_eq!(
        read(document_owner.id, 0).await["result"]["next_offset"],
        49_151
    );
    assert_eq!(reader.page_full_reads(), 1);

    // Damage a later byte, not the returned page, without changing the length.
    // Distinct file metadata makes this independent of timestamp resolution.
    let path = data
        .join("assets")
        .join(session.workspace_id.to_string())
        .join(&reference.sha256);
    let mut damaged = bytes;
    *damaged.last_mut().unwrap() ^= 1;
    std::fs::write(&path, damaged).unwrap();
    std::fs::File::open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let response = read(document_owner.id, 0).await;
    assert_eq!(response["error"]["code"], wire::STORAGE_ERROR);
    assert!(response.get("result").is_none());
    assert_eq!(reader.page_full_reads(), 2);
    assert!(core.storage.lock().unwrap().is_poisoned());
}
