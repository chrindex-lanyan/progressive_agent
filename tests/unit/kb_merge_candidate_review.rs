use super::merge_candidate_plan_tests::{preview, request};
use super::*;

fn review_args(plan: &Value, target: &Value) -> Value {
    json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"target_item_id":target})
}

fn content_args(args: &Value, review: &Value, field: &str) -> Value {
    json!({"review":args,"expected_review_digest":review["review_digest"],"field":field,
        "fingerprint":{"bytes":review["fields"][field]["bytes"],"sha256":review["fields"][field]["sha256"]}})
}

fn read(f: &Fixture, args: &Value, review: &Value, field: &str) -> String {
    f.ok(
        "kb.merge.candidate.review.content",
        content_args(args, review, field),
    )["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn merge_candidate_review_reads_complete_unicode_target_and_rechecks_every_fragment() {
    let f = fixture();
    let category = f.category("Complete candidate targets", None).0;
    let body = "界🙂<script>literal</script>\n".repeat(1000);
    let draft = f.item(category, "Frozen target", &body, "draft").0;
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    let target = plan["units"][0]["target_id"].clone();
    let args = review_args(&plan, &target);
    let before = f.ok("kb.item.get", json!({"id":draft}));
    let job = f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}));
    let review = f.ok("kb.merge.candidate.review", args.clone());
    assert_eq!(review["source_item_ids"], json!([draft]));
    assert_eq!(review["primary_source_item_id"], json!(draft));
    assert_eq!(review["fields"]["body"]["bytes"], body.len());
    let mut page_args = content_args(&args, &review, "body");
    page_args["limit"] = json!(4013);
    let mut output = String::new();
    loop {
        page_args["offset"] = json!(output.len());
        let page = f.ok("kb.merge.candidate.review.content", page_args.clone());
        assert_eq!(page["review"], args);
        assert_eq!(page["review_digest"], review["review_digest"]);
        assert_eq!(page["read_only"], true);
        assert_eq!(page["requires_review"], true);
        let text = page["text"].as_str().unwrap();
        assert!(text.len() <= 4013);
        output.push_str(text);
        assert_eq!(page["next_offset"], output.len());
        if page["eof"] == true {
            break;
        }
    }
    assert_eq!(output, body);
    assert_eq!(f.ok("kb.item.get", json!({"id":draft})), before);
    assert_eq!(
        f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]})),
        job
    );
    // Unselected inventory counts are deliberately not frozen content.
    f.item(category, "Unselected draft", "unrelated", "draft");
    assert_eq!(f.ok("kb.merge.candidate.review", args.clone()), review);
    let next = content_args(&args, &review, "body");
    f.ok(
        "kb.item.update",
        json!({"id":draft,"expected_revision":1,"body":"changed"}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review.content", next)),
        "kb_merge_candidate_stale"
    );
}

#[test]
fn merge_candidate_review_projects_primary_union_target_retention_and_mapped_relation_identities() {
    let f = fixture();
    let category = f.category("Sources", None).0;
    let a = f.item(category, "Primary", "primary body", "draft").0;
    let b = f.item(category, "Secondary", "secondary body", "draft").0;
    let c = f.item(category, "Other endpoint", "endpoint", "draft").0;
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
    f.ok("kb.relation.create",json!({"from_item_id":b,"to_item_id":c,"relation_type":"association","process_note":"process","structure_note":"structure"}));
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let tc = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Targets"}),
    )["category"]["id"]
        .clone();
    let create = |title: &str| {
        f.ok("kb.item.create",json!({"scope":"global","category_id":tc,"title":title,"body":"old",
        "process":"steps","structure":"parts","relation_summary":"links","status":"active","related_labels":["SHARED","retained"]}))["item"]["id"].clone()
    };
    let target = create("Existing group target");
    let endpoint = create("Existing endpoint");
    let retained = f.ok(
        "kb.evidence.add",
        json!({"scope":"global","item_id":target,"kind":"manual","locator":"retained proof"}),
    )["evidence"]["id"]
        .clone();
    let current = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    let mut plan_args = request(&preview(&f, &[(a, "draft"), (b, "draft"), (c, "draft")]));
    plan_args["item_groups"] = json!([
        {"source_item_ids":[a,b],"primary_source_item_id":a,"target_item_id":target,"expected_target_revision":current["item"]["revision"]},
        {"source_item_ids":[c],"primary_source_item_id":c,"target_item_id":endpoint,"expected_target_revision":1}
    ]);
    let plan = f.ok("kb.merge.candidate.plan", plan_args);
    let args = review_args(&plan, &target);
    let review = f.ok("kb.merge.candidate.review", args.clone());
    assert_eq!(review["primary_source_item_id"], json!(a));
    assert_eq!(read(&f, &args, &review, "body"), "primary body");
    let labels: Vec<String> =
        serde_json::from_str(&read(&f, &args, &review, "related_labels")).unwrap();
    assert!(
        labels.contains(&"SHARED".to_owned())
            && labels.contains(&"secondary".to_owned())
            && labels.contains(&"retained".to_owned())
    );
    assert_eq!(labels.len(), 3);
    let evidence: Value = serde_json::from_str(&read(&f, &args, &review, "evidence")).unwrap();
    assert_eq!(evidence.as_array().unwrap().len(), 3);
    assert!(
        evidence
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == retained)
    );
    let relations: Value = serde_json::from_str(&read(&f, &args, &review, "relations")).unwrap();
    assert_eq!(relations[0]["from_item_id"], target);
    assert_eq!(relations[0]["to_item_id"], endpoint);
    assert!(
        plan["mappings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "relation" && m["target_id"] == relations[0]["id"])
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target})),
        current
    );
    f.ok("kb.item.update",json!({"scope":"global","id":target,"expected_revision":current["item"]["revision"],"body":"independent change"}));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review", args)),
        "kb_merge_mapping_revision_mismatch"
    );
}

#[test]
fn merge_candidate_review_rejects_wrong_target_plan_fingerprint_ranges_and_unauthorized_reads() {
    let f = fixture();
    let category = f.category("Bound review", None).0;
    let draft = f.item(category, "Bound", "界🙂body", "draft").0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    let args = review_args(&plan, &plan["units"][0]["target_id"]);
    let review = f.ok("kb.merge.candidate.review", args.clone());
    assert_eq!(
        static_code(
            &f.service
                .handle("kb.merge.candidate.review", args.clone(), "ungranted")
                .unwrap_err()
        ),
        "kb_grant_denied"
    );
    let content = content_args(&args, &review, "body");
    assert_eq!(
        static_code(
            &f.service
                .handle(
                    "kb.merge.candidate.review.content",
                    content.clone(),
                    "ungranted"
                )
                .unwrap_err()
        ),
        "kb_grant_denied"
    );
    let mut wrong = args.clone();
    wrong["target_item_id"] = json!(Uuid::new_v4());
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review", wrong)),
        "kb_merge_candidate_target_invalid"
    );
    let mut wrong = args.clone();
    wrong["plan_digest"] = json!("0".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review", wrong)),
        "kb_merge_candidate_review_stale"
    );
    for (field, value) in [
        ("limit", json!(3)),
        ("limit", json!(16385)),
        ("offset", json!(u64::MAX)),
        ("field", json!("unknown")),
        ("extra", json!(true)),
    ] {
        let mut wrong = content.clone();
        wrong[field] = value;
        assert!(f.call("kb.merge.candidate.review.content", wrong).is_err());
    }
    for offset in [1, 4] {
        let mut wrong = content.clone();
        wrong["offset"] = json!(offset);
        assert_eq!(
            static_code(&f.err("kb.merge.candidate.review.content", wrong)),
            "kb_merge_candidate_content_offset_invalid"
        );
    }
    let mut wrong = content.clone();
    wrong["fingerprint"]["sha256"] = json!("0".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review.content", wrong)),
        "kb_merge_candidate_review_stale"
    );
    let mut wrong = content.clone();
    wrong["expected_review_digest"] = json!("0".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review.content", wrong)),
        "kb_merge_candidate_review_stale"
    );
    let mut end = content;
    end["offset"] = review["fields"]["body"]["bytes"].clone();
    assert_eq!(f.ok("kb.merge.candidate.review.content", end)["text"], "");
    f.ok(
        "kb.merge.cancel",
        json!({"job_id":plan["job"]["id"],"expected_revision":1}),
    );
    assert_eq!(f.ok("kb.merge.candidate.review", args), review);
}

#[test]
fn merge_candidate_review_freezes_reused_tag_spelling_even_without_a_target_item_revision() {
    let f = fixture();
    let category = f.category("Names", None).0;
    let tag = f.ok("kb.tag.create", json!({"name":"SAME"}))["tag"]["id"].clone();
    let draft = f.item(category, "Names", "body", "draft").0;
    f.ok(
        "kb.item.update",
        json!({"id":draft,"expected_revision":1,"tags":[tag]}),
    );
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let target_tag = f.ok("kb.tag.create", json!({"scope":"global","name":"same"}))["tag"].clone();
    let plan = f.ok(
        "kb.merge.candidate.plan",
        request(&preview(&f, &[(draft, "draft")])),
    );
    let args = review_args(&plan, &plan["units"][0]["target_id"]);
    let review = f.ok("kb.merge.candidate.review", args.clone());
    let tags: Value = serde_json::from_str(&read(&f, &args, &review, "tags")).unwrap();
    assert_eq!(tags[0]["name"], "same");
    assert_eq!(tags[0]["id"], target_tag["id"]);
    f.ok("kb.tag.rename",json!({"scope":"global","id":target_tag["id"],"expected_revision":target_tag["revision"],"name":"Same"}));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.review", args)),
        "kb_merge_candidate_review_stale"
    );
}

#[test]
fn merge_candidate_review_bounds_complete_targets_before_saving_any_job() {
    let f = fixture_with(KbLimits {
        max_total_bytes: 128 * 1024 * 1024,
        max_item_bytes: 4 * 1024 * 1024,
        ..KbLimits::default()
    });
    let category = f.category("Bounded prospective targets", None).0;
    let draft = f
        .item(
            category,
            "Large incoming scalar",
            &"x".repeat(300_000),
            "draft",
        )
        .0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let tc = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Existing"}),
    )["category"]["id"]
        .clone();
    let target = f.ok(
        "kb.item.create",
        json!({"scope":"global","category_id":tc,"title":"Retained evidence","body":"before",
        "process":"steps","structure":"parts","relation_summary":"links","status":"active"}),
    )["item"]["id"]
        .clone();
    for index in 0..13 {
        f.ok("kb.evidence.add",json!({"scope":"global","item_id":target,"kind":"manual","locator":format!("proof-{index}"),"excerpt":"e".repeat(60_000)}));
    }
    let before = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    let mut args = request(&preview(&f, &[(draft, "draft")]));
    args["item_mappings"] = json!([{"source_item_id":draft,"target_item_id":target,"expected_target_revision":before["item"]["revision"]}]);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.plan", args)),
        "kb_merge_candidate_snapshot_limit"
    );
    assert_eq!(f.ok("kb.merge.list", json!({}))["jobs"], json!([]));
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target})),
        before
    );
}
