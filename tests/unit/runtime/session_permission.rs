use super::*;
use crate::wire::{BUSY, CONFLICT};

#[tokio::test]
async fn default_is_workspace_write_and_read_only_survives_restart() {
    let (temp, runtime, session) = fixture(PromptSettings::default()).await;
    let config = runtime.session_configuration(session).await.unwrap();
    assert_eq!(config["permission_mode"], "workspace-write");
    assert_eq!(config["revision"], 0);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::WorkspaceWrite
    );
    assert_eq!(
        runtime.session_permission_mode(Uuid::new_v4()),
        PermissionMode::ReadOnly
    );

    let operation = Uuid::new_v4();
    let config = runtime
        .set_permission_mode(session, operation, 0, PermissionMode::ReadOnly, false)
        .await
        .unwrap();
    assert_eq!(
        config,
        runtime.session_configuration(session).await.unwrap()
    );
    assert_eq!(config["permission_mode"], "read-only");
    assert_eq!(config["revision"], 1);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::ReadOnly
    );

    let registry = runtime.registry();
    drop(runtime);
    let workspace = temp.path().join("workspace");
    let storage = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let (events, _) = broadcast::channel(64);
    let runtime = RuntimeService::new_configured(
        Arc::new(Mutex::new(storage)),
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
        registry,
        PromptSettings::default(),
        RuntimeSettings::default(),
        events,
    );
    runtime.recover().await.unwrap();
    assert_eq!(
        runtime.session_configuration(session).await.unwrap(),
        config
    );
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::ReadOnly
    );
    let replay = runtime
        .set_permission_mode(session, operation, 0, PermissionMode::ReadOnly, false)
        .await
        .unwrap();
    assert_eq!(replay, config);
    let events = runtime.history(session).await.unwrap();
    let mut changes = events
        .iter()
        .filter(|event| event.kind == "session.permission.changed");
    assert_eq!(
        changes.next().unwrap().payload["metadata"]["permission_mode"],
        "read-only"
    );
    assert!(changes.next().is_none());
}

#[tokio::test]
async fn sqlite_upgrade_defaults_pre_permission_sessions_without_rewriting_history() {
    let (temp, runtime, session) = fixture(PromptSettings::default()).await;
    let history = runtime.history(session).await.unwrap();
    let original_event = history.first().unwrap();
    drop(runtime);

    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    let db = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    db.execute_batch(
        "ALTER TABLE session_metadata DROP COLUMN permission_mode;
         DROP TABLE IF EXISTS team_task_claims;
         DROP INDEX IF EXISTS team_task_claims_team;
         PRAGMA user_version=32;",
    )
    .unwrap();
    drop(db);
    let storage = Storage::open(&data, &workspace).unwrap();
    let metadata = storage.session_metadata(session).unwrap();
    assert_eq!(metadata.permission_mode, PermissionMode::WorkspaceWrite);
    assert_eq!(metadata.revision, 0);
    let loaded = storage
        .event_status(session, original_event.event_id)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.checksum, original_event.checksum);
    assert_eq!(loaded.payload, original_event.payload);
}

#[tokio::test]
async fn dangerous_mode_requires_confirmation_and_replay_never_reapplies_it() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let operation = Uuid::new_v4();
    let unconfirmed = runtime
        .set_permission_mode(
            session,
            operation,
            0,
            PermissionMode::DangerFullAccess,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(unconfirmed.code, -32602);
    assert_eq!(
        unconfirmed.data.unwrap()["code"],
        "dangerous_permission_confirmation_required"
    );
    assert_eq!(metadata(&runtime, session).await.revision, 0);

    let danger = runtime
        .set_permission_mode(
            session,
            operation,
            0,
            PermissionMode::DangerFullAccess,
            true,
        )
        .await
        .unwrap();
    assert_eq!(danger["permission_mode"], "danger-full-access");
    assert_eq!(danger["revision"], 1);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::DangerFullAccess
    );
    let other = runtime
        .db(|store| Ok(store.create_session(Uuid::new_v4(), "independent")?.id))
        .await
        .unwrap();
    let identity_error = runtime
        .set_permission_mode(other, operation, 0, PermissionMode::DangerFullAccess, true)
        .await
        .unwrap_err();
    assert_eq!(identity_error.code, CONFLICT);
    assert_eq!(
        metadata(&runtime, other).await.permission_mode,
        PermissionMode::WorkspaceWrite
    );

    let read_only = runtime
        .set_permission_mode(session, Uuid::new_v4(), 1, PermissionMode::ReadOnly, false)
        .await
        .unwrap();
    let replay = runtime
        .set_permission_mode(
            session,
            operation,
            0,
            PermissionMode::DangerFullAccess,
            true,
        )
        .await
        .unwrap();
    assert_eq!(replay, read_only);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::ReadOnly
    );
    let changed_operation = runtime
        .set_permission_mode(session, operation, 0, PermissionMode::WorkspaceWrite, false)
        .await
        .unwrap_err();
    assert_eq!(changed_operation.code, CONFLICT);
    let events = runtime.history(session).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "session.permission.changed")
            .count(),
        2
    );
}

#[tokio::test]
async fn permission_update_checks_shared_revision_owner_and_durable_waiting_run() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    runtime
        .set_prompt(session, Uuid::new_v4(), Some("temporary prompt".into()))
        .await
        .unwrap();
    let stale = runtime
        .set_permission_mode(session, Uuid::new_v4(), 0, PermissionMode::ReadOnly, false)
        .await
        .unwrap_err();
    assert_eq!(stale.code, CONFLICT);
    assert_eq!(
        stale.data.unwrap(),
        json!({
            "code":"session_permission_revision_conflict","revision":1
        })
    );

    let _owner = owned_step(&runtime, session).await;
    let revision = metadata(&runtime, session).await.revision;
    let operation = Uuid::new_v4();
    let busy = runtime
        .set_permission_mode(
            session,
            operation,
            revision,
            PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(busy.code, BUSY);
    release(&runtime, session);

    let run = Uuid::new_v4();
    runtime
        .db(move |store| {
            store.create_run(session, run)?;
            store.update_run(run, "waiting_approval", 0, 0, None)
        })
        .await
        .unwrap();
    let waiting = runtime
        .set_permission_mode(
            session,
            operation,
            revision,
            PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(waiting.code, CONFLICT);
    assert_eq!(metadata(&runtime, session).await.revision, revision);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::WorkspaceWrite
    );
    runtime
        .db(move |store| store.update_run(run, "interrupted", 0, 0, Some("test")))
        .await
        .unwrap();
    let changed = runtime
        .set_permission_mode(
            session,
            operation,
            revision,
            PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap();
    assert_eq!(changed["revision"], revision + 1);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::ReadOnly
    );
}

#[tokio::test]
async fn rejected_permission_cas_releases_queued_text_exactly_once() {
    use crate::journal::SessionAction;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = requests.clone();
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"id\":\"mock\",\"model\":\"models-test\",\"choices\":[{\"index\":0,",
                        "\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n",
                    ),
                )
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (_temp, base, session) = fixture(PromptSettings::default()).await;
    let config = ProviderConfig {
        profile: Profile::OpenAi,
        base_url: format!("http://{address}"),
        model: "models-test".into(),
        max_output_tokens: 128,
        max_output_tokens_declared: true,
        ..ProviderConfig::default()
    };
    let client = Arc::new(ChatClient::new(config.clone(), "loopback-only".into()).unwrap());
    let runtime = RuntimeService::new(
        base.store.clone(),
        base.tools.clone(),
        Some(client),
        Some(config),
        RuntimeSettings::default(),
        base.events.clone(),
    );
    drop(base);
    runtime.recover().await.unwrap();
    runtime.bind_session_model(session).await.unwrap();
    let stale_revision = metadata(&runtime, session).await.revision;
    runtime
        .set_permission_mode(
            session,
            Uuid::new_v4(),
            stale_revision,
            PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap();
    // Recovery is complete; omit the activation sweep so only the permission
    // writer can wake the queued input after its rejected CAS.
    runtime.ready.store(true, Ordering::SeqCst);

    // Put a normal submit in the exact interval between guard acquisition and
    // the permission write; its own kick cannot acquire an owner here.
    let operation = Uuid::new_v4();
    let guard = runtime.begin_management(session, operation).await.unwrap();
    let queued = runtime
        .submit(session, Uuid::new_v4(), "Process this queued text".into())
        .await
        .unwrap();
    assert_eq!(queued["queued"], true);
    let input: Uuid = serde_json::from_value(queued["input"]["id"].clone()).unwrap();
    {
        let coord = runtime.lock();
        let state = &coord.sessions[&session];
        assert_eq!(state.management, Some(operation));
        assert!(state.owner.is_none());
    }
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    let revision = metadata(&runtime, session).await.revision;
    let error = runtime
        .write_permission_mode(
            session,
            operation,
            SessionAction::SetPermissionMode {
                mode: PermissionMode::WorkspaceWrite,
                expected_revision: stale_revision,
                confirm_dangerous: false,
            },
            guard,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(
        error.data.unwrap(),
        json!({"code":"session_permission_revision_conflict","revision":revision})
    );
    assert!(runtime.lock().sessions[&session].management.is_none());

    runtime.drain(Duration::from_secs(8)).await;
    assert!(runtime.lock().sessions[&session].owner.is_none());
    let metadata = metadata(&runtime, session).await;
    assert_eq!(metadata.revision, revision);
    assert_eq!(metadata.permission_mode, PermissionMode::ReadOnly);
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::ReadOnly
    );
    let history = runtime.history(session).await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "session.permission.changed")
            .count(),
        1
    );
    let snapshots: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].payload["input_ids"], json!([input]));
    let inputs = runtime
        .db(move |store| {
            assert!(store.session_action_status(operation)?.is_none());
            store.list_inputs(session)
        })
        .await
        .unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, input);
    assert_eq!(inputs[0].consumed_by, Some(snapshots[0].event_id));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn permission_rejection_does_not_wake_inputs_under_a_persisted_run() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    runtime.ready.store(true, Ordering::SeqCst);
    let operation = Uuid::new_v4();
    let guard = runtime.begin_management(session, operation).await.unwrap();
    let queued = runtime
        .submit(session, Uuid::new_v4(), "Queued behind the fence".into())
        .await
        .unwrap();
    assert_eq!(queued["queued"], true);
    let persisted_run = Uuid::new_v4();
    runtime
        .db(move |store| store.create_run(session, persisted_run))
        .await
        .unwrap();
    let error = runtime
        .write_permission_mode(
            session,
            operation,
            SessionAction::SetPermissionMode {
                mode: PermissionMode::ReadOnly,
                expected_revision: 0,
                confirm_dangerous: false,
            },
            guard,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(
        error.message,
        "session has an active or waiting approval run"
    );
    {
        let coord = runtime.lock();
        assert!(coord.sessions[&session].management.is_none());
        assert!(coord.sessions[&session].owner.is_none());
    }
    let pending = runtime
        .db(move |store| store.pending_inputs(session))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(queued["input"]["id"], json!(pending[0].id));
}

#[tokio::test]
async fn a_team_only_batch_does_not_inherit_dangerous_session_authority() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    runtime
        .set_permission_mode(
            session,
            Uuid::new_v4(),
            0,
            PermissionMode::DangerFullAccess,
            true,
        )
        .await
        .unwrap();
    let leader = Uuid::new_v4();
    runtime
        .append(
            session,
            "user.message",
            json!({
                "rendering_version":1, "origin":"team_message", "step_id":Uuid::new_v4(),
                "team_message":{
                    "message_id":Uuid::new_v4(), "team_id":Uuid::new_v4(), "member_id":leader,
                    "sender_member_id":Uuid::new_v4(), "recipient_member_id":leader,
                    "role":"assistant", "source_sha256":"a".repeat(64)
                },
                "message":{"role":"user","content":"team information only"}
            }),
        )
        .await
        .unwrap();
    runtime.hydrate(session).await.unwrap();
    assert_eq!(
        runtime.session_permission_mode(session),
        PermissionMode::ReadOnly
    );
    assert_eq!(
        metadata(&runtime, session).await.permission_mode,
        PermissionMode::DangerFullAccess
    );
}
