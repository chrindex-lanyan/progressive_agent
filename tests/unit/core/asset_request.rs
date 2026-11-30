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
