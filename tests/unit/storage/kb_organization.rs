use super::*;
use crate::kb::{OrganizationArgs, OrganizationListArgs, OrganizationRecord};

#[test]
fn organization_list_is_bounded_scoped_private_and_reconciles_orphans_without_resending() {
    let f = fixture("workspace", false);
    let generation = Uuid::new_v4();
    let (mut args, _, _) = prepared(&f, generation);
    let mut ids = vec![args.operation_id];
    for n in 0..20 {
        f.service
            .organization_cancel(OWNER, &args.reference(), generation)
            .unwrap();
        args.operation_id = Uuid::from_u128(100 + n);
        ids.push(args.operation_id);
        f.service
            .organization_prepare(OWNER, args.clone(), generation)
            .unwrap();
    }
    let running = BTreeSet::from([args.operation_id]);
    let mut query = OrganizationListArgs {
        source_workspace_id: Some(f.source),
        after: None,
        limit: 7,
    };
    let mut seen = Vec::new();
    loop {
        let page = f
            .service
            .organization_list(OWNER, &query, generation, &running)
            .unwrap();
        assert_eq!(page["source_workspace_id"], json!(f.source));
        assert_eq!(page["source_scope_id"], json!(f.scope));
        assert_eq!(page["total"], 21);
        assert_eq!(page["read_only"], true);
        assert_eq!(page["after"], json!(query.after));
        assert_eq!(page["operations"].as_array().unwrap().len(), 7);
        for row in page["operations"].as_array().unwrap() {
            assert_eq!(row.as_object().unwrap().len(), 20);
            assert!(row.get("instructions").is_none());
            assert!(row.get("candidate_plan_args").is_none());
            assert_ne!(row["status"], "interrupted");
            seen.push(id(&row["operation_id"]));
        }
        assert!(!page.to_string().contains("FOREIGN_BODY_SECRET"));
        query.after = serde_json::from_value(page["next_after"].clone()).unwrap();
        if query.after.is_none() {
            break;
        }
    }
    ids.sort();
    assert_eq!(seen, ids);
    query.limit = 20;
    let page = f
        .service
        .organization_list(OWNER, &query, generation, &BTreeSet::new())
        .unwrap();
    let orphan = page["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["operation_id"] == json!(args.operation_id))
        .unwrap();
    assert_eq!(orphan["status"], "interrupted");
    assert_eq!(result(&f, &args, generation)["status"], "interrupted");
    for limit in [0, 21, u32::MAX] {
        query.limit = limit;
        assert_eq!(
            f.service
                .organization_list(OWNER, &query, generation, &running)
                .unwrap_err()
                .code,
            -32602
        );
    }
    query.limit = 20;
    assert!(
        f.service
            .organization_list("other-client", &query, generation, &running)
            .is_err()
    );
    let local = OrganizationListArgs {
        source_workspace_id: None,
        after: None,
        limit: 20,
    };
    assert_eq!(
        f.service
            .organization_list(OWNER, &local, generation, &running)
            .unwrap()["total"],
        0
    );
    f.unchanged();
    assert_eq!(f.targets(), 0);
    let f = f.reopen();
    assert!(
        f.service
            .organization_list(OWNER, &query, Uuid::new_v4(), &running)
            .is_err()
    );
    f.source_grant();
    assert!(
        f.service
            .organization_list(OWNER, &query, Uuid::new_v4(), &running)
            .is_err()
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(
        f.service
            .organization_list(OWNER, &query, Uuid::new_v4(), &running)
            .unwrap()["total"],
        21
    );
}

fn prepared(f: &Fixture, generation: Uuid) -> (OrganizationArgs, OrganizationRecord, Value) {
    f.all_grants();
    let (parent, _) = candidate_apply_kind_request(f, "active");
    let session = f
        .store
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "Organization accounting")
        .unwrap()
        .id;
    let args:OrganizationArgs=serde_json::from_value(json!({"source_workspace_id":f.source,"session_id":session,"job_id":parent["job"]["id"],
        "plan_digest":parent["plan_digest"],"expected_revision":parent["job"]["revision"],"operation_id":Uuid::new_v4(),
        "selection":{"provider_id":"test","model_id":"test"},"instructions":"organize"})).unwrap();
    let captured = f
        .service
        .organization_prepare(OWNER, args.clone(), generation)
        .unwrap();
    assert!(
        captured
            .input
            .unwrap()
            .to_string()
            .contains("FOREIGN_BODY_SECRET")
    );
    (args, captured.record, parent)
}
fn assets(f: &Fixture, args: &OrganizationArgs, generation: Uuid) -> crate::storage::AssetRef {
    let mut store = f.store.lock().unwrap();
    let request = store.put_asset(b"{\"frozen\":\"request\"}").unwrap();
    let response = store.put_asset(b"{\"frozen\":\"response\"}").unwrap();
    store
        .kb_organization_request(&args.reference(), generation, request)
        .unwrap();
    store
        .kb_organization_response(&args.reference(), generation, response.clone())
        .unwrap();
    response
}
fn edits(f: &Fixture, args: &OrganizationArgs) -> Vec<crate::kb::MergeCandidateContentEdit> {
    let primary:String=f.store.lock().unwrap().db.query_row("SELECT source_ref FROM kb_merge_units WHERE job_id=?1 AND kind='item' ORDER BY ordinal LIMIT 1",
        [args.job_id.to_string()],|r|r.get(0)).unwrap();
    serde_json::from_value(json!([{"source_item_id":primary,"fields":{"title":"Foreign organized","body":"PENDING_MODEL_RESULT",
        "process":"organized process","structure":"organized structure","relation_summary":"organized links"}}])).unwrap()
}
fn result(f: &Fixture, args: &OrganizationArgs, generation: Uuid) -> Value {
    f.service
        .organization_get(OWNER, &args.reference(), generation)
        .unwrap()
}

#[test]
fn organization_foreign_archived_source_preserved_and_reopen_requires_both_grants() {
    let f = fixture("workspace", false);
    let generation = Uuid::new_v4();
    let (args, _, parent) = prepared(&f, generation);
    let response = assets(&f, &args, generation);
    let saved = f
        .service
        .organization_finish(
            OWNER,
            &args.reference(),
            generation,
            edits(&f, &args),
            response,
            || Ok(()),
        )
        .unwrap();
    assert_eq!(saved.state, "completed");
    assert!(saved.candidate_job_id.is_some());
    f.unchanged();
    assert_eq!(f.targets(), 0);
    assert_eq!(
        f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":parent["job"]["id"]})
        )["job"]["status"],
        "cancelled"
    );
    let f = f.reopen();
    let next_generation = Uuid::new_v4();
    assert!(
        f.service
            .organization_get(OWNER, &args.reference(), next_generation)
            .is_err()
    );
    f.source_grant();
    assert!(
        f.service
            .organization_get(OWNER, &args.reference(), next_generation)
            .is_err()
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let status = result(&f, &args, next_generation);
    assert_eq!(status["status"], "completed");
    assert_eq!(status["candidate_job_id"], json!(saved.candidate_job_id));
    let replay = f
        .service
        .organization_prepare(OWNER, args, next_generation)
        .unwrap();
    assert!(replay.input.is_none());
    assert_eq!(replay.record.state, "completed");
    assert!(
        f.service
            .organization_get(
                "other-client",
                &replay.record.args.reference(),
                next_generation
            )
            .is_err()
    );
    f.unchanged();
    assert_eq!(f.targets(), 0);
}

#[test]
fn organization_candidate_transaction_failure_rolls_back_replacement_and_operation() {
    let f = fixture("", false);
    let generation = Uuid::new_v4();
    let (args, record, parent) = prepared(&f, generation);
    let before = f.ok(
        "kb.merge.get",
        json!({"source_workspace_id":f.source,"job_id":parent["job"]["id"]}),
    );
    let response = assets(&f, &args, generation);
    f.store.lock().unwrap().db.execute_batch("CREATE TEMP TRIGGER fail_organization_plan BEFORE INSERT ON kb_ops WHEN NEW.kind='kb.merge.candidate.organize.plan' BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(
        f.service
            .organization_finish(
                OWNER,
                &args.reference(),
                generation,
                edits(&f, &args),
                response,
                || Ok(())
            )
            .is_err()
    );
    let store = f.store.lock().unwrap();
    let count: u64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id=?1",
            [record.candidate_operation_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    store
        .db
        .execute_batch("DROP TRIGGER fail_organization_plan")
        .unwrap();
    drop(store);
    let f = f.reopen();
    f.all_grants();
    assert_eq!(
        f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":parent["job"]["id"]})
        ),
        before
    );
    assert_eq!(
        f.ok("kb.merge.list", json!({"source_workspace_id":f.source}))["total"],
        1
    );
    assert_eq!(result(&f, &args, Uuid::new_v4())["status"], "interrupted");
    f.unchanged();
}

#[test]
fn organization_read_reconciles_plan_commit_before_final_metadata_and_persists_completion() {
    reconcile_committed_candidate(false);
}

#[test]
fn organization_list_reconciles_committed_candidate_before_marking_it_interrupted() {
    reconcile_committed_candidate(true);
}

fn reconcile_committed_candidate(list: bool) {
    let f = fixture("", false);
    let generation = Uuid::new_v4();
    let (args, _, _) = prepared(&f, generation);
    let response = assets(&f, &args, generation);
    f.store.lock().unwrap().db.execute_batch("CREATE TEMP TRIGGER fail_organization_metadata BEFORE UPDATE ON kb_ops WHEN NEW.kind='kb.merge.candidate.organize' AND json_extract(NEW.result_json,'$.state')='completed' BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(
        f.service
            .organization_finish(
                OWNER,
                &args.reference(),
                generation,
                edits(&f, &args),
                response,
                || Ok(())
            )
            .is_err()
    );
    let stored: String = f
        .store
        .lock()
        .unwrap()
        .db
        .query_row(
            "SELECT json_extract(result_json,'$.state') FROM kb_ops WHERE operation_id=?1",
            [args.operation_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, "ready");
    let f = f.reopen();
    f.all_grants();
    let status = if list {
        let query = OrganizationListArgs {
            source_workspace_id: Some(f.source),
            after: None,
            limit: 20,
        };
        f.service
            .organization_list(OWNER, &query, Uuid::new_v4(), &BTreeSet::new())
            .unwrap()["operations"][0]
            .clone()
    } else {
        result(&f, &args, Uuid::new_v4())
    };
    assert_eq!(status["status"], "completed");
    assert_eq!(
        f.ok("kb.merge.list", json!({"source_workspace_id":f.source}))["total"],
        2
    );
    let stored: String = f
        .store
        .lock()
        .unwrap()
        .db
        .query_row(
            "SELECT json_extract(result_json,'$.state') FROM kb_ops WHERE operation_id=?1",
            [args.operation_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, "completed");
    f.unchanged();
    assert_eq!(f.targets(), 0);
    let mut next = args.clone();
    next.job_id = id(&status["candidate_job_id"]);
    next.operation_id = Uuid::new_v4();
    let plan = f.ok(
        "kb.merge.get",
        json!({"source_workspace_id":f.source,"job_id":next.job_id}),
    );
    next.plan_digest = plan["job"]["plan_digest"].as_str().unwrap().into();
    next.expected_revision = 1;
    assert!(
        f.service
            .organization_prepare(OWNER, next, Uuid::new_v4())
            .unwrap()
            .input
            .is_some()
    );
}

#[test]
fn organization_reopen_projects_incomplete_request_without_sending_and_rejects_receipt_collision() {
    for collision in [false, true] {
        let f = fixture("", false);
        let generation = Uuid::new_v4();
        let (args, record, _) = prepared(&f, generation);
        assets(&f, &args, generation);
        if collision {
            f.store.lock().unwrap().db.execute("INSERT INTO kb_ops(operation_id,scope_id,kind,digest,result_json,created_at) VALUES(?1,?2,'kb.merge.candidate.plan',?3,?4,?5)",
                params![record.candidate_operation_id.to_string(),f.scope.to_string(),"0".repeat(64),json!({"job":{"id":Uuid::new_v4()}}).to_string(),now_timestamp()]).unwrap();
        }
        let f = f.reopen();
        f.all_grants();
        let next = Uuid::new_v4();
        if collision {
            assert!(
                f.service
                    .organization_get(OWNER, &args.reference(), next)
                    .is_err()
            );
        } else {
            assert_eq!(result(&f, &args, next)["status"], "interrupted");
            let replay = f
                .service
                .organization_prepare(OWNER, args.clone(), next)
                .unwrap();
            assert!(replay.input.is_none());
            assert_eq!(replay.record.public(next)["status"], "interrupted");
        }
        assert_eq!(
            f.ok("kb.merge.list", json!({"source_workspace_id":f.source}))["total"],
            1
        );
        f.unchanged();
    }
}

#[test]
fn organization_final_save_checks_session_lifecycle_controls_live_grant_and_cancel() {
    for mutation in ["lifecycle", "stopped", "grant", "cancel", "admission"] {
        let f = fixture("", false);
        let generation = Uuid::new_v4();
        let (args, _, _) = prepared(&f, generation);
        let response = assets(&f, &args, generation);
        match mutation {
            "lifecycle" => {
                f.store
                    .lock()
                    .unwrap()
                    .apply_session_action(
                        args.session_id,
                        Uuid::new_v4(),
                        crate::journal::SessionAction::Archive,
                    )
                    .unwrap();
            }
            "stopped" => {
                f.store
                    .lock()
                    .unwrap()
                    .set_control(
                        args.session_id,
                        crate::storage::ControlFlag::UserStopped,
                        true,
                    )
                    .unwrap();
            }
            "grant" => {
                f.service.grants().clear_subject(OWNER);
            }
            "cancel" => {
                f.service
                    .organization_cancel(OWNER, &args.reference(), generation)
                    .unwrap();
            }
            _ => {}
        }
        assert!(
            f.service
                .organization_finish(
                    OWNER,
                    &args.reference(),
                    generation,
                    edits(&f, &args),
                    response,
                    || {
                        if mutation == "admission" {
                            Err(RpcError::new(
                                crate::wire::CONFLICT,
                                "fixture admission refusal",
                            ))
                        } else {
                            Ok(())
                        }
                    }
                )
                .is_err(),
            "{mutation} was not rejected"
        );
        f.all_grants();
        assert_eq!(
            f.ok("kb.merge.list", json!({"source_workspace_id":f.source}))["total"],
            1
        );
        f.unchanged();
        assert_eq!(f.targets(), 0);
    }
}

#[test]
fn organization_reconcile_recovers_oversized_plan_over_64kib() {
    let f = fixture("", false);
    let generation = Uuid::new_v4();
    let (args, record, _) = prepared(&f, generation);
    let response = assets(&f, &args, generation);
    // Make the organized candidate edits exceed 64 KiB so the full plan
    // response would have been truncated by `bounded_result`.
    let mut big_edits = edits(&f, &args);
    let large_text = "A".repeat(40 * 1024);
    for edit in &mut big_edits {
        edit.fields.insert("body".to_owned(), large_text.clone());
        edit.fields.insert("process".to_owned(), large_text.clone());
    }
    f.store.lock().unwrap().db.execute_batch("CREATE TEMP TRIGGER fail_organization_metadata BEFORE UPDATE ON kb_ops WHEN NEW.kind='kb.merge.candidate.organize' AND json_extract(NEW.result_json,'$.state')='completed' BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(
        f.service
            .organization_finish(
                OWNER,
                &args.reference(),
                generation,
                big_edits,
                response,
                || Ok(())
            )
            .is_err()
    );
    // Verify the persisted `kb.merge.candidate.organize.plan` receipt kept
    // `job.id` cleanly without `_pa_ledger` truncation.
    let stored_plan: String = f
        .store
        .lock()
        .unwrap()
        .db
        .query_row(
            "SELECT result_json FROM kb_ops WHERE operation_id=?1",
            [record.candidate_operation_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let plan_value: Value = serde_json::from_str(&stored_plan).unwrap();
    assert!(plan_value.get("_pa_ledger").is_none());
    let expected_job_id = plan_value["job"]["id"].clone();
    assert!(expected_job_id.as_str().is_some());

    // Reopen and reconcile: recovery must succeed and preserve candidate_job_id.
    let f = f.reopen();
    f.all_grants();
    let status = result(&f, &args, Uuid::new_v4());
    assert_eq!(status["status"], "completed");
    assert_eq!(status["candidate_job_id"], expected_job_id);
}
