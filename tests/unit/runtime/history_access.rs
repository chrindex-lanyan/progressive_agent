use super::*;
use crate::history_access::{HistoryAccess, HistoryGrant};

pub(super) async fn record_artifact_call(f: &Fixture, run: Uuid, step: &Step, slot: &CallSlot) {
    let snapshot = f
        .runtime
        .snapshot(f.session, run, step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime.append(f.session, "model.response", json!({"run_id":run,"step_id":step.id,"purpose":"main",
        "snapshot_event_id":snapshot.0,"call_slots":[slot],
        "message":{"role":"assistant","content":null,"tool_calls":[{"id":slot.provider_tool_id,"type":"function","function":{"name":slot.provider_tool_name,"arguments":slot.raw_arguments}}]}})).await.unwrap();
}

#[tokio::test]
async fn session_artifact_real_file_product_is_scoped_replayable_and_revocable() {
    use crate::history_access::{ReadTarget, SourcePermission};
    let mut f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(200_000),
            ..Default::default()
        },
    )
    .await;
    let access = Arc::new(HistoryAccess::default());
    f.runtime.install_history_access(access.clone());
    let source = f.session;
    std::fs::write(
        f.workspace.join("product.txt"),
        "产物秘密 source-artifact\n".repeat(3000),
    )
    .unwrap();
    let make_slot = |name: &str, args: Value| CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: name.into(),
        provider_tool_name: wire_tool_name(name).into(),
        raw_arguments: args.to_string(),
    };
    let (source_run, source_step) = admission_owner(&f).await;
    let producer = make_slot("file.read", json!({"path":"product.txt"}));
    record_artifact_call(&f, source_run, &source_step, &producer).await;
    f.runtime
        .call(source, source_run, &source_step, &producer)
        .await
        .unwrap();
    let produced = result(&events(&f).await, producer.call_id);
    assert_eq!(produced["status"], "completed");
    assert_eq!(produced["artifacts"].as_array().unwrap().len(), 1);
    let (consumer, workspace) = f
        .runtime
        .db(|store| {
            let c = store.create_session(Uuid::new_v4(), "artifact reader")?;
            Ok((c.id, c.workspace_id))
        })
        .await
        .unwrap();
    f.session = consumer;
    let (run, old) = admission_owner(&f).await;
    let grant = access
        .grant_for(
            Uuid::new_v4(),
            workspace,
            consumer,
            SourcePermission::new(source, ReadTarget::SessionArtifacts),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let denied = make_slot("history.artifact.list", json!({"session_id":source}));
    record_artifact_call(&f, run, &old, &denied).await;
    f.runtime.call(consumer, run, &old, &denied).await.unwrap();
    assert_eq!(
        result(&events(&f).await, denied.call_id)["status"],
        "denied"
    );
    let step = f.runtime.begin_step(consumer, run).await.unwrap();
    assert!(step.artifact_read);
    assert!(!step.history_read);
    let prefix = f.runtime.main_prefix(consumer, &step).await.unwrap();
    let names: Vec<_> = prefix
        .tools
        .iter()
        .filter_map(|v| v["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"history_artifact_get"));
    assert!(!names.contains(&"history_search"));
    let sources = make_slot("history.artifact.sources", json!({}));
    record_artifact_call(&f, run, &step, &sources).await;
    f.runtime
        .call(consumer, run, &step, &sources)
        .await
        .unwrap();
    let listed_sources = result(&events(&f).await, sources.call_id);
    assert_eq!(
        listed_sources["result"]["sources"][0]["session_id"],
        json!(source)
    );
    assert_eq!(
        listed_sources["result"]["sources"][0]["target"],
        "session_artifacts"
    );
    let help = make_slot("help", json!({"names":["history_artifact_get"]}));
    record_artifact_call(&f, run, &step, &help).await;
    f.runtime.call(consumer, run, &step, &help).await.unwrap();
    assert_eq!(
        result(&events(&f).await, help.call_id)["result"]["tools"][0]["function"]["name"],
        "history_artifact_get"
    );
    let list = make_slot("history.artifact.list", json!({"session_id":source}));
    record_artifact_call(&f, run, &step, &list).await;
    f.runtime.call(consumer, run, &step, &list).await.unwrap();
    let listed = result(&events(&f).await, list.call_id);
    assert_eq!(listed["status"], "completed");
    let reference = &listed["result"]["artifacts"][0];
    assert_eq!(
        reference["event_id"],
        json!(producer.primary_result_event_id)
    );
    assert_eq!(
        reference["sha256"],
        produced["artifacts"][0]["asset"]["sha256"]
    );
    let read = make_slot(
        "history.artifact.get",
        json!({"session_id":source,"event_id":reference["event_id"],"artifact_index":reference["artifact_index"],"expected_sha256":reference["sha256"],"max_bytes":256}),
    );
    record_artifact_call(&f, run, &step, &read).await;
    f.runtime.call(consumer, run, &step, &read).await.unwrap();
    assert!(
        result(&events(&f).await, read.call_id)["result"]["text"]
            .as_str()
            .unwrap()
            .contains("source-artifact")
    );
    let snapshot = f
        .runtime
        .snapshot(consumer, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime
        .model(consumer, run, &step, &snapshot)
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        f.mock.requests.lock().unwrap()[0]
            .to_string()
            .contains("source-artifact")
    );
    assert_eq!(
        f.runtime.replay(consumer).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        consumer,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    access.revoke(grant.created_by, grant.grant_id).unwrap();
    assert!(
        f.runtime
            .model(consumer, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(!f.runtime.member_history_allowed(consumer));
    assert!(
        f.runtime
            .call(consumer, run, &step, &make_slot("file.list", json!({})))
            .await
            .is_err()
    );
    assert_eq!(
        core_tool_name("history_artifact_get"),
        "history.artifact.get"
    );
}

async fn source(f: &Fixture) -> (Arc<HistoryAccess>, Uuid, Uuid) {
    let access = Arc::new(HistoryAccess::default());
    f.runtime.install_history_access(access.clone());
    let (source, workspace) = f
        .runtime
        .db(|store| {
            let s = store.create_session(Uuid::new_v4(), "private source")?;
            Ok((s.id, s.workspace_id))
        })
        .await
        .unwrap();
    f.runtime
        .append(
            source,
            "user.message",
            json!({"message":{"role":"user","content":"source-secret 证据"}}),
        )
        .await
        .unwrap();
    (access, source, workspace)
}
fn allow(access: &HistoryAccess, workspace: Uuid, consumer: Uuid, source: Uuid) -> HistoryGrant {
    access
        .grant(
            Uuid::new_v4(),
            workspace,
            consumer,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap()
}
fn slot(source: Uuid) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "history.search".into(),
        provider_tool_name: "history_search".into(),
        raw_arguments: json!({"session_id":source,"query":"source-secret"}).to_string(),
    }
}
pub(super) fn result(events: &[JournalEvent], call: Uuid) -> Value {
    let event = events
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["call_id"] == json!(call))
        .unwrap();
    serde_json::from_str(event.payload["message"]["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn session_history_tools_freeze_visibility_and_preserve_replay() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            ..Default::default()
        },
    )
    .await;
    let (access, source, workspace) = source(&f).await;
    let (run, old) = admission_owner(&f).await;
    assert!(!old.history_read);
    allow(&access, workspace, f.session, source);
    let denied = slot(source);
    record_call(&f, run, &old, &denied).await;
    f.runtime.call(f.session, run, &old, &denied).await.unwrap();
    assert_eq!(
        result(&events(&f).await, denied.call_id)["status"],
        "denied"
    );
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(step.history_read);
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(
        prefix
            .tools
            .iter()
            .any(|v| v["function"]["name"] == "history_search")
    );
    assert!(
        !super::super::team_tools::member_tool_definitions(&f.runtime)
            .unwrap()
            .iter()
            .any(|v| v["function"]["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("history_")))
    );
    let read = slot(source);
    record_call(&f, run, &step, &read).await;
    f.runtime.call(f.session, run, &step, &read).await.unwrap();
    let history = events(&f).await;
    assert_eq!(result(&history, read.call_id)["status"], "completed");
    let audit = history
        .iter()
        .position(|e| e.payload["action"] == "session_history_read")
        .unwrap();
    let output = history
        .iter()
        .position(|e| e.kind == "tool.result" && e.payload["call_id"] == json!(read.call_id))
        .unwrap();
    assert!(audit < output);
    assert!(access.has_dependencies(f.session));
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let completion = f
        .runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    assert_eq!(completion.message["content"], "done");
    let sent = f.mock.requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].to_string().contains("source-secret"));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn session_history_revocation_blocks_main_summary_approval_and_members() {
    for purpose in ["main", "context_summary", "auto_approval"] {
        let f = fixture(
            Vec::new(),
            RuntimeSettings {
                context_budget_tokens: Some(100_000),
                ..Default::default()
            },
        )
        .await;
        let (access, source, workspace) = source(&f).await;
        let grant = allow(&access, workspace, f.session, source);
        let (run, mut step) = admission_owner(&f).await;
        let read = slot(source);
        record_call(&f, run, &step, &read).await;
        f.runtime.call(f.session, run, &step, &read).await.unwrap();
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
        access.revoke(grant.created_by, grant.grant_id).unwrap();
        let result = if purpose == "context_summary" {
            f.runtime
                .auxiliary_model(f.session, run, &step, &snapshot)
                .await
        } else {
            f.runtime.model(f.session, run, &step, &snapshot).await
        };
        assert!(result.is_err(), "{purpose}");
        assert!(
            f.mock.requests.lock().unwrap().is_empty(),
            "{purpose} must not send"
        );
        assert!(
            events(&f)
                .await
                .iter()
                .any(|e| e.payload["action"] == "model_not_sent")
        );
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
        assert!(f.mock.requests.lock().unwrap().is_empty());
        assert!(
            f.runtime
                .call(f.session, run, &step, &slot(source))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn session_history_revocation_after_snapshot_checks_actual_transport() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            ..Default::default()
        },
    )
    .await;
    let (access, source, workspace) = source(&f).await;
    let grant = allow(&access, workspace, f.session, source);
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let session = f.session;
    let send = tokio::spawn(async move { runtime.model(session, run, &step, &snapshot).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    access.revoke(grant.created_by, grant.grant_id).unwrap();
    gate.release.notify_one();
    assert!(send.await.unwrap().is_err());
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn session_history_queued_read_rechecks_revocation_after_start_permit() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (access, source, workspace) = source(&f).await;
    let grant = allow(&access, workspace, f.session, source);
    let (run, step) = admission_owner(&f).await;
    let gate = Arc::new(super::super::plan_tools::PlanTestGate {
        session: f.session,
        phase: 2,
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    super::super::plan_tools::install_plan_test_gate(gate.clone());
    let read = slot(source);
    let call = read.call_id;
    let runtime = f.runtime.clone();
    let session = f.session;
    let task = tokio::spawn(async move { runtime.call(session, run, &step, &read).await });
    let _ = tokio::time::timeout(Duration::from_secs(5), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap();
    access.revoke(grant.created_by, grant.grant_id).unwrap();
    gate.release.add_permits(1);
    task.await.unwrap().unwrap();
    super::super::plan_tools::remove_plan_test_gate(&gate);
    let history = events(&f).await;
    assert_eq!(result(&history, call)["status"], "failed");
    assert!(
        !history
            .iter()
            .any(|e| e.payload["action"] == "session_history_read")
    );
}

async fn record_call(f: &Fixture, run: Uuid, step: &Step, slot: &CallSlot) {
    f.runtime.append(f.session,"model.response",json!({"run_id":run,"step_id":step.id,"purpose":"main","message":{"role":"assistant","content":null,"tool_calls":[{"id":slot.provider_tool_id,"type":"function","function":{"name":slot.provider_tool_name,"arguments":slot.raw_arguments}}]}})).await.unwrap();
}
