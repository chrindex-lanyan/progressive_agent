use super::*;
use std::collections::BTreeSet;

fn setup() -> (Fixture, Uuid) {
    let f = fixture();
    let (category, _) = f.category("Retained history", None);
    let (item, _) = f.item(category, "Item", "private original body", "active");
    (f, item)
}
fn query(f: &Fixture, item: Uuid, extra: Value) -> Value {
    let mut args = json!({"item_id":item});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    f.ok("kb.revision.query", args)
}
fn next_args(page: &Value, offset: usize) -> Value {
    json!({"scope":page["scope"],"item_id":page["item_id"],"offset":offset,
        "limit":page["limit"],"expected_item_revision":page["item_revision"]})
}

#[test]
fn revision_query_returns_metadata_without_historical_bodies_or_read_audits() {
    let (f, item) = setup();
    f.ok("kb.item.update",json!({"id":item,"expected_revision":1,"body":"private replacement body","confidence":0.75}));
    let before = f.ok("kb.audit.list", json!({}));
    let page = query(&f, item, json!({}));
    assert_eq!(page["total"], 2);
    assert_eq!(page["item_revision"], 2);
    assert_eq!(page["projection"], "revision_metadata");
    assert_eq!(page["consistency"], "item_revision");
    assert_eq!(
        page["retention"],
        json!({"configured_limit":50,"oldest_seq":1,"newest_seq":2,"complete_from_creation":true})
    );
    assert_eq!(page["revisions"][0]["seq"], 2);
    assert_eq!(page["revisions"][0]["confidence_before"], 0.5);
    assert_eq!(page["revisions"][0]["confidence_after"], 0.75);
    assert!(
        page["revisions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("changed").is_none())
    );
    assert!(!page.to_string().contains("private"));
    assert_eq!(f.ok("kb.audit.list", json!({})), before);
    let legacy = f.ok("kb.revision.list", json!({"item_id":item}));
    assert!(legacy["revisions"][0]["changed"].is_object());
    assert!(!CAPABILITIES.contains(&REVISION_QUERY_CAPABILITY));
}

#[test]
fn revision_query_pages_more_than_twenty_rows_and_reports_pruned_history() {
    let f = fixture_with(KbLimits {
        revision_retention: 25,
        ..KbLimits::default()
    });
    let (category, _) = f.category("Retention", None);
    let (item, _) = f.item(category, "Item", "initial", "active");
    for expected in 1..36 {
        f.ok("kb.item.update",json!({"id":item,"expected_revision":expected,"body":format!("private body {expected}")}));
    }
    assert_eq!(
        f.ok("kb.item.get", json!({"id":item}))["item"]["revisions"]
            .as_array()
            .unwrap()
            .len(),
        20
    );
    let first = query(&f, item, json!({"limit":7}));
    assert_eq!(first["total"], 25);
    assert_eq!(first["item_revision"], 36);
    assert_eq!(
        first["retention"],
        json!({"configured_limit":25,"oldest_seq":12,"newest_seq":36,"complete_from_creation":false})
    );
    let mut seen = BTreeSet::new();
    for offset in [0, 7, 14, 21] {
        let page = f.ok("kb.revision.query", next_args(&first, offset));
        assert_eq!(page["retention"], first["retention"]);
        let rows = page["revisions"].as_array().unwrap();
        assert!(
            rows.windows(2)
                .all(|r| r[0]["seq"].as_u64() > r[1]["seq"].as_u64())
        );
        for row in rows {
            assert!(seen.insert(row["seq"].as_u64().unwrap()));
        }
    }
    assert_eq!(seen, (12..=36).collect());
    assert_eq!(
        f.ok("kb.revision.query", next_args(&first, 25))["revisions"],
        json!([])
    );
}

#[test]
fn item_archive_keeps_revisions_within_configured_retention() {
    let f = fixture_with(KbLimits {
        revision_retention: 2,
        ..KbLimits::default()
    });
    let (category, _) = f.category("Archive retention", None);
    let (item, revision) = f.item(category, "Item", "initial body", "active");
    f.ok(
        "kb.item.update",
        json!({"id":item,"expected_revision":revision,"body":"edited body"}),
    );
    let before = query(&f, item, json!({}));
    assert_eq!(before["total"], 2);
    assert_eq!(before["retention"]["oldest_seq"], 1);

    let receipt = f.ok(
        "kb.item.archive",
        json!({"id":item,"expected_revision":before["item_revision"]}),
    );
    assert_eq!(receipt["archived"], true);
    assert_eq!(receipt["revision"], 3);
    let archived = query(&f, item, json!({}));
    assert_eq!(archived["total"], 2);
    assert_eq!(archived["item_revision"], 3);
    assert_eq!(archived["revisions"][0]["change_summary"], "item.archive");
    assert_eq!(archived["revisions"][0]["seq"], 3);
    assert_eq!(archived["revisions"][1]["seq"], 2);
    assert_eq!(
        archived["retention"],
        json!({"configured_limit":2,"oldest_seq":2,"newest_seq":3,"complete_from_creation":false})
    );

    assert_eq!(
        f.ok(
            "kb.item.archive",
            json!({"id":item,"expected_revision":receipt["revision"]}),
        ),
        receipt
    );
    assert_eq!(query(&f, item, json!({})), archived);
}

#[test]
fn revision_query_changes_invalidate_pages_but_pending_or_rejected_review_does_not() {
    let (f, item) = setup();
    let first = query(&f, item, json!({"limit":1}));
    let pending = f.ok(
        "kb.proposal.create",
        json!({"target_item_id":item,"base_revision":1,
        "candidate":{"body":"candidate body"},"reason":"review"}),
    );
    assert_eq!(f.ok("kb.revision.query", next_args(&first, 0)), first);
    f.ok("kb.proposal.reject",json!({"proposal_id":pending["proposal"]["id"],"expected_revision":1,"reason":"not accepted"}));
    assert_eq!(f.ok("kb.revision.query", next_args(&first, 0)), first);
    let approved = f.ok(
        "kb.proposal.create",
        json!({"target_item_id":item,"base_revision":1,
        "candidate":{"body":"approved body","confidence":0.8},"reason":"verified"}),
    );
    f.ok(
        "kb.proposal.approve",
        json!({"proposal_id":approved["proposal"]["id"],"expected_revision":1}),
    );
    assert_eq!(
        static_code(&f.err("kb.revision.query", next_args(&first, 1))),
        "kb_revision_query_changed"
    );
    let after = query(&f, item, json!({"limit":1}));
    assert_eq!(after["total"], 2);
    assert_eq!(after["revisions"][0]["change_summary"], "proposal.approved");
    assert_eq!(after["revisions"][0]["confidence_after"], 0.8);
}

#[test]
fn revision_query_rejects_invalid_arguments_and_foreign_items() {
    let (f, item) = setup();
    for extra in [
        json!({"offset":1}),
        json!({"limit":0}),
        json!({"limit":101}),
        json!({"offset":1_000_001}),
        json!({"expected_item_revision":0}),
        json!({"expected_item_revision":u64::MAX}),
        json!({"snapshot":"invalid"}),
        json!({"workspace_id":Uuid::new_v4()}),
        json!({"item_id":Uuid::nil()}),
    ] {
        let mut args = json!({"item_id":item});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(f.call("kb.revision.query", args).is_err());
    }
    assert_eq!(
        f.err("kb.revision.query", json!({"item_id":Uuid::new_v4()}))
            .code,
        wire::NOT_FOUND
    );
}

#[test]
fn revision_query_archive_and_unrelated_metadata_keep_history_readable() {
    let (f, item) = setup();
    let first = query(&f, item, json!({}));
    f.category("Unrelated", None);
    f.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    );
    assert_eq!(f.ok("kb.revision.query", next_args(&first, 0)), first);
}

#[test]
fn revision_query_global_metadata_needs_current_read_grant() {
    let f = fixture();
    let args = json!({"scope":"global","item_id":Uuid::new_v4(),"expected_item_revision":0});
    assert_eq!(
        static_code(&f.err("kb.revision.query", args.clone())),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["write"]}));
    assert_eq!(
        static_code(&f.err("kb.revision.query", args)),
        "kb_grant_denied"
    );
    let grant = f.ok("grant.grant", json!({"scopes":["read"]}))["grants"][0]["grant_id"].clone();
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Shared"}),
    )["category"]["id"]
        .clone();
    let item = f.ok("kb.item.create",json!({"scope":"global","category_id":category,"title":"Item","body":"private","process":"p","structure":"s","relation_summary":"r","status":"active"}))["item"]["id"].clone();
    let page = f.ok(
        "kb.revision.query",
        json!({"scope":"global","item_id":item,"limit":1}),
    );
    f.ok("grant.revoke", json!({"grant_id":grant}));
    assert_eq!(
        static_code(&f.err("kb.revision.query", next_args(&page, 1))),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(f.ok("kb.revision.query", next_args(&page, 0)), page);
}

#[test]
fn revision_query_reopen_keeps_history_without_exposing_a_foreign_workspace() {
    let (f, item) = setup();
    let first = query(&f, item, json!({}));
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    } = f;
    drop(service);
    drop(storage);
    let data = _root.path().join("data");
    let open = |path: &std::path::Path| {
        KbService::new(
            Arc::new(Mutex::new(Storage::open(&data, path).unwrap())),
            path,
            KbLimits::default(),
            protected_roots.clone(),
        )
        .unwrap()
    };
    let reopened = open(&workspace);
    assert_eq!(
        reopened
            .handle("kb.revision.query", next_args(&first, 0), SUBJECT)
            .unwrap(),
        first
    );
    drop(reopened);
    let second = _root.path().join("second");
    fs::create_dir(&second).unwrap();
    fs::set_permissions(&second, fs::Permissions::from_mode(0o700)).unwrap();
    let foreign = open(&second);
    assert_eq!(
        foreign
            .handle("kb.revision.query", next_args(&first, 0), SUBJECT)
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
}
