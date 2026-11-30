use super::*;

fn current(f: &Fixture, id: Uuid) -> Value {
    f.ok("kb.item.get", json!({"scope":"workspace","id":id}))["item"].clone()
}
fn patch_args(item: &Value, patch: Value) -> Value {
    json!({"target_item_id":item["id"],"base_revision":item["revision"],"reason":"explicit collection changes for review","candidate":{"collection_patch":patch}})
}
fn row(endpoint: Uuid) -> Value {
    json!({"to_item_id":endpoint,"relation_type":"association","direction":"forward","process_note":"new process","structure_note":"new structure","confidence":0.7,"evidence_ids":[]})
}
fn propose(f: &Fixture, args: Value) -> Result<Value, RpcError> {
    f.service
        .model_main_proposal_create(model_session(), Uuid::new_v4(), args)
}

#[test]
fn model_collections_preserve_unseen_records_and_apply_one_atomic_review() {
    let f = fixture();
    let category = f.category("Collection review", None).0;
    let target = f.item(category, "Target", "body", "active").0;
    let endpoints: Vec<Uuid> = (0..11)
        .map(|i| {
            f.item(category, &format!("Endpoint {i}"), "endpoint", "active")
                .0
        })
        .collect();
    let evidence:Vec<Value>=(0..6).map(|i|f.ok("kb.evidence.add",json!({"scope":"workspace","item_id":target,"kind":"manual","locator":format!("source {i}"),"excerpt":format!("original {i}"),"captured_at":"2026-11-01T00:00:00Z"}))["evidence"].clone()).collect();
    let incoming=f.ok("kb.relation.create",json!({"scope":"workspace","from_item_id":endpoints[10],"to_item_id":target,"relation_type":"association","process_note":"incoming","structure_note":"retain"}))["relation"].clone();
    let relations: Vec<Value> = (0..10)
        .map(|i| {
            let mut args = row(endpoints[i]);
            args["from_item_id"] = json!(target);
            args["scope"] = json!("workspace");
            if i == 2 {
                args["evidence_ids"] = json!([evidence[1]["id"]]);
            }
            f.ok("kb.relation.create", args)["relation"].clone()
        })
        .collect();
    let before = current(&f, target);
    let neighbor_before = current(&f, endpoints[2]);
    let projection = f
        .service
        .model_item_get(model_session(), json!({"id":target}))
        .unwrap();
    assert!(projection["item"]["evidence"].as_array().unwrap().len() < 6);
    assert!(projection["item"]["relations"].as_array().unwrap().len() < 11);
    let linked = projection["item"]["relations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == relations[2]["id"])
        .unwrap();
    assert_eq!(linked["evidence_ids"], json!([evidence[1]["id"]]));
    assert_eq!(linked["evidence_ids_omitted"], 0);
    let mut changed = row(endpoints[0]);
    changed["id"] = relations[0]["id"].clone();
    changed["process_note"] = json!("changed process");
    let bases: Vec<Value> = [endpoints[0], endpoints[1], endpoints[10]]
        .iter()
        .map(|id| json!({"item_id":id,"revision":current(&f,*id)["revision"]}))
        .collect();
    let args = patch_args(
        &before,
        json!({"evidence":{"upsert":[{"id":evidence[0]["id"],"kind":"manual","locator":"source 0 changed","excerpt":"new excerpt"},{"kind":"manual","locator":"new source","excerpt":"new evidence"}],"remove":[evidence[1]["id"]]},
        "relations":{"upsert":[changed,row(endpoints[10])],"remove":[relations[1]["id"]],"endpoint_revisions":bases}}),
    );
    let operation = Uuid::new_v4();
    let pending = f
        .service
        .model_main_proposal_create(model_session(), operation, args.clone())
        .unwrap();
    assert_eq!(pending["applied"], false);
    assert_eq!(pending["requires_review"], true);
    assert_eq!(current(&f, target), before);
    let proposal = f.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":pending["proposal_id"]}),
    )["proposal"]
        .clone();
    let candidate = &proposal["candidate"];
    assert_eq!(candidate["evidence"].as_array().unwrap().len(), 6);
    assert_eq!(candidate["relations"].as_array().unwrap().len(), 10);
    assert!(
        candidate["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == evidence[5]["id"] && e["excerpt"] == "original 5")
    );
    assert!(
        candidate["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == relations[9]["id"])
    );
    assert!(
        candidate["relations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["id"] != incoming["id"])
    );
    assert!(
        f.service
            .model_main_proposal_create(Uuid::new_v4(), operation, args.clone())
            .is_err()
    );
    f.ok("kb.proposal.approve",json!({"scope":"workspace","proposal_id":pending["proposal_id"],"expected_revision":proposal["revision"]}));
    let after = current(&f, target);
    assert_eq!(
        after["revision"].as_u64(),
        before["revision"].as_u64().map(|v| v + 1)
    );
    assert_eq!(after["relations"].as_array().unwrap().len(), 11);
    assert!(
        after["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == &incoming)
    );
    assert!(
        after["relations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == relations[2]["id"])
            .unwrap()["evidence_ids"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        current(&f, endpoints[2])["revision"].as_u64(),
        neighbor_before["revision"].as_u64().map(|v| v + 1)
    );
    assert_eq!(
        f.service
            .model_main_proposal_create(model_session(), operation, args)
            .unwrap(),
        pending
    );
}

#[test]
fn model_collections_reject_unknown_ids_stale_endpoints_and_invalid_input_without_writes() {
    let f = fixture();
    let category = f.category("Patch validation", None).0;
    let target = f.item(category, "Target", "body", "active").0;
    let endpoint = f.item(category, "Endpoint", "body", "active").0;
    let before = current(&f, target);
    let valid =
        json!({"evidence":{"upsert":[{"kind":"manual","locator":"new","excerpt":"explicit"}]}});
    let cases = vec![
        json!({}),
        Value::Null,
        json!({"evidence":null}),
        json!({"unknown":true}),
        json!({"evidence":{"upsert":[{"kind":"manual","locator":"missing excerpt"}]}}),
        json!({"evidence":{"remove":[Uuid::new_v4()]}}),
        json!({"evidence":{"remove":[target,target]}}),
        json!({"evidence":{"upsert":(0..17).map(|i|json!({"kind":"manual","locator":i.to_string(),"excerpt":"x"})).collect::<Vec<_>>()}}),
        json!({"relations":{"upsert":[row(endpoint)],"endpoint_revisions":[]}}),
        json!({"relations":{"upsert":[row(endpoint)],"endpoint_revisions":[{"item_id":endpoint,"revision":999}]}}),
        json!({"relations":{"upsert":[row(target)],"endpoint_revisions":[{"item_id":target,"revision":1}]}}),
    ];
    for patch in cases {
        assert!(
            propose(&f, patch_args(&before, patch.clone())).is_err(),
            "{patch}"
        );
    }
    assert!(
        f.service
            .model_proposal_create(
                model_session(),
                Uuid::new_v4(),
                patch_args(&before, valid.clone())
            )
            .is_err()
    );
    let mut stale = patch_args(&before, valid.clone());
    stale["base_revision"] = json!(0);
    assert!(propose(&f, stale).is_err());
    for key in ["scope", "subject", "operation_id"] {
        let mut args = patch_args(&before, valid.clone());
        args[key] = json!("forged");
        assert!(propose(&f, args).is_err());
    }
    assert_eq!(current(&f, target), before);
    assert_eq!(
        f.ok("kb.proposal.list", json!({"scope":"workspace"}))["total"],
        0
    );
    let pending = propose(&f, patch_args(&before, valid)).unwrap();
    f.ok("kb.proposal.reject",json!({"scope":"workspace","proposal_id":pending["proposal_id"],"expected_revision":1,"reason":"keep existing evidence"}));
    assert_eq!(current(&f, target), before);
}

#[test]
fn model_collections_bound_complete_materialization_and_preserve_scalar_operation_compatibility() {
    let f = fixture();
    let category = f.category("Bounded patch", None).0;
    let target = f.item(category, "Target", "body", "active").0;
    f.ok("kb.evidence.add",json!({"scope":"workspace","item_id":target,"kind":"manual","locator":"large retained","excerpt":"a".repeat(33*1024)}));
    let before = current(&f, target);
    let args = patch_args(
        &before,
        json!({"evidence":{"upsert":[{"kind":"manual","locator":"new","excerpt":"small"}]}}),
    );
    assert_eq!(
        static_code(&propose(&f, args).unwrap_err()),
        "kb_collection_candidate_too_large"
    );
    assert_eq!(current(&f, target), before);
    let scalar = json!({"target_item_id":target,"base_revision":before["revision"],"reason":"scalar remains compatible","candidate":{"body":"new body"}});
    let operation = Uuid::new_v4();
    let old = f
        .service
        .model_proposal_create(model_session(), operation, scalar.clone())
        .unwrap();
    assert_eq!(
        f.service
            .model_main_proposal_create(model_session(), operation, scalar)
            .unwrap(),
        old
    );
}

#[test]
fn model_collections_recheck_endpoints_and_capacity_at_approval_without_partial_effects() {
    let f = fixture();
    let category = f.category("Patch CAS", None).0;
    let target = f.item(category, "Target", "body", "active").0;
    let endpoint = f.item(category, "Endpoint", "body", "active").0;
    let before = current(&f, target);
    let endpoint_before = current(&f, endpoint);
    let pending = propose(&f, patch_args(&before, json!({
        "evidence":{"upsert":[{"kind":"manual","locator":"new source","excerpt":"pending evidence"}]},
        "relations":{"upsert":[row(endpoint)],"endpoint_revisions":[{"item_id":endpoint,"revision":endpoint_before["revision"]}]}
    }))).unwrap();
    f.ok("kb.item.update", json!({"scope":"workspace","id":endpoint,"expected_revision":endpoint_before["revision"],"body":"changed after proposal"}));
    let error = f.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":pending["proposal_id"],"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_proposal_endpoint_conflict");
    assert_eq!(current(&f, target), before);
    assert_eq!(
        f.ok(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":pending["proposal_id"]})
        )["proposal"]["status"],
        "pending_review"
    );

    let f = fixture_with(KbLimits {
        max_total_bytes: 10_000_000,
        max_item_bytes: 2_000,
        evidence_max_bytes: 1024,
        revision_retention: 50,
    });
    let category = f.category("Patch capacity", None).0;
    let target = f.item(category, "Target", "body", "active").0;
    let before = current(&f, target);
    let pending=propose(&f,patch_args(&before,json!({"evidence":{"upsert":(0..3).map(|i|json!({"kind":"manual","locator":format!("source {i}"),"excerpt":"x".repeat(900)})).collect::<Vec<_>>()}}))).unwrap();
    let error = f.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":pending["proposal_id"],"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_item_too_large");
    assert_eq!(current(&f, target), before);
    assert_eq!(
        f.ok(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":pending["proposal_id"]})
        )["proposal"]["status"],
        "pending_review"
    );
}

#[test]
fn model_collections_reads_bound_relation_evidence_links_and_report_exact_omissions() {
    let f = fixture();
    let category = f.category("Bounded relation evidence", None).0;
    let target = f.item(category, "Target", "body", "active").0;
    let endpoint = f.item(category, "Endpoint", "body", "active").0;
    let ids:Vec<Value>=(0..17).map(|i|f.ok("kb.evidence.add",json!({"scope":"workspace","item_id":target,"kind":"manual","locator":format!("source {i}"),"excerpt":"evidence"}))["evidence"]["id"].clone()).collect();
    let mut relation = row(endpoint);
    relation["scope"] = json!("workspace");
    relation["from_item_id"] = json!(target);
    relation["evidence_ids"] = json!(ids);
    f.ok("kb.relation.create", relation);
    let read = f
        .service
        .model_item_get(model_session(), json!({"id":target}))
        .unwrap();
    let links = read["item"]["relations"][0]["evidence_ids"]
        .as_array()
        .unwrap();
    assert_eq!(links.len(), 16);
    assert!(links.iter().all(|id| ids.contains(id)));
    assert_eq!(read["item"]["relations"][0]["evidence_ids_omitted"], 1);
    assert_eq!(read["omitted"]["relation_evidence_ids"], 1);
    assert_eq!(read["truncated"], true);
    assert!(serde_json::to_vec(&read).unwrap().len() <= 32 * 1024);
}
