use super::*;

fn source() -> (Fixture, Uuid) {
    let fixture = fixture();
    let category = fixture.category("Archive source", None).0;
    let item = fixture
        .item(category, "Preserved source", "Preserved body", "active")
        .0;
    (fixture, item)
}
fn archive_kb(fixture: &Fixture) {
    fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","operation_id":Uuid::new_v4(),"confirm":true}),
    );
}
fn lifecycle(fixture: &Fixture, archived: bool) -> Result<Value, RpcError> {
    let mut store = fixture.storage.lock().unwrap();
    let info = store.workspace_info().unwrap();
    let args=serde_json::from_value(json!({"workspace_id":info["workspace_id"],"expected_revision":info["revision"],"operation_id":Uuid::new_v4(),"confirm":true})).unwrap();
    let changed = store.change_workspace(args, archived, SUBJECT)?;
    if let Some(guard) = changed.guard {
        guard.finish().unwrap();
    }
    Ok(changed.response)
}
fn plan(fixture: &Fixture) -> Value {
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let preview = fixture.ok("kb.merge.preview", json!({"allow_archived_source":true}));
    fixture.ok(
        "kb.merge.plan",
        json!({"allow_archived_source":true,"expected_source_digest":preview["source_digest"]}),
    )
}
fn apply_params(plan: &Value) -> Value {
    json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true})
}
fn applied(fixture: &Fixture, plan: &Value) -> Value {
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    fixture.ok("kb.merge.apply", apply_params(plan))
}

#[test]
fn merge_archived_requires_explicit_opt_in_and_preserves_items_and_proposals() {
    let (fixture, item) = source();
    let before = fixture.ok("kb.item.get", json!({"id":item}));
    let proposal=fixture.ok("kb.proposal.create",json!({"target_item_id":item,"base_revision":1,"candidate":{"title":"Pending title"},"reason":"Keep pending"}));
    archive_kb(&fixture);
    assert_eq!(
        fixture.ok("kb.observe.summary", json!({}))["merge_source_modes"],
        json!(["current_v1", "archived_v1", "cross_workspace_v1"])
    );
    let preview = fixture.ok("kb.merge.preview", json!({"allow_archived_source":true}));
    assert_eq!(preview["selection"]["source_policy"]["kb_archived"], true);
    assert_eq!(
        preview["selection"]["source_policy"]["workspace_lifecycle"],
        "active"
    );
    assert_eq!(preview["excluded"]["pending_proposals"], 1);
    assert_eq!(
        static_code(&fixture.err("kb.merge.plan", json!({"allow_archived_source":true}))),
        "kb_grant_denied"
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    for params in [json!({}), json!({"allow_archived_source":false})] {
        assert_eq!(
            static_code(&fixture.err("kb.merge.plan", params)),
            "kb_scope_archived"
        );
    }
    let planned = plan(&fixture);
    assert_eq!(
        static_code(&fixture.err("kb.merge.apply", apply_params(&planned))),
        "kb_grant_denied"
    );
    let mut unconfirmed = apply_params(&planned);
    unconfirmed["confirm"] = json!(false);
    assert_eq!(
        static_code(&fixture.err("kb.merge.apply", unconfirmed)),
        "kb_merge_confirm_required"
    );
    assert_eq!(applied(&fixture, &planned)["job"]["status"], "completed");
    assert_eq!(fixture.ok("kb.item.get", json!({"id":item})), before);
    assert_eq!(
        fixture.ok(
            "kb.proposal.get",
            json!({"proposal_id":proposal["proposal"]["id"]})
        )["proposal"],
        proposal["proposal"]
    );
    assert_eq!(
        fixture.ok("kb.observe.summary", json!({}))["archived"],
        true
    );
    assert_eq!(
        static_code(&fixture.err(
            "kb.item.update",
            json!({"id":item,"expected_revision":1,"title":"Forbidden"})
        )),
        "kb_scope_archived"
    );
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn merge_archived_full_workspace_keeps_execution_disabled_and_controls_unchanged() {
    let (fixture, item) = source();
    let session = fixture
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "Keep paused")
        .unwrap()
        .id;
    lifecycle(&fixture, true).unwrap();
    let before = fixture.ok("kb.item.get", json!({"id":item}));
    let info = fixture.storage.lock().unwrap().workspace_info().unwrap();
    let controls = fixture.storage.lock().unwrap().controls(session).unwrap();
    let planned = plan(&fixture);
    assert_eq!(
        planned["selection"]["source_policy"]["workspace_lifecycle"],
        "archived"
    );
    assert_eq!(planned["selection"]["source_policy"]["kb_archived"], false);
    assert_eq!(
        static_code(&lifecycle(&fixture, false).unwrap_err()),
        "workspace_busy"
    );
    assert_eq!(applied(&fixture, &planned)["job"]["status"], "completed");
    let store = fixture.storage.lock().unwrap();
    assert_eq!(store.workspace_info().unwrap(), info);
    assert_eq!(
        serde_json::to_value(store.controls(session).unwrap()).unwrap(),
        serde_json::to_value(controls).unwrap()
    );
    assert!(store.workspace_gate().execute().is_err());
    drop(store);
    assert_eq!(fixture.ok("kb.item.get", json!({"id":item})), before);
    assert_eq!(
        static_code(&fixture.err(
            "kb.item.update",
            json!({"id":item,"expected_revision":1,"title":"Forbidden"})
        )),
        "workspace_inactive"
    );
}

#[test]
fn merge_archived_preview_binds_state_and_requires_fresh_plan_after_archive() {
    let (fixture, _) = source();
    let original = fixture.ok("kb.merge.preview", json!({"allow_archived_source":true}));
    archive_kb(&fixture);
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(
        static_code(&fixture.err(
            "kb.merge.plan",
            json!({"allow_archived_source":true,"expected_source_digest":original["source_digest"]})
        )),
        "kb_merge_plan_stale"
    );
    assert_eq!(fixture.ok("kb.merge.list", json!({}))["total"], 0);
    let fresh = fixture.ok("kb.merge.preview", json!({"allow_archived_source":true}));
    assert_ne!(fresh["source_digest"], original["source_digest"]);
    assert_eq!(
        fresh["source_snapshot"]["items"],
        original["source_snapshot"]["items"]
    );
    assert_eq!(plan(&fixture)["job"]["status"], "planned");
}

#[test]
fn merge_archived_request_is_strict_and_default_false_keeps_operation_replay() {
    let (fixture, _) = source();
    for method in ["kb.merge.preview", "kb.merge.plan"] {
        for value in [json!(null), json!(1), json!("true"), json!({})] {
            assert_eq!(
                fixture
                    .err(method, json!({"allow_archived_source":value}))
                    .code,
                -32602
            );
        }
    }
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let operation = Uuid::new_v4();
    let old = fixture.ok("kb.merge.plan", json!({"operation_id":operation}));
    assert_eq!(
        fixture.ok(
            "kb.merge.plan",
            json!({"operation_id":operation,"allow_archived_source":false})
        ),
        old
    );
    assert!(
        fixture
            .call(
                "kb.merge.plan",
                json!({"operation_id":operation,"allow_archived_source":true})
            )
            .is_err()
    );
    assert!(old["selection"].get("source_policy").is_none());
    let mut escalated = apply_params(&old);
    escalated["allow_archived_source"] = json!(true);
    assert_eq!(fixture.err("kb.merge.apply", escalated).code, -32602);
    assert_eq!(fixture.ok("kb.merge.list", json!({}))["total"], 1);
}

#[test]
fn merge_archived_legacy_plan_cannot_gain_archive_permission() {
    let (fixture, _) = source();
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let old = fixture.ok("kb.merge.plan", json!({}));
    // Simulate persisted state changing outside the lifecycle API, which normally blocks pending jobs.
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    assert_eq!(
        static_code(&fixture.err("kb.merge.apply", apply_params(&old))),
        "kb_scope_archived"
    );
    assert!(
        fixture.ok("kb.item.list", json!({"scope":"global"}))["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn merge_archived_policy_changes_stop_start_and_step_before_target_writes() {
    for phase in ["start", "step"] {
        let (fixture, _) = source();
        archive_kb(&fixture);
        let planned = plan(&fixture);
        let job = serde_json::from_value(planned["job"]["id"].clone()).unwrap();
        if phase == "step" {
            fixture
                .storage
                .lock()
                .unwrap()
                .kb_merge_apply_start(
                    KbScope::Workspace,
                    job,
                    planned["plan_digest"].as_str().unwrap(),
                    SUBJECT,
                    &KbLimits::default(),
                )
                .unwrap();
        }
        fixture
            .storage
            .lock()
            .unwrap()
            .kb_test_set_archived(KbScope::Workspace, false)
            .unwrap();
        fixture.ok("grant.grant", json!({"scopes":["write"]}));
        if phase == "start" {
            assert_eq!(
                static_code(&fixture.err("kb.merge.apply", apply_params(&planned))),
                "kb_merge_source_policy_stale"
            );
            assert_eq!(
                fixture.ok("kb.merge.get", json!({"job_id":job}))["job"]["status"],
                "conflict"
            );
        } else {
            let response = fixture
                .storage
                .lock()
                .unwrap()
                .kb_merge_apply_step(KbScope::Workspace, job, SUBJECT, &KbLimits::default())
                .unwrap();
            assert_eq!(response["job"]["status"], "partial");
            assert_eq!(
                response["job"]["error"]["code"],
                "kb_merge_source_policy_stale"
            );
            assert_eq!(response["job"]["counts"]["applied"], 0);
        }
        assert!(
            fixture.ok("kb.item.list", json!({"scope":"global"}))["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn merge_archived_target_archive_still_rejects_plan_start_and_step() {
    for phase in ["plan", "start", "step"] {
        let (fixture, _) = source();
        archive_kb(&fixture);
        fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
        let planned = (phase != "plan").then(|| plan(&fixture));
        if phase == "step" {
            let p = planned.as_ref().unwrap();
            fixture
                .storage
                .lock()
                .unwrap()
                .kb_merge_apply_start(
                    KbScope::Workspace,
                    serde_json::from_value(p["job"]["id"].clone()).unwrap(),
                    p["plan_digest"].as_str().unwrap(),
                    SUBJECT,
                    &KbLimits::default(),
                )
                .unwrap();
        }
        fixture
            .storage
            .lock()
            .unwrap()
            .kb_test_set_archived(KbScope::Global, true)
            .unwrap();
        match phase {
            "plan" => assert_eq!(
                static_code(&fixture.err("kb.merge.plan", json!({"allow_archived_source":true}))),
                "kb_scope_archived"
            ),
            "start" => assert_eq!(
                static_code(
                    &fixture.err("kb.merge.apply", apply_params(planned.as_ref().unwrap()))
                ),
                "kb_scope_archived"
            ),
            _ => {
                let p = planned.as_ref().unwrap();
                let result = fixture
                    .storage
                    .lock()
                    .unwrap()
                    .kb_merge_apply_step(
                        KbScope::Workspace,
                        serde_json::from_value(p["job"]["id"].clone()).unwrap(),
                        SUBJECT,
                        &KbLimits::default(),
                    )
                    .unwrap();
                assert_eq!(result["job"]["status"], "partial");
                assert_eq!(result["job"]["error"]["code"], "kb_scope_archived");
            }
        }
        assert!(
            fixture.ok("kb.item.list", json!({"scope":"global"}))["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn merge_archived_cancel_releases_restore_block_without_restoring_source() {
    for whole_workspace in [false, true] {
        let (fixture, item) = source();
        if whole_workspace {
            lifecycle(&fixture, true).unwrap();
        } else {
            archive_kb(&fixture);
        }
        let planned = plan(&fixture);
        if whole_workspace {
            assert!(lifecycle(&fixture, false).is_err());
        } else {
            fixture.err(
                "kb.scope.restore",
                json!({"scope":"workspace","operation_id":Uuid::new_v4(),"confirm":true}),
            );
        }
        fixture.ok("grant.grant", json!({"scopes":["write"]}));
        let cancel = fixture.ok(
            "kb.merge.cancel",
            json!({"job_id":planned["job"]["id"],"expected_revision":planned["job"]["revision"]}),
        );
        assert_eq!(cancel["job"]["status"], "cancelled");
        assert_eq!(
            fixture.ok("kb.observe.summary", json!({}))["archived"],
            true
        );
        assert_eq!(
            fixture.ok("kb.item.get", json!({"id":item}))["item"]["revision"],
            1
        );
        if whole_workspace {
            assert_eq!(
                lifecycle(&fixture, false).unwrap()["workspace"]["lifecycle"],
                "active"
            );
        } else {
            fixture.ok(
                "kb.scope.restore",
                json!({"scope":"workspace","operation_id":Uuid::new_v4(),"confirm":true}),
            );
        }
    }
}

#[test]
fn merge_archived_full_workspace_pending_input_remains_busy_and_preserved() {
    let (fixture, _) = source();
    let session = fixture
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "Pending")
        .unwrap()
        .id;
    fixture
        .storage
        .lock()
        .unwrap()
        .enqueue_input(session, Uuid::new_v4(), "Do not consume")
        .unwrap();
    lifecycle(&fixture, true).unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let preview = fixture.ok("kb.merge.preview", json!({"allow_archived_source":true}));
    assert_eq!(preview["busy"]["unconsumed_inputs"], 1);
    assert_eq!(
        static_code(&fixture.err("kb.merge.plan", json!({"allow_archived_source":true}))),
        "kb_merge_source_busy"
    );
    assert_eq!(
        fixture.ok("kb.merge.preview", json!({"allow_archived_source":true}))["busy"]["unconsumed_inputs"],
        1
    );
}

#[test]
fn merge_archived_existing_target_update_preserves_uuid_and_source() {
    let (fixture, item) = source();
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let first = fixture.ok("kb.merge.plan", json!({}));
    let copied = applied(&fixture, &first);
    let target = copied["job"]["units"][0]["target_id"].clone();
    fixture.ok(
        "kb.item.update",
        json!({"id":item,"expected_revision":1,"body":"Updated archived source"}),
    );
    archive_kb(&fixture);
    let source_before = fixture.ok("kb.item.get", json!({"id":item}));
    let params = json!({"allow_archived_source":true,"item_ids":[item],"item_mappings":[{"source_item_id":item,"target_item_id":target,"expected_target_revision":1}]});
    let preview = fixture.ok("kb.merge.preview", params.clone());
    assert_eq!(preview["actions"]["update"], 1);
    let planned = fixture.ok("kb.merge.plan", params);
    assert_eq!(applied(&fixture, &planned)["job"]["status"], "completed");
    let updated = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(updated["item"]["id"], target);
    assert_eq!(updated["item"]["revision"], 2);
    assert_eq!(updated["item"]["body"], "Updated archived source");
    assert_eq!(fixture.ok("kb.item.get", json!({"id":item})), source_before);
}

#[test]
fn merge_archived_reopen_retains_policy_without_restoring_grants_or_execution() {
    let (fixture, item) = source();
    lifecycle(&fixture, true).unwrap();
    let before = fixture.ok("kb.item.get", json!({"id":item}));
    let planned = plan(&fixture);
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    } = fixture;
    drop(service);
    drop(storage);
    let storage = Arc::new(Mutex::new(
        Storage::open(&_root.path().join("data"), &workspace).unwrap(),
    ));
    let service = KbService::new(
        storage.clone(),
        &workspace,
        KbLimits::default(),
        protected_roots.clone(),
    )
    .unwrap();
    let fixture = Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    };
    assert_eq!(
        static_code(&fixture.err("kb.merge.get", json!({"job_id":planned["job"]["id"]}))),
        "kb_grant_denied"
    );
    assert_eq!(
        static_code(&fixture.err("kb.merge.apply", apply_params(&planned))),
        "kb_grant_denied"
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let loaded = fixture.ok("kb.merge.get", json!({"job_id":planned["job"]["id"]}));
    assert_eq!(loaded["job"]["selection"], planned["job"]["selection"]);
    assert_eq!(applied(&fixture, &planned)["job"]["status"], "completed");
    assert!(
        fixture
            .storage
            .lock()
            .unwrap()
            .workspace_gate()
            .execute()
            .is_err()
    );
    assert_eq!(fixture.ok("kb.item.get", json!({"id":item})), before);
}

#[test]
fn merge_archived_opt_in_still_requires_exclusive_execution_admission() {
    let (fixture, _) = source();
    archive_kb(&fixture);
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let gate = fixture.storage.lock().unwrap().workspace_gate();
    let lease = gate.execute().unwrap();
    assert_eq!(
        static_code(&fixture.err("kb.merge.plan", json!({"allow_archived_source":true}))),
        "kb_merge_source_busy"
    );
    drop(lease);
    assert_eq!(plan(&fixture)["job"]["status"], "planned");
}
