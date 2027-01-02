use super::*;

// Isolate registry assertions from the independently tested recall tools.
fn plan_registry_settings() -> RuntimeSettings {
    let mut settings = RuntimeSettings::default();
    settings.compaction.enabled = false;
    settings
}

fn plan_slot(name: &str, arguments: Value) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: format!("provider-{}", Uuid::new_v4()),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: name.into(),
        provider_tool_name: name.replace('.', "_"),
        raw_arguments: arguments.to_string(),
    }
}

fn plan_result(events: &[JournalEvent], call_id: Uuid) -> (Value, Value) {
    let mut kinds = Vec::new();
    let mut result = Value::Null;
    for event in events
        .iter()
        .filter(|event| event.payload["call_id"] == call_id.to_string())
    {
        kinds.push(event.kind.clone());
        if event.kind == "tool.result" {
            let content = event.payload["message"]["content"]
                .as_str()
                .expect("plan result message is inline");
            result = serde_json::from_str(content).unwrap();
        }
    }
    (json!(kinds), result)
}

#[tokio::test]
async fn plan_schema_is_injected_only_for_tool_capable_main_requests() {
    let f = fixture(Vec::new(), plan_registry_settings()).await;
    let (_run, mut step) = admission_owner(&f).await;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let registry_names: Vec<_> = prefix
        .registry
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(registry_names.contains(&"task.plan.get"));
    assert!(registry_names.contains(&"task.plan.set"));
    assert_eq!(
        registry_names
            .iter()
            .filter(|name| name.starts_with("task.plan."))
            .count(),
        2
    );
    let help = prefix
        .registry
        .iter()
        .find(|tool| tool["function"]["name"] == "help")
        .unwrap();
    let help_names = help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(help_names.len(), registry_names.len());
    assert!(help_names.iter().any(|name| name == "web.read"));
    assert!(help_names.iter().any(|name| name == "task.plan.get"));
    assert!(help_names.iter().any(|name| name == "task.plan.set"));
    assert!(help_names.iter().any(|name| name == "user.question"));
    assert_eq!(
        help["function"]["parameters"]["properties"]["names"]["maxItems"],
        json!(help_names.len())
    );
    let set = prefix
        .registry
        .iter()
        .find(|tool| tool["function"]["name"] == "task.plan.set")
        .unwrap();
    let properties = &set["function"]["parameters"]["properties"]["items"]["items"]["properties"];
    assert!(properties.get("detail").is_some());
    assert!(properties.get("blocked_reason").is_some());
    assert!(properties.get("waiting_for").is_some());
    assert!(properties.get("waiting_on").is_some());
    assert_eq!(properties["waiting_on"]["deprecated"], true);
    assert!(properties.get("unblock_condition").is_some());
    assert!(properties.get("completed_at").is_none());
    let tool_names: Vec<_> = prefix
        .tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"task_plan_get"));
    assert!(tool_names.contains(&"task_plan_set"));
    assert!(tool_names.contains(&"web_read"));
    assert!(
        f.runtime
            .tools
            .definitions()
            .iter()
            .all(|tool| tool["function"]["name"]
                .as_str()
                .is_none_or(|name| !name.starts_with("task.plan."))),
        "plan tools must not be exposed through ToolHost"
    );

    step.model.capabilities.tools = false;
    let hidden = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(hidden.registry.is_empty());
    assert!(hidden.tools.is_empty());
}

#[tokio::test]
async fn plan_get_and_set_really_persist_and_emit_the_tool_chain() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();

    let get_slot = plan_slot("task.plan.get", json!({}));
    f.runtime
        .call(f.session, run, &step, &get_slot)
        .await
        .unwrap();
    let history = events(&f).await;
    let (kinds, get_result) = plan_result(&history, get_slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(get_result["status"], "completed");
    assert_eq!(get_result["effect"], "read");
    assert_eq!(get_result["result"]["revision"], 0);
    assert_eq!(get_result["result"]["items"], json!([]));

    let set_slot = plan_slot(
        "task.plan.set",
        json!({
            "expected_revision": 0,
            "items": [
                {"id": first, "title": "Inspect workspace", "status": "in_progress"},
                {"id": second, "title": "Verify result", "depends_on": [first]}
            ]
        }),
    );
    f.runtime
        .call(f.session, run, &step, &set_slot)
        .await
        .unwrap();
    let history = events(&f).await;
    let (kinds, set_result) = plan_result(&history, set_slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(set_result["status"], "completed");
    assert_eq!(set_result["effect"], "write");
    assert_eq!(set_result["result"]["revision"], 1);
    assert_eq!(set_result["result"]["items"][0]["id"], first.to_string());
    assert_eq!(
        set_result["result"]["items"][1]["depends_on"][0],
        first.to_string()
    );

    let session = f.session;
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.items.len(), 2);
    assert_eq!(plan.items[0].title, "Inspect workspace");
    assert_eq!(plan.items[0].status, "in_progress");
    assert_eq!(plan.items[1].depends_on, vec![first]);
    assert_eq!(
        f.runtime
            .db(move |store| store.plan(session))
            .await
            .unwrap()
            .revision,
        1
    );
}

#[tokio::test]
async fn plan_blocked_alias_detail_and_clear_roundtrip() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let blocked = plan_slot(
        "task.plan.set",
        json!({
            "expected_revision": 0,
            "items": [{
                "title": "waiting",
                "detail": "needs external input",
                "status": "blocked",
                "blocked_reason": "approval missing",
                "waiting_on": "operator",
                "unblock_condition": "approval arrives"
            }]
        }),
    );
    f.runtime
        .call(f.session, run, &step, &blocked)
        .await
        .unwrap();
    let session = f.session;
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.items[0].detail, "needs external input");
    assert_eq!(
        plan.items[0].blocked_reason.as_deref(),
        Some("approval missing")
    );
    assert_eq!(plan.items[0].waiting_for.as_deref(), Some("operator"));
    assert_eq!(
        plan.items[0].unblock_condition.as_deref(),
        Some("approval arrives")
    );
    assert_eq!(plan.items[0].order_index, 0);

    let id = plan.items[0].id;
    let clear = plan_slot(
        "task.plan.set",
        json!({
            "expected_revision": 1,
            "items": [{
                "id": id,
                "title": "clear",
                "detail": "kept",
                "status": "pending",
                "blocked_reason": "stale",
                "waiting_on": "stale",
                "unblock_condition": "stale"
            }]
        }),
    );
    f.runtime.call(f.session, run, &step, &clear).await.unwrap();
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 2);
    assert_eq!(plan.items[0].detail, "kept");
    assert!(plan.items[0].blocked_reason.is_none());
    assert!(plan.items[0].waiting_for.is_none());
    assert!(plan.items[0].unblock_condition.is_none());
}

#[tokio::test]
async fn omitted_revision_never_overwrites_an_unseen_plan() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let first = plan_slot(
        "task.plan.set",
        json!({"items":[{"title":"Task","status":"blocked","blocked_reason":"Waiting for input"}]}),
    );
    f.runtime.call(f.session, run, &step, &first).await.unwrap();
    let plan = f.runtime.store.lock().unwrap().plan(f.session).unwrap();
    assert_eq!(plan.revision, 1);
    assert!(!crate::plan::plan_node_actionable(&plan.items[0]));
    let stale = plan_slot("task.plan.set", json!({"items":[]}));
    f.runtime.call(f.session, run, &step, &stale).await.unwrap();
    let (_, receipt) = plan_result(&events(&f).await, stale.call_id);
    assert_eq!(receipt["result"]["code"], "plan_revision_conflict");
    assert_eq!(receipt["result"]["remaining_items"], 1);
    assert!(
        receipt["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("task_plan_get")
    );
}

#[tokio::test]
async fn completed_plan_conflict_discloses_the_revision_without_overwriting() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let set = plan_slot(
        "task.plan.set",
        json!({"items":[{"title":"Previous","status":"done"}]}),
    );
    f.runtime.call(f.session, run, &step, &set).await.unwrap();
    let next = plan_slot("task.plan.set", json!({"items":[{"title":"Next"}]}));
    f.runtime.call(f.session, run, &step, &next).await.unwrap();
    let (_, receipt) = plan_result(&events(&f).await, next.call_id);
    assert_eq!(receipt["result"]["remaining_items"], 0);
    assert_eq!(receipt["result"]["current_revision"], 1);
    assert!(
        receipt["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("expected_revision=1")
    );
    assert_eq!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .plan(f.session)
            .unwrap()
            .items[0]
            .title,
        "Previous"
    );
}

#[tokio::test]
async fn plan_replacements_use_only_the_revision_visible_to_that_request() {
    let update = |title: &str| json!({"items":[{"title":title}]});
    let f = fixture(
        vec![
            calls(&[("new", "task.plan.set", update("First"))]),
            calls(&[
                ("next", "task.plan.set", update("Second")),
                ("stale", "task.plan.set", update("Do not overwrite")),
            ]),
            calls(&[("read", "task.plan.get", json!({}))]),
            calls(&[("merge", "task.plan.set", update("Merged"))]),
            calls(&[(
                "explicit",
                "task.plan.set",
                json!({"expected_revision":0,"items":[]}),
            )]),
            text("Done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let receipts = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .map(|e| {
            serde_json::from_str::<Value>(e.payload["message"]["content"].as_str().unwrap())
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 6);
    assert_eq!(receipts[1]["result"]["revision"], 2);
    assert_eq!(receipts[2]["result"]["code"], "plan_revision_conflict");
    assert_eq!(receipts[2]["result"]["current_revision"], 2);
    assert!(
        receipts[2]["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("task_plan_get")
    );
    assert_eq!(receipts[3]["result"]["items"][0]["title"], "Second");
    assert_eq!(receipts[4]["result"]["revision"], 3);
    assert_eq!(receipts[5]["result"]["code"], "plan_revision_conflict");
    let plan = f.runtime.store.lock().unwrap().plan(f.session).unwrap();
    assert_eq!(plan.revision, 3);
    assert_eq!(plan.items[0].title, "Merged");
}

#[test]
fn only_complete_matched_session_plans_supply_a_revision() {
    let session = Uuid::new_v4();
    let call = calls(&[("p", "task.plan.get", json!({}))]).1;
    let mut msg = json!({"role":"tool","tool_call_id":"p","content":
        json!({"status":"completed","result":{"session_id":session,"revision":33,
            "reminder_interval_sec":600,"items":[]}}).to_string()});
    let visible = |messages: &[Value]| tool_loop::visible_versions(messages, session).plan_revision;
    assert_eq!(visible(&[call.clone(), msg.clone()]), Some(33));
    assert!(
        tool_loop::visible_versions(&[call.clone(), msg.clone()], Uuid::new_v4())
            .plan_revision
            .is_none()
    );
    assert_eq!(visible(&[msg.clone()]), None);
    let mut history = vec![call.clone(), msg.clone(), call];
    msg["content"] = json!(json!({"status":"failed","result":{"current_revision":34}}).to_string());
    history.push(msg);
    assert_eq!(visible(&history), None);
    history[3]["content"] = json!(
        json!({"status":"completed","result":{"session_id":session,"revision":34,"preview":"..."}})
            .to_string()
    );
    assert_eq!(visible(&history), None);
}

#[tokio::test]
async fn plan_set_rejects_stale_cas_unknown_fields_and_invalid_items_without_writing() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let item = Uuid::new_v4();
    let initial = plan_slot(
        "task.plan.set",
        json!({
            "expected_revision": 0,
            "items": [{"id": item, "title": "Keep me"}]
        }),
    );
    f.runtime
        .call(f.session, run, &step, &initial)
        .await
        .unwrap();

    let stale = plan_slot(
        "task.plan.set",
        json!({"expected_revision": 0, "items": []}),
    );
    f.runtime.call(f.session, run, &step, &stale).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = plan_result(&history, stale.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "failed");
    assert_eq!(result["effect"], "none");
    assert_eq!(result["result"]["code"], "plan_revision_conflict");
    assert_eq!(result["result"]["current_revision"], 1);
    let session = f.session;
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.items[0].id, item);

    let unknown = plan_slot("task.plan.get", json!({"unexpected": true}));
    f.runtime
        .call(f.session, run, &step, &unknown)
        .await
        .unwrap();
    let history = events(&f).await;
    let (_, result) = plan_result(&history, unknown.call_id);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["result"]["code"], "invalid_plan_arguments");

    let invalid = plan_slot(
        "task.plan.set",
        json!({
            "expected_revision": 1,
            "items": [{"title": "Bad status", "status": "invalid"}]
        }),
    );
    f.runtime
        .call(f.session, run, &step, &invalid)
        .await
        .unwrap();
    let history = events(&f).await;
    let (_, result) = plan_result(&history, invalid.call_id);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["result"]["code"], "invalid_plan_items");
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.items[0].id, item);
}

#[test]
fn uncertain_plan_write_uses_unknown_effect_not_none() {
    let error = crate::wire::RpcError::new(
        crate::wire::STORAGE_ERROR,
        "storage commit outcome is unknown",
    );
    let write = crate::runtime::plan_tools::failure(error.clone(), true);
    assert_eq!(write.status, "unknown");
    assert_eq!(write.effect, "unknown");
    assert_eq!(write.result["code"], "plan_storage_uncertain");

    let read = crate::runtime::plan_tools::failure(error, false);
    assert_eq!(read.status, "failed");
    assert_eq!(read.effect, "none");
    assert_eq!(read.result["code"], "plan_storage_error");
}

fn plan_gate(session: Uuid, phase: u8) -> std::sync::Arc<crate::runtime::plan_tools::PlanTestGate> {
    let gate = std::sync::Arc::new(crate::runtime::plan_tools::PlanTestGate {
        session,
        phase,
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    crate::runtime::plan_tools::install_plan_test_gate(gate.clone());
    gate
}

#[tokio::test]
async fn plan_set_refuses_cancellation_before_dispatch_without_writing() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let gate = plan_gate(f.session, 1);
    let slot = plan_slot(
        "task.plan.set",
        json!({"expected_revision": 0, "items": [{"title": "must not persist"}]}),
    );
    let call = f.runtime.call(f.session, run, &step, &slot);
    let control = async {
        gate.entered.acquire().await.unwrap().forget();
        f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .unwrap()
            .owner
            .as_ref()
            .unwrap()
            .cancel
            .cancel();
        gate.release.add_permits(1);
    };
    let (result, ()) = tokio::join!(call, control);
    result.unwrap();
    let history = events(&f).await;
    let (_, outcome) = plan_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "interrupted");
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["result"]["code"], "cancelled");
    let session = f.session;
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 0);
    assert!(plan.items.is_empty());
    crate::runtime::plan_tools::remove_plan_test_gate(&gate);
}

#[tokio::test]
async fn plan_write_racing_cancellation_reports_actual_persistence() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let gate = plan_gate(f.session, 2);
    let slot = plan_slot(
        "task.plan.set",
        json!({"expected_revision": 0, "items": [{"title": "actually persisted"}]}),
    );
    let call = f.runtime.call(f.session, run, &step, &slot);
    let control = async {
        gate.entered.acquire().await.unwrap().forget();
        f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .unwrap()
            .owner
            .as_ref()
            .unwrap()
            .cancel
            .cancel();
        gate.release.add_permits(1);
    };
    let (result, ()) = tokio::join!(call, control);
    result.unwrap();
    let history = events(&f).await;
    let (_, outcome) = plan_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["effect"], "write");
    let session = f.session;
    let plan = f
        .runtime
        .db(move |store| store.plan(session))
        .await
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.items[0].title, "actually persisted");
    crate::runtime::plan_tools::remove_plan_test_gate(&gate);
}

#[tokio::test]
async fn generic_help_index_includes_the_leader_plan_tools() {
    let f = fixture(Vec::new(), plan_registry_settings()).await;
    let (run, step) = admission_owner(&f).await;
    let slot = plan_slot("help", json!({}));
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = plan_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "none");
    assert_eq!(result["result"]["index"], true);
    let tools = result["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    // This legacy call has no request snapshot. It adds the two plan tools,
    // user_question and skill_read to the built-in host tools.
    let builtins = f.runtime.backend.definitions();
    assert_eq!(names.len(), builtins.len() + 4);
    for tool in &builtins {
        assert!(names.contains(&wire_tool_name(tool["function"]["name"].as_str().unwrap())));
    }
    assert!(names.contains(&"git_diff"));
    assert!(names.contains(&"task_plan_get"));
    assert!(names.contains(&"task_plan_set"));
    assert!(names.contains(&"user_question"));
    assert!(names.contains(&"skill_read"));
}

#[tokio::test]
async fn named_plan_help_returns_the_exact_leader_schema() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let slot = plan_slot("help", json!({"names":["task_plan_get","task_plan_set"]}));
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = plan_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "none");
    let tools = result["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["function"]["name"], "task_plan_get");
    assert_eq!(tools[1]["function"]["name"], "task_plan_set");
    assert_eq!(
        tools[1]["function"]["parameters"]["required"],
        json!(["items", "description"])
    );
    assert_eq!(
        tools[1]["function"]["parameters"]["properties"]["items"]["maxItems"],
        500
    );
}

#[tokio::test]
async fn non_plan_tools_still_use_the_normal_toolhost_path() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let slot = plan_slot("file.list", json!({"path": "."}));
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = plan_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "completed");
    assert!(result["effect"].is_string());
    let intent = history
        .iter()
        .find(|event| {
            event.kind == "tool.intent" && event.payload["call_id"] == slot.call_id.to_string()
        })
        .unwrap();
    assert_eq!(intent.payload["plan"]["name"], "file.list");
    assert!(!history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["call_id"] == slot.call_id.to_string()
            && event.payload["effect"] == "write"
    }));
}
