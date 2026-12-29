use super::tests::dispatch;
use super::*;
use std::path::PathBuf;
use std::time::Duration;

struct Fixture {
    core: Arc<Core>,
    workspace: PathBuf,
    data: PathBuf,
    _attached: PathBuf,
    session: Uuid,
    _source: Uuid,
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
            _attached: attached,
            session,
            _source: source,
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
    f.rpc("session.transcript", json!({"session_id": f.session}))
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
    assert_eq!(live["pending_approval_session_ids"], json!([]));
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
    let export = f
        .rpc("session.transcript", json!({"session_id": f.session}))
        .await
        .unwrap();
    assert!(export.is_object());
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
async fn git_operations_are_operator_only_and_use_the_bound_workspace() {
    let f = Fixture::new(None).await;
    let info = f.core.business("system.info", json!({})).await.unwrap();
    let guest = f
        .core
        .business_with_subject("system.info", json!({}), "guest")
        .await
        .unwrap();
    for method in [
        "workspace.git.status",
        "workspace.git.diff",
        "workspace.git.review",
        "workspace.git.write",
    ] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(method))
        );
        assert!(
            !guest["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(method))
        );
        assert_eq!(
            f.core
                .business_with_subject(method, json!({}), "guest")
                .await
                .unwrap_err()
                .code,
            wire::NOT_FOUND
        );
    }
    let err = f
        .core
        .business("workspace.git.status", json!({"root": f.data}))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602);
    let err = f
        .core
        .business("workspace.git.status", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "git_not_repository");
    assert_eq!(
        f.core
            .business(
                "workspace.git.diff",
                json!({"path":"../file","group":"staged"})
            )
            .await
            .unwrap_err()
            .code,
        -32602
    );
}

#[tokio::test]
async fn git_operator_writes_only_the_reviewed_index_in_the_active_workspace() {
    let f = Fixture::new(None).await;
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&f.workspace)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    git(&["config", "commit.gpgsign", "false"]);
    git(&["config", "core.hooksPath", ".git/hooks"]);
    let path = f.workspace.join("code.rs");
    std::fs::write(&path, "staged").unwrap();
    let status = f
        .core
        .business("workspace.git.status", json!({}))
        .await
        .unwrap();
    let stage = json!({"action":"stage","path":"code.rs","index_token":status["index_token"]});
    let mut invalid = stage.clone();
    invalid["root"] = json!(f.data);
    assert_eq!(
        f.core
            .business("workspace.git.write", invalid)
            .await
            .unwrap_err()
            .code,
        -32602
    );
    assert!(!f.workspace.join(".git/index").exists());
    f.core.business("workspace.git.write", stage).await.unwrap();
    let status = f
        .core
        .business("workspace.git.status", json!({}))
        .await
        .unwrap();
    std::fs::write(&path, "later").unwrap();
    let request =
        json!({"action":"commit","message":"reviewed","index_token":status["index_token"]});
    let result = f
        .core
        .business("workspace.git.write", request)
        .await
        .unwrap();
    assert_eq!(git(&["rev-parse", "HEAD"]).trim(), result["commit"]);
    assert_eq!(git(&["show", "HEAD:code.rs"]), "staged");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "later");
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

#[tokio::test]
async fn workspace_get_reports_pending_approval_session_ids() {
    use axum::{Router, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = Arc::new(AtomicUsize::new(0));
    let route_hits = hits.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let route_hits = route_hits.clone();
            async move {
                let n = route_hits.fetch_add(1, Ordering::SeqCst);
                let event = if n == 0 {
                    json!({
                        "id": "workspace-approval-fixture",
                        "model": "workspace-approval-fixture",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_write_1",
                                    "type": "function",
                                    "function": {
                                        "name": "file_write",
                                        "arguments": json!({"path": "out.txt", "content": "hi", "create_new": true}).to_string()
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    })
                } else {
                    json!({
                        "id": "workspace-approval-fixture",
                        "model": "workspace-approval-fixture",
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": "ok"},
                            "finish_reason": "stop"
                        }]
                    })
                };
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {event}\n\ndata: [DONE]\n\n"),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let config = ProviderConfig {
        base_url: format!("http://{address}/v1"),
        model: "workspace-approval-fixture".into(),
        ..Default::default()
    };
    let f = Fixture::new(Some((
        Arc::new(ChatClient::new(config.clone(), "fixture-only".into()).unwrap()),
        config,
    )))
    .await;
    // ReadOnly mode forces a human approval gate on file.write.
    let initial = f
        .rpc("session.state", json!({"session_id": f.session}))
        .await
        .unwrap();
    let rev = initial["metadata"]["revision"].as_u64().unwrap();
    f.core
        .business_with_access(
            "session.permission.set",
            json!({"session_id": f.session, "operation_id": Uuid::new_v4(), "expected_revision": rev, "mode": "read-only"}),
            "operator",
            true,
        )
        .await
        .unwrap();
    f.rpc(
        "session.submit",
        json!({"session_id": f.session, "operation_id": Uuid::new_v4(), "text": "write file"}),
    )
    .await
    .unwrap();
    let mut approval_id = None;
    for _ in 0..200 {
        let state = f
            .rpc("session.state", json!({"session_id": f.session}))
            .await
            .unwrap();
        if let Some(id) = state["pending_approval_id"].as_str() {
            approval_id = Some(id.to_owned());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let approval_id = approval_id.expect("session should pause on pending approval");
    let during = f.rpc("workspace.get", json!({})).await.unwrap();
    assert_eq!(during["pending_approval_session_ids"], json!([f.session]));
    assert_eq!(during["running_session_ids"], json!([]));
    f.core
        .business_with_access(
            "approval.decide",
            json!({"session_id": f.session, "approval_id": approval_id, "approved": false, "reason": "test"}),
            "operator",
            true,
        )
        .await
        .unwrap();
    idle(&f).await;
    let after = f.rpc("workspace.get", json!({})).await.unwrap();
    assert_eq!(after["pending_approval_session_ids"], json!([]));
    assert_eq!(after["running_session_ids"], json!([]));
    f.core.drain_runtime(Duration::from_secs(5)).await;
    server.abort();
}
