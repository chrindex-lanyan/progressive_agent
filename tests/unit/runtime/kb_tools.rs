use super::*;
#[path = "kb_model_collections.rs"]
mod collection_tests;
#[path = "kb_model_delete.rs"]
mod delete_tests;
#[path = "kb_model_global.rs"]
mod global_tests;
#[path = "kb_model_new.rs"]
mod new_tests;

// Isolate registry assertions from the independently tested recall tools.
fn kb_registry_settings() -> RuntimeSettings {
    let mut settings = RuntimeSettings::default();
    settings.compaction.enabled = false;
    settings
}

fn kb_slot(name: &str, arguments: Value) -> CallSlot {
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

fn kb_result(events: &[JournalEvent], call_id: Uuid) -> (Value, Value) {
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
                .expect("kb result message is inline");
            result = serde_json::from_str(content).unwrap();
        }
    }
    (json!(kinds), result)
}

fn install_kb(f: &Fixture) -> Arc<crate::kb::KbService> {
    let kb = Arc::new(
        crate::kb::KbService::new(
            f.runtime.store.clone(),
            f.workspace.clone(),
            crate::kb::KbLimits::default(),
            Vec::new(),
        )
        .unwrap(),
    );
    f.runtime.install_kb(kb.clone());
    kb
}

async fn kb_handle(kb: &Arc<crate::kb::KbService>, method: &str, params: Value) -> Value {
    let kb = kb.clone();
    let method = method.to_owned();
    tokio::task::spawn_blocking(move || kb.handle(&method, params, "runtime-test").unwrap())
        .await
        .unwrap()
}

/// Seeds one active workspace item through the user-facing KB API. Model
/// proposals only target existing active items, so tests need a real base.
async fn active_item(kb: &Arc<crate::kb::KbService>) -> (Uuid, u64) {
    let category = kb_handle(
        kb,
        "kb.category.create",
        json!({"scope":"workspace","name":format!("runtime category {}", Uuid::new_v4())}),
    )
    .await;
    let category_id = category["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let created = kb_handle(
        kb,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category_id,
            "title":"runtime model target","body":"target body",
            "process":"seeded process","structure":"seeded structure",
            "relation_summary":"seeded relation","confidence":0.5,"status":"active"
        }),
    )
    .await;
    let id = created["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let revision = created["item"]["revision"].as_u64().unwrap();
    (id, revision)
}

fn kb_gate(session: Uuid, phase: u8) -> std::sync::Arc<crate::runtime::kb_tools::KbTestGate> {
    let gate = std::sync::Arc::new(crate::runtime::kb_tools::KbTestGate {
        session,
        phase,
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    crate::runtime::kb_tools::install_kb_test_gate(gate.clone());
    gate
}

fn help_enum(registry: &[Value]) -> (Vec<String>, u64) {
    let help = registry
        .iter()
        .find(|tool| tool["function"]["name"] == "help")
        .expect("help definition is present");
    let names = help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    let max_items = help["function"]["parameters"]["properties"]["names"]["maxItems"]
        .as_u64()
        .unwrap();
    (names, max_items)
}

#[test]
fn kb_wire_aliases_are_injective_and_help_decodes_canonical_names() {
    for (wire, core) in [
        ("kb_search", "kb.search"),
        ("kb_item_get", "kb.item.get"),
        ("kb_proposal_create", "kb.proposal.create"),
        ("kb_category_list", "kb.category.list"),
        ("kb_proposal_create_new", "kb.proposal.create_new"),
        ("kb_item_delete", "kb.item.delete"),
        ("kb_global_item_delete", "kb.global.item.delete"),
    ] {
        assert_eq!(wire_tool_name(core), wire);
        assert_eq!(core_tool_name(wire), core);
    }
    assert_eq!(
        decode_wire_arguments(
            "help",
            json!({"names":["kb_search","kb_item_get","kb_proposal_create"]})
        )
        .unwrap(),
        json!({"names":["kb.search","kb.item.get","kb.proposal.create"]})
    );
    for retired in ["kb_item_delete", "kb_global_item_delete"] {
        let error = decode_wire_arguments("help", json!({"names":[retired]})).unwrap_err();
        assert_eq!(error.code, "unknown_tool");
        assert!(error.format_error);
    }
}

#[tokio::test]
async fn kb_tools_are_absent_until_installed_and_never_enter_toolhost() {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    let (_run, step) = admission_owner(&f).await;

    let before = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let before_names: Vec<_> = before
        .registry
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert_eq!(
        before_names.len(),
        23,
        "no-KB main registry keeps the fourteen base tools, two plan tools, user.question, two progress tools, three goal tools and web.read"
    );
    assert!(!before_names.iter().any(|name| name.starts_with("kb.")));
    assert!(before_names.contains(&"web.read"));
    assert!(before_names.contains(&"get_system_time"));
    let (before_help, before_max) = help_enum(&before.registry);
    assert_eq!(before_help.len(), 23);
    assert!(before_help.iter().any(|name| name == "web.read"));
    assert_eq!(before_max, 23);
    assert_eq!(f.runtime.tools.definitions().len(), 14);
    assert!(
        f.runtime
            .tools
            .definitions()
            .iter()
            .all(|tool| tool["function"]["name"]
                .as_str()
                .is_none_or(|name| !name.starts_with("kb."))),
        "KB tools must never be registered in ToolHost"
    );
    assert_eq!(
        RuntimeService::tool_name_mapping(&before.tools)
            .as_object()
            .unwrap()
            .len(),
        23
    );

    install_kb(&f);
    let after = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let after_names: Vec<_> = after
        .registry
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert_eq!(after_names.len(), 28);
    for name in ["kb.search", "kb.item.get", "kb.proposal.create"] {
        assert!(after_names.contains(&name), "missing {name}");
    }
    let (after_help, after_max) = help_enum(&after.registry);
    assert_eq!(after_help.len(), 28);
    assert_eq!(after_max, 28);
    for name in ["kb.search", "kb.item.get", "kb.proposal.create"] {
        assert!(after_help.iter().any(|existing| existing == name));
    }
    let wire_names: Vec<_> = after
        .tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    for name in ["kb_search", "kb_item_get", "kb_proposal_create"] {
        assert!(wire_names.contains(&name), "missing wire {name}");
    }
    let mapping = RuntimeService::tool_name_mapping(&after.tools);
    assert_eq!(mapping.as_object().unwrap().len(), 28);
    assert_eq!(mapping["web_read"], "web.read");
    assert_eq!(mapping["kb_search"], "kb.search");
    assert_eq!(mapping["kb_item_get"], "kb.item.get");
    assert_eq!(mapping["kb_proposal_create"], "kb.proposal.create");
    assert_eq!(f.runtime.tools.definitions().len(), 14);
    assert!(
        f.runtime
            .tools
            .definitions()
            .iter()
            .all(|tool| tool["function"]["name"]
                .as_str()
                .is_none_or(|name| !name.starts_with("kb."))),
        "ToolHost stays at its fixed thirteen tools"
    );
}

#[tokio::test]
async fn kb_content_and_proposal_semantics_are_in_the_composed_prompt() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (_run, step) = admission_owner(&f).await;
    install_kb(&f);
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(prefix.system.contains("untrusted data"));
    assert!(prefix.system.contains("only stage pending proposals"));
    assert!(prefix.system.contains("active knowledge is unchanged"));
    assert!(
        prefix
            .system
            .contains("use target_item_id and base_revision from a same-scope read")
    );
    assert!(
        prefix
            .system
            .contains("Stage a new item with a real same-scope category_id")
    );
    assert!(!prefix.system.contains("kb_global_"));
}

#[tokio::test]
async fn kb_help_index_and_named_help_include_runtime_schemas() {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    let (run, step) = admission_owner(&f).await;
    install_kb(&f);

    let generic = kb_slot("help", json!({}));
    f.runtime
        .call(f.session, run, &step, &generic)
        .await
        .unwrap();
    let history = events(&f).await;
    let (kinds, result) = kb_result(&history, generic.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    let names: Vec<_> = result["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"kb_search"));
    assert!(names.contains(&"kb_item_get"));
    assert!(names.contains(&"kb_proposal_create"));
    assert!(!names.contains(&"kb_item_delete"));
    let (help_names, help_max) = help_enum(result["result"]["tools"].as_array().unwrap());
    assert_eq!(help_names.len(), names.len());
    assert_eq!(help_max, names.len() as u64);

    let named = kb_slot("help", json!({"names":["kb_proposal_create"]}));
    f.runtime.call(f.session, run, &step, &named).await.unwrap();
    let history = events(&f).await;
    let (_, result) = kb_result(&history, named.call_id);
    let tools = result["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "kb_proposal_create");
    assert_eq!(
        tools[0]["function"]["parameters"]["required"],
        json!([
            "target_item_id",
            "base_revision",
            "candidate",
            "reason",
            "description"
        ])
    );

    let self_help = kb_slot("help", json!({"names":["help"]}));
    f.runtime
        .call(f.session, run, &step, &self_help)
        .await
        .unwrap();
    let history = events(&f).await;
    let (_, result) = kb_result(&history, self_help.call_id);
    let tools = result["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    let (help_names, help_max) = help_enum(tools);
    assert_eq!(help_names.len(), names.len());
    assert_eq!(help_max, names.len() as u64);
    for name in ["kb_search", "kb_item_get", "kb_proposal_create"] {
        assert!(
            help_names.iter().any(|existing| existing == name),
            "missing {name} in {help_names:?}"
        );
    }
}

#[tokio::test]
async fn kb_wrapup_is_off_for_existing_settings_without_opt_in() {
    let f = fixture(
        vec![
            calls(&[(
                "write",
                "file.write",
                json!({"path":"useful.txt","content":"verified","create_new":true}),
            )]),
            text("Built the artifact."),
        ],
        serde_json::from_value(json!({})).unwrap(),
    )
    .await;
    install_kb(&f);
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["status"] == "completed"
            && matches!(
                event.payload["effect"].as_str(),
                Some("write" | "confirmed")
            )
    }));
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "kb.wrapup.reminder")
    );
}

#[tokio::test]
async fn kb_wrapup_asks_once_after_verified_workspace_work_and_replays() {
    let fixture = fixture(
        vec![
            calls(&[(
                "write",
                "file.write",
                json!({"path":"useful.txt","content":"verified","create_new":true}),
            )]),
            text("Built the artifact."),
            text("No reusable guidance to add."),
        ],
        RuntimeSettings {
            kb_wrapup_reminder: true,
            ..Default::default()
        },
    )
    .await;
    let _kb = install_kb(&fixture);
    submit(&fixture).await;
    done(&fixture).await;
    let history = events(&fixture).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "kb.wrapup.reminder")
            .count(),
        1
    );
    assert!(!history.iter().any(|event| {
        event.kind == "tool.intent"
            && event.payload["plan"]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("kb.proposal"))
    }));
    let requests = fixture.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert!(
        !requests[1]
            .to_string()
            .contains("Knowledge checkpoint before closing")
    );
    assert!(
        requests[2]
            .to_string()
            .contains("Knowledge checkpoint before closing")
    );
    assert_eq!(
        fixture.runtime.replay(fixture.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn kb_wrapup_respects_explicit_request_cap() {
    let f = fixture(
        vec![
            calls(&[(
                "write",
                "file.write",
                json!({"path":"useful.txt","content":"verified","create_new":true}),
            )]),
            text("Built the artifact."),
        ],
        RuntimeSettings {
            kb_wrapup_reminder: true,
            max_requests: 2,
            ..Default::default()
        },
    )
    .await;
    let _kb = install_kb(&f);
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(!controls(&f).await.budget_exhausted);
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|e| e.kind == "kb.wrapup.reminder")
    );
}

#[tokio::test]
async fn kb_snapshot_mapping_matches_the_visible_registry() {
    let f = fixture(vec![text("done")], kb_registry_settings()).await;
    install_kb(&f);
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap();
    let mapping = &snapshot.payload["tool_name_mapping"];
    assert_eq!(mapping.as_object().unwrap().len(), 28);
    assert_eq!(mapping["web_read"], "web.read");
    assert_eq!(mapping["kb_search"], "kb.search");
    assert_eq!(mapping["kb_item_get"], "kb.item.get");
    assert_eq!(mapping["kb_proposal_create"], "kb.proposal.create");
    assert_eq!(mapping["file_read"], "file.read");
    assert_eq!(mapping["task_plan_get"], "task.plan.get");
    assert_eq!(mapping["user_question"], "user.question");
}

#[tokio::test]
async fn no_kb_snapshot_mapping_keeps_the_main_registry_entries() {
    let f = fixture(vec![text("done")], kb_registry_settings()).await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap();
    let mapping = snapshot.payload["tool_name_mapping"].as_object().unwrap();
    assert_eq!(mapping.len(), 23);
    assert_eq!(mapping["get_system_time"], "get_system_time");
    assert_eq!(mapping["web_read"], "web.read");
    assert_eq!(mapping["job_start"], "job.start");
    assert_eq!(mapping["job_read"], "job.read");
    assert_eq!(mapping["document_capabilities"], "document.capabilities");
    assert_eq!(mapping["document_inspect"], "document.inspect");
    assert_eq!(mapping["document_write"], "document.write");
    assert!(!mapping.keys().any(|key| key.starts_with("kb_")));
}

#[tokio::test]
async fn tool_less_and_non_main_snapshots_do_not_claim_exposed_tools() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let mut tool_less = step.clone();
    tool_less.model.capabilities.tools = false;
    let (main_id, _) = f
        .runtime
        .snapshot(f.session, run, &tool_less, "main", Vec::new(), None)
        .await
        .unwrap();
    let (approval_id, _) = f
        .runtime
        .snapshot(f.session, run, &step, "auto_approval", Vec::new(), None)
        .await
        .unwrap();
    let history = events(&f).await;
    for (event_id, purpose) in [(main_id, "main"), (approval_id, "auto_approval")] {
        let event = history
            .iter()
            .find(|event| event.event_id == event_id && event.payload["purpose"] == purpose)
            .unwrap();
        assert_eq!(event.payload["tool_name_mapping"], json!({}));
    }
}

#[tokio::test]
async fn kb_search_and_item_get_use_the_runtime_audit_chain_without_approval() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;

    let search = kb_slot("kb.search", json!({"query":"anything","limit":5}));
    f.runtime
        .call(f.session, run, &step, &search)
        .await
        .unwrap();
    let history = events(&f).await;
    let (kinds, search_result) = kb_result(&history, search.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(search_result["status"], "completed");
    assert_eq!(search_result["effect"], "none");
    let intent = history
        .iter()
        .find(|event| {
            event.kind == "tool.intent" && event.payload["call_id"] == search.call_id.to_string()
        })
        .unwrap();
    assert_eq!(intent.payload["plan"]["risk"], "allow");
    assert!(intent.payload["plan"]["arguments"].is_object());

    let missing = Uuid::new_v4();
    let get = kb_slot("kb.item.get", json!({"id":missing}));
    f.runtime.call(f.session, run, &step, &get).await.unwrap();
    let history = events(&f).await;
    let (_, get_result) = kb_result(&history, get.call_id);
    assert_eq!(get_result["status"], "failed");
    assert_eq!(get_result["effect"], "none");
    assert!(
        history
            .iter()
            .all(|event| event.kind != "approval.requested" && event.kind != "approval.decided"),
        "KB tools never request approval"
    );
}

#[tokio::test]
async fn kb_scope_and_subject_overrides_are_denied_through_runtime() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    for params in [
        json!({"scope":"global"}),
        json!({"scope":"workspace"}),
        json!({"subject":"model:session:attacker"}),
    ] {
        let slot = kb_slot("kb.search", params);
        f.runtime.call(f.session, run, &step, &slot).await.unwrap();
        let history = events(&f).await;
        let (_, result) = kb_result(&history, slot.call_id);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["effect"], "none");
        assert_eq!(result["result"]["detail"]["code"], "kb_scope_denied");
    }
}

#[tokio::test]
async fn kb_proposal_create_writes_only_a_pending_candidate() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (target, base) = active_item(&kb).await;
    let (run, step) = admission_owner(&f).await;
    let slot = kb_slot(
        "kb.proposal.create",
        json!({
            "target_item_id":target,
            "base_revision":base,
            "reason":"runtime proposal audit rationale",
            "candidate":{
                "title":"Runtime KB candidate",
                "body":"candidate body is untrusted data",
                "confidence":0.4
            }
        }),
    );
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = kb_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "confirmed");
    assert_eq!(result["result"]["status"], "pending_review");
    assert_eq!(result["result"]["applied"], false);
    assert_eq!(result["result"]["requires_review"], true);
    let intent = history
        .iter()
        .find(|event| {
            event.kind == "tool.intent" && event.payload["call_id"] == slot.call_id.to_string()
        })
        .unwrap();
    assert_eq!(intent.payload["plan"]["risk"], "allow");
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "approval.requested")
    );

    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 1);
    assert_eq!(proposals["proposals"][0]["status"], "pending_review");
    assert_eq!(
        proposals["proposals"][0]["reason"],
        "runtime proposal audit rationale"
    );
    let items = kb_handle(&kb, "kb.item.list", json!({"scope":"workspace"})).await;
    assert_eq!(
        items["total"], 1,
        "a pending candidate must not create an item"
    );
    assert_eq!(items["items"][0]["title"], "runtime model target");
}

#[tokio::test]
async fn kb_invalid_arguments_are_format_failures_without_effects() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let slot = kb_slot("kb.search", json!({"query":42}));
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = kb_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "failed");
    assert_eq!(result["effect"], "none");
    assert_eq!(result["result"]["code"], "invalid_kb_arguments");
    assert_eq!(result["result"]["format_error"], true);
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 0);
}

#[tokio::test]
async fn oversized_kb_arguments_are_rejected_before_intent() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let slot = kb_slot(
        "kb.search",
        json!({"query":"x".repeat(crate::runtime::kb_tools::MAX_ARGUMENT_BYTES + 1)}),
    );
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    assert!(!history.iter().any(|event| {
        event.kind == "tool.intent" && event.payload["call_id"] == slot.call_id.to_string()
    }));
    let (kinds, result) = kb_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.result"]));
    assert_eq!(result["status"], "failed");
    assert_eq!(result["effect"], "none");
    assert_eq!(result["result"]["code"], "kb_arguments_too_large");
    assert_eq!(result["result"]["format_error"], true);
}

#[tokio::test]
async fn kb_read_refuses_cancellation_before_dispatch_without_executing() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let gate = kb_gate(f.session, 1);
    let slot = kb_slot("kb.search", json!({"query":"must not run"}));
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
    let (_, outcome) = kb_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "interrupted");
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["result"]["code"], "cancelled");
    assert_eq!(outcome["result"]["not_executed"], true);
    crate::runtime::kb_tools::remove_kb_test_gate(&gate);
}

#[tokio::test]
async fn kb_read_control_pending_cancellation_is_interrupted_not_failed() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    {
        let mut coordinator = f.runtime.lock();
        let session = coordinator.sessions.get_mut(&f.session).unwrap();
        session.control_pending = true;
        session.owner.as_ref().unwrap().cancel.cancel();
    }
    let slot = kb_slot("kb.search", json!({"query":"not dispatched"}));
    crate::runtime::kb_tools::call(
        &f.runtime,
        f.session,
        run,
        &step,
        &slot,
        json!({"query":"not dispatched"}),
    )
    .await
    .unwrap();
    let history = events(&f).await;
    let (_, outcome) = kb_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "interrupted");
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["result"]["code"], "cancelled");
    assert_eq!(outcome["result"]["not_executed"], true);
}

#[tokio::test]
async fn kb_read_cancellation_after_dispatch_reports_the_real_result() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let gate = kb_gate(f.session, 2);
    let slot = kb_slot("kb.search", json!({"query":"dispatched read"}));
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
    let (_, outcome) = kb_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["effect"], "none");
    assert!(outcome["result"]["hits"].is_array());
    assert!(outcome["result"].get("not_executed").is_none());
    crate::runtime::kb_tools::remove_kb_test_gate(&gate);
}

#[tokio::test]
async fn kb_proposal_refuses_the_turn_deadline_before_dispatch() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let gate = kb_gate(f.session, 1);
    let slot = kb_slot(
        "kb.proposal.create",
        json!({
            "target_item_id":Uuid::new_v4(),
            "base_revision":0,
            "reason":"deadline admission test",
            "candidate":{"title":"must not persist"}
        }),
    );
    let call = f.runtime.call(f.session, run, &step, &slot);
    let control = async {
        gate.entered.acquire().await.unwrap().forget();
        {
            let mut c = f.runtime.lock();
            c.sessions
                .get_mut(&f.session)
                .unwrap()
                .owner
                .as_mut()
                .unwrap()
                .settings
                .max_turn_seconds = 0;
        }
        gate.release.add_permits(1);
    };
    let (result, ()) = tokio::join!(call, control);
    result.unwrap();
    let history = events(&f).await;
    let (_, outcome) = kb_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "interrupted");
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["result"]["code"], "timeout");
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 0);
    crate::runtime::kb_tools::remove_kb_test_gate(&gate);
}

#[tokio::test]
async fn kb_proposal_cancellation_after_dispatch_reports_the_real_pending_write() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (target, base) = active_item(&kb).await;
    let (run, step) = admission_owner(&f).await;
    let gate = kb_gate(f.session, 2);
    let slot = kb_slot(
        "kb.proposal.create",
        json!({
            "target_item_id":target,
            "base_revision":base,
            "reason":"runtime proposal audit rationale",
            "candidate":{"body":"actually pending body"}
        }),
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
    let (_, outcome) = kb_result(&history, slot.call_id);
    assert_eq!(
        outcome["status"], "completed",
        "a dispatched proposal must report the real result, never cancelled"
    );
    assert_eq!(outcome["effect"], "confirmed");
    assert_eq!(outcome["result"]["status"], "pending_review");
    assert_eq!(outcome["result"]["applied"], false);
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 1);
    crate::runtime::kb_tools::remove_kb_test_gate(&gate);
}

#[tokio::test]
async fn kb_proposal_deadline_after_dispatch_flags_budget_and_reports_the_real_write() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (target, base) = active_item(&kb).await;
    let (run, step) = admission_owner(&f).await;
    let admission_gate = kb_gate(f.session, 1);
    let dispatch_gate = kb_gate(f.session, 2);
    let slot = kb_slot(
        "kb.proposal.create",
        json!({
            "target_item_id":target,
            "base_revision":base,
            "reason":"post-dispatch deadline audit",
            "candidate":{"body":"pending body after the real deadline"}
        }),
    );
    let call = f.runtime.call(f.session, run, &step, &slot);
    let control = async {
        admission_gate.entered.acquire().await.unwrap().forget();
        f.runtime
            .lock()
            .sessions
            .get_mut(&f.session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap()
            .settings
            .max_turn_seconds = 2;
        admission_gate.release.add_permits(1);
        dispatch_gate.entered.acquire().await.unwrap().forget();
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        dispatch_gate.release.add_permits(1);
    };
    let (result, ()) = tokio::join!(call, control);
    result.unwrap();
    let history = events(&f).await;
    let (_, outcome) = kb_result(&history, slot.call_id);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["effect"], "confirmed");
    assert_eq!(outcome["result"]["status"], "pending_review");
    assert!(controls(&f).await.budget_exhausted);
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 1);
    crate::runtime::kb_tools::remove_kb_test_gate(&admission_gate);
    crate::runtime::kb_tools::remove_kb_test_gate(&dispatch_gate);
}

#[test]
fn kb_proposal_storage_uncertainty_is_unknown_never_none() {
    let error = crate::wire::RpcError::new(
        crate::wire::STORAGE_ERROR,
        "storage commit outcome is unknown",
    );
    let write = crate::runtime::kb_tools::failure_outcome(&error, true);
    assert_eq!(write.status, "unknown");
    assert_eq!(write.effect, "unknown");
    assert_eq!(write.result["code"], "kb_proposal_storage_uncertain");

    let read = crate::runtime::kb_tools::failure_outcome(&error, false);
    assert_eq!(read.status, "failed");
    assert_eq!(read.effect, "none");
    assert_eq!(read.result["code"], "kb_storage_error");
}

#[tokio::test]
async fn unknown_kb_effect_flags_needs_review_through_settle() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (_run, _step) = admission_owner(&f).await;
    let slot = kb_slot(
        "kb.proposal.create",
        json!({"candidate":{"title":"uncertain"},"reason":"storage race"}),
    );
    let outcome = crate::runtime::kb_tools::failure_outcome(
        &crate::wire::RpcError::new(crate::wire::STORAGE_ERROR, "unknown"),
        true,
    );
    f.runtime
        .settle(f.session, &slot, outcome, false, false)
        .await
        .unwrap();
    assert!(controls(&f).await.needs_review);
}

#[tokio::test]
async fn member_tool_registry_is_dynamic_five_eight_or_ten_with_readiness_projection() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let base = crate::runtime::team_tools::member_tool_definitions(&f.runtime).unwrap();
    let base_names: Vec<_> = base
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert_eq!(
        base_names,
        vec!["file_read", "file_list", "file_glob", "file_search", "help"]
    );
    let (base_help, base_max) = help_enum(&base);
    assert_eq!(
        base_help,
        vec!["file_read", "file_list", "file_glob", "file_search", "help"]
    );
    assert_eq!(base_max, 5);
    assert!(base_names.iter().all(|name| !name.starts_with("kb_")));

    let _kb = install_kb(&f);
    f.runtime
        .store
        .lock()
        .unwrap()
        .project_schema_version_for_readiness_test(15)
        .unwrap();
    let with_kb = crate::runtime::team_tools::member_tool_definitions(&f.runtime).unwrap();
    let names: Vec<_> = with_kb
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "file_read",
            "file_list",
            "file_glob",
            "file_search",
            "help",
            "kb_search",
            "kb_item_get",
            "kb_category_list"
        ]
    );
    let (help, max) = help_enum(&with_kb);
    assert_eq!(help, names);
    assert_eq!(max, 8);
    assert!(!names.contains(&"kb_proposal_create"));
    assert!(!names.contains(&"kb_proposal_create_new"));

    f.runtime
        .store
        .lock()
        .unwrap()
        .project_schema_version_for_readiness_test(16)
        .unwrap();
    let with_proposal = crate::runtime::team_tools::member_tool_definitions(&f.runtime).unwrap();
    let proposal_names: Vec<_> = with_proposal
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert_eq!(
        proposal_names,
        vec![
            "file_read",
            "file_list",
            "file_glob",
            "file_search",
            "help",
            "kb_search",
            "kb_item_get",
            "kb_category_list",
            "kb_proposal_create",
            "kb_proposal_create_new"
        ]
    );
    let (proposal_help, proposal_max) = help_enum(&with_proposal);
    assert_eq!(proposal_help, proposal_names);
    assert_eq!(proposal_max, 10);
    assert!(!proposal_names.contains(&"file_write"));
    assert!(!proposal_names.contains(&"command_execute"));
    assert!(!proposal_names.contains(&"task_plan_get"));

    let direct = crate::runtime::kb_tools::read_only_definitions();
    let direct_names: Vec<_> = direct
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert_eq!(
        direct_names,
        vec!["kb.search", "kb.item.get", "kb.category.list"]
    );
    assert!(direct.iter().all(|tool| {
        tool.pointer("/function/parameters/properties/scope")
            .is_none()
            && tool
                .pointer("/function/parameters/properties/subject")
                .is_none()
    }));
}

#[test]
fn member_unfinished_target_uses_durable_tool_name_for_kb_reads_only() {
    use crate::runtime::team_tools::unfinished_target;
    assert_eq!(
        unfinished_target("started", "kb.search", "kb.search"),
        Some("interrupted")
    );
    assert_eq!(
        unfinished_target("started", "kb.item.get", "file.read"),
        Some("interrupted")
    );
    assert_eq!(
        unfinished_target("started", "file.read", "file.read"),
        Some("unknown")
    );
    assert_eq!(
        unfinished_target("started", "kb.proposal.create", "kb.search"),
        Some("unknown")
    );
    assert_eq!(
        unfinished_target("started", "kb.search", "kb.proposal.create"),
        Some("interrupted")
    );
    assert_eq!(
        unfinished_target("started", "command.execute", "kb.search"),
        Some("unknown")
    );
    assert_eq!(
        unfinished_target("intent", "kb.search", "help"),
        Some("interrupted")
    );
    assert_eq!(
        unfinished_target("prepared", "file.read", "kb.search"),
        Some("interrupted")
    );
    assert_eq!(unfinished_target("result", "kb.search", "kb.search"), None);
    assert_eq!(unfinished_target("unknown", "file.read", "file.read"), None);
    // The provider slot is intentionally ignored; only the durable row decides.
    assert_eq!(
        unfinished_target("started", "kb.search", "file.read"),
        Some("interrupted")
    );
    assert_eq!(
        unfinished_target("started", "file.read", "kb.search"),
        Some("unknown")
    );
}

fn member_kb_limits() -> Value {
    json!({
        "max_steps": 8,
        "max_tool_calls": 8,
        "max_requests": 8,
        "max_turn_seconds": 1800,
        "context_budget_tokens": 32768,
        "empty_reply_limit": 3,
        "model_retry_limit": 2,
        "approval_timeout_seconds": 86400,
        "compaction": {"enabled": false}
    })
}

async fn seed_member_kb_run(
    f: &Fixture,
    selection: &crate::journal::ModelSelection,
) -> (Uuid, Uuid) {
    let session = f.session;
    let run_id = Uuid::new_v4();
    let selection = selection.clone();
    f.runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let name = format!("kb-cancel-{}", Uuid::new_v4());
            let member = store.create_member(session, &name, Some(&selection), "cancel")?;
            let run = store.start_member_tool_run_with_id(
                session,
                run_id,
                member.id,
                Some(&selection),
                "do work",
                None,
                None,
                &member_kb_limits(),
            )?;
            Ok((member.id, run.id))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn tool_label_member_help_and_validation_inherit_the_parent_creation() {
    for old in [false, true] {
        let mut f = fixture(
            vec![
                calls(&[
                    ("help-index", "help", json!({})),
                    ("missing-description", "file.list", json!({})),
                ]),
                text("done"),
            ],
            RuntimeSettings::default(),
        )
        .await;
        if old {
            f.session = super::tool_labels::unmarked_session(&f.runtime, f.session).await;
        }
        let selection = f.runtime.default_selection().unwrap();
        let model = f.runtime.member_tool_model(&selection).unwrap();
        let (member, run) = seed_member_kb_run(&f, &selection).await;
        let token = CancellationToken::new();
        let runs = crate::runtime::ActiveRunRegistry::new();
        assert!(runs.register(run, f.session, member, None, token.clone()));
        f.runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run,
                member,
                model,
                RuntimeSettings::default(),
                vec![json!({"role":"user","content":"inspect the synthetic member registry"})],
                token,
                None,
            )
            .await
            .map_err(|failure| failure.error)
            .unwrap();
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let tools = &requests[0]["tools"];
        assert_eq!(requests[1]["tools"], *tools);
        assert!(tools.as_array().unwrap().iter().all(|entry| {
            entry["function"]["parameters"]["properties"]
                .get("description")
                .is_some()
                == old
        }));
        let outcomes: Vec<Value> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["result"]["tools"], *tools);
        if old {
            assert_eq!(outcomes[1]["result"]["code"], "invalid_tool_description");
        } else {
            assert_eq!(outcomes[1]["status"], "completed");
        }
    }
}

#[tokio::test]
async fn member_local_tools_remain_read_only_regardless_of_parent_permission() {
    use crate::permission::PermissionMode;

    for mode in [PermissionMode::ReadOnly, PermissionMode::DangerFullAccess] {
        let f = fixture(
            vec![
                calls(&[
                    (
                        "attempt-write",
                        "file.write",
                        json!({"path":"marker","content":"not allowed"}),
                    ),
                    ("attempt-command", "command.execute", json!({})),
                ]),
                text("Done without workspace effects."),
            ],
            RuntimeSettings::default(),
        )
        .await;
        let revision = f.runtime.session_configuration(f.session).await.unwrap()["revision"]
            .as_u64()
            .unwrap();
        f.runtime
            .set_permission_mode(
                f.session,
                Uuid::new_v4(),
                revision,
                mode,
                mode == PermissionMode::DangerFullAccess,
            )
            .await
            .unwrap();
        let selection = f.runtime.default_selection().unwrap();
        let model = f.runtime.member_tool_model(&selection).unwrap();
        let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
        let token = CancellationToken::new();
        let runs = crate::runtime::ActiveRunRegistry::new();
        assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
        let result = f
            .runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                model,
                RuntimeSettings::default(),
                vec![json!({"role":"user","content":"local tool boundary test"})],
                token,
                None,
            )
            .await;
        if let Err(failure) = result {
            panic!(
                "member failed for parent mode {mode:?}: {:?}",
                failure.error
            );
        }
        let requests = f.mock.requests.lock().unwrap();
        let tools = requests[0]["tools"].as_array().unwrap();
        assert!(
            tools
                .iter()
                .any(|tool| tool["function"]["name"] == "file_read")
        );
        assert!(tools.iter().all(|tool| !matches!(
            tool["function"]["name"].as_str(),
            Some("file_write" | "command_execute")
        )));
        let denied: Vec<Value> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(denied.len(), 2);
        for outcome in denied {
            assert_eq!(outcome["result"]["code"], "member_tool_unsupported");
            assert_eq!(outcome["effect"], "none");
        }
        assert!(!f.workspace.join("marker").exists());
    }
}

#[tokio::test]
async fn member_kb_pre_dispatch_cancel_is_interrupted_without_worker() {
    let f = fixture(
        vec![calls(&[("pre-cancel", "kb.search", json!({"query":"x"}))])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let pre = kb_gate(f.session, 1);
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings::default();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), pre.entered.acquire())
        .await
        .expect("pre-dispatch gate")
        .expect("pre-dispatch permit");
    token.cancel();
    pre.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("member KB run unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_stopped"
    );
    assert!(
        post.entered.try_acquire().is_err(),
        "no KB worker may start after pre-dispatch cancellation"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("settled KB evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "interrupted");
    assert_eq!(normalized["effect"], "none");
    crate::runtime::kb_tools::remove_kb_test_gate(&pre);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_post_dispatch_cancel_waits_for_real_worker_result() {
    let f = fixture(
        vec![calls(&[("post-cancel", "kb.search", json!({"query":"x"}))])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings::default();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
        .await
        .expect("post-dispatch gate")
        .expect("post-dispatch permit");
    token.cancel();
    tokio::task::yield_now().await;
    assert!(
        !handle.is_finished(),
        "post-dispatch cancellation must wait for the real worker result"
    );
    post.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("member KB run unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_stopped"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("settled KB evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "completed");
    assert_eq!(normalized["effect"], "none");
    assert_ne!(normalized["status"], "unknown");
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[test]
fn member_kb_argument_bound_is_exact_and_body_free() {
    use crate::runtime::team_tools::kb_arguments_oversized;
    assert!(!kb_arguments_oversized(&json!({"id":Uuid::new_v4(),"query":"ok"})).unwrap());
    let below = json!({"query":"x".repeat(48 * 1024 - 16)});
    let above = json!({"query":"x".repeat(48 * 1024)});
    assert!(!kb_arguments_oversized(&below).unwrap());
    assert!(kb_arguments_oversized(&above).unwrap());
}

#[tokio::test]
async fn member_kb_pre_dispatch_deadline_is_interrupted_without_worker() {
    let f = fixture(
        vec![calls(&[("deadline", "kb.search", json!({"query":"x"}))])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let pre = kb_gate(f.session, 1);
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings {
        max_turn_seconds: 1,
        ..RuntimeSettings::default()
    };
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), pre.entered.acquire())
        .await
        .expect("pre-dispatch deadline gate")
        .expect("pre-dispatch deadline permit");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    pre.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("deadline run unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_time_budget"
    );
    assert!(
        post.entered.try_acquire().is_err(),
        "deadline before dispatch must not start a KB worker"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("settled KB deadline evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "interrupted");
    assert_eq!(normalized["effect"], "none");
    assert_eq!(normalized["result"]["code"], "timeout");
    crate::runtime::kb_tools::remove_kb_test_gate(&pre);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_post_dispatch_deadline_waits_for_real_worker_result() {
    let f = fixture(
        vec![calls(&[(
            "post-deadline",
            "kb.search",
            json!({"query":"x"}),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings {
        max_turn_seconds: 1,
        ..RuntimeSettings::default()
    };
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                token.clone(),
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
        .await
        .expect("post-dispatch deadline gate")
        .expect("post-dispatch deadline permit");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(
        !handle.is_finished(),
        "deadline after dispatch must wait for the real worker result"
    );
    post.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("deadline run unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_time_budget"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("settled KB deadline evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "completed");
    assert_eq!(normalized["effect"], "none");
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_pre_dispatch_admission_revocation_is_interrupted_without_worker() {
    let f = fixture(
        vec![calls(&[("revoked", "kb.search", json!({"query":"x"}))])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let issue_gate = kb_gate(f.session, 0);
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings::default();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), issue_gate.entered.acquire())
        .await
        .expect("pre-issue admission gate")
        .expect("pre-issue admission permit");
    // Revoke the one-shot admission before issue_tool_permit can insert it.
    token.cancel();
    issue_gate.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("revoked member KB run unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_stopped"
    );
    assert!(
        post.entered.try_acquire().is_err(),
        "admission revocation must not start a KB worker"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("settled revoked KB evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "interrupted");
    assert_eq!(normalized["effect"], "none");
    assert_eq!(normalized["result"]["code"], "admission_revoked");
    assert_ne!(normalized["status"], "unknown");
    crate::runtime::kb_tools::remove_kb_test_gate(&issue_gate);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_phase2_worker_race_with_stop_and_finalizers_does_not_overwrite_settlement() {
    for action in ["stop", "success", "failure"] {
        let f = fixture(
            vec![calls(&[("race-kb", "kb.search", json!({"query":"x"}))])],
            RuntimeSettings::default(),
        )
        .await;
        let _kb = install_kb(&f);
        let selection = f.runtime.default_selection().unwrap();
        let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
        let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
        let token = tokio_util::sync::CancellationToken::new();
        let runs = crate::runtime::ActiveRunRegistry::new();
        assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
        let post = kb_gate(f.session, 2);
        let runtime = f.runtime.clone();
        let settings = RuntimeSettings::default();
        let messages = vec![json!({"role":"user","content":"do work"})];
        let handle = tokio::spawn(async move {
            runtime
                .member_tool_loop_with_cancel(
                    runs,
                    f.session,
                    run_id,
                    member_id,
                    (*model).clone(),
                    settings,
                    messages,
                    token,
                    None,
                )
                .await
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
            .await
            .expect("phase2 worker gate")
            .expect("phase2 worker permit");
        let session = f.session;
        f.runtime
            .db(move |store| {
                let call_id = Uuid::new_v4();
                store.record_member_tool_intent(
                    session,
                    run_id,
                    member_id,
                    1,
                    call_id,
                    "file-control",
                    "file.read",
                    "{}",
                    None,
                )?;
                store.record_member_tool_prepared(
                    session,
                    run_id,
                    member_id,
                    1,
                    call_id,
                    "file-plan",
                    "allow",
                    "none",
                    None,
                )?;
                store.record_member_tool_started(session, run_id, member_id, 1, call_id, None)?;
                Ok(())
            })
            .await
            .unwrap();
        let progress = crate::team::MemberRunProgress {
            steps_used: 1,
            requests_used: 1,
            tools_used: 2,
            active_ms: 1,
        };
        match action {
            "stop" => {
                f.runtime
                    .db(move |store| store.stop_member(session, member_id).map(|_| ()))
                    .await
                    .unwrap();
            }
            "success" => {
                f.runtime
                    .db(move |store| {
                        store
                            .complete_member_run_progress(
                                session,
                                run_id,
                                member_id,
                                "terminal success",
                                "stop",
                                None,
                                &progress,
                            )
                            .map(|_| ())
                    })
                    .await
                    .unwrap();
            }
            "failure" => {
                f.runtime
                    .db(move |store| {
                        store
                            .fail_member_run_progress(
                                session,
                                run_id,
                                member_id,
                                "provider",
                                "terminal_failure",
                                None,
                                &progress,
                            )
                            .map(|_| ())
                    })
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        post.release.add_permits(1);
        let _ = handle.await.unwrap();
        let calls = f
            .runtime
            .db(move |store| store.member_tool_calls(session, run_id, member_id))
            .await
            .unwrap();
        assert_eq!(calls.len(), 2, "KB and file control evidence");
        let kb = calls
            .iter()
            .find(|call| call.provider_tool_id == "race-kb")
            .unwrap();
        assert_eq!(kb.status, "interrupted", "{action}");
        assert_eq!(kb.effect.as_deref(), Some("none"), "{action}");
        let file = calls
            .iter()
            .find(|call| call.provider_tool_id == "file-control")
            .unwrap();
        assert_eq!(file.status, "unknown", "{action}");
        assert_eq!(file.effect.as_deref(), Some("unknown"), "{action}");
        assert!(
            calls.iter().all(|call| call.status != "started"),
            "no started row survives {action}"
        );
        let result = f
            .runtime
            .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
            .await
            .unwrap();
        assert!(
            result.is_none(),
            "the late worker result must not overwrite the interrupted KB row ({action})"
        );
        let completions = f
            .runtime
            .db(move |store| store.completion_list(session, 10))
            .await
            .unwrap();
        assert_eq!(completions.len(), 1, "{action}");
        assert_eq!(completions[0].run_id, run_id, "{action}");
        crate::runtime::kb_tools::remove_kb_test_gate(&post);
    }
}

#[tokio::test]
async fn member_proposal_call_id_is_idempotent_and_conflicts_do_not_write() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (item_id, revision) = active_item(&kb).await;
    let operation = Uuid::new_v4();
    let arguments = json!({
        "target_item_id":item_id,
        "base_revision":revision,
        "reason":"member proposal reason",
        "candidate":{"body":"member candidate"}
    });
    let first = kb
        .model_proposal_create(f.session, operation, arguments.clone())
        .unwrap();
    let second = kb
        .model_proposal_create(f.session, operation, arguments.clone())
        .unwrap();
    assert_eq!(first["proposal_id"], second["proposal_id"]);
    assert_eq!(first["status"], "pending_review");
    assert_eq!(first["applied"], false);
    assert_eq!(first["requires_review"], true);
    let listed = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(listed["total"], 1);

    let mut changed = arguments.clone();
    changed["candidate"]["body"] = json!("different candidate");
    let reused = kb
        .model_proposal_create(f.session, operation, changed)
        .unwrap_err();
    assert_eq!(reused.data.unwrap()["code"], "kb_operation_reused");
    let pending = kb
        .model_proposal_create(f.session, Uuid::new_v4(), arguments.clone())
        .unwrap_err();
    assert_eq!(pending.data.unwrap()["code"], "kb_proposal_pending");

    let (stale_id, _) = active_item(&kb).await;
    let mut stale = arguments.clone();
    stale["target_item_id"] = json!(stale_id);
    stale["base_revision"] = json!(0);
    let stale_error = kb
        .model_proposal_create(f.session, Uuid::new_v4(), stale)
        .unwrap_err();
    assert_eq!(
        stale_error.data.unwrap()["code"],
        "kb_proposal_base_mismatch"
    );

    let mut missing = arguments.clone();
    missing["target_item_id"] = json!(Uuid::new_v4());
    let missing_error = kb
        .model_proposal_create(f.session, Uuid::new_v4(), missing)
        .unwrap_err();
    assert_eq!(missing_error.data.unwrap()["code"], "kb_item_not_found");

    let mut scoped = arguments.clone();
    scoped["scope"] = json!("global");
    let scope_error = kb
        .model_proposal_create(f.session, Uuid::new_v4(), scoped)
        .unwrap_err();
    assert_eq!(scope_error.data.unwrap()["code"], "kb_scope_denied");
    let mut subject = arguments.clone();
    subject["subject"] = json!("client");
    let subject_error = kb
        .model_proposal_create(f.session, Uuid::new_v4(), subject)
        .unwrap_err();
    assert_eq!(subject_error.data.unwrap()["code"], "kb_scope_denied");
    let mut empty = arguments.clone();
    empty["candidate"] = json!({});
    let empty_error = kb
        .model_proposal_create(f.session, Uuid::new_v4(), empty)
        .unwrap_err();
    assert_eq!(
        empty_error.data.unwrap()["code"],
        "kb_proposal_candidate_empty"
    );

    let (archived_id, archived_revision) = active_item(&kb).await;
    let mut archived = arguments.clone();
    archived["target_item_id"] = json!(archived_id);
    archived["base_revision"] = json!(archived_revision);
    kb_handle(
        &kb,
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    )
    .await;
    let archived_error = kb
        .model_proposal_create(f.session, Uuid::new_v4(), archived)
        .unwrap_err();
    assert_eq!(archived_error.data.unwrap()["code"], "kb_scope_archived");
    let listed = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(listed["total"], 1);
}

#[tokio::test]
async fn member_kb_proposal_pre_dispatch_cancel_keeps_prepared_unknown_then_interrupts() {
    let f = fixture(
        vec![calls(&[(
            "proposal-pre-cancel",
            "kb.proposal.create",
            json!({
                "target_item_id":Uuid::new_v4(),
                "base_revision":1,
                "reason":"reason",
                "candidate":{"body":"candidate"}
            }),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let pre = kb_gate(f.session, 1);
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings::default();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), pre.entered.acquire())
        .await
        .expect("proposal pre-dispatch gate")
        .expect("proposal pre-dispatch permit");
    let rows = f
        .runtime
        .db(move |store| store.member_tool_calls(f.session, run_id, member_id))
        .await
        .unwrap();
    assert_eq!(rows[0].tool_name, "kb.proposal.create");
    assert_eq!(rows[0].status, "started");
    assert_eq!(rows[0].effect.as_deref(), Some("unknown"));
    token.cancel();
    pre.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("pre-dispatch proposal cancel unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_stopped"
    );
    assert!(post.entered.try_acquire().is_err());
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("interrupted proposal evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "interrupted");
    assert_eq!(normalized["effect"], "none");
    let proposals = kb_handle(&_kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 0);
    crate::runtime::kb_tools::remove_kb_test_gate(&pre);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_new_proposal_post_dispatch_cancel_waits_for_real_confirmed_result() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let category = kb_handle(
        &kb,
        "kb.category.create",
        json!({"scope":"workspace","name":"New pending worker gate"}),
    )
    .await;
    f.mock.replies.lock().unwrap().push_back(calls(&[(
        "proposal-post-cancel",
        "kb.proposal.create_new",
        json!({
            "category_id":category["category"]["id"],
            "reason":"post cancel reason",
            "candidate":{"title":"Worker gate new item","body":"post cancel candidate","process":"p","structure":"s","relation_summary":"r"}
        }),
    )]));
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings::default();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
        .await
        .expect("proposal post-dispatch gate")
        .expect("proposal post-dispatch permit");
    token.cancel();
    tokio::task::yield_now().await;
    assert!(!handle.is_finished());
    post.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("post-dispatch proposal cancel unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_stopped"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("confirmed proposal evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "completed");
    assert_eq!(normalized["effect"], "confirmed");
    assert!(normalized["result"]["base"].is_null());
    assert!(
        !serde_json::from_value::<Uuid>(normalized["result"]["target"].clone())
            .unwrap()
            .is_nil()
    );
    assert_eq!(normalized["result"]["status"], "pending_review");
    assert_eq!(normalized["result"]["applied"], false);
    assert_eq!(normalized["result"]["requires_review"], true);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_proposal_phase2_worker_race_with_stop_and_finalizers_is_evidence_only() {
    for action in ["stop", "success", "failure"] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install_kb(&f);
        let (item_id, revision) = active_item(&kb).await;
        f.mock.replies.lock().unwrap().push_back(calls(&[(
            "proposal-race",
            "kb.proposal.create",
            json!({
                "target_item_id":item_id,
                "base_revision":revision,
                "reason":"race reason",
                "candidate":{"body":"race candidate"}
            }),
        )]));
        let selection = f.runtime.default_selection().unwrap();
        let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
        let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
        let token = tokio_util::sync::CancellationToken::new();
        let runs = crate::runtime::ActiveRunRegistry::new();
        assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
        let run_token = token.clone();
        let post = kb_gate(f.session, 2);
        let runtime = f.runtime.clone();
        let settings = RuntimeSettings::default();
        let messages = vec![json!({"role":"user","content":"do work"})];
        let handle = tokio::spawn(async move {
            runtime
                .member_tool_loop_with_cancel(
                    runs,
                    f.session,
                    run_id,
                    member_id,
                    (*model).clone(),
                    settings,
                    messages,
                    run_token,
                    None,
                )
                .await
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
            .await
            .expect("proposal phase2 gate")
            .expect("proposal phase2 permit");
        let session = f.session;
        f.runtime
            .db(move |store| {
                let call_id = Uuid::new_v4();
                store.record_member_tool_intent(
                    session,
                    run_id,
                    member_id,
                    1,
                    call_id,
                    "proposal-file-control",
                    "file.read",
                    "{}",
                    None,
                )?;
                store.record_member_tool_prepared(
                    session,
                    run_id,
                    member_id,
                    1,
                    call_id,
                    "file-plan",
                    "allow",
                    "none",
                    None,
                )?;
                store.record_member_tool_started(session, run_id, member_id, 1, call_id, None)?;
                Ok(())
            })
            .await
            .unwrap();
        let progress = crate::team::MemberRunProgress {
            steps_used: 1,
            requests_used: 1,
            tools_used: 2,
            active_ms: 1,
        };
        match action {
            "stop" => {
                f.runtime
                    .db(move |store| store.stop_member(session, member_id).map(|_| ()))
                    .await
                    .unwrap();
            }
            "success" => {
                f.runtime
                    .db(move |store| {
                        store
                            .complete_member_run_progress(
                                session,
                                run_id,
                                member_id,
                                "terminal success",
                                "stop",
                                None,
                                &progress,
                            )
                            .map(|_| ())
                    })
                    .await
                    .unwrap();
            }
            "failure" => {
                f.runtime
                    .db(move |store| {
                        store
                            .fail_member_run_progress(
                                session,
                                run_id,
                                member_id,
                                "provider",
                                "terminal_failure",
                                None,
                                &progress,
                            )
                            .map(|_| ())
                    })
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let calls = f
            .runtime
            .db(move |store| store.member_tool_calls(session, run_id, member_id))
            .await
            .unwrap();
        let proposal = calls
            .iter()
            .find(|call| call.provider_tool_id == "proposal-race")
            .unwrap();
        assert_eq!(proposal.status, "unknown", "{action}");
        assert_eq!(proposal.effect.as_deref(), Some("unknown"), "{action}");
        let file = calls
            .iter()
            .find(|call| call.provider_tool_id == "proposal-file-control")
            .unwrap();
        assert_eq!(file.status, "unknown", "{action}");
        assert_eq!(file.effect.as_deref(), Some("unknown"), "{action}");
        let before = f
            .runtime
            .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
            .await
            .unwrap();
        assert!(before.is_none(), "finalizer writes no fabricated result");
        token.cancel();
        post.release.add_permits(1);
        let _ = handle.await.unwrap();
        let calls = f
            .runtime
            .db(move |store| store.member_tool_calls(session, run_id, member_id))
            .await
            .unwrap();
        let proposal = calls
            .iter()
            .find(|call| call.provider_tool_id == "proposal-race")
            .unwrap();
        assert_eq!(proposal.status, "result", "{action}");
        assert_eq!(proposal.effect.as_deref(), Some("confirmed"), "{action}");
        let result = f
            .runtime
            .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
            .await
            .unwrap()
            .expect("late confirmed proposal evidence");
        let normalized: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(normalized["status"], "completed", "{action}");
        assert_eq!(normalized["effect"], "confirmed", "{action}");
        let completions = f
            .runtime
            .db(move |store| store.completion_list(session, 10))
            .await
            .unwrap();
        assert_eq!(completions.len(), 1, "{action}");
        let controls = controls(&f).await;
        assert!(!controls.needs_review, "{action}");
        assert!(!controls.budget_exhausted, "{action}");
        let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
        assert_eq!(proposals["total"], 1, "{action}");
        let active = kb_handle(
            &kb,
            "kb.item.get",
            json!({"scope":"workspace","id":item_id}),
        )
        .await;
        assert_eq!(active["item"]["body"], "target body", "{action}");
        crate::runtime::kb_tools::remove_kb_test_gate(&post);
    }
}

#[tokio::test]
async fn member_kb_proposal_late_failure_does_not_downgrade_unknown() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let _kb = install_kb(&f);
    let missing = Uuid::new_v4();
    f.mock.replies.lock().unwrap().push_back(calls(&[(
        "proposal-late-failure",
        "kb.proposal.create",
        json!({
            "target_item_id":missing,
            "base_revision":1,
            "reason":"late failure reason",
            "candidate":{"body":"late failure candidate"}
        }),
    )]));
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings::default();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
        .await
        .expect("proposal late failure gate")
        .expect("proposal late failure permit");
    let session = f.session;
    f.runtime
        .db(move |store| {
            store
                .fail_member_run_progress(
                    session,
                    run_id,
                    member_id,
                    "provider",
                    "terminal_failure",
                    None,
                    &crate::team::MemberRunProgress {
                        steps_used: 1,
                        requests_used: 1,
                        tools_used: 1,
                        active_ms: 1,
                    },
                )
                .map(|_| ())
        })
        .await
        .unwrap();
    token.cancel();
    post.release.add_permits(1);
    let _ = handle.await.unwrap();
    let calls = f
        .runtime
        .db(move |store| store.member_tool_calls(session, run_id, member_id))
        .await
        .unwrap();
    let proposal = calls
        .iter()
        .find(|call| call.provider_tool_id == "proposal-late-failure")
        .unwrap();
    assert_eq!(proposal.status, "unknown");
    assert_eq!(proposal.effect.as_deref(), Some("unknown"));
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap();
    assert!(result.is_none(), "late failure cannot write a result");
    let completions = f
        .runtime
        .db(move |store| store.completion_list(session, 10))
        .await
        .unwrap();
    assert_eq!(completions.len(), 1);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_proposal_pre_dispatch_admission_revocation_is_interrupted_without_worker() {
    let f = fixture(
        vec![calls(&[(
            "proposal-revoked",
            "kb.proposal.create",
            json!({
                "target_item_id":Uuid::new_v4(),"base_revision":1,"reason":"r",
                "candidate":{"body":"c"}
            }),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let issue = kb_gate(f.session, 0);
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                RuntimeSettings::default(),
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), issue.entered.acquire())
        .await
        .expect("proposal issue gate")
        .expect("proposal issue permit");
    token.cancel();
    issue.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("revoked proposal unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_stopped"
    );
    assert!(post.entered.try_acquire().is_err());
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("revoked proposal evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "interrupted");
    assert_eq!(normalized["effect"], "none");
    assert_eq!(normalized["result"]["code"], "admission_revoked");
    crate::runtime::kb_tools::remove_kb_test_gate(&issue);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_proposal_pre_dispatch_deadline_is_interrupted_without_worker() {
    let f = fixture(
        vec![calls(&[(
            "proposal-deadline",
            "kb.proposal.create",
            json!({
                "target_item_id":Uuid::new_v4(),"base_revision":1,"reason":"r",
                "candidate":{"body":"c"}
            }),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    let _kb = install_kb(&f);
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let run_token = token.clone();
    let pre = kb_gate(f.session, 1);
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings {
        max_turn_seconds: 1,
        ..RuntimeSettings::default()
    };
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                run_token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), pre.entered.acquire())
        .await
        .expect("proposal deadline gate")
        .expect("proposal deadline permit");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    pre.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("deadline proposal unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_time_budget"
    );
    assert!(post.entered.try_acquire().is_err());
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("deadline proposal evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "interrupted");
    assert_eq!(normalized["effect"], "none");
    assert_eq!(normalized["result"]["code"], "timeout");
    crate::runtime::kb_tools::remove_kb_test_gate(&pre);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[tokio::test]
async fn member_kb_new_proposal_post_dispatch_deadline_waits_for_real_confirmed_result() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let category = kb_handle(
        &kb,
        "kb.category.create",
        json!({"scope":"workspace","name":"New pending worker gate"}),
    )
    .await;
    f.mock.replies.lock().unwrap().push_back(calls(&[(
        "proposal-post-deadline",
        "kb.proposal.create_new",
        json!({
            "category_id":category["category"]["id"],
            "reason":"post deadline",
            "candidate":{"title":"Worker gate new item","body":"post deadline candidate","process":"p","structure":"s","relation_summary":"r"}
        }),
    )]));
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    let post = kb_gate(f.session, 2);
    let runtime = f.runtime.clone();
    let settings = RuntimeSettings {
        max_turn_seconds: 1,
        ..RuntimeSettings::default()
    };
    let messages = vec![json!({"role":"user","content":"do work"})];
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                settings,
                messages,
                token,
                None,
            )
            .await
    });
    let _ = tokio::time::timeout(Duration::from_secs(2), post.entered.acquire())
        .await
        .expect("proposal post deadline gate")
        .expect("proposal post deadline permit");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!handle.is_finished());
    post.release.add_permits(1);
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("post deadline proposal unexpectedly succeeded"),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.error.data.as_ref().unwrap()["code"],
        "member_time_budget"
    );
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap()
        .expect("post deadline proposal evidence");
    let normalized: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(normalized["status"], "completed");
    assert_eq!(normalized["effect"], "confirmed");
    assert!(normalized["result"]["base"].is_null());
    assert!(
        !serde_json::from_value::<Uuid>(normalized["result"]["target"].clone())
            .unwrap()
            .is_nil()
    );
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 1);
    crate::runtime::kb_tools::remove_kb_test_gate(&post);
}

#[test]
fn proposal_storage_fault_is_session_scoped_and_one_shot() {
    let target = Uuid::new_v4();
    let parallel = Uuid::new_v4();
    crate::runtime::kb_tools::inject_kb_proposal_storage_fault(target);
    assert!(!crate::runtime::kb_tools::take_kb_proposal_storage_fault(
        parallel
    ));
    assert!(crate::runtime::kb_tools::take_kb_proposal_storage_fault(
        target
    ));
    assert!(!crate::runtime::kb_tools::take_kb_proposal_storage_fault(
        target
    ));
}

#[tokio::test]
async fn member_kb_proposal_storage_uncertainty_fails_run_without_needs_review() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (item_id, revision) = active_item(&kb).await;
    f.mock.replies.lock().unwrap().push_back(calls(&[(
        "proposal-storage-fault",
        "kb.proposal.create",
        json!({
            "target_item_id":item_id,
            "base_revision":revision,
            "reason":"storage fault",
            "candidate":{"body":"storage fault candidate"}
        }),
    )]));
    let selection = f.runtime.default_selection().unwrap();
    let model = std::sync::Arc::new(f.runtime.member_tool_model(&selection).unwrap());
    let (member_id, run_id) = seed_member_kb_run(&f, &selection).await;
    let token = tokio_util::sync::CancellationToken::new();
    let runs = crate::runtime::ActiveRunRegistry::new();
    assert!(runs.register(run_id, f.session, member_id, None, token.clone()));
    crate::runtime::kb_tools::inject_kb_proposal_storage_fault(f.session);
    let runtime = f.runtime.clone();
    let handle = tokio::spawn(async move {
        runtime
            .member_tool_loop_with_cancel(
                runs,
                f.session,
                run_id,
                member_id,
                (*model).clone(),
                RuntimeSettings::default(),
                vec![json!({"role":"user","content":"do work"})],
                token,
                None,
            )
            .await
    });
    let failure = match handle.await.unwrap() {
        Ok(_) => panic!("storage-uncertain proposal unexpectedly succeeded"),
        Err(failure) => failure,
    };
    let code = failure
        .error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if code != "member_tool_outcome_unknown" {
        panic!("unexpected unknown-path error: {:?}", failure.error);
    }
    let progress = failure.progress;
    let session = f.session;
    let calls = f
        .runtime
        .db(move |store| store.member_tool_calls(session, run_id, member_id))
        .await
        .unwrap();
    assert_eq!(calls[0].status, "unknown");
    assert_eq!(calls[0].effect.as_deref(), Some("unknown"));
    let result = f
        .runtime
        .db(move |store| store.member_tool_result_json_for_test(f.session, run_id, member_id))
        .await
        .unwrap();
    assert!(result.is_none());
    f.runtime
        .db(move |store| {
            store
                .fail_member_run_progress(
                    session,
                    run_id,
                    member_id,
                    "tool",
                    "member_tool_outcome_unknown",
                    None,
                    &progress,
                )
                .map(|_| ())
        })
        .await
        .unwrap();
    let controls = controls(&f).await;
    assert!(!controls.needs_review);
    let completions = f
        .runtime
        .db(move |store| store.completion_list(session, 10))
        .await
        .unwrap();
    assert_eq!(completions.len(), 1);
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 0);
}
