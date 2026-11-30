use super::*;

fn setup() -> (Fixture, Uuid) {
    let f = fixture();
    let (category, _) = f.category("Revision detail", None);
    let (item, _) = f.item(category, "Item", "original body", "active");
    (f, item)
}
fn latest(f: &Fixture, item: Uuid) -> Uuid {
    serde_json::from_value(
        f.ok("kb.revision.query", json!({"item_id":item}))["revisions"][0]["id"].clone(),
    )
    .unwrap()
}
fn get(f: &Fixture, item: Uuid, revision: Uuid) -> Value {
    f.ok(
        "kb.revision.get",
        json!({"item_id":item,"revision_id":revision}),
    )
}
fn content_args(detail: &Value, offset: u64, limit: u64) -> Value {
    json!({"scope":detail["scope"],"item_id":detail["item_id"],"revision_id":detail["revision"]["id"],
        "fingerprint":detail["changes"]["fingerprint"],"offset":offset,"limit":limit})
}

#[test]
fn revision_detail_preserves_recorded_before_after_and_never_invents_creation_body() {
    let (f, item) = setup();
    let creation = latest(&f, item);
    let original = get(&f, item, creation);
    assert_eq!(original["coverage"], "recorded_changes");
    assert_eq!(original["changes"]["state"], "inline");
    assert!(original["changes"]["value"].get("body").is_none());
    f.ok("kb.item.update",json!({"id":item,"expected_revision":1,"body":"changed 你好\n<script>text</script>","confidence":0.8}));
    let detail = get(&f, item, latest(&f, item));
    assert_eq!(
        detail["changes"]["value"]["body"],
        json!({"before":"original body","after":"changed 你好\n<script>text</script>"})
    );
    assert_eq!(detail["revision"]["confidence_after"], 0.8);
    assert_eq!(
        get(&f, item, creation),
        original,
        "live item body must not replace saved history"
    );
    assert!(!CAPABILITIES.contains(&REVISION_GET_CAPABILITY));
    assert!(!CAPABILITIES.contains(&REVISION_CONTENT_CAPABILITY));
}

#[test]
fn revision_detail_large_record_uses_verified_utf8_fragments_with_bounded_responses() {
    let (f, item) = setup();
    let body = "你好🌍".repeat(7000);
    f.ok(
        "kb.item.update",
        json!({"id":item,"expected_revision":1,"body":body}),
    );
    let detail = get(&f, item, latest(&f, item));
    assert_eq!(detail["changes"]["state"], "paged");
    assert!(detail["changes"]["value"].is_null());
    let mut offset = 0;
    let mut raw = String::new();
    loop {
        let part = f.ok("kb.revision.content", content_args(&detail, offset, 4097));
        assert_eq!(part["fingerprint"], detail["changes"]["fingerprint"]);
        assert_eq!(part["offset"], offset);
        assert!(part["text"].as_str().unwrap().len() <= 4097);
        assert!(serde_json::to_vec(&part).unwrap().len() < 512 * 1024);
        raw.push_str(part["text"].as_str().unwrap());
        let next = part["next_offset"].as_u64().unwrap();
        if part["eof"] == true {
            offset = next;
            break;
        }
        assert!(next > offset);
        offset = next;
    }
    assert_eq!(raw.len() as u64, offset);
    assert_eq!(
        detail["changes"]["fingerprint"]["sha256"],
        format!("{:x}", Sha256::digest(raw.as_bytes()))
    );
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap()["body"]["after"],
        body
    );
    let end = f.ok("kb.revision.content", content_args(&detail, offset, 4097));
    assert_eq!(end["text"], "");
    assert_eq!(end["eof"], true);
    let middle = raw.find('你').unwrap() as u64 + 1;
    assert_eq!(
        static_code(&f.err("kb.revision.content", content_args(&detail, middle, 4097))),
        "kb_revision_content_offset_invalid"
    );
    let mut stale = content_args(&detail, 0, 4097);
    stale["fingerprint"]["sha256"] = json!("0".repeat(64));
    assert_eq!(
        static_code(&f.err("kb.revision.content", stale)),
        "kb_revision_content_changed"
    );
}

#[test]
fn revision_detail_review_references_distinguish_noop_approvals_and_report_truncation() {
    let (f, item) = setup();
    let creation = latest(&f, item);
    let approve = |base: u64, body: &str, reason: &str| {
        let proposal=f.ok("kb.proposal.create",json!({"target_item_id":item,"base_revision":base,"candidate":{"body":body},"reason":reason}));
        f.ok(
            "kb.proposal.approve",
            json!({"proposal_id":proposal["proposal"]["id"],"expected_revision":1}),
        )
    };
    assert_eq!(
        approve(1, "original body", "no change")["proposal"]["applied_revision"],
        1
    );
    let first = get(&f, item, creation);
    assert_eq!(first["revision"]["change_summary"], "item.created");
    assert_eq!(
        first["reviews"]["relationship"],
        "applied_version_reference"
    );
    assert_eq!(first["reviews"]["entries"][0]["base_revision"], 1);
    assert_eq!(first["reviews"]["entries"][0]["applied_revision"], 1);
    assert_eq!(
        approve(1, "approved body", "real change")["proposal"]["applied_revision"],
        2
    );
    let changed = latest(&f, item);
    for _ in 0..12 {
        approve(2, "approved body", &format!("{}长尾巴", "理".repeat(255)));
    }
    let detail = get(&f, item, changed);
    assert_eq!(detail["revision"]["seq"], 2);
    assert_eq!(
        detail["changes"]["value"]["body"],
        json!({"before":"original body","after":"approved body"})
    );
    assert_eq!(detail["reviews"]["total"], 13);
    assert_eq!(detail["reviews"]["entries"].as_array().unwrap().len(), 10);
    assert_eq!(detail["reviews"]["truncated"], true);
    assert!(
        detail["reviews"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reason_truncated"] == true)
    );
    assert!(
        detail["reviews"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reason_excerpt"].as_str().unwrap().chars().count() == 256)
    );
    assert_eq!(get(&f, item, creation)["reviews"]["total"], 1);
}

#[test]
fn revision_detail_pruning_does_not_redirect_old_ids_to_current_content() {
    let f = fixture_with(KbLimits {
        revision_retention: 2,
        ..KbLimits::default()
    });
    let (cat, _) = f.category("Pruning", None);
    let (item, _) = f.item(cat, "Item", "initial", "active");
    let id = latest(&f, item);
    let first = get(&f, item, id);
    for expected in 1..3 {
        f.ok(
            "kb.item.update",
            json!({"id":item,"expected_revision":expected,"body":format!("updated {expected}")}),
        );
    }
    assert_eq!(
        static_code(&f.err("kb.revision.get", json!({"item_id":item,"revision_id":id}))),
        "kb_revision_not_found"
    );
    assert_eq!(
        static_code(&f.err("kb.revision.content", content_args(&first, 0, 16384))),
        "kb_revision_not_found"
    );
}

#[test]
fn revision_detail_global_get_and_fragments_recheck_read_grant() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["write"]}));
    let missing = json!({"scope":"global","item_id":Uuid::new_v4(),"revision_id":Uuid::new_v4()});
    assert_eq!(
        static_code(&f.err("kb.revision.get", missing)),
        "kb_grant_denied"
    );
    let grant = f.ok("grant.grant", json!({"scopes":["read"]}))["grants"][0]["grant_id"].clone();
    let cat = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Shared"}),
    )["category"]["id"]
        .clone();
    let item=f.ok("kb.item.create",json!({"scope":"global","category_id":cat,"title":"Item","body":"private","process":"p","structure":"s","relation_summary":"r","status":"active"}))["item"].clone();
    let params =
        json!({"scope":"global","item_id":item["id"],"revision_id":item["revisions"][0]["id"]});
    let detail = f.ok("kb.revision.get", params.clone());
    f.ok("grant.revoke", json!({"grant_id":grant}));
    assert_eq!(
        static_code(&f.err("kb.revision.get", params)),
        "kb_grant_denied"
    );
    assert_eq!(
        static_code(&f.err("kb.revision.content", content_args(&detail, 0, 16384))),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(
        f.ok("kb.revision.content", content_args(&detail, 0, 16384))["eof"],
        true
    );
    let mut wrong_scope = content_args(&detail, 0, 16384);
    wrong_scope["scope"] = json!("workspace");
    assert_eq!(
        static_code(&f.err("kb.revision.content", wrong_scope)),
        "kb_revision_not_found"
    );
}

#[test]
fn revision_detail_invalid_stored_json_and_oversized_rows_fail_without_echoing_content() {
    let (f, item) = setup();
    let id = latest(&f, item);
    let db = rusqlite::Connection::open(f._root.path().join("data/storage.sqlite3")).unwrap();
    for (raw, code) in [
        (
            "{invalid private marker".to_owned(),
            "kb_revision_content_invalid",
        ),
        ("[]".into(), "kb_revision_content_invalid"),
        (
            format!("{{\"x\":\"{}\"}}", "x".repeat(16 * 1024 * 1024)),
            "kb_revision_content_too_large",
        ),
    ] {
        db.execute(
            "UPDATE kb_revisions SET changed_json=?1 WHERE id=?2",
            rusqlite::params![raw, id.to_string()],
        )
        .unwrap();
        let error = f.err("kb.revision.get", json!({"item_id":item,"revision_id":id}));
        assert_eq!(static_code(&error), code);
        assert!(!format!("{error:?}").contains("private marker"));
    }
}

#[test]
fn revision_detail_strict_scope_item_and_fragment_bounds_keep_archived_reads() {
    let (f, item) = setup();
    let id = latest(&f, item);
    let first = get(&f, item, id);
    let (cat, _) = f.category("Other", None);
    let (other, _) = f.item(cat, "Other", "body", "active");
    assert_eq!(
        static_code(&f.err("kb.revision.get", json!({"item_id":other,"revision_id":id}))),
        "kb_revision_not_found"
    );
    for params in [
        json!({"item_id":item,"revision_id":Uuid::nil()}),
        json!({"item_id":item,"revision_id":id,"workspace_id":Uuid::new_v4()}),
    ] {
        assert!(f.call("kb.revision.get", params).is_err());
    }
    for (key, value) in [
        ("limit", json!(0)),
        ("limit", json!(3)),
        ("limit", json!(65537)),
        ("offset", json!(u64::MAX)),
        ("extra", json!(true)),
    ] {
        let mut params = content_args(&first, 0, 16384);
        params[key] = value;
        assert!(f.call("kb.revision.content", params).is_err());
    }
    let before = f.ok("kb.audit.list", json!({}));
    get(&f, item, id);
    f.ok("kb.revision.content", content_args(&first, 0, 16384));
    assert_eq!(f.ok("kb.audit.list", json!({})), before);
    f.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    );
    assert_eq!(get(&f, item, id), first);
}
