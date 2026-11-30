use super::*;

pub(super) fn preview(f: &Fixture, ids: &[(Uuid, &str)]) -> Value {
    let mut refs = Vec::new();
    let mut scope = Value::Null;
    for (id, kind) in ids {
        let page = f.ok("kb.merge.candidate.list", json!({"kind":kind}));
        scope = page["source_scope_id"].clone();
        let row = page["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(id))
            .unwrap();
        let mut r = json!({"kind":kind,"id":id,"expected_revision":row["revision"]});
        if *kind == "proposal" {
            r["expected_candidate_digest"] = row["candidate_digest"].clone();
        }
        refs.push(r);
    }
    f.ok(
        "kb.merge.candidate.preview",
        json!({"expected_source_scope_id":scope,"candidates":refs}),
    )
}

pub(super) fn request(preview: &Value) -> Value {
    json!({"expected_source_scope_id":preview["source_scope_id"],"expected_source_policy":preview["source_policy"],
        "expected_preview_digest":preview["preview_digest"],"candidates":preview["selection"],"operation_id":Uuid::new_v4()})
}

fn cancel(f: &Fixture, plan: &Value) {
    f.ok("grant.grant", json!({"scopes":["write"]}));
    f.ok(
        "kb.merge.cancel",
        json!({"job_id":plan["job"]["id"],"expected_revision":plan["job"]["revision"]}),
    );
}

#[test]
fn merge_candidate_content_edits_reject_unknown_fields_duplicates_wrong_sources_and_oversized_snapshots()
 {
    let f = fixture_with(KbLimits {
        max_item_bytes: 4 * 1024 * 1024,
        ..KbLimits::default()
    });
    let category = f.category("Text organization", None).0;
    let source = f.item(category, "Source", "s", "active").0;
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let selected = preview(&f, &[(source, "active")]);
    let before = f.ok("kb.merge.list", json!({}));
    for edits in [
        json!([]),
        json!([{"source_item_id":source,"fields":{}}]),
        json!([{"source_item_id":source,"fields":{"body":null}}]),
        json!([{"source_item_id":source,"fields":{"body":"new","confidence":1}}]),
        json!([{"source_item_id":source,"fields":{"status":"active"}}]),
        json!([{"source_item_id":source,"fields":{"body":"new"},"approved":true}]),
        json!([{"source_item_id":source,"fields":{"title":" spaced "}}]),
        json!([{"source_item_id":source,"fields":{"process":"  "}}]),
        json!([{"source_item_id":source,"fields":{"title":"x".repeat(1025)}}]),
        json!([{"source_item_id":source,"fields":{"body":"x".repeat(1024*1024)}}]),
        json!([{"source_item_id":source,"fields":{"body":"a"}},{"source_item_id":source,"fields":{"body":"b"}}]),
        json!([{"source_item_id":Uuid::nil(),"fields":{"body":"a"}}]),
        json!([{"source_item_id":Uuid::new_v4(),"fields":{"body":"a"}}]),
    ] {
        let mut args = request(&selected);
        args["content_edits"] = edits;
        f.err("kb.merge.candidate.plan", args);
        assert_eq!(f.ok("kb.merge.list", json!({})), before);
    }
    // Count original text and pending replacements together, not only the
    // smaller projected target; exceeding the shared snapshot writes no job.
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":1,"body":"a".repeat(550_000)}),
    );
    let mut args = request(&preview(&f, &[(source, "active")]));
    args["content_edits"] =
        json!([{"source_item_id":source,"fields":{"body":"b".repeat(550_000)}}]);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args)),
        "kb_merge_candidate_snapshot_limit"
    );
    assert_eq!(f.ok("kb.merge.list", json!({})), before);
}

#[test]
fn merge_candidate_content_edits_bind_even_unchanged_source_references_and_do_not_hide_source_changes()
 {
    let f = fixture();
    let category = f.category("Edited versions", None).0;
    let source = f.item(category, "Source", "original", "active").0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let selected = preview(&f, &[(source, "active")]);
    let mut args = request(&selected);
    args["content_edits"] = json!([{"source_item_id":source,"fields":{"body":"pending text"}}]);
    let plan = f.ok("kb.merge.candidate.plan", args.clone());
    assert_eq!(f.ok("kb.merge.candidate.plan", args.clone()), plan);
    args["content_edits"][0]["fields"]["body"] = json!("different text");
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args)),
        "kb_operation_reused"
    );
    let query = json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"target_item_id":plan["units"][0]["target_id"]});
    assert_eq!(
        f.ok("kb.merge.candidate.review", query.clone())["fields"]["body"]["excerpt"],
        "pending text"
    );
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":1,"body":"source changed"}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review", query)),
        "kb_merge_candidate_stale"
    );
    assert_eq!(f.ok("kb.item.list", json!({"scope":"global"}))["total"], 0);
    assert_eq!(
        f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"],
        plan["job"]
    );
}

#[test]
fn merge_candidate_plan_saves_mixed_sources_and_replays_without_approving_or_writing_targets() {
    let f = fixture();
    let category = f.category("Candidate plans", None).0;
    let draft = f.item(category, "Draft plan", "DRAFT_PLAN_BODY", "draft").0;
    let proposal=f.ok("kb.proposal.create",json!({"candidate":{"category_id":category,"title":"Proposal plan","body":"PROPOSAL_PLAN_BODY",
        "process":"Steps","structure":"Parts","relation_summary":"Links","evidence":[{"kind":"manual","locator":"new proof"}]},"reason":"review independently"}))["proposal"].clone();
    let proposal_id = proposal["id"].as_str().unwrap().parse().unwrap();
    let p = preview(&f, &[(draft, "draft"), (proposal_id, "proposal")]);
    let args = request(&p);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args.clone())),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let before = f.ok("kb.observe.summary", json!({"scope":"global"}));
    let source = f.ok("kb.item.get", json!({"id":draft}));
    let planned = f.ok("kb.merge.candidate.plan", args.clone());
    assert_eq!(planned["job"]["status"], "planned");
    assert_eq!(
        planned["job"]["candidate_review"]["status"],
        "pending_review"
    );
    assert_eq!(
        planned["job"]["candidate_review"]["active_apply_allowed"],
        false
    );
    assert_eq!(planned["selection"]["active_only"], false);
    assert_eq!(
        planned["selection"]["candidate_source"]["origins"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(planned["counts"]["items"], 2);
    assert_eq!(planned["counts"]["evidence"], 1);
    assert_eq!(planned["conflicts"], json!([]));
    assert_eq!(f.ok("kb.merge.candidate.plan", args.clone()), planned);
    let loaded = f.ok("kb.merge.get", json!({"job_id":planned["job"]["id"]}));
    assert_eq!(loaded["job"], planned["job"]);
    assert_eq!(f.ok("kb.item.get", json!({"id":draft})), source);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":proposal_id}))["proposal"],
        proposal
    );
    assert_eq!(
        f.ok("kb.observe.summary", json!({"scope":"global"})),
        before
    );
    f.ok("grant.grant", json!({"scopes":["write"]}));
    assert_eq!(static_code(&f.err("kb.merge.apply",json!({"job_id":planned["job"]["id"],"plan_digest":planned["plan_digest"],"confirm":true}))),"kb_merge_candidate_review_required");
    assert_eq!(
        f.ok("kb.merge.get", json!({"job_id":planned["job"]["id"]})),
        loaded
    );
    assert_eq!(
        f.ok("kb.observe.summary", json!({"scope":"global"})),
        before
    );
    let mut changed = args;
    changed["expected_preview_digest"] = json!("a".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", changed)),
        "kb_operation_reused"
    );
    cancel(&f, &planned);
}

#[test]
fn merge_candidate_plan_materializes_patch_over_base_and_rejects_stale_or_duplicate_representations()
 {
    let f = fixture();
    let category = f.category("Patch base", None).0;
    let draft = f.item(category, "Inherited title", "base body", "draft").0;
    let base = f.ok("kb.item.get", json!({"id":draft}))["item"].clone();
    let p=f.ok("kb.proposal.create",json!({"target_item_id":draft,"base_revision":base["revision"],"candidate":{"body":"patched body","related_labels":["union label"]},"reason":"patch"}))["proposal"].clone();
    let id = p["id"].as_str().unwrap().parse().unwrap();
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let duplicate = request(&preview(&f, &[(draft, "draft"), (id, "proposal")]));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", duplicate)),
        "kb_merge_candidate_identity_conflict"
    );
    let selected = preview(&f, &[(id, "proposal")]);
    let args = request(&selected);
    let planned = f.ok("kb.merge.candidate.plan", args.clone());
    let fields = &planned["job"]["candidate_review"]["projections"][0]["fields"];
    assert_eq!(fields["title"]["excerpt"], "Inherited title");
    assert_eq!(fields["body"]["excerpt"], "patched body");
    assert_eq!(fields["process"]["excerpt"], base["process"]);
    assert_eq!(planned["units"][0]["source_ref"], json!(draft));
    cancel(&f, &planned);
    f.ok(
        "kb.item.update",
        json!({"id":draft,"expected_revision":base["revision"],"body":"independent change"}),
    );
    let mut fresh = request(&preview(&f, &[(id, "proposal")]));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", fresh.clone())),
        "kb_proposal_base_mismatch"
    );
    fresh["expected_preview_digest"] = selected["preview_digest"].clone();
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", fresh)),
        "kb_merge_candidate_preview_stale"
    );
}

#[test]
fn merge_candidate_plan_records_incomplete_fields_and_unmapped_relations() {
    let f = fixture();
    let category = f.category("Incomplete candidates", None).0;
    let draft = f.ok(
        "kb.item.create",
        json!({"category_id":category,"title":"Incomplete","status":"draft"}),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let other = f.item(category, "Unselected endpoint", "body", "active").0;
    f.ok("kb.relation.create",json!({"from_item_id":draft,"to_item_id":other,"relation_type":"association","process_note":"why","structure_note":"how"}));
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let planned = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    let conflicts = planned["conflicts"].as_array().unwrap();
    assert_eq!(
        conflicts
            .iter()
            .filter(|c| c["code"] == "kb_merge_candidate_incomplete")
            .count(),
        3
    );
    assert_eq!(
        conflicts
            .iter()
            .filter(|c| c["code"] == "kb_merge_candidate_relation_unmapped")
            .count(),
        1
    );
    assert_eq!(planned["counts"]["relations"], 0);
    assert!(
        planned["job"]["candidate_review"]["projections"][0]["fields"]["relations"]["bytes"]
            .as_u64()
            .unwrap()
            > 2
    );
    cancel(&f, &planned);
}

#[test]
fn merge_candidate_plan_checks_policy_preview_and_target_versions_before_persisting() {
    let f = fixture();
    let category = f.category("Bound candidate plan", None).0;
    let draft = f.item(category, "Source", "body", "draft").0;
    let selected = preview(&f, &[(draft, "draft")]);
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    for (field, value, code) in [
        (
            "expected_source_scope_id",
            json!(Uuid::new_v4()),
            "kb_merge_candidate_source_mismatch",
        ),
        (
            "expected_preview_digest",
            json!("0".repeat(64)),
            "kb_merge_candidate_preview_stale",
        ),
    ] {
        let mut args = request(&selected);
        args[field] = value;
        assert_eq!(static_code(&f.err("kb.merge.candidate.plan", args)), code);
    }
    let mut args = request(&selected);
    args["expected_source_policy"]["workspace_revision"] = json!(99);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args)),
        "kb_merge_candidate_policy_stale"
    );
    let target_category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Existing targets"}),
    )["category"]["id"]
        .clone();
    let target:Uuid=serde_json::from_value(f.ok("kb.item.create",json!({"scope":"global","category_id":target_category,
        "title":"Existing target","body":"target","process":"steps","structure":"parts","relation_summary":"links","status":"active"}))["item"]["id"].clone()).unwrap();
    let mut args = request(&selected);
    args["item_mappings"] =
        json!([{"source_item_id":draft,"target_item_id":target,"expected_target_revision":2}]);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args.clone())),
        "kb_merge_mapping_revision_mismatch"
    );
    assert_eq!(f.ok("kb.merge.list", json!({}))["jobs"], json!([]));
    args["item_mappings"][0]["expected_target_revision"] = json!(1);
    let plan = f.ok("kb.merge.candidate.plan", args);
    assert_eq!(plan["units"][0]["action"], "update");
    assert_eq!(plan["units"][0]["target_id"], json!(target));
    assert!(
        plan["target_changes"][0]["replacements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["field"] == "body")
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["body"],
        "target"
    );
}

#[test]
fn merge_candidate_plan_primary_groups_keep_all_origins_and_report_self_relations() {
    let f = fixture();
    let category = f.category("Grouped candidates", None).0;
    let a = f
        .item(category, "Primary candidate", "primary body", "draft")
        .0;
    let b = f
        .item(category, "Secondary candidate", "secondary body", "draft")
        .0;
    f.ok(
        "kb.item.update",
        json!({"id":a,"expected_revision":1,"related_labels":["primary label"]}),
    );
    f.ok(
        "kb.item.update",
        json!({"id":b,"expected_revision":1,"related_labels":["secondary label"]}),
    );
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let target_category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Target"}),
    )["category"]["id"]
        .clone();
    let target = f.ok(
        "kb.item.create",
        json!({"scope":"global","category_id":target_category,"title":"Target","body":"before",
        "process":"steps","structure":"parts","relation_summary":"links","status":"active"}),
    )["item"]
        .clone();
    let mut args = request(&preview(&f, &[(a, "draft"), (b, "draft")]));
    args["item_groups"] = json!([{"source_item_ids":[b,a],"primary_source_item_id":a,"target_item_id":target["id"],"expected_target_revision":1}]);
    let plan = f.ok("kb.merge.candidate.plan", args);
    assert_eq!(plan["conflicts"], json!([]));
    assert_eq!(
        plan["job"]["candidate_review"]["origins"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let change = &plan["target_changes"][0];
    assert_eq!(change["group_sources"].as_array().unwrap().len(), 2);
    assert_eq!(
        change["replacements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["field"] == "body")
            .unwrap()["after"]["excerpt"],
        "primary body"
    );
    assert_eq!(change["collection_changes"]["related_labels"]["total"], 2);
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target["id"]}))["item"],
        target
    );
    cancel(&f, &plan);
    f.ok("kb.relation.create",json!({"from_item_id":a,"to_item_id":b,"relation_type":"association","process_note":"why","structure_note":"how"}));
    let mut args = request(&preview(&f, &[(a, "draft"), (b, "draft")]));
    args["item_groups"] = plan["selection"]["update"]["item_groups"].clone();
    let error = f.err("kb.merge.candidate.plan", args);
    assert_eq!(static_code(&error), "kb_merge_group_relation_conflict");
    assert_eq!(
        error.data.unwrap()["conflicts"][0]["code"],
        "kb_merge_group_self_relation"
    );
}

#[test]
fn merge_candidate_plan_materializes_evidence_and_outgoing_replacements_without_restoring_removed_edges()
 {
    let f = fixture();
    let category = f.category("Collection patches", None).0;
    let a = f.item(category, "Proposal base", "body", "active").0;
    let b = f.item(category, "Draft endpoint", "body", "draft").0;
    f.ok(
        "kb.evidence.add",
        json!({"item_id":a,"kind":"manual","locator":"old evidence"}),
    );
    f.ok("kb.relation.create",json!({"from_item_id":a,"to_item_id":b,"relation_type":"association","process_note":"why","structure_note":"how"}));
    let current = f.ok("kb.item.get", json!({"id":a}))["item"].clone();
    let endpoint = f.ok("kb.item.get", json!({"id":b}))["item"].clone();
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":a,"base_revision":current["revision"],"candidate":{
        "evidence":[{"kind":"manual","locator":"replacement evidence"}],"relations":[],"relation_endpoint_revisions":[{"item_id":b,"revision":endpoint["revision"]}]},"reason":"replace collections"}))["proposal"].clone();
    let id = serde_json::from_value(proposal["id"].clone()).unwrap();
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let args = request(&preview(&f, &[(b, "draft"), (id, "proposal")]));
    let plan = f.ok("kb.merge.candidate.plan", args);
    assert_eq!(plan["counts"]["relations"], 0);
    assert_eq!(plan["counts"]["evidence"], 1);
    assert_eq!(plan["conflicts"], json!([]));
    assert_eq!(f.ok("kb.item.get", json!({"id":a}))["item"], current);
    assert_eq!(f.ok("kb.item.get", json!({"id":b}))["item"], endpoint);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":id}))["proposal"],
        proposal
    );
    cancel(&f, &plan);
    let again = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(b, "draft"), (id, "proposal")])),
    );
    assert_eq!(
        again["source_digest"], plan["source_digest"],
        "virtual evidence IDs and default captured_at must be stable"
    );
    assert_eq!(
        again["job"]["candidate_review"],
        plan["job"]["candidate_review"]
    );
}

#[test]
fn merge_candidate_plan_bounds_inherited_base_payload_even_when_the_patch_is_small() {
    let f = fixture_with(KbLimits {
        max_item_bytes: 2 * 1024 * 1024,
        ..KbLimits::default()
    });
    let category = f.category("Budgeted materialization", None).0;
    let base = f
        .item(category, "Large base", &"x".repeat(1024 * 1024), "active")
        .0;
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":base,"base_revision":1,"candidate":{"title":"Small patch"},"reason":"bounded planning"}))["proposal"].clone();
    let id = serde_json::from_value(proposal["id"].clone()).unwrap();
    let args = request(&preview(&f, &[(id, "proposal")]));
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args)),
        "kb_merge_candidate_snapshot_limit"
    );
    assert_eq!(f.ok("kb.merge.list", json!({}))["jobs"], json!([]));
}
