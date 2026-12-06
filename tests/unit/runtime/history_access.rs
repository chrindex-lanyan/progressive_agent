use super::*;
use crate::history_access::{HistoryAccess, HistoryGrant};

pub(super) async fn record_artifact_call(
    f: &Fixture,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
) -> Uuid {
    let snapshot = f
        .runtime
        .snapshot(f.session, run, step, "main", Vec::new(), None)
        .await
        .unwrap();
    record_call_for_snapshot(f, run, step, snapshot.0, slot).await;
    snapshot.0
}

async fn record_call_for_snapshot(
    f: &Fixture,
    run: Uuid,
    step: &Step,
    snapshot: Uuid,
    slot: &CallSlot,
) {
    record_batch_for_snapshot(f, run, step, snapshot, std::slice::from_ref(slot)).await;
}

async fn record_batch_for_snapshot(
    f: &Fixture,
    run: Uuid,
    step: &Step,
    snapshot: Uuid,
    slots: &[CallSlot],
) {
    let calls: Vec<_> = slots
        .iter()
        .map(|slot| {
            json!({
                "id":slot.provider_tool_id,"type":"function",
                "function":{"name":slot.provider_tool_name,"arguments":slot.raw_arguments},
            })
        })
        .collect();
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"run_id":run,"step_id":step.id,"purpose":"main",
        "snapshot_event_id":snapshot,"call_slots":slots,
        "message":{"role":"assistant","content":null,"tool_calls":calls}}),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn session_artifact_real_file_product_is_scoped_replayable_and_revocable() {
    exercise_artifact_grant(false).await;
}

#[tokio::test]
async fn selected_artifact_reaches_model_without_permission_for_other_products() {
    exercise_artifact_grant(true).await;
}

async fn exercise_artifact_grant(selected: bool) {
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
    let sibling = if selected {
        std::fs::write(
            f.workspace.join("sibling.txt"),
            "ungranted-sibling".repeat(5000),
        )
        .unwrap();
        let other = make_slot("file.read", json!({"path":"sibling.txt"}));
        record_artifact_call(&f, source_run, &source_step, &other).await;
        f.runtime
            .call(source, source_run, &source_step, &other)
            .await
            .unwrap();
        let outcome = result(&events(&f).await, other.call_id);
        Some((
            other.primary_result_event_id,
            outcome["artifacts"][0]["asset"]["sha256"].clone(),
        ))
    } else {
        None
    };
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
    let mut permission = SourcePermission::new(source, ReadTarget::SessionArtifacts);
    let selection = json!({"source":{"kind":"tool_artifact","source_id":producer.primary_result_event_id,"ordinal":0},
        "expected_sha256":produced["artifacts"][0]["asset"]["sha256"]});
    if selected && let SourcePermission::Session(scope) = &mut permission {
        scope.selected = Some(serde_json::from_value(selection.clone()).unwrap());
    }
    let grant = access
        .grant_for(
            Uuid::new_v4(),
            workspace,
            consumer,
            permission,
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
    assert!(names.contains(&"history_search")); // Only original workspace text, independently of the artifact grant.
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
    let reference = if let Some((id, digest)) = sibling {
        assert_eq!(listed["status"], "failed");
        assert_eq!(
            listed_sources["result"]["sources"][0]["selected"],
            selection
        );
        let other = make_slot(
            "history.artifact.get",
            json!({"session_id":source,"event_id":id,
            "artifact_index":0,"expected_sha256":digest}),
        );
        record_artifact_call(&f, run, &step, &other).await;
        f.runtime.call(consumer, run, &step, &other).await.unwrap();
        assert_eq!(result(&events(&f).await, other.call_id)["status"], "failed");
        json!({"event_id":selection["source"]["source_id"],"artifact_index":selection["source"]["ordinal"],"sha256":selection["expected_sha256"]})
    } else {
        assert_eq!(listed["status"], "completed");
        listed["result"]["artifacts"][0].clone()
    };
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
        !f.mock.requests.lock().unwrap()[0]
            .to_string()
            .contains("ungranted-sibling")
    );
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
    let (source, workspace, _) = legacy_source(f).await;
    (access, source, workspace)
}

const LEGACY_TEXT: &str = "source-secret 证据";

async fn legacy_source(f: &Fixture) -> (Uuid, Uuid, Uuid) {
    let (source, workspace) = f
        .runtime
        .db(|store| {
            let s = store.create_session(Uuid::new_v4(), "private source")?;
            Ok((s.id, s.workspace_id))
        })
        .await
        .unwrap();
    let event = Uuid::new_v4();
    f.runtime
        .append_id(
            source,
            event,
            "user.message",
            json!({"message":{"role":"user","content":LEGACY_TEXT}}),
        )
        .await
        .unwrap();
    (source, workspace, event)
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
    let (run, old) = admission_owner(&f).await;
    assert!(!old.history_read);
    let unoffered = f
        .runtime
        .snapshot(f.session, run, &old, "main", Vec::new(), None)
        .await
        .unwrap();
    let (access, source, workspace) = source(&f).await;
    allow(&access, workspace, f.session, source);
    let denied = slot(source);
    record_call_for_snapshot(&f, run, &old, unoffered.0, &denied).await;
    f.runtime
        .call_from_snapshot(f.session, run, &old, &denied, Some((unoffered.0, false)))
        .await
        .unwrap();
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
    let main = record_artifact_call(&f, run, &step, &read).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &read, Some((main, false)))
        .await
        .unwrap();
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
        let main = record_artifact_call(&f, run, &step, &read).await;
        f.runtime
            .call_from_snapshot(f.session, run, &step, &read, Some((main, false)))
            .await
            .unwrap();
        assert_eq!(
            result(&events(&f).await, read.call_id)["status"],
            "completed"
        );
        let pending_main = f
            .runtime
            .snapshot(f.session, run, &step, "main", Vec::new(), None)
            .await
            .unwrap();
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
        let pending = slot(source);
        record_call_for_snapshot(&f, run, &step, pending_main.0, &pending).await;
        assert!(
            f.runtime
                .call_from_snapshot(
                    f.session,
                    run,
                    &step,
                    &pending,
                    Some((pending_main.0, false))
                )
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
    let main = record_artifact_call(&f, run, &step, &read).await;
    let runtime = f.runtime.clone();
    let session = f.session;
    let task = tokio::spawn(async move {
        runtime
            .call_from_snapshot(session, run, &step, &read, Some((main, false)))
            .await
    });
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

#[tokio::test]
async fn session_history_catalog_and_original_text_use_frozen_main_scope() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            ..Default::default()
        },
    )
    .await;
    // The persisted ReadOnly policy allows the grant-free original-text view;
    // it does not create an explicit history or artifact grant.
    f.runtime
        .set_permission_mode(
            f.session,
            Uuid::new_v4(),
            0,
            crate::permission::PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap();
    let (run, step) = admission_owner(&f).await;
    assert!(!step.history_read && !step.artifact_read);
    let not_offered = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let (access, source, workspace) = source(&f).await;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let history_tools: Vec<_> = prefix
        .tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .filter(|name| name.starts_with("history_"))
        .collect();
    assert_eq!(
        history_tools,
        ["history_sources", "history_search", "history_event_get"]
    );

    let denied = catalog_slot();
    record_call_for_snapshot(&f, run, &step, not_offered.0, &denied).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &denied, Some((not_offered.0, false)))
        .await
        .unwrap();
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    let main = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let catalog = catalog_slot();
    record_call_for_snapshot(&f, run, &step, main.0, &catalog).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &catalog, Some((main.0, false)))
        .await
        .unwrap();
    let input = append_direct_input(&f, source).await;
    let next = f.runtime.begin_step(f.session, run).await.unwrap();
    let main = f
        .runtime
        .snapshot(f.session, run, &next, "main", Vec::new(), None)
        .await
        .unwrap();
    // This new grant must not widen the view of the already frozen step.
    allow(&access, workspace, f.session, source);
    let read = slot(source);
    record_call_for_snapshot(&f, run, &next, main.0, &read).await;
    f.runtime
        .call_from_snapshot(f.session, run, &next, &read, Some((main.0, false)))
        .await
        .unwrap();
    let history = events(&f).await;
    assert_eq!(result(&history, denied.call_id)["status"], "denied");
    let found = result(&history, catalog.call_id);
    assert_eq!(found["status"], "completed");
    assert_eq!(found["result"]["sources"], json!([]));
    assert_eq!(
        found["result"]["local_candidates"],
        json!([{"session_id":source,"workspace_id":workspace}])
    );
    let body = result(&history, read.call_id);
    assert_eq!(body["status"], "completed");
    let matches = body["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["event_id"], json!(input));
    let audits: Vec<_> = history
        .iter()
        .filter(|e| e.payload["action"] == "session_history_read")
        .collect();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0].payload["call_id"], json!(catalog.call_id));
    assert_eq!(audits[0].payload["source_session_ids"], json!([]));
    assert_eq!(audits[1].payload["call_id"], json!(read.call_id));
    assert_eq!(audits[1].payload["source_session_ids"], json!([source]));
    assert!(
        audits
            .iter()
            .all(|audit| audit.payload["grant_ids"] == json!([]))
    );
    assert!(access.has_dependencies(f.session));
    assert!(f.mock.requests.lock().unwrap().is_empty());

    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .team_read_only = true;
    let restricted = f.runtime.main_prefix(f.session, &next).await.unwrap();
    assert!(!restricted.tools.iter().any(|tool| {
        tool["function"]["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("history_"))
    }));
}

fn catalog_slot() -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "history.sources".into(),
        provider_tool_name: "history_sources".into(),
        raw_arguments: "{}".into(),
    }
}

async fn append_direct_input(f: &Fixture, source: Uuid) -> Uuid {
    let input = f
        .runtime
        .db(move |store| {
            store.enqueue_input(source, Uuid::new_v4(), "source-secret direct submission")
        })
        .await
        .unwrap();
    let injected = crate::context::render_injected(
        input.origin,
        &input.created_at,
        &input.created_at,
        &input.content,
    )
    .unwrap();
    f.runtime.append_id(source, input.id, "user.message", json!({
        "input_id":input.id, "operation_id":input.operation_id, "step_id":Uuid::new_v4(),
        "origin":injected.origin, "created_at":injected.created_at, "injected_at":injected.injected_at,
        "timezone":injected.timezone, "rendering_version":injected.rendering_version,
        "original_content":injected.original_content, "message":injected.message,
    })).await.unwrap();
    input.id
}

#[tokio::test]
async fn session_history_frozen_main_mixes_captured_grants_and_original_text() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (access, local, workspace) = source(&f).await;
    let input = append_direct_input(&f, local).await;
    let (granted, _, granted_legacy) = legacy_source(&f).await;
    let (late, _, late_legacy) = legacy_source(&f).await;
    let (revoked, _, _) = legacy_source(&f).await;
    append_direct_input(&f, revoked).await;
    allow(&access, workspace, f.session, granted);
    let stale_grant = allow(&access, workspace, f.session, revoked);
    let (run, step) = admission_owner(&f).await;
    assert!(step.history_read);
    let main = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    allow(&access, workspace, f.session, late);
    access
        .revoke(stale_grant.created_by, stale_grant.grant_id)
        .unwrap();
    let replacement = allow(&access, workspace, f.session, revoked);
    assert_ne!(replacement.grant_id, stale_grant.grant_id);

    let mut late_read = slot(late);
    late_read.name = "history.event.get".into();
    late_read.provider_tool_name = wire_tool_name(&late_read.name).into();
    late_read.raw_arguments = json!({
        "session_id":late,"event_id":late_legacy,
        "expected_text_sha256":crate::compaction::digest(LEGACY_TEXT.as_bytes()),
    })
    .to_string();
    let mut calls = [
        slot(local),
        slot(granted),
        late_read,
        slot(revoked),
        catalog_slot(),
    ];
    for (index, slot) in calls.iter_mut().enumerate() {
        slot.index = index;
    }
    record_batch_for_snapshot(&f, run, &step, main.0, &calls).await;
    for slot in &calls {
        f.runtime
            .call_from_snapshot(f.session, run, &step, slot, Some((main.0, false)))
            .await
            .unwrap();
    }

    let history = events(&f).await;
    let [local_read, granted_read, late_read, revoked_read, catalog] =
        calls.map(|slot| result(&history, slot.call_id));
    assert_eq!(local_read["status"], "completed", "{local_read}");
    let matches = local_read["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["event_id"], json!(input));
    assert_eq!(matches[0]["text"], "source-secret direct submission");
    assert_eq!(granted_read["status"], "completed", "{granted_read}");
    assert_eq!(
        granted_read["result"]["matches"][0]["event_id"],
        json!(granted_legacy)
    );
    assert_eq!(granted_read["result"]["matches"][0]["text"], LEGACY_TEXT);
    assert_eq!(late_read["status"], "failed", "{late_read}");
    assert_eq!(revoked_read["status"], "failed", "{revoked_read}");
    assert_eq!(catalog["status"], "completed", "{catalog}");
    let sources = catalog["result"]["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["session_id"], json!(granted));
    let candidates = catalog["result"]["local_candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for session in [local, late] {
        assert!(candidates.contains(&json!({"session_id":session,"workspace_id":workspace})));
    }
    assert!(f.mock.requests.lock().unwrap().is_empty());
}
