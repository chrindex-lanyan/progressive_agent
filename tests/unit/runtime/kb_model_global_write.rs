use super::*;

async fn write_authority(f: &Fixture) -> (Arc<HistoryAccess>, Uuid, Uuid) {
    let (access, workspace, source) = global_authority(f).await;
    let client = Uuid::new_v4();
    let write = access
        .grant_model_global_kb_write(
            client,
            workspace,
            f.session,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    (access, client, write.grant_id)
}

async fn new_candidate(kb: &Arc<crate::kb::KbService>) -> Value {
    kb_handle(kb, "grant.grant", json!({"scopes":["read","write"]})).await;
    let category = kb_handle(
        kb,
        "kb.category.create",
        json!({"scope":"global","name":"Global write review"}),
    )
    .await;
    json!({"category_id":category["category"]["id"],"reason":"human review required","candidate":{
        "title":"GLOBAL_PENDING_SECRET","body":"new global finding","process":"p","structure":"s","relation_summary":"r"}})
}

async fn pending_count(kb: &Arc<crate::kb::KbService>) -> u64 {
    kb_handle(
        kb,
        "kb.proposal.list",
        json!({"scope":"global","status":"pending_review"}),
    )
    .await["total"]
        .as_u64()
        .unwrap()
}

async fn wait_pending(kb: &Arc<crate::kb::KbService>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending_count(kb).await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn global_kb_write_registry_requires_write_grant_only_and_keeps_members_isolated() {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    install_kb(&f);
    let (access, workspace, source) = global_authority(&f).await;
    let (run, step) = admission_owner(&f).await;
    assert!(!step.kb_global_write);
    let slot = kb_slot("kb.global.proposal.create_new", json!({}));
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    assert_eq!(
        kb_result(&events(&f).await, slot.call_id).1["result"]["code"],
        "kb_model_write_grant_required"
    );
    access
        .grant_model_global_kb_write(
            Uuid::new_v4(),
            workspace,
            f.session,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(step.kb_global_read && step.kb_global_write);
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert_eq!(prefix.registry.len(), 33);
    assert!(prefix.system.contains("- kb_global_proposal_create\n"));
    assert!(prefix.system.contains("- kb_global_proposal_create_new\n"));
    assert!(
        prefix
            .system
            .contains("only for reusable, de-identified knowledge")
    );
    assert!(
        prefix.system.len() + serde_json::to_vec(&prefix.tools).unwrap().len() + 2048
            < step
                .settings
                .effective_input_budget(step.model.capabilities.context_window),
        "global KB registry leaves insufficient room for a tool round trip: system={}, tools={}, budget={}",
        prefix.system.len(),
        serde_json::to_vec(&prefix.tools).unwrap().len(),
        step.settings
            .effective_input_budget(step.model.capabilities.context_window)
    );
    for name in crate::runtime::kb_tools::global::WRITE_NAMES {
        assert!(
            prefix
                .registry
                .iter()
                .any(|d| d["function"]["name"] == name)
        );
        assert!(help_enum(&prefix.registry).0.contains(&name.to_string()));
        assert!(!f.runtime.team_read_only_tool_allowed(name));
        assert!(
            crate::runtime::kb_tools::member_definitions()
                .iter()
                .all(|d| d["function"]["name"] != name)
        );
        assert_eq!(core_tool_name(wire_tool_name(name)), name);
    }
    let help = kb_slot(
        "help",
        json!({"names":["kb_global_proposal_create","kb_global_proposal_create_new"]}),
    );
    f.runtime.call(f.session, run, &step, &help).await.unwrap();
    assert_eq!(
        kb_result(&events(&f).await, help.call_id).1["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn global_kb_write_revocation_at_dispatch_and_delivery_preserves_actual_effect() {
    for phase in [1, 2] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install_kb(&f);
        let args = new_candidate(&kb).await;
        let (access, client, write) = write_authority(&f).await;
        let (run, step) = admission_owner(&f).await;
        let slot = kb_slot("kb.global.proposal.create_new", args);
        let gate = kb_gate(f.session, phase);
        let (result, ()) = tokio::join!(f.runtime.call(f.session, run, &step, &slot), async {
            gate.entered.acquire().await.unwrap().forget();
            if phase == 2 {
                wait_pending(&kb).await;
            }
            access.revoke_model_global_kb(client, write).unwrap();
            gate.release.add_permits(1);
        });
        result.unwrap();
        crate::runtime::kb_tools::remove_kb_test_gate(&gate);
        let history = events(&f).await;
        let (_, outcome) = kb_result(&history, slot.call_id);
        assert_eq!(
            outcome["effect"],
            if phase == 1 { "none" } else { "confirmed" },
            "phase {phase}"
        );
        assert_eq!(pending_count(&kb).await, u64::from(phase == 2));
        assert_eq!(
            kb_handle(&kb, "kb.item.list", json!({"scope":"global"})).await["total"],
            0
        );
        if phase == 2 {
            assert_eq!(outcome["status"], "completed");
            assert_eq!(outcome["result"]["status"], "pending_review");
        }
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "audit.note" && e.payload["version"] == 6)
                .count(),
            usize::from(phase == 2)
        );
    }
}

#[tokio::test]
async fn global_kb_write_cancellation_before_or_after_commit_keeps_effect_truthful() {
    for phase in [1, 2] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install_kb(&f);
        let args = new_candidate(&kb).await;
        write_authority(&f).await;
        let (run, step) = admission_owner(&f).await;
        let slot = kb_slot("kb.global.proposal.create_new", args);
        let gate = kb_gate(f.session, phase);
        let (result, ()) = tokio::join!(f.runtime.call(f.session, run, &step, &slot), async {
            gate.entered.acquire().await.unwrap().forget();
            if phase == 2 {
                wait_pending(&kb).await;
            }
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
        });
        result.unwrap();
        crate::runtime::kb_tools::remove_kb_test_gate(&gate);
        let (_, outcome) = kb_result(&events(&f).await, slot.call_id);
        assert_eq!(
            outcome["status"],
            if phase == 1 {
                "interrupted"
            } else {
                "completed"
            }
        );
        assert_eq!(
            outcome["effect"],
            if phase == 1 { "none" } else { "confirmed" }
        );
        assert_eq!(pending_count(&kb).await, u64::from(phase == 2));
    }
}

#[tokio::test]
async fn global_kb_write_revocation_after_snapshot_blocks_actual_transport() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (access, client, write) = write_authority(&f).await;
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
    access.revoke_model_global_kb(client, write).unwrap();
    gate.release.notify_one();
    assert!(send.await.unwrap().is_err());
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn global_kb_write_audit_failure_requires_review_without_resending_committed_proposal() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let args = new_candidate(&kb).await;
    write_authority(&f).await;
    *f.mock.replies.lock().unwrap() = vec![calls(&[(
        "write-fault",
        "kb.global.proposal.create_new",
        args,
    )])]
    .into();
    let before = kb_gate(f.session, 3);
    let delivery = kb_gate(f.session, 2);
    let sessions = f._temp.path().join("data/sessions");
    let parked = f._temp.path().join("data/parked-sessions");
    let ((), ()) = tokio::join!(
        async {
            submit(&f).await;
            f.runtime.drain(Duration::from_secs(8)).await;
        },
        async {
            before.entered.acquire().await.unwrap().forget();
            std::fs::rename(&sessions, &parked).unwrap();
            std::fs::write(&sessions, b"audit unavailable after proposal commit").unwrap();
            before.release.add_permits(1);
            delivery.entered.acquire().await.unwrap().forget();
            // Listing acquires Storage, so observing the proposal also waits for the
            // worker's failed audit append and lock release before restoring journals.
            wait_pending(&kb).await;
            std::fs::remove_file(&sessions).unwrap();
            std::fs::rename(&parked, &sessions).unwrap();
            delivery.release.add_permits(1);
        }
    );
    // An actual journal failure poisons Storage; even settlement cannot append.
    // Reopening must preserve the proposal and classify the started call unknown.
    assert!(f.runtime.poisoned.load(Ordering::SeqCst));
    crate::runtime::kb_tools::remove_kb_test_gate(&before);
    crate::runtime::kb_tools::remove_kb_test_gate(&delivery);
    f.runtime.shutdown();
    let store = f.runtime.store.clone();
    let data = f._temp.path().join("data");
    let scratch = f._temp.path().join("recovery-placeholder");
    let workspace = f.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let replacement = Storage::open(&scratch, &workspace).unwrap();
        let mut guard = store.lock().unwrap();
        drop(std::mem::replace(&mut *guard, replacement));
        *guard = Storage::open(&data, &workspace).unwrap();
    })
    .await
    .unwrap();
    let (sender, _) = broadcast::channel(256);
    let runtime = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        sender,
    );
    runtime.recover().await.unwrap();
    f.runtime = runtime;
    let history = events(&f).await;
    let call_id = history
        .iter()
        .find(|e| e.kind == "tool.started")
        .unwrap()
        .payload["call_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (_, outcome) = kb_result(&history, call_id);
    assert_eq!(outcome["status"], "unknown");
    assert_eq!(outcome["effect"], "unknown");
    assert_eq!(outcome["result"]["code"], "outcome_unknown");
    assert!(controls(&f).await.needs_review);
    assert_eq!(pending_count(&kb).await, 1);
    assert_eq!(
        kb_handle(&kb, "kb.item.list", json!({"scope":"global"})).await["total"],
        0
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        1
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.result").count(),
        1
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn global_kb_write_loopback_freezes_pending_effects_and_replays_after_write_revoke() {
    loopback_pending_replay(false).await;
}

#[tokio::test]
async fn global_kb_model_collections_loopback_freezes_reviewed_effects_and_replays_after_write_revoke()
 {
    loopback_pending_replay(true).await;
}

async fn loopback_pending_replay(collections: bool) {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    let kb = install_kb(&f);
    let args = new_candidate(&kb).await;
    let id = global_item(&kb).await;
    let active =
        kb_handle(&kb, "kb.item.get", json!({"scope":"global","id":id})).await["item"].clone();
    let (access, client, write) = write_authority(&f).await;
    let mut candidate = json!({"body":"corrected body"});
    if collections {
        candidate["collection_patch"] = json!({"evidence":{"upsert":[{"kind":"manual","locator":"loopback source","excerpt":"COLLECTION_REPLAY_EVIDENCE"}]}});
    }
    *f.mock.replies.lock().unwrap()=vec![calls(&[
        ("new","kb.global.proposal.create_new",args),
        ("update","kb.global.proposal.create",json!({"target_item_id":id,"base_revision":active["revision"],"reason":"review correction","candidate":candidate})),
    ]),text("Global proposals need human review"),text("Read remains separately authorized")].into();
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let request_count = f.mock.requests.lock().unwrap().len();
    let pending_request_estimate = if request_count == 1 {
        let first = f.mock.requests.lock().unwrap()[0].clone();
        let (_, context, _) = f.runtime.main_view(f.session, None).await.unwrap();
        let mut messages = vec![first["messages"][0].clone()];
        messages.extend(context);
        let config = f.runtime.provider_config.as_ref().unwrap();
        let body =
            chat::build_request(config, &messages, first["tools"].as_array().unwrap()).unwrap();
        Some(serde_json::to_vec(&body).unwrap().len() + 256 + config.max_output_tokens as usize)
    } else {
        None
    };
    assert_eq!(
        request_count,
        2,
        "pending_request_estimate={pending_request_estimate:?}; {:?}",
        history
            .iter()
            .filter(|e| matches!(
                e.kind.as_str(),
                "run.finished" | "budget.exhausted" | "audit.note" | "tool.result"
            ))
            .map(|e| (&e.kind, &e.payload))
            .collect::<Vec<_>>()
    );
    let audits: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "audit.note" && e.payload["version"] == 6)
        .collect();
    assert_eq!(audits.len(), 2);
    for audit in audits {
        let source = &audit.payload["source_permissions"][0]["global_scope_id"];
        assert_eq!(audit.payload["grant_ids"], json!([source]));
        assert_eq!(audit.payload["write_grant_id"], json!(write));
    }
    for event in history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
    {
        assert_eq!(
            event.payload["tool_name_mapping"]
                .as_object()
                .unwrap()
                .len(),
            33
        );
        assert_eq!(event.payload["tool_name_mapping"]["web_read"], "web.read");
        assert_eq!(
            event.payload["tool_name_mapping"]["kb_global_proposal_create_new"],
            "kb.global.proposal.create_new"
        );
    }
    assert!(history.iter().all(|e| e.kind != "approval.requested"));
    assert_eq!(pending_count(&kb).await, 2);
    assert_eq!(
        kb_handle(&kb, "kb.item.get", json!({"scope":"global","id":id})).await["item"],
        active
    );
    assert_eq!(
        kb_handle(&kb, "kb.item.list", json!({"scope":"global"})).await["total"],
        1
    );
    if collections {
        let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"global"})).await;
        let proposal = proposals["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["target_item_id"] == json!(id))
            .unwrap();
        assert_eq!(
            proposal["candidate"]["evidence"][0]["excerpt"],
            "COLLECTION_REPLAY_EVIDENCE"
        );
        kb_handle(
            &kb,
            "kb.proposal.approve",
            json!({"scope":"global","proposal_id":proposal["id"],"expected_revision":1}),
        )
        .await;
    }
    let reviewed = kb_handle(&kb, "kb.item.get", json!({"scope":"global","id":id})).await;
    access.revoke_model_global_kb(client, write).unwrap();
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let history = events(&f).await;
    let last = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    assert_eq!(
        last.payload["tool_name_mapping"].as_object().unwrap().len(),
        31
    );
    assert_eq!(last.payload["tool_name_mapping"]["web_read"], "web.read");
    assert!(
        last.payload["tool_name_mapping"]
            .get("kb_global_proposal_create_new")
            .is_none()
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
    assert_eq!(
        kb_handle(&kb, "kb.item.get", json!({"scope":"global","id":id})).await,
        reviewed
    );
    assert_eq!(pending_count(&kb).await, if collections { 1 } else { 2 });
}
