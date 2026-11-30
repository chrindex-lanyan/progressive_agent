use super::merge_candidate_plan_tests::{preview, request};
use super::*;

fn confirmation(f: &Fixture, plan: &Value) -> Value {
    let targets: BTreeSet<_> = plan["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["kind"] == "item")
        .map(|u| u["target_id"].as_str().unwrap())
        .collect();
    let reviews: Vec<_> = targets.into_iter().map(|target| {
        let review = f.ok("kb.merge.candidate.review", json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"target_item_id":target}));
        json!({"target_item_id":target,"review_digest":review["review_digest"]})
    }).collect();
    json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"expected_revision":plan["job"]["revision"],
        "target_reviews":reviews,"operation_id":Uuid::new_v4(),"confirm":true})
}

fn target_for(plan: &Value, source: Uuid) -> Value {
    plan["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["kind"] == "item" && u["source_ref"] == json!(source))
        .unwrap()["target_id"]
        .clone()
}

fn global_item(f: &Fixture, name: &str) -> Value {
    let category =
        f.ok("kb.category.create", json!({"scope":"global","name":name}))["category"]["id"].clone();
    f.ok("kb.item.create",json!({"scope":"global","category_id":category,"title":name,"body":"before",
        "process":"steps","structure":"parts","relation_summary":"links","status":"active","related_labels":["SHARED","retained"]}))["item"]["id"].clone()
}

#[test]
fn merge_candidate_content_edits_preserve_originals_and_require_complete_target_review_before_atomic_application()
 {
    let f = fixture();
    let cat = f.category("Organized targets", None).0;
    let source = f.item(cat, "Original title", "ORIGINAL_SOURCE", "active").0;
    let original = f.ok("kb.item.get", json!({"id":source}));
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let mut args = request(&preview(&f, &[(source, "active")]));
    let body = format!(
        "{}UNEXPOSED_END_OF_ORGANIZED_CONTENT",
        "整理后的正文🙂\n".repeat(1800)
    );
    args["content_edits"] =
        json!([{"source_item_id":source,"fields":{"title":"Organized title","body":body}}]);
    let plan = f.ok("kb.merge.candidate.plan", args.clone());
    assert_eq!(
        plan["job"]["candidate_review"]["projections"][0]["fields"]["body"]["excerpt"],
        "ORIGINAL_SOURCE"
    );
    let edits = &plan["selection"]["candidate_source"]["content_edits"];
    assert_eq!(edits["version"], 1);
    assert_eq!(edits["items"][0]["fields"]["body"]["bytes"], body.len());
    assert!(
        !plan
            .to_string()
            .contains("UNEXPOSED_END_OF_ORGANIZED_CONTENT")
    );
    assert_eq!(f.ok("kb.item.list", json!({"scope":"global"}))["total"], 0);
    let target = target_for(&plan, source);
    let query = json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"target_item_id":target});
    let review = f.ok("kb.merge.candidate.review", query.clone());
    assert_eq!(review["fields"]["title"]["excerpt"], "Organized title");
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let page=f.ok("kb.merge.candidate.review.content",json!({"review":query,"expected_review_digest":review["review_digest"],"field":"body",
            "fingerprint":{"bytes":review["fields"]["body"]["bytes"],"sha256":review["fields"]["body"]["sha256"]},"offset":offset,"limit":16384}));
        text.push_str(page["text"].as_str().unwrap());
        offset = page["next_offset"].as_u64().unwrap();
        if page["eof"] == true {
            break;
        }
    }
    assert_eq!(text, body);
    let apply = confirmation(&f, &plan);
    let result = f.ok("kb.merge.candidate.apply", apply.clone());
    assert_eq!(result["job"]["status"], "completed");
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(after["item"]["title"], "Organized title");
    assert_eq!(after["item"]["body"], body);
    assert_eq!(after["item"]["process"], original["item"]["process"]);
    assert_eq!(f.ok("kb.item.get", json!({"id":source})), original);
    assert_eq!(f.ok("kb.merge.candidate.apply", apply), result);
}

#[test]
fn merge_candidate_content_edits_apply_only_to_group_primary_and_preserve_all_origin_collections() {
    let f = fixture();
    let cat = f.category("Organized group", None).0;
    let primary = f.item(cat, "Primary", "primary body", "active").0;
    let secondary = f.item(cat, "Secondary", "secondary body", "draft").0;
    f.ok(
        "kb.item.update",
        json!({"id":primary,"expected_revision":1,"related_labels":["primary label"]}),
    );
    f.ok(
        "kb.item.update",
        json!({"id":secondary,"expected_revision":1,"related_labels":["secondary label"]}),
    );
    let before = [
        f.ok("kb.item.get", json!({"id":primary})),
        f.ok("kb.item.get", json!({"id":secondary})),
    ];
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let target = global_item(&f, "Existing organized target");
    let mut args = request(&preview(&f, &[(primary, "active"), (secondary, "draft")]));
    args["item_groups"] = json!([{"source_item_ids":[primary,secondary],"primary_source_item_id":primary,"target_item_id":target,"expected_target_revision":1}]);
    args["content_edits"] = json!([{"source_item_id":secondary,"fields":{"body":"organized"}}]);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args.clone())),
        "kb_merge_candidate_edit_target_invalid"
    );
    args["content_edits"][0]["source_item_id"] = json!(primary);
    let plan = f.ok("kb.merge.candidate.plan", args);
    let applied = f.ok("kb.merge.candidate.apply", confirmation(&f, &plan));
    assert_eq!(applied["job"]["status"], "completed");
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(after["item"]["body"], "organized");
    assert_eq!(after["item"]["title"], "Primary");
    assert_eq!(after["item"]["revision"], 2);
    let labels = after["item"]["related_labels"].as_array().unwrap();
    for label in ["primary label", "secondary label", "retained"] {
        assert!(labels.contains(&json!(label)));
    }
    assert_eq!(f.ok("kb.item.get", json!({"id":primary})), before[0]);
    assert_eq!(f.ok("kb.item.get", json!({"id":secondary})), before[1]);
}

#[test]
fn merge_candidate_apply_active_and_draft_sources_remap_their_relation_without_mutating_either_source()
 {
    let f = fixture();
    let cat = f.category("Unified organization", None).0;
    let active = f.item(cat, "Current source", "active body", "active").0;
    let draft = f.item(cat, "Draft endpoint", "draft body", "draft").0;
    f.ok("kb.relation.create",json!({"from_item_id":active,"to_item_id":draft,"relation_type":"association","process_note":"source edge","structure_note":"pair"}));
    let before_active = f.ok("kb.item.get", json!({"id":active}));
    let before_draft = f.ok("kb.item.get", json!({"id":draft}));
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let p = preview(&f, &[(active, "active"), (draft, "draft")]);
    let mut pending = request(&p);
    pending["content_edits"] =
        json!([{"source_item_id":active,"fields":{"body":"organized active body"}}]);
    let plan = f.ok("kb.merge.candidate.plan", pending);
    assert_eq!(plan["conflicts"], json!([]));
    assert_eq!(plan["selection"]["active_only"], false);
    let args = confirmation(&f, &plan);
    let result = f.ok("kb.merge.candidate.apply", args.clone());
    assert_eq!(result["job"]["status"], "completed");
    let target = f.ok(
        "kb.item.get",
        json!({"scope":"global","id":target_for(&plan,active)}),
    );
    assert_eq!(target["item"]["body"], "organized active body");
    assert_eq!(
        target["item"]["relations"][0]["to_item_id"],
        target_for(&plan, draft)
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":active})), before_active);
    assert_eq!(f.ok("kb.item.get", json!({"id":draft})), before_draft);
    assert_eq!(f.ok("kb.merge.candidate.apply", args), result);
    assert_eq!(
        static_code(&f.err(
            "kb.merge.apply",
            json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true})
        )),
        "kb_merge_candidate_review_required"
    );
}

#[test]
fn merge_candidate_apply_active_source_status_change_rejects_prior_confirmation_and_keeps_targets_empty()
 {
    let f = fixture();
    let cat = f.category("Source versions", None).0;
    let active = f.item(cat, "Current", "body", "active").0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(active, "active")])),
    );
    let args = confirmation(&f, &plan);
    f.ok(
        "kb.item.update",
        json!({"id":active,"expected_revision":1,"status":"draft"}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.apply", args)),
        "kb_merge_candidate_stale"
    );
    assert_eq!(f.ok("kb.item.list", json!({"scope":"global"}))["total"], 0);
    let job = f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"].clone();
    assert_eq!(job, plan["job"]);
}

#[test]
fn merge_candidate_apply_mixed_virtual_relations_and_evidence_match_review_without_approving_sources()
 {
    let f = fixture();
    let cat = f.category("Candidate application", None).0;
    let draft = f.item(cat, "Draft", "draft body", "draft").0;
    let base = f.item(cat, "Proposal base", "base body", "active").0;
    let proof = f.ok(
        "kb.evidence.add",
        json!({"item_id":draft,"kind":"manual","locator":"endpoint proof"}),
    )["evidence"]["id"]
        .clone();
    let p=f.ok("kb.proposal.create",json!({"target_item_id":base,"base_revision":1,"candidate":{"category_id":cat,"title":"Proposed target","body":"proposed body",
        "process":"steps","structure":"parts","relation_summary":"links","evidence":[{"kind":"manual","locator":"virtual evidence"}],
        "relations":[{"to_item_id":draft,"relation_type":"association","process_note":"virtual relation","structure_note":"why","evidence_ids":[proof]}],
        "relation_endpoint_revisions":[{"item_id":draft,"revision":item_revision(&f,draft)}]},"reason":"independent target review"}))["proposal"].clone();
    let pid: Uuid = serde_json::from_value(p["id"].clone()).unwrap();
    let logical: Uuid = serde_json::from_value(p["target_item_id"].clone()).unwrap();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft"), (pid, "proposal")])),
    );
    assert_eq!(plan["conflicts"], json!([]));
    let before = f.ok("kb.item.get", json!({"id":draft}));
    let base_before = f.ok("kb.item.get", json!({"id":base}));
    let args = confirmation(&f, &plan);
    let mut incomplete = args.clone();
    incomplete["target_reviews"].as_array_mut().unwrap().pop();
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.apply", incomplete)),
        "kb_merge_candidate_confirmation_stale"
    );
    let result = f.ok("kb.merge.candidate.apply", args.clone());
    assert_eq!(result["job"]["status"], "completed");
    assert_eq!(result["applied"], true);
    assert_eq!(result["atomic"], true);
    assert_eq!(
        result["job"]["candidate_application"]["operation_id"],
        args["operation_id"]
    );
    assert_eq!(result["job"]["counts"]["applied"], 3);
    assert_eq!(f.ok("kb.item.get", json!({"id":draft})), before);
    assert_eq!(f.ok("kb.item.get", json!({"id":base})), base_before);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":pid}))["proposal"],
        p
    );
    let target = f.ok(
        "kb.item.get",
        json!({"scope":"global","id":target_for(&plan,logical)}),
    );
    assert_eq!(target["item"]["body"], "proposed body");
    assert_eq!(target["item"]["status"], "active");
    assert_eq!(target["item"]["evidence"][0]["locator"], "virtual evidence");
    assert_eq!(
        target["item"]["relations"][0]["process_note"],
        "virtual relation"
    );
    assert_eq!(
        target["item"]["relations"][0]["to_item_id"],
        target_for(&plan, draft)
    );
    let audits = f
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Global)
        .unwrap();
    assert_eq!(f.ok("kb.merge.candidate.apply", args.clone()), result);
    let mut reordered = args.clone();
    reordered["target_reviews"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_eq!(f.ok("kb.merge.candidate.apply", reordered), result);
    assert_eq!(
        f.storage
            .lock()
            .unwrap()
            .kb_test_audits(KbScope::Global)
            .unwrap(),
        audits
    );
    let mut changed = args;
    changed["expected_revision"] = json!(2);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.apply", changed)),
        "kb_operation_reused"
    );
    assert_eq!(
        static_code(&f.err(
            "kb.merge.apply",
            json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true})
        )),
        "kb_merge_candidate_review_required"
    );
}

#[test]
fn merge_candidate_apply_primary_group_keeps_all_origins_and_independent_collections() {
    let f = fixture();
    let cat = f.category("Grouped apply", None).0;
    let a = f.item(cat, "Primary", "primary body", "draft").0;
    let b = f.item(cat, "Secondary", "secondary body", "draft").0;
    let c = f.item(cat, "Endpoint", "endpoint body", "draft").0;
    for (id, label) in [(a, "shared"), (b, "secondary")] {
        f.ok(
            "kb.item.update",
            json!({"id":id,"expected_revision":1,"related_labels":[label]}),
        );
        f.ok(
            "kb.evidence.add",
            json!({"item_id":id,"kind":"manual","locator":label}),
        );
    }
    let source_relation:Uuid=serde_json::from_value(f.ok("kb.relation.create",json!({"from_item_id":b,"to_item_id":c,"relation_type":"association","process_note":"mapped","structure_note":"edge"}))["relation"]["id"].clone()).unwrap();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let target = global_item(&f, "Group target");
    let end = global_item(&f, "Group endpoint");
    f.ok(
        "kb.evidence.add",
        json!({"scope":"global","item_id":target,"kind":"manual","locator":"retained proof"}),
    );
    let revision =
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["revision"].clone();
    let end_revision =
        f.ok("kb.item.get", json!({"scope":"global","id":end}))["item"]["revision"].clone();
    let before: Vec<_> = [a, b, c]
        .iter()
        .map(|id| f.ok("kb.item.get", json!({"id":id})))
        .collect();
    let mut args = request(&preview(&f, &[(a, "draft"), (b, "draft"), (c, "draft")]));
    args["item_groups"] = json!([
        {"source_item_ids":[a,b],"primary_source_item_id":a,"target_item_id":target,"expected_target_revision":revision},
        {"source_item_ids":[c],"primary_source_item_id":c,"target_item_id":end,"expected_target_revision":end_revision}]);
    let plan = f.ok("kb.merge.candidate.plan", args);
    assert_eq!(plan["conflicts"], json!([]));
    let result = f.ok("kb.merge.candidate.apply", confirmation(&f, &plan));
    assert_eq!(result["job"]["status"], "completed");
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(after["item"]["body"], "primary body");
    assert_eq!(
        after["item"]["related_labels"],
        json!(["retained", "secondary", "SHARED"])
    );
    assert_eq!(after["item"]["evidence"].as_array().unwrap().len(), 3);
    let origins: BTreeSet<_> = result["job"]["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["kind"] == "item" && u["target_id"] == target && u["status"] == "applied")
        .map(|u| serde_json::from_value::<Uuid>(u["source_ref"].clone()).unwrap())
        .collect();
    assert_eq!(origins, BTreeSet::from([a, b]));
    assert_eq!(after["item"]["relations"][0]["to_item_id"], end);
    assert_eq!(after["item"]["relations"][0]["process_note"], "mapped");
    for (id, old) in [a, b, c].iter().zip(before) {
        assert_eq!(f.ok("kb.item.get", json!({"id":id})), old);
    }
    // A later candidate plan may update its own mapped edge, retaining the
    // target identity. Independent target edges are never silently replaced.
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_relation_process_note(KbScope::Workspace, source_relation, "mapped v2")
        .unwrap();
    let before: Vec<_> = [a, b, c]
        .iter()
        .map(|id| f.ok("kb.item.get", json!({"id":id})))
        .collect();
    let mut next = request(&preview(&f, &[(a, "draft"), (b, "draft"), (c, "draft")]));
    next["item_groups"] = plan["selection"]["update"]["item_groups"].clone();
    for group in next["item_groups"].as_array_mut().unwrap() {
        group["expected_target_revision"] = f.ok(
            "kb.item.get",
            json!({"scope":"global","id":group["target_item_id"]}),
        )["item"]["revision"]
            .clone();
    }
    let next = f.ok("kb.merge.candidate.plan", next);
    assert_eq!(next["conflicts"], json!([]));
    let edge = next["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["kind"] == "relation")
        .unwrap();
    assert_eq!(edge["action"], "update");
    assert_eq!(
        f.ok("kb.merge.candidate.apply", confirmation(&f, &next))["job"]["status"],
        "completed"
    );
    let updated = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(
        updated["item"]["relations"][0]["id"],
        after["item"]["relations"][0]["id"]
    );
    assert_eq!(updated["item"]["relations"][0]["process_note"], "mapped v2");
    for (id, old) in [a, b, c].iter().zip(before) {
        assert_eq!(f.ok("kb.item.get", json!({"id":id})), old);
    }
}

#[test]
fn merge_candidate_apply_requires_exact_confirmation_and_rejects_cancelled_or_conflicting_plans() {
    let f = fixture();
    let cat = f.category("Confirm candidate", None).0;
    let draft = f.item(cat, "Candidate", "body", "draft").0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    let args = confirmation(&f, &plan);
    let before = f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}));
    for (field, value) in [
        ("confirm", json!(false)),
        ("operation_id", json!(Uuid::nil())),
        ("expected_revision", json!(0)),
        ("target_reviews", json!([])),
        (
            "target_reviews",
            json!([args["target_reviews"][0], args["target_reviews"][0]]),
        ),
        ("unrecognized", json!(true)),
    ] {
        let mut bad = args.clone();
        bad[field] = value;
        assert_eq!(f.err("kb.merge.candidate.apply", bad).code, -32602);
    }
    for (field, value) in [
        ("plan_digest", json!("0".repeat(64))),
        ("expected_revision", json!(2)),
        (
            "target_reviews",
            json!([{"target_item_id":Uuid::new_v4(),"review_digest":"0".repeat(64)}]),
        ),
        (
            "target_reviews",
            json!([{"target_item_id":args["target_reviews"][0]["target_item_id"],"review_digest":"0".repeat(64)}]),
        ),
    ] {
        let mut bad = args.clone();
        bad[field] = value;
        assert_eq!(
            static_code(&f.err("kb.merge.candidate.apply", bad)),
            "kb_merge_candidate_confirmation_stale"
        );
    }
    assert_eq!(
        f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]})),
        before
    );
    f.ok(
        "kb.merge.cancel",
        json!({"job_id":plan["job"]["id"],"expected_revision":plan["job"]["revision"]}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.apply", args)),
        "kb_merge_candidate_confirmation_stale"
    );
    let other = f.item(cat, "Unselected", "body", "draft").0;
    f.ok("kb.relation.create",json!({"from_item_id":draft,"to_item_id":other,"relation_type":"association","process_note":"why","structure_note":"how"}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    assert!(!plan["conflicts"].as_array().unwrap().is_empty());
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.apply", confirmation(&f, &plan))),
        "kb_merge_candidate_conflict"
    );
    assert_eq!(f.ok("kb.item.list", json!({"scope":"global"}))["total"], 0);
}

#[test]
fn merge_candidate_apply_rechecks_source_target_and_reused_tag_spelling_without_writes() {
    for change in ["source", "target", "tag"] {
        let f = fixture();
        let cat = f.category("Versioned candidate", None).0;
        let draft = f.item(cat, "Candidate", "body", "draft").0;
        let tag = f.tag("shared").0;
        f.ok(
            "kb.item.update",
            json!({"id":draft,"expected_revision":1,"tags":[tag]}),
        );
        f.ok("grant.grant", json!({"scopes":["read","write"]}));
        let target = global_item(&f, "Versioned target");
        let target_tag =
            f.ok("kb.tag.create", json!({"scope":"global","name":"SHARED"}))["tag"].clone();
        let mut plan_args = request(&preview(&f, &[(draft, "draft")]));
        plan_args["item_mappings"] =
            json!([{"source_item_id":draft,"target_item_id":target,"expected_target_revision":1}]);
        let plan = f.ok("kb.merge.candidate.plan", plan_args);
        let args = confirmation(&f, &plan);
        match change {
            "source" => {
                f.ok(
                    "kb.item.update",
                    json!({"id":draft,"expected_revision":2,"body":"changed source"}),
                );
            }
            "target" => {
                f.ok("kb.item.update",json!({"scope":"global","id":target,"expected_revision":1,"body":"independent target"}));
            }
            _ => {
                f.ok("kb.tag.rename",json!({"scope":"global","id":target_tag["id"],"expected_revision":target_tag["revision"],"name":"Shared"}));
            }
        }
        let before = f.ok("kb.item.get", json!({"scope":"global","id":target}));
        let code = static_code(&f.err("kb.merge.candidate.apply", args)).to_owned();
        assert_eq!(
            code,
            match change {
                "source" => "kb_merge_candidate_stale",
                "target" => "kb_merge_mapping_revision_mismatch",
                _ => "kb_merge_candidate_review_stale",
            }
        );
        assert_eq!(
            f.ok("kb.item.get", json!({"scope":"global","id":target})),
            before
        );
        assert_eq!(
            f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"],
            plan["job"]
        );
    }
}

#[test]
fn merge_candidate_apply_requires_live_read_and_write_for_apply_and_receipt_replay() {
    let f = fixture();
    let cat = f.category("Candidate authority", None).0;
    let draft = f.item(cat, "Candidate", "body", "draft").0;
    let grants = f.ok("grant.grant", json!({"scopes":["read","write"]}))["grants"].clone();
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    let args = confirmation(&f, &plan);
    for access in ["read", "write"] {
        let grant = grants
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["scope"] == access)
            .unwrap();
        f.ok("grant.revoke", json!({"grant_id":grant["grant_id"]}));
        assert_eq!(
            static_code(&f.err("kb.merge.candidate.apply", args.clone())),
            "kb_grant_denied"
        );
        f.ok("grant.grant", json!({"scopes":[access]}));
    }
    assert_eq!(
        static_code(
            &f.service
                .handle("kb.merge.candidate.apply", args.clone(), "other-client")
                .unwrap_err()
        ),
        "kb_grant_denied"
    );
    let result = f.ok("kb.merge.candidate.apply", args.clone());
    f.service.grants.clear();
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.apply", args.clone())),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    assert_eq!(f.ok("kb.merge.candidate.apply", args), result);
}

#[test]
fn merge_candidate_apply_rechecks_saved_source_policy_and_target_archive_before_commit() {
    for scope in [KbScope::Workspace, KbScope::Global] {
        let f = fixture();
        let cat = f.category("Candidate archive", None).0;
        let draft = f.item(cat, "Candidate", "body", "draft").0;
        f.ok("grant.grant", json!({"scopes":["read","write"]}));
        let plan = f.ok(
            "kb.merge.candidate.plan",
            request(&preview(&f, &[(draft, "draft")])),
        );
        let args = confirmation(&f, &plan);
        f.storage
            .lock()
            .unwrap()
            .kb_test_set_archived(scope, true)
            .unwrap();
        let error = f.err("kb.merge.candidate.apply", args);
        assert_eq!(static_code(&error), "kb_scope_archived");
        assert_eq!(
            f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"],
            plan["job"]
        );
    }
}

#[test]
fn merge_candidate_apply_capacity_failure_rolls_back_all_units_and_preserves_retry_identity() {
    let f = fixture();
    let cat = f.category("Candidate capacity", None).0;
    let a = f.item(cat, "First", &"a".repeat(2000), "draft").0;
    let b = f.item(cat, "Second", &"b".repeat(2000), "draft").0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(a, "draft"), (b, "draft")])),
    );
    let args = confirmation(&f, &plan);
    let limited = KbService::new(
        f.storage.clone(),
        &f.workspace,
        KbLimits {
            max_total_bytes: 4096,
            max_item_bytes: 4096,
            evidence_max_bytes: 1024,
            revision_retention: 50,
        },
        f.protected_roots.clone(),
    )
    .unwrap();
    limited
        .handle("grant.grant", json!({"scopes":["read","write"]}), SUBJECT)
        .unwrap();
    let before = f.ok("kb.observe.summary", json!({"scope":"global"}));
    let ops = f.storage.lock().unwrap().kb_test_ops_count().unwrap();
    let error = limited
        .handle("kb.merge.candidate.apply", args.clone(), SUBJECT)
        .unwrap_err();
    assert_eq!(static_code(&error), "kb_capacity_full");
    assert_eq!(
        f.ok("kb.observe.summary", json!({"scope":"global"})),
        before
    );
    assert_eq!(
        f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"],
        plan["job"]
    );
    assert_eq!(f.storage.lock().unwrap().kb_test_ops_count().unwrap(), ops);
    assert_eq!(
        f.ok("kb.merge.candidate.apply", args)["job"]["counts"]["applied"],
        2
    );
}
