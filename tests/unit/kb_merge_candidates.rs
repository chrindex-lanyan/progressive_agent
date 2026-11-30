use super::*;

fn candidate_ref(row: &Value) -> Value {
    let mut value = json!({"kind":row["kind"],"id":row["id"],"expected_revision":row["revision"]});
    if row["kind"] == "proposal" {
        value["expected_candidate_digest"] = row["candidate_digest"].clone();
    }
    value
}

fn candidate_args(page: &Value, refs: Vec<Value>) -> Value {
    json!({"expected_source_scope_id":page["source_scope_id"],"candidates":refs})
}

#[test]
fn merge_candidates_active_selection_is_explicit_paged_and_full_content_remains_version_bound() {
    let f = fixture();
    let category = f.category("Active organization sources", None).0;
    let body = "已生效🙂完整内容".repeat(1800);
    let source = f.item(category, "Active content", &body, "active").0;
    for n in 0..20 {
        f.item(category, &format!("Active {n}"), "body", "active");
    }
    let draft = f.item(category, "Excluded draft", "draft", "draft").0;
    let page = f.ok("kb.merge.candidate.list", json!({"kind":"active"}));
    let last = f.ok(
        "kb.merge.candidate.list",
        json!({"kind":"active","offset":20}),
    );
    assert_eq!(page["total"], 21);
    assert_eq!(page["next_offset"], 20);
    assert_eq!(last["candidates"].as_array().unwrap().len(), 1);
    assert!(
        page["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "active" && r["target_item_id"].is_null())
    );
    let args = candidate_args(
        &page,
        vec![json!({"kind":"active","id":source,"expected_revision":1})],
    );
    let p = f.ok("kb.merge.candidate.preview", args.clone());
    assert_eq!(p["candidates"][0]["representation"], "active_snapshot");
    assert_eq!(p["candidates"][0]["fields"]["status"]["excerpt"], "active");
    assert_eq!(p["excluded"]["active_items"], 20);
    assert_eq!(p["excluded"]["draft_items"], 1);
    let before = f.ok("kb.item.get", json!({"id":source}));
    let row = &p["candidates"][0];
    let field = &row["fields"]["body"];
    let mut content = json!({"expected_source_scope_id":p["source_scope_id"],"expected_source_policy":p["source_policy"],"candidate":p["selection"][0],
        "expected_source_digest":row["source_digest"],"field":"body","fingerprint":{"bytes":field["bytes"],"sha256":field["sha256"]},"offset":0,"limit":16384});
    let mut reconstructed = String::new();
    loop {
        let part = f.ok("kb.merge.candidate.content", content.clone());
        reconstructed.push_str(part["text"].as_str().unwrap());
        if part["eof"] == true {
            break;
        }
        content["offset"] = part["next_offset"].clone();
    }
    assert_eq!(reconstructed, body);
    assert_eq!(f.ok("kb.item.get", json!({"id":source})), before);
    assert!(
        f.ok("grant.list", json!({}))["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let mut wrong = args.clone();
    wrong["candidates"][0]["id"] = json!(draft);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", wrong)),
        "kb_merge_candidate_stale"
    );
    let mut invalid = args.clone();
    invalid["candidates"][0]["expected_candidate_digest"] = json!("a".repeat(64));
    assert!(f.call("kb.merge.candidate.preview", invalid).is_err());
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":1,"body":"new version"}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", args)),
        "kb_merge_candidate_stale"
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", content)),
        "kb_merge_candidate_stale"
    );
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":2,"status":"draft"}),
    );
    assert_eq!(
        static_code(&f.err(
            "kb.merge.candidate.preview",
            candidate_args(
                &page,
                vec![json!({"kind":"active","id":source,"expected_revision":3})]
            )
        )),
        "kb_merge_candidate_stale"
    );
}

#[test]
fn merge_candidates_active_and_its_pending_proposal_are_distinct_choices_but_cannot_duplicate_one_logical_source()
 {
    let f = fixture();
    let cat = f.category("Logical source", None).0;
    let active = f.item(cat, "Current", "current body", "active").0;
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":active,"base_revision":1,"candidate":{"body":"pending body"},"reason":"alternative"}))["proposal"].clone();
    let p = super::merge_candidate_plan_tests::preview(
        &f,
        &[
            (active, "active"),
            (
                proposal["id"].as_str().unwrap().parse().unwrap(),
                "proposal",
            ),
        ],
    );
    assert_eq!(p["excluded"]["active_items"], 0);
    assert_eq!(p["excluded"]["pending_proposals"], 0);
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(
        static_code(&f.err(
            "kb.merge.candidate.plan",
            super::merge_candidate_plan_tests::request(&p)
        )),
        "kb_merge_candidate_identity_conflict"
    );
    assert_eq!(f.ok("kb.merge.list", json!({}))["total"], 0);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":proposal["id"]}))["proposal"],
        proposal
    );
}

#[test]
fn merge_candidates_draft_snapshot_binds_every_relation_beyond_the_graph_display_limit() {
    let f = fixture();
    let category = f.category("Complete candidate relations", None).0;
    let root = f.item(category, "Root draft", "body", "draft").0;
    for n in 0..201 {
        let other = f.item(category, &format!("Related {n}"), "body", "draft").0;
        f.ok("kb.relation.create",json!({"from_item_id":root,"to_item_id":other,"relation_type":"association", "process_note":"steps","structure_note":"parts"}));
    }
    let mut relations = Vec::new();
    let mut snapshot: Option<Value> = None;
    for offset in [0, 100, 200] {
        let mut args = json!({"item_id":root,"offset":offset,"limit":100});
        if let Some(value) = &snapshot {
            args["snapshot"] = value.clone();
        }
        let page = f.ok("kb.relation.query", args);
        snapshot = Some(page["snapshot"].clone());
        assert_eq!(page["total"], 201);
        relations.extend(page["relations"].as_array().unwrap().iter().cloned());
    }
    relations.sort_by_key(|r| {
        (
            r["created_at"].as_str().unwrap().to_owned(),
            r["id"].as_str().unwrap().to_owned(),
        )
    });
    let page = f.ok("kb.merge.candidate.list", json!({"kind":"draft"}));
    let revision = f.ok("kb.item.get", json!({"id":root}))["item"]["revision"].clone();
    let preview = f.ok(
        "kb.merge.candidate.preview",
        candidate_args(
            &page,
            vec![json!({"kind":"draft","id":root,"expected_revision":revision})],
        ),
    );
    let value = json!(relations);
    let saved = &preview["candidates"][0]["fields"]["relations"];
    assert_eq!(saved["bytes"], serde_json::to_vec(&value).unwrap().len());
    assert_eq!(saved["sha256"], canonical_digest(&value).unwrap());
}

#[test]
fn merge_candidates_preview_mixed_drafts_and_proposals_never_publishes_or_changes_sources() {
    let f = fixture();
    let category = f.category("Candidate sources", None).0;
    let active = f
        .item(category, "Active source", "approved body", "active")
        .0;
    let draft = f
        .item(
            category,
            "Draft source",
            &"界🙂<script>source</script>".repeat(20),
            "draft",
        )
        .0;
    f.ok("kb.evidence.add",json!({"item_id":draft,"kind":"manual","locator":"candidate evidence","excerpt":"source excerpt"}));
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":active,"base_revision":1,"candidate":{"body":"Pending replacement"},"reason":"Explicit review"}))["proposal"].clone();
    let before_active = f.ok("kb.item.get", json!({"id":active}));
    let before_draft = f.ok("kb.item.get", json!({"id":draft}));
    let before_merge = f.ok("kb.merge.preview", json!({}));
    let before_summary = f.ok("kb.observe.summary", json!({}));
    let drafts = f.ok("kb.merge.candidate.list", json!({"kind":"draft"}));
    let proposals = f.ok("kb.merge.candidate.list", json!({"kind":"proposal"}));
    assert_eq!(drafts["total"], 1);
    assert_eq!(proposals["total"], 1);
    let refs = vec![
        candidate_ref(&proposals["candidates"][0]),
        candidate_ref(&drafts["candidates"][0]),
    ];
    let preview = f.ok(
        "kb.merge.candidate.preview",
        candidate_args(&drafts, refs.clone()),
    );
    assert_eq!(preview["read_only"], true);
    assert_eq!(preview["requires_review"], true);
    assert_eq!(preview["excluded"]["active_items"], 1);
    assert_eq!(preview["excluded"]["draft_items"], 0);
    assert_eq!(preview["candidates"][0]["status"], "draft");
    assert_eq!(
        preview["candidates"][0]["fields"]["body"]["truncated"],
        true
    );
    assert!(
        preview["candidates"][0]["fields"]["body"]["excerpt"]
            .as_str()
            .unwrap()
            .len()
            <= 128
    );
    assert_eq!(preview["candidates"][1]["representation"], "proposal_patch");
    assert_eq!(
        preview["candidates"][1]["fields"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(preview["candidates"][1]["base"]["consistent"], true);
    assert_eq!(
        f.ok(
            "kb.merge.candidate.preview",
            candidate_args(&drafts, refs.into_iter().rev().collect())
        ),
        preview
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":active})), before_active);
    assert_eq!(f.ok("kb.item.get", json!({"id":draft})), before_draft);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":proposal["id"]}))["proposal"],
        proposal
    );
    assert_eq!(f.ok("kb.merge.preview", json!({})), before_merge);
    assert_eq!(f.ok("kb.observe.summary", json!({})), before_summary);
    assert_eq!(f.ok("grant.list", json!({}))["grants"], json!([]));
    assert!(
        f.call("kb.merge.preview", json!({"include":{"drafts":true}}))
            .is_err()
    );
}

#[test]
fn merge_candidates_inventory_pages_and_strict_selection_do_not_broaden_to_active_content() {
    let f = fixture();
    let category = f.category("Candidate pages", None).0;
    let active = f
        .item(category, "Active excluded", "active body", "active")
        .0;
    for n in 0..22 {
        f.item(category, &format!("Draft {n}"), "draft", "draft");
    }
    let first = f.ok("kb.merge.candidate.list", json!({"kind":"draft"}));
    let last = f.ok(
        "kb.merge.candidate.list",
        json!({"kind":"draft","offset":20}),
    );
    assert_eq!(first["total"], 22);
    assert_eq!(first["next_offset"], 20);
    assert_eq!(last["next_offset"], Value::Null);
    let rows = first["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .chain(last["candidates"].as_array().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<BTreeSet<_>>()
            .len(),
        22
    );
    let selected = candidate_ref(rows[0]);
    let good = candidate_args(&first, vec![selected.clone()]);
    assert_eq!(
        f.ok("kb.merge.candidate.preview", good.clone())["excluded"]["draft_items"],
        21
    );
    for args in [
        json!({}),
        json!({"kind":"deleted"}),
        json!({"kind":"draft","scope":"global"}),
        json!({"kind":"draft","limit":21}),
        json!({"kind":"draft","offset":1000001}),
    ] {
        assert!(f.call("kb.merge.candidate.list", args).is_err());
    }
    let mut cases = vec![
        candidate_args(&first, vec![]),
        candidate_args(&first, vec![selected.clone(), selected.clone()]),
        candidate_args(&first, vec![selected.clone(); 65]),
    ];
    for (key, value) in [
        ("expected_revision", json!(0)),
        ("id", json!(Uuid::nil())),
        ("expected_candidate_digest", json!("a".repeat(64))),
        ("extra", json!(true)),
    ] {
        let mut bad = good.clone();
        bad["candidates"][0][key] = value;
        cases.push(bad);
    }
    for bad in cases {
        assert!(f.call("kb.merge.candidate.preview", bad).is_err());
    }
    let mut active_args = good.clone();
    active_args["candidates"][0]["id"] = json!(active);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", active_args)),
        "kb_merge_candidate_stale"
    );
    let mut wrong_scope = good.clone();
    wrong_scope["expected_source_scope_id"] = json!(Uuid::new_v4());
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", wrong_scope)),
        "kb_merge_candidate_source_mismatch"
    );
    f.ok("kb.item.update",json!({"id":selected["id"],"expected_revision":selected["expected_revision"],"body":"changed draft"}));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", good)),
        "kb_merge_candidate_stale"
    );
}

#[test]
fn merge_candidates_proposal_patches_bind_digests_and_report_stale_bases_without_approval() {
    let f = fixture();
    let category = f.category("Proposal candidates", None).0;
    let target = f.item(category, "Base", "base body", "active").0;
    let existing=f.ok("kb.proposal.create",json!({"target_item_id":target,"base_revision":1,"candidate":{"title":"Proposed title"},"reason":"review"}))["proposal"].clone();
    let new=f.ok("kb.proposal.create",json!({"candidate":{"title":"Incomplete new candidate","status":"active"},"reason":"review later"}))["proposal"].clone();
    let page = f.ok("kb.merge.candidate.list", json!({"kind":"proposal"}));
    let args = candidate_args(
        &page,
        page["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(candidate_ref)
            .collect(),
    );
    let preview = f.ok("kb.merge.candidate.preview", args.clone());
    let new_row = preview["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == new["id"])
        .unwrap();
    assert_eq!(new_row["base"]["consistent"], true);
    assert!(new_row["base"]["current_revision"].is_null());
    assert!(
        f.call("kb.item.get", json!({"id":new["target_item_id"]}))
            .is_err()
    );
    f.ok(
        "kb.item.update",
        json!({"id":target,"expected_revision":1,"body":"independent edit"}),
    );
    let changed = f.ok("kb.merge.candidate.preview", args.clone());
    let row = changed["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == existing["id"])
        .unwrap();
    assert_eq!(row["review_issues"], json!(["kb_proposal_base_mismatch"]));
    assert_ne!(changed["preview_digest"], preview["preview_digest"]);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":existing["id"]}))["proposal"],
        existing
    );
    let mut bad = args.clone();
    bad["candidates"][0]["expected_candidate_digest"] = json!("f".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", bad)),
        "kb_merge_candidate_stale"
    );
    let new_id = serde_json::from_value(new["id"].clone()).unwrap();
    f.storage
        .lock()
        .unwrap()
        .kb_test_tamper_candidate(KbScope::Workspace, new_id)
        .unwrap();
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", args)),
        "kb_merge_candidate_stale"
    );
}

#[test]
fn merge_candidates_snapshot_quota_and_archived_opt_in_are_read_only() {
    let f = fixture();
    let category = f.category("Large drafts", None).0;
    for n in 0..5 {
        f.item(
            category,
            &format!("Draft {n}"),
            &"x".repeat(220_000),
            "draft",
        );
    }
    let page = f.ok("kb.merge.candidate.list", json!({"kind":"draft"}));
    let refs = page["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(candidate_ref)
        .collect::<Vec<_>>();
    let before = f.ok("kb.observe.summary", json!({}));
    assert_eq!(
        static_code(&f.err(
            "kb.merge.candidate.preview",
            candidate_args(&page, refs.clone())
        )),
        "kb_merge_candidate_snapshot_limit"
    );
    assert_eq!(f.ok("kb.observe.summary", json!({})), before);
    let one = candidate_args(&page, vec![refs[0].clone()]);
    let plain = f.ok("kb.merge.candidate.preview", one.clone());
    f.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.list", json!({"kind":"draft"}))),
        "kb_scope_archived"
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.preview", one.clone())),
        "kb_scope_archived"
    );
    let mut archived = one;
    archived["allow_archived_source"] = json!(true);
    let selected = f.ok("kb.merge.candidate.preview", archived);
    assert_ne!(selected["preview_digest"], plain["preview_digest"]);
    assert_eq!(selected["source_policy"]["kb_archived"], true);
    assert_eq!(f.ok("kb.observe.summary", json!({}))["archived"], true);
}
