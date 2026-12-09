use super::tests::dispatch;
use super::*;
use std::path::PathBuf;
use std::time::Duration;

struct Fixture {
    core: Arc<Core>,
    workspace: PathBuf,
    data: PathBuf,
    attached: PathBuf,
    session: Uuid,
    source: Uuid,
    instance: Uuid,
    client: Uuid,
    _root: Arc<tempfile::TempDir>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}
impl Fixture {
    async fn new(provider: Option<(Arc<ChatClient>, ProviderConfig)>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let attached = root.path().join("attached");
        let data = root.path().join("data");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&attached).unwrap();
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
        let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
        let core = Core::new(store, 4);
        let mut tools = ToolHost::new(&workspace, Default::default()).unwrap();
        tools.protect(&data).unwrap();
        let (client, config) = provider.map_or((None, None), |(client, config)| {
            (Some(client), Some(config))
        });
        core.configure_runtime(
            Arc::new(tools),
            client,
            config,
            RuntimeSettings {
                // This fixture exercises real tool declarations, whose conservative
                // UTF-8 reservation exceeds a small model window before dispatch.
                context_budget_tokens: Some(262144),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        core.initialized();
        let instance = Uuid::new_v4();
        let client = serde_json::from_value(
            core.handle(
                instance,
                "client.open",
                json!({"key":"workspace-lifecycle"}),
            )
            .await
            .unwrap()["client_ref"]
                .clone(),
        )
        .unwrap();
        Self {
            core,
            workspace,
            data,
            attached,
            session,
            source,
            instance,
            client,
            _root: Arc::new(root),
        }
    }
    async fn rpc(&self, method: &str, args: Value) -> Result<Value, RpcError> {
        dispatch(&self.core, self.instance, self.client, method, args).await
    }
    async fn action_args(&self) -> Value {
        let current = self.rpc("workspace.get", json!({})).await.unwrap()["workspace"].clone();
        json!({"workspace_id":current["workspace_id"],"expected_revision":current["revision"],"operation_id":Uuid::new_v4(),"confirm":true})
    }
    async fn set(&self, archived: bool) -> Value {
        self.rpc(
            if archived {
                "workspace.archive"
            } else {
                "workspace.restore"
            },
            self.action_args().await,
        )
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn workspace_lifecycle_rpc_preserves_inspection_revokes_grants_and_refreshes_warm_controls() {
    let f = Fixture::new(None).await;
    let history = json!({"target":"session_history","scopes":["read"],"consumer_session_id":f.session,"source_session_id":f.source});
    let root = json!({"target":"workspace_root","scopes":["read","write","execute"],"consumer_session_id":f.session,"root_path":f.attached});
    f.rpc("grant.grant", history.clone()).await.unwrap();
    f.rpc("grant.grant", root.clone()).await.unwrap();
    let before = f
        .rpc("session.state", json!({"session_id":f.session}))
        .await
        .unwrap();
    assert_eq!(before["effective_controls"]["user_stopped"], false);
    let mut events = f.core.events.subscribe();
    let archive_args = f.action_args().await;
    let archived = f
        .rpc("workspace.archive", archive_args.clone())
        .await
        .unwrap();
    assert_eq!(archived["workspace"]["lifecycle"], "archived");
    assert!(!f.core.runtime().unwrap().is_active());
    let changed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let e = events.recv().await.unwrap();
            if e["method"] == "workspace.changed" {
                break e;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(changed["params"]["workspace"]["lifecycle"], "archived");
    assert_eq!(
        f.rpc("workspace.list", json!({})).await.unwrap()["workspaces"],
        json!([])
    );
    assert_eq!(
        f.rpc("workspace.list", json!({"lifecycle":"archived"}))
            .await
            .unwrap()["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let grants = f.rpc("grant.list", json!({})).await.unwrap();
    assert_eq!(grants["session_history"]["grants"], json!([]));
    assert_eq!(grants["workspace_roots"]["grants"], json!([]));
    for request in [history.clone(), root.clone()] {
        assert!(f.rpc("grant.grant", request).await.is_err());
    }
    assert!(
        f.rpc(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"denied"})
        )
        .await
        .is_err()
    );
    assert!(
        f.rpc("session.resume", json!({"session_id":f.session}))
            .await
            .is_err()
    );
    let state = f
        .rpc("session.state", json!({"session_id":f.session}))
        .await
        .unwrap();
    assert_eq!(state["effective_controls"]["user_stopped"], true);
    f.rpc("session.replay", json!({"session_id":f.session}))
        .await
        .unwrap();
    f.set(false).await;
    assert!(f.core.runtime().unwrap().is_active());
    let restored = f
        .rpc("session.state", json!({"session_id":f.session}))
        .await
        .unwrap();
    assert_eq!(restored["effective_controls"]["user_stopped"], true);
    assert!(restored["active_run_id"].is_null());
    let grants = f.rpc("grant.list", json!({})).await.unwrap();
    assert_eq!(grants["session_history"]["grants"], json!([]));
    assert_eq!(grants["workspace_roots"]["grants"], json!([]));
    f.rpc("grant.grant", root).await.unwrap();
    let mut notifications = f.core.events.subscribe();
    let old = f.rpc("workspace.archive", archive_args).await.unwrap();
    assert_eq!(old["workspace"]["lifecycle"], "archived");
    assert_eq!(
        f.rpc("workspace.get", json!({})).await.unwrap()["workspace"]["lifecycle"],
        "active"
    );
    while let Ok(event) = notifications.try_recv() {
        assert_ne!(event["method"], "workspace.changed");
    }
}

#[tokio::test]
async fn workspace_lifecycle_rpc_rejects_registered_member_before_its_database_row() {
    let f = Fixture::new(None).await;
    let run = Uuid::new_v4();
    assert!(f.core.team_runs.register(
        run,
        f.session,
        Uuid::new_v4(),
        None,
        CancellationToken::new()
    ));
    let args = f.action_args().await;
    assert_eq!(
        f.rpc("workspace.archive", args.clone())
            .await
            .unwrap_err()
            .code,
        wire::BUSY
    );
    assert_eq!(
        f.rpc("workspace.get", json!({})).await.unwrap()["workspace"]["lifecycle"],
        "active"
    );
    f.core.team_runs.unregister(run);
    f.rpc("workspace.archive", args).await.unwrap();
    assert!(!f.core.team_runs.register(
        Uuid::new_v4(),
        f.session,
        Uuid::new_v4(),
        None,
        CancellationToken::new()
    ));
}

#[tokio::test]
async fn workspace_lifecycle_archived_restart_keeps_inspection_and_explicit_restore() {
    let f = Fixture::new(None).await;
    let original = f.set(true).await["workspace"]["workspace_id"].clone();
    let data = f.data.clone();
    let workspace = f.workspace.clone();
    let session = f.session;
    f.core.drain_runtime(Duration::from_secs(5)).await;
    // Release every original owner before reopening the same data lock.
    let owner = f._root.clone();
    drop(f);
    let store = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(store, 2);
    core.configure_runtime(
        Arc::new(ToolHost::new(&workspace, Default::default()).unwrap()),
        None,
        None,
        Default::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let info = core.business("workspace.get", json!({})).await.unwrap();
    assert_eq!(info["workspace"]["workspace_id"], original);
    assert_eq!(info["workspace"]["lifecycle"], "archived");
    assert!(
        core.business("session.resume", json!({"session_id":session}))
            .await
            .is_err()
    );
    assert_eq!(
        core.business("session.state", json!({"session_id":session}))
            .await
            .unwrap()["controls"]["user_stopped"],
        true
    );
    core.business("workspace.restore",json!({"workspace_id":original,"expected_revision":info["workspace"]["revision"],"operation_id":Uuid::new_v4(),"confirm":true})).await.unwrap();
    assert_eq!(
        core.business("session.state", json!({"session_id":session}))
            .await
            .unwrap()["controls"]["user_stopped"],
        true
    );
    core.shutdown();
    drop(owner);
}

#[derive(Clone)]
struct ModelGate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    requests: Arc<std::sync::atomic::AtomicUsize>,
}
async fn model_reply(
    axum::extract::State(gate): axum::extract::State<ModelGate>,
    axum::Json(_body): axum::Json<Value>,
) -> impl axum::response::IntoResponse {
    gate.requests.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_one();
    gate.release.acquire().await.unwrap().forget();
    let event = json!({"id":"workspace-fixture","model":"workspace-fixture","choices":[{"index":0,"delta":{"role":"assistant","content":"Preserved response.","reasoning_content":"Fixture reasoning retained in history."},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
}
async fn idle(f: &Fixture) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if f.rpc("session.state", json!({"session_id":f.session}))
                .await
                .unwrap()["active_run_id"]
                .is_null()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn archived_session_and_workspace_restart_preserve_real_input_consumption() {
    let gate = ModelGate {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(model_reply))
        .with_state(gate.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let config = ProviderConfig {
        base_url: format!("http://{address}/v1"),
        model: "workspace-fixture".into(),
        ..Default::default()
    };
    let provider = Arc::new(ChatClient::new(config.clone(), "fixture-only".into()).unwrap());
    for (archive_workspace, requests) in [(false, 1), (true, 2)] {
        let f = Fixture::new(Some((provider.clone(), config.clone()))).await;
        let session = f.session;
        let args = json!({"session_id":session});
        let submitted = f.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"consume before archiving"}),
        ).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        gate.release.add_permits(1);
        idle(&f).await;
        let state = f.rpc("session.state", args.clone()).await.unwrap();
        let input = state["inputs"][0].clone();
        assert_eq!(input["id"], submitted["input"]["id"]);
        assert!(input["consumed_by"].is_string());
        assert_eq!(gate.requests.load(Ordering::SeqCst), requests);

        if archive_workspace {
            f.set(true).await;
        } else {
            f.rpc(
                "session.archive",
                json!({"session_id":session,"operation_id":Uuid::new_v4()}),
            )
            .await
            .unwrap();
        }
        let before = f
            .core
            .storage
            .lock()
            .unwrap()
            .events(session, 0, 64)
            .unwrap();
        f.core.drain_runtime(Duration::from_secs(5)).await;
        let root = f._root.clone();
        let (data, workspace) = (f.data.clone(), f.workspace.clone());
        drop(f);

        let store = Storage::open(&data, &workspace).unwrap();
        let core = Core::new(store, 2);
        core.configure_runtime(
            Arc::new(ToolHost::new(&workspace, Default::default()).unwrap()),
            Some(provider.clone()),
            Some(config.clone()),
            Default::default(),
        )
        .await
        .unwrap();
        core.initialized();
        let state = core.business("session.state", args).await.unwrap();
        assert_eq!(state["inputs"], json!([input]));
        assert!(state["active_run_id"].is_null());
        if archive_workspace {
            let workspace = core.business("workspace.get", json!({})).await.unwrap();
            assert_eq!(workspace["workspace"]["lifecycle"], "archived");
        } else {
            assert_eq!(state["metadata"]["lifecycle"], "archived");
        }
        core.drain_runtime(Duration::from_secs(5)).await;
        let after = core.storage.lock().unwrap().events(session, 0, 64).unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        assert_eq!(gate.requests.load(Ordering::SeqCst), requests);
        drop(core);
        drop(root);
    }
    server.abort();
}

#[tokio::test]
async fn workspace_lifecycle_live_model_busy_then_replay_restore_and_explicit_resume() {
    let gate = ModelGate {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(model_reply))
        .with_state(gate.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let config = ProviderConfig {
        base_url: format!("http://{address}/v1"),
        model: "workspace-fixture".into(),
        ..Default::default()
    };
    let f = Fixture::new(Some((
        Arc::new(ChatClient::new(config.clone(), "fixture-only".into()).unwrap()),
        config,
    )))
    .await;
    f.rpc(
        "session.submit",
        json!({"session_id":f.session,"operation_id":Uuid::new_v4(),"text":"first"}),
    )
    .await
    .unwrap();
    if tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
        .await
        .is_err()
    {
        panic!(
            "model not admitted: {}",
            f.rpc("session.state", json!({"session_id":f.session}))
                .await
                .unwrap()
        );
    }
    let live = f.rpc("workspace.get", json!({})).await.unwrap();
    assert_eq!(live["running_session_ids"], json!([f.session]));
    let args = f.action_args().await;
    assert_eq!(
        f.rpc("workspace.archive", args.clone())
            .await
            .unwrap_err()
            .code,
        wire::BUSY
    );
    gate.release.add_permits(1);
    idle(&f).await;
    let completed = f.rpc("workspace.get", json!({})).await.unwrap();
    assert_eq!(completed["running_session_ids"], json!([]));
    f.rpc("workspace.archive", args).await.unwrap();
    let replay = f
        .rpc("session.replay", json!({"session_id":f.session}))
        .await
        .unwrap();
    assert!(replay.is_object());
    let built = crate::bundle::build_export(
        &f.core.storage.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let verified = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["replay"]["replayable"], true);
    assert_eq!(gate.requests.load(Ordering::SeqCst), 1);
    f.set(false).await;
    f.rpc(
        "session.submit",
        json!({"session_id":f.session,"operation_id":Uuid::new_v4(),"text":"queued until resume"}),
    )
    .await
    .unwrap();
    let state = f
        .rpc("session.state", json!({"session_id":f.session}))
        .await
        .unwrap();
    assert_eq!(state["effective_controls"]["user_stopped"], true);
    assert!(state["active_run_id"].is_null());
    let queued = f.rpc("workspace.get", json!({})).await.unwrap();
    assert_eq!(queued["running_session_ids"], json!([]));
    assert_eq!(gate.requests.load(Ordering::SeqCst), 1);
    f.rpc("session.resume", json!({"session_id":f.session}))
        .await
        .unwrap();
    if tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
        .await
        .is_err()
    {
        panic!(
            "model not resumed: {}",
            f.rpc("session.state", json!({"session_id":f.session}))
                .await
                .unwrap()
        );
    }
    assert_eq!(gate.requests.load(Ordering::SeqCst), 2);
    gate.release.add_permits(1);
    idle(&f).await;
    f.core.drain_runtime(Duration::from_secs(5)).await;
    server.abort();
}

#[tokio::test]
async fn workspace_lifecycle_scheduler_survives_archive_but_restored_sessions_stay_stopped() {
    let f = Fixture::new(None).await;
    let id = Uuid::new_v4();
    f.rpc("automation.save",json!({"id":id,"session_id":f.session,"expected_revision":0,"title":"after restore","prompt":"inspect","due_at":"2026-01-01T00:00:00Z","timezone":"UTC","enabled":false})).await.unwrap();
    f.set(true).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        f.rpc("automation.runs", json!({"session_id":f.session,"id":id}))
            .await
            .unwrap()["runs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    f.set(false).await;
    f.rpc(
        "automation.set_enabled",
        json!({"session_id":f.session,"id":id,"expected_revision":1,"enabled":true}),
    )
    .await
    .unwrap();
    let runs = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let runs = f
                .rpc("automation.runs", json!({"session_id":f.session,"id":id}))
                .await
                .unwrap();
            if !runs["runs"].as_array().unwrap().is_empty() {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runs["runs"][0]["status"], "needs_attention");
    assert_eq!(runs["runs"][0]["reason"], "user_stopped");
    assert!(runs["runs"][0]["input_id"].is_null());
}

#[tokio::test]
async fn workspace_get_and_tool_context_report_unified_local_location() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
    assert_eq!(tools.context_info()["location"], "local");
    let core = Core::new(store, 2);
    core.configure_runtime(tools, None, None, RuntimeSettings::default())
        .await
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(instance, "client.open", json!({"key":"location"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let got = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request(1,"workspace.get",json!({}))}),
        )
        .await
        .unwrap();
    assert_eq!(got["response"]["result"]["workspace"]["location"], "local");
    let info = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request(2,"system.info",json!({}))}),
        )
        .await
        .unwrap();
    let caps = info["response"]["result"]["capabilities"]
        .as_array()
        .unwrap();
    for removed in [
        "grant.session_history",
        "grant.session_artifacts",
        "grant.workspace_roots",
        "grant.remote_ssh",
        "ssh.connections.list",
        "session.document_grant",
        "session.asset_grant",
    ] {
        assert!(
            !caps.iter().any(|c| c == removed),
            "unexpected capability {removed}"
        );
    }
    core.drain_runtime(std::time::Duration::from_secs(1)).await;
}
