use super::history_access_tests::{record_artifact_call, result};
use super::*;
use crate::history_access::{HistoryAccess, HistoryGrant, ReadTarget, SourcePermission};

async fn foreign_fixture() -> (Fixture, Arc<HistoryAccess>, Uuid, Uuid, Uuid) {
    let (f, (foreign, source)) = fixture_profile_seeded(
        Vec::new(),
        RuntimeSettings { context_budget_tokens: Some(200_000), ..Default::default() },
        Profile::OpenAi,
        |root| {
            let path = root.join("foreign-workspace");
            std::fs::create_dir(&path).unwrap();
            let mut store = Storage::open(&root.join("data"), &path).unwrap();
            let source = store.create_session(Uuid::new_v4(), "foreign source").unwrap().id;
            let content = "source-secret 外部消息\n".repeat(3000);
            let asset = store.put_asset(&serde_json::to_vec(&json!({"role":"user","content":content})).unwrap()).unwrap();
            let draft = crate::journal::EventDraft {
                event_id: Uuid::new_v4(), session_id: source, kind: "user.message".into(),
                created_at: chrono::Utc::now().to_rfc3339(),
                payload: json!({"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"injected_at":chrono::Utc::now().to_rfc3339(),"message_asset":asset}),
            };
            assert!(matches!(store.append(draft), crate::storage::AppendOutcome::Committed(_)));
            (store.get_session(source).unwrap().workspace_id, source)
        },
    ).await;
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let access = Arc::new(HistoryAccess::default());
    f.runtime.install_history_access(access.clone());
    (f, access, workspace, foreign, source)
}
fn authorize(
    access: &HistoryAccess,
    workspace: Uuid,
    foreign: Uuid,
    consumer: Uuid,
    source: Uuid,
    creator: Uuid,
) -> HistoryGrant {
    access
        .grant_cross_for(
            creator,
            workspace,
            consumer,
            SourcePermission::in_workspace(source, ReadTarget::SessionHistory, foreign, workspace),
            Uuid::new_v4(),
            access.prepare_generation().unwrap(),
        )
        .unwrap()
}
fn search(source: Uuid) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "history.search".into(),
        provider_tool_name: "history_search".into(),
        raw_arguments: json!({"session_id":source,"query":"source-secret","limit":1}).to_string(),
    }
}

#[tokio::test]
async fn cross_workspace_history_runtime_reads_once_renews_and_preserves_replay_export() {
    let (f, access, workspace, foreign, source) = foreign_fixture().await;
    let creator = Uuid::new_v4();
    let grant = authorize(&access, workspace, foreign, f.session, source, creator);
    let (run, step) = admission_owner(&f).await;
    let first = search(source);
    let offered = record_artifact_call(&f, run, &step, &first).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &first, Some((offered, false)))
        .await
        .unwrap();
    let initial = result(&events(&f).await, first.call_id);
    assert_eq!(initial["status"], "completed");
    assert!(initial.to_string().contains("source-secret"));
    let denied = search(source);
    let offered = record_artifact_call(&f, run, &step, &denied).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &denied, Some((offered, false)))
        .await
        .unwrap();
    assert_ne!(
        result(&events(&f).await, denied.call_id)["status"],
        "completed"
    );
    let renewed = authorize(&access, workspace, foreign, f.session, source, creator);
    assert_eq!(grant.grant_id, renewed.grant_id);
    let read = CallSlot {
        name: "history.event.get".into(),
        provider_tool_name: "history_event_get".into(),
        raw_arguments:
            json!({"session_id":source,"event_id":initial["result"]["matches"][0]["event_id"],
            "expected_text_sha256":initial["result"]["matches"][0]["text_sha256"],"max_bytes":256})
            .to_string(),
        ..search(source)
    };
    let offered = record_artifact_call(&f, run, &step, &read).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &read, Some((offered, false)))
        .await
        .unwrap();
    assert_eq!(
        result(&events(&f).await, read.call_id)["status"],
        "completed"
    );
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        f.mock.requests.lock().unwrap()[0]
            .to_string()
            .contains("source-secret")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let history = events(&f).await;
    let reads: Vec<_> = history
        .iter()
        .filter(|e| e.payload["action"] == "session_history_read")
        .collect();
    assert_eq!(reads.len(), 2);
    assert!(reads.iter().all(|e| {
        e.payload["version"] == 4
            && e.payload["cross_read_authorizations"]
                .as_array()
                .unwrap()
                .len()
                == 1
    }));
    access.revoke(creator, grant.grant_id).unwrap();
    assert!(
        f.runtime
            .model(f.session, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let replacement = authorize(&access, workspace, foreign, f.session, source, creator);
    assert_ne!(replacement.grant_id, grant.grant_id);
    // A new live Grant restores use of already consumed context, not a new
    // history read on this Step. Provider admission still rechecks live scope.
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].to_string().contains("source-secret"));
    }
    assert!(!f.runtime.member_history_allowed(f.session));
}

#[tokio::test]
async fn cross_workspace_history_runtime_revocation_blocks_main_summary_approval_and_members() {
    for purpose in ["main", "context_summary", "auto_approval"] {
        let (f, access, workspace, foreign, source) = foreign_fixture().await;
        let creator = Uuid::new_v4();
        let grant = authorize(&access, workspace, foreign, f.session, source, creator);
        let (run, mut step) = admission_owner(&f).await;
        let read = search(source);
        let offered = record_artifact_call(&f, run, &step, &read).await;
        f.runtime
            .call_from_snapshot(f.session, run, &step, &read, Some((offered, false)))
            .await
            .unwrap();
        assert_eq!(
            result(&events(&f).await, read.call_id)["status"],
            "completed"
        );
        step.approval_only = purpose == "auto_approval";
        let snapshot = f
            .runtime
            .snapshot(
                f.session,
                run,
                &step,
                purpose,
                Vec::new(),
                Some(vec![
                    json!({"role":"user","content":"derived source-secret"}),
                ]),
            )
            .await
            .unwrap();
        access.revoke(creator, grant.grant_id).unwrap();
        let outcome = if purpose == "context_summary" {
            f.runtime
                .auxiliary_model(f.session, run, &step, &snapshot)
                .await
        } else {
            f.runtime.model(f.session, run, &step, &snapshot).await
        };
        assert!(outcome.is_err(), "{purpose}");
        assert!(
            f.runtime
                .member_turn_with_cancel(
                    f.session,
                    Uuid::new_v4(),
                    &step.model.selection,
                    &[json!({"role":"user","content":"derived source-secret"})],
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
        assert!(f.mock.requests.lock().unwrap().is_empty(), "{purpose}");
        assert!(
            events(&f)
                .await
                .iter()
                .any(|e| e.payload["action"] == "model_not_sent")
        );
    }
}
