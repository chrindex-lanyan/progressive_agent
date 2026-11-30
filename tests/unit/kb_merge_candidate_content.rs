use super::*;

fn selected_preview(f: &Fixture, kind: &str) -> Value {
    let list = f.ok("kb.merge.candidate.list", json!({"kind":kind}));
    let row = &list["candidates"][0];
    let mut reference = json!({"kind":kind,"id":row["id"],"expected_revision":row["revision"]});
    if kind == "proposal" {
        reference["expected_candidate_digest"] = row["candidate_digest"].clone();
    }
    f.ok(
        "kb.merge.candidate.preview",
        json!({"expected_source_scope_id":list["source_scope_id"],"candidates":[reference]}),
    )
}

fn content_args(preview: &Value, field: &str) -> Value {
    let row = &preview["candidates"][0];
    let summary = if field == "reason" {
        &row["reason"]
    } else {
        &row["fields"][field]
    };
    json!({"expected_source_scope_id":preview["source_scope_id"],"expected_source_policy":preview["source_policy"],
        "allow_archived_source":preview["source_policy"]["allow_archived_source"],
        "candidate":preview["selection"][0],"expected_source_digest":row["source_digest"],"field":field,
        "fingerprint":{"bytes":summary["bytes"],"sha256":summary["sha256"]}})
}

fn all_pages(f: &Fixture, mut args: Value, limit: usize) -> String {
    let mut text = String::new();
    args["limit"] = json!(limit);
    loop {
        args["offset"] = json!(text.len());
        let page = f.ok("kb.merge.candidate.content", args.clone());
        assert_eq!(page["read_only"], true);
        assert_eq!(page["requires_review"], true);
        assert_eq!(page["candidate"], args["candidate"]);
        assert_eq!(page["source_digest"], args["expected_source_digest"]);
        assert_eq!(page["source_policy"], args["expected_source_policy"]);
        assert_eq!(page["fingerprint"], args["fingerprint"]);
        let part = page["text"].as_str().unwrap();
        assert!(part.len() <= limit);
        text.push_str(part);
        assert_eq!(page["next_offset"], text.len());
        if page["eof"] == true {
            break;
        }
        assert!(!part.is_empty());
    }
    assert_eq!(args["fingerprint"]["bytes"], text.len());
    text
}

#[test]
fn merge_candidate_content_pages_reconstruct_unicode_and_collections_without_changing_sources() {
    let f = fixture();
    let category = f.category("Candidate original", None).0;
    let body = "界🙂\n<script>literal</script>".repeat(1200);
    let draft = f.item(category, "Full field", &body, "draft").0;
    f.ok(
        "kb.evidence.add",
        json!({"item_id":draft,"kind":"manual","locator":"source","excerpt":"证据🙂".repeat(60)}),
    );
    let before = f.ok("kb.item.get", json!({"id":draft}));
    let summary = f.ok("kb.observe.summary", json!({}));
    let preview = selected_preview(&f, "draft");
    let args = content_args(&preview, "body");
    assert_eq!(all_pages(&f, args.clone(), 4013), body);
    let first = f.ok("kb.merge.candidate.content", args.clone());
    assert_eq!(first["limit"], 16384);
    assert_eq!(first["format"], "text");
    let mut eof = args;
    eof["offset"] = json!(body.len());
    let end = f.ok("kb.merge.candidate.content", eof);
    assert_eq!(end["text"], "");
    assert_eq!(end["eof"], true);
    let evidence_args = content_args(&preview, "evidence");
    let evidence = all_pages(&f, evidence_args.clone(), 53);
    assert_eq!(
        serde_json::from_str::<Value>(&evidence).unwrap(),
        before["item"]["evidence"]
    );
    assert_eq!(
        f.ok("kb.merge.candidate.content", evidence_args)["format"],
        "json"
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":draft})), before);
    assert_eq!(f.ok("kb.observe.summary", json!({})), summary);
    assert_eq!(f.ok("grant.list", json!({}))["grants"], json!([]));
    let empty = f.ok(
        "kb.item.create",
        json!({"category_id":category,"title":"Empty draft fields","status":"draft"}),
    )["item"]
        .clone();
    let empty_preview = f.ok(
        "kb.merge.candidate.preview",
        json!({"expected_source_scope_id":preview["source_scope_id"],
        "candidates":[{"kind":"draft","id":empty["id"],"expected_revision":empty["revision"]}]}),
    );
    let empty_page = f.ok(
        "kb.merge.candidate.content",
        content_args(&empty_preview, "body"),
    );
    assert_eq!(empty_page["fingerprint"]["bytes"], 0);
    assert_eq!(empty_page["text"], "");
    assert_eq!(empty_page["next_offset"], 0);
    assert_eq!(empty_page["eof"], true);
}

#[test]
fn merge_candidate_content_rejects_invalid_ranges_fingerprints_and_changed_source_policy() {
    let f = fixture();
    let category = f.category("Bound source", None).0;
    let draft = f.item(category, "Bound draft", "界🙂content", "draft").0;
    let preview = selected_preview(&f, "draft");
    let args = content_args(&preview, "body");
    for (key, value) in [
        ("limit", json!(3)),
        ("limit", json!(16385)),
        ("offset", json!(u64::MAX)),
        ("field", json!("not_a_field")),
        ("expected_source_policy", Value::Null),
        ("extra", json!(true)),
    ] {
        let mut bad = args.clone();
        bad[key] = value;
        assert!(f.call("kb.merge.candidate.content", bad).is_err());
    }
    for offset in [1, 4] {
        let mut bad = args.clone();
        bad["offset"] = json!(offset);
        assert_eq!(
            static_code(&f.err("kb.merge.candidate.content", bad)),
            "kb_merge_candidate_content_offset_invalid"
        );
    }
    let mut wrong = args.clone();
    wrong["fingerprint"]["sha256"] = json!("f".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", wrong)),
        "kb_merge_candidate_content_stale"
    );
    let mut wrong = args.clone();
    wrong["expected_source_digest"] = json!("e".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", wrong)),
        "kb_merge_candidate_content_stale"
    );
    let mut wrong = args.clone();
    wrong["expected_source_scope_id"] = json!(Uuid::new_v4());
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", wrong)),
        "kb_merge_candidate_source_mismatch"
    );
    let mut wrong = args.clone();
    wrong["expected_source_policy"]["workspace_revision"] = json!(2);
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", wrong)),
        "kb_merge_candidate_policy_stale"
    );
    f.ok(
        "kb.item.update",
        json!({"id":draft,"expected_revision":1,"body":"new body"}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", args)),
        "kb_merge_candidate_stale"
    );
    let fresh = selected_preview(&f, "draft");
    let mut selection = json!({"expected_source_scope_id":fresh["source_scope_id"],"candidates":fresh["selection"],"allow_archived_source":true});
    let opted = f.ok("kb.merge.candidate.preview", selection.clone());
    f.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", content_args(&opted, "body"))),
        "kb_merge_candidate_policy_stale"
    );
    let archived = f.ok("kb.merge.candidate.preview", selection.clone());
    assert_eq!(
        all_pages(&f, content_args(&archived, "body"), 4),
        "new body"
    );
    selection["allow_archived_source"] = json!(false);
    assert!(f.call("kb.merge.candidate.preview", selection).is_err());
}

#[test]
fn merge_candidate_content_reads_only_explicit_proposal_fields_and_rechecks_the_base() {
    let f = fixture();
    let category = f.category("Patch source", None).0;
    let target = f.item(category, "Active source", "active body", "active").0;
    let proposed = "候选🙂".repeat(100);
    let reason = "独立审核".repeat(100);
    let pending = f.ok(
        "kb.proposal.create",
        json!({"target_item_id":target,"base_revision":1,
        "candidate":{"body":proposed,"related_labels":["标签一","标签二"]},"reason":reason}),
    )["proposal"]
        .clone();
    let preview = selected_preview(&f, "proposal");
    let args = content_args(&preview, "body");
    assert_eq!(all_pages(&f, args.clone(), 29), proposed);
    assert_eq!(all_pages(&f, content_args(&preview, "reason"), 31), reason);
    assert_eq!(
        serde_json::from_str::<Value>(&all_pages(&f, content_args(&preview, "related_labels"), 7))
            .unwrap(),
        json!(["标签一", "标签二"])
    );
    let mut missing = args.clone();
    missing["field"] = json!("process");
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", missing)),
        "kb_merge_candidate_field_missing"
    );
    f.ok(
        "kb.item.update",
        json!({"id":target,"expected_revision":1,"body":"Independent current body"}),
    );
    assert_eq!(
        static_code(&f.err("kb.merge.candidate.content", args)),
        "kb_merge_candidate_content_stale"
    );
    let fresh = selected_preview(&f, "proposal");
    assert_eq!(
        fresh["candidates"][0]["review_issues"],
        json!(["kb_proposal_base_mismatch"])
    );
    assert_eq!(all_pages(&f, content_args(&fresh, "body"), 16384), proposed);
    assert_eq!(
        f.ok("kb.proposal.get", json!({"proposal_id":pending["id"]}))["proposal"],
        pending
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"id":target}))["item"]["body"],
        "Independent current body"
    );
}
