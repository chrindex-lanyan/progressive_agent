use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::collections::BTreeSet;

fn setup() -> (Fixture, Uuid, Vec<Uuid>) {
    let f = fixture();
    let (category, _) = f.category("Query", None);
    let (root, _) = f.item(category, "Root", "body", "active");
    let mut ids = Vec::new();
    for (i, (kind, direction, from_root)) in [
        ("causal", "forward", true),
        ("dependency", "forward", false),
        ("association", "reverse", true),
        ("evolution", "reverse", false),
        ("composition", "bidirectional", true),
    ]
    .into_iter()
    .enumerate()
    {
        let (other, _) = f.item(category, &format!("Other {i}"), "body", "draft");
        let (from, to) = if from_root {
            (root, other)
        } else {
            (other, root)
        };
        ids.push(relation_id(&add_relation(
            &f,
            from,
            to,
            kind,
            direction,
            "过程",
            "结构",
            0.5,
            &[],
        )));
    }
    (f, root, ids)
}
fn ids(page: &Value) -> BTreeSet<Uuid> {
    page["relations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| serde_json::from_value(r["id"].clone()).unwrap())
        .collect()
}
fn query(f: &Fixture, root: Uuid, extra: Value) -> Value {
    let mut args = json!({"item_id":root});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    f.ok("kb.relation.query", args)
}
fn with_snapshot(page: &Value, offset: usize) -> Value {
    json!({"scope":page["scope"],"item_id":page["item_id"],"relation_type":page["relation_type"],
        "direction":page["direction"],"offset":offset,"limit":page["limit"],"snapshot":page["snapshot"]})
}

#[test]
fn relation_query_filters_logical_direction_type_and_preserves_drafts() {
    let (f, root, relations) = setup();
    let all = query(&f, root, json!({}));
    assert_eq!(all["total"], 5);
    assert_eq!(ids(&all), relations.iter().copied().collect());
    for (direction, indexes) in [
        ("incoming", vec![1, 2, 4]),
        ("outgoing", vec![0, 3, 4]),
        ("bidirectional", vec![4]),
    ] {
        let page = query(&f, root, json!({"direction":direction}));
        assert_eq!(
            ids(&page),
            indexes.into_iter().map(|i| relations[i]).collect()
        );
        assert_eq!(page["total"].as_u64().unwrap() as usize, ids(&page).len());
    }
    assert_eq!(
        ids(&query(
            &f,
            root,
            json!({"direction":"incoming","relation_type":"association"})
        )),
        [relations[2]].into()
    );
    assert_eq!(
        query(
            &f,
            root,
            json!({"direction":"incoming","relation_type":"causal"})
        )["total"],
        0
    );
    assert!(!CAPABILITIES.contains(&RELATION_QUERY_CAPABILITY));
    assert_eq!(
        f.ok("kb.relation.incidents", json!({"item_id":root}))["relations"],
        all["relations"]
    );
}

#[test]
fn relation_query_pages_share_snapshot_and_reads_do_not_change_the_scope() {
    let (f, root, relations) = setup();
    let before = f.ok("kb.audit.list", json!({}));
    let first = query(&f, root, json!({"limit":2}));
    let mut seen = ids(&first);
    let mut order = first["relations"].as_array().unwrap().clone();
    for offset in [2, 4] {
        let page = f.ok("kb.relation.query", with_snapshot(&first, offset));
        assert_eq!(page["snapshot"], first["snapshot"]);
        for id in ids(&page) {
            assert!(seen.insert(id));
        }
        order.extend(page["relations"].as_array().unwrap().clone());
    }
    assert_eq!(seen, relations.into_iter().collect());
    assert!(
        order
            .windows(2)
            .all(|w| (w[0]["created_at"].as_str(), w[0]["id"].as_str())
                < (w[1]["created_at"].as_str(), w[1]["id"].as_str()))
    );
    assert_eq!(f.ok("kb.relation.query", with_snapshot(&first, 0)), first);
    assert!(
        f.ok("kb.relation.query", with_snapshot(&first, 6))["relations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(f.ok("kb.audit.list", json!({})), before);
}

#[test]
fn relation_query_rejects_malformed_and_rebound_snapshots_and_strict_arguments() {
    let (f, root, _) = setup();
    let first = query(&f, root, json!({"limit":2}));
    for (field, value) in [
        ("relation_type", json!("causal")),
        ("direction", json!("incoming")),
        ("limit", json!(3)),
    ] {
        let mut args = with_snapshot(&first, 2);
        args[field] = value;
        assert_eq!(
            static_code(&f.err("kb.relation.query", args)),
            "kb_relation_snapshot_invalid"
        );
    }
    for snapshot in [
        "".to_owned(),
        "?".into(),
        "a".repeat(2049),
        URL_SAFE_NO_PAD.encode(b"{}"),
        URL_SAFE_NO_PAD.encode(b"null"),
    ] {
        let mut args = with_snapshot(&first, 2);
        args["snapshot"] = json!(snapshot);
        assert_eq!(
            static_code(&f.err("kb.relation.query", args)),
            "kb_relation_snapshot_invalid"
        );
    }
    let raw: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(first["snapshot"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    for (field, value) in [
        ("version", json!(2)),
        ("workspace", json!(Uuid::new_v4())),
        ("scope", json!(Uuid::new_v4())),
        ("item", json!(Uuid::new_v4())),
        ("unknown", json!(true)),
    ] {
        let mut changed = raw.clone();
        changed[field] = value;
        let mut args = with_snapshot(&first, 2);
        args["snapshot"] = json!(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&changed).unwrap()));
        assert_eq!(
            static_code(&f.err("kb.relation.query", args)),
            "kb_relation_snapshot_invalid"
        );
    }
    for extra in [
        json!({"offset":1}),
        json!({"offset":1_000_001}),
        json!({"limit":0}),
        json!({"limit":101}),
        json!({"direction":"forward"}),
        json!({"relation_type":"unknown"}),
        json!({"workspace_id":Uuid::new_v4()}),
        json!({"unknown":true}),
    ] {
        let mut args = json!({"item_id":root});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(f.call("kb.relation.query", args).is_err());
    }
}

#[test]
fn relation_query_scope_changes_invalidate_old_pages_until_explicit_refresh() {
    let (f, root, relations) = setup();
    let first = query(&f, root, json!({"limit":2}));
    f.ok("kb.relation.delete", json!({"relation_id":relations[0]}));
    assert_eq!(
        static_code(&f.err("kb.relation.query", with_snapshot(&first, 2))),
        "kb_relation_snapshot_changed"
    );
    let after = query(&f, root, json!({"limit":2}));
    assert_eq!(after["total"], 4);
    assert_ne!(after["snapshot"], first["snapshot"]);
    let (_, _) = f.category("New metadata", None);
    assert_eq!(
        static_code(&f.err("kb.relation.query", with_snapshot(&after, 2))),
        "kb_relation_snapshot_changed"
    );
    let before_archive = query(&f, root, json!({"limit":2}));
    f.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","operation_id":Uuid::new_v4(),"confirm":true}),
    );
    assert_eq!(
        static_code(&f.err("kb.relation.query", with_snapshot(&before_archive, 2))),
        "kb_relation_snapshot_changed"
    );
    assert_eq!(query(&f, root, json!({}))["total"], 4);
}

#[test]
fn relation_query_scope_snapshot_survives_unrelated_global_writes() {
    let (f, root, _) = setup();
    let first = query(&f, root, json!({"limit":2}));
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Other scope"}),
    );
    assert_eq!(
        f.ok("kb.relation.query", with_snapshot(&first, 2))["snapshot"],
        first["snapshot"]
    );
}

#[test]
fn relation_query_global_reads_require_current_grant_for_every_page() {
    let f = fixture();
    assert_eq!(
        static_code(&f.err(
            "kb.relation.query",
            json!({"scope":"global","item_id":Uuid::new_v4(),"snapshot":"invalid"})
        )),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["write"]}));
    assert_eq!(
        static_code(&f.err(
            "kb.relation.query",
            json!({"scope":"global","item_id":Uuid::new_v4()})
        )),
        "kb_grant_denied"
    );
    let grant = f.ok("grant.grant", json!({"scopes":["read"]}))["grants"][0]["grant_id"].clone();
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Shared"}),
    )["category"]["id"]
        .clone();
    let root = f.ok("kb.item.create", json!({"scope":"global","category_id":category,"title":"Root","body":"body","process":"p","structure":"s","relation_summary":"r","status":"active"}))["item"]["id"].clone();
    let first = f.ok(
        "kb.relation.query",
        json!({"scope":"global","item_id":root,"limit":1}),
    );
    f.ok("grant.revoke", json!({"grant_id":grant}));
    assert_eq!(
        static_code(&f.err("kb.relation.query", with_snapshot(&first, 1))),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(f.ok("kb.relation.query", with_snapshot(&first, 0)), first);
}

#[test]
fn relation_query_paginates_all_210_edges_beyond_the_item_snapshot_cap() {
    let f = fixture();
    let (category, _) = f.category("Large query", None);
    let (root, _) = f.item(category, "Root", "body", "active");
    let mut expected = BTreeSet::new();
    for i in 0..14 {
        let (target, _) = f.item(category, &format!("Target {i}"), "body", "draft");
        for kind in [
            "causal",
            "composition",
            "dependency",
            "association",
            "evolution",
        ] {
            for direction in ["forward", "reverse", "bidirectional"] {
                expected.insert(relation_id(&add_relation(
                    &f,
                    root,
                    target,
                    kind,
                    direction,
                    "process",
                    "structure",
                    0.5,
                    &[],
                )));
            }
        }
    }
    let first = query(&f, root, json!({"limit":100}));
    assert_eq!(first["total"], 210);
    let mut seen = ids(&first);
    for (offset, count) in [(100, 100), (200, 10)] {
        let page = f.ok("kb.relation.query", with_snapshot(&first, offset));
        assert_eq!(page["relations"].as_array().unwrap().len(), count);
        for id in ids(&page) {
            assert!(seen.insert(id));
        }
    }
    assert_eq!(seen, expected);
    let incoming = query(
        &f,
        root,
        json!({"direction":"incoming","relation_type":"dependency"}),
    );
    assert_eq!(incoming["total"], 28);
    assert!(
        incoming["relations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["relation_type"] == "dependency" && r["direction"] != "forward")
    );
}

#[test]
fn relation_query_review_evidence_and_index_rebuild_respect_scope_consistency() {
    let (f, root, _) = setup();
    let initial = query(&f, root, json!({"limit":2}));
    f.storage
        .lock()
        .unwrap()
        .kb_rebuild_index(KbScope::Workspace)
        .unwrap();
    assert_eq!(
        f.ok("kb.relation.query", with_snapshot(&initial, 0)),
        initial
    );
    let revision = f.ok("kb.item.get", json!({"id":root}))["item"]["revision"].clone();
    let proposal = f.ok("kb.proposal.create", json!({"target_item_id":root,
        "base_revision":revision,"candidate":{"title":"Reviewed root"},"reason":"verified correction"}));
    let pending = query(&f, root, json!({"limit":2}));
    f.ok(
        "kb.proposal.approve",
        json!({"proposal_id":proposal["proposal"]["id"],"expected_revision":1}),
    );
    assert_eq!(
        static_code(&f.err("kb.relation.query", with_snapshot(&pending, 2))),
        "kb_relation_snapshot_changed"
    );
    let approved = query(&f, root, json!({"limit":2}));
    assert_eq!(approved["total"], 5);
    f.ok(
        "kb.evidence.add",
        json!({"item_id":root,"kind":"file","locator":"docs/source.md",
        "excerpt":"verified evidence","captured_at":"2026-11-08T20:00:00Z"}),
    );
    assert_eq!(
        static_code(&f.err("kb.relation.query", with_snapshot(&approved, 2))),
        "kb_relation_snapshot_changed"
    );
    assert_eq!(query(&f, root, json!({}))["total"], 5);
}

#[test]
fn relation_query_snapshot_survives_reopen_but_never_selects_a_foreign_workspace() {
    let (f, root, _) = setup();
    let first = query(&f, root, json!({"limit":2}));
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
            .handle("kb.relation.query", with_snapshot(&first, 0), SUBJECT)
            .unwrap(),
        first
    );
    drop(reopened);
    let second = _root.path().join("second-workspace");
    fs::create_dir(&second).unwrap();
    fs::set_permissions(&second, fs::Permissions::from_mode(0o700)).unwrap();
    let foreign = open(&second);
    assert_eq!(
        foreign
            .handle("kb.relation.query", with_snapshot(&first, 2), SUBJECT)
            .unwrap_err()
            .code,
        crate::wire::NOT_FOUND
    );
}
