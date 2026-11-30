use super::*;

fn new_args(category: Uuid) -> Value {
    json!({"category_id":category,"reason":"new knowledge for review","candidate":{
        "title":"New model knowledge","body":"literal <script>pending</script> 新内容",
        "process":"how it was derived","structure":"parts and hierarchy",
        "relation_summary":"how it relates","confidence":0.7
    }})
}

#[test]
fn model_new_category_pages_are_bounded_scoped_and_include_empty_categories() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let secret = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"global-only secret"}),
    );
    let mut expected = Vec::new();
    for n in 0..41 {
        expected.push(f.category(&format!("Category {n}"), None).0.to_string());
    }
    expected.sort();
    let mut ids = Vec::new();
    let mut after = Value::Null;
    for count in [20, 20, 1] {
        let page = f
            .service
            .model_category_list(model_session(), json!({"after":after}))
            .unwrap();
        assert_eq!(page["scope"], "workspace");
        assert_eq!(page["read_only"], true);
        assert_eq!(page["limit"], 20);
        assert_eq!(page["after"], after);
        let rows = page["categories"].as_array().unwrap();
        assert_eq!(rows.len(), count);
        assert!(serde_json::to_vec(&page).unwrap().len() < 16 * 1024);
        for row in rows {
            assert_eq!(
                hit_keys(row),
                vec!["depth", "id", "name", "parent_id", "revision"]
            );
            assert_ne!(row["id"], secret["category"]["id"]);
            ids.push(row["id"].as_str().unwrap().to_owned());
        }
        after = page["next_after"].clone();
    }
    assert!(after.is_null());
    assert_eq!(ids, expected);
    assert_eq!(
        f.ok("kb.item.list", json!({"scope":"workspace"}))["total"],
        0
    );
    for args in [
        json!({"limit":0}),
        json!({"limit":21}),
        json!({"after":Uuid::nil()}),
        json!({"scope":"global"}),
        json!({"subject":"forged"}),
        json!({"offset":0}),
    ] {
        assert!(
            f.service
                .model_category_list(model_session(), args)
                .is_err()
        );
    }
}

#[test]
fn model_new_proposal_is_invisible_until_review_and_operation_replay_is_exact() {
    let f = fixture();
    let category = f.category("New item category", None).0;
    let args = new_args(category);
    let operation = Uuid::new_v4();
    let created = f
        .service
        .model_proposal_create_new(model_session(), operation, args.clone())
        .unwrap();
    assert_eq!(created["status"], "pending_review");
    assert!(created["base"].is_null());
    assert_eq!(created["applied"], false);
    assert_eq!(created["requires_review"], true);
    assert_eq!(
        f.service
            .model_proposal_create_new(model_session(), operation, args.clone())
            .unwrap(),
        created
    );
    let target = created["target"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert!(!target.is_nil());
    assert!(
        f.service
            .model_item_get(model_session(), json!({"id":target}))
            .is_err()
    );
    assert!(
        f.service.model_search(model_session(), json!({})).unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.ok("kb.item.list", json!({"scope":"workspace"}))["total"],
        0
    );
    let proposal = f.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":created["proposal_id"]}),
    );
    assert_eq!(
        proposal["proposal"]["created_by"],
        format!("model:session:{}", model_session())
    );
    assert_eq!(
        proposal["proposal"]["candidate"]["category_id"],
        json!(category)
    );
    let mut changed = args.clone();
    changed["candidate"]["body"] = json!("changed");
    assert!(
        f.service
            .model_proposal_create_new(model_session(), operation, changed)
            .is_err()
    );
    f.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":created["proposal_id"],"expected_revision":2}),
    );
    assert_eq!(
        f.ok("kb.item.list", json!({"scope":"workspace"}))["total"],
        0
    );
    let approve =
        json!({"scope":"workspace","proposal_id":created["proposal_id"],"expected_revision":1});
    let approved = f.ok("kb.proposal.approve", approve.clone());
    assert_eq!(approved["item"]["id"], created["target"]);
    assert_eq!(approved["item"]["status"], "active");
    assert_eq!(approved["item"]["revision"], 1);
    assert_eq!(approved["item"]["body"], args["candidate"]["body"]);
    assert_eq!(
        f.ok("kb.proposal.approve", approve)["proposal"]["applied_revision"],
        1
    );
    assert_eq!(
        f.service
            .model_proposal_create_new(model_session(), operation, args.clone())
            .unwrap(),
        created
    );
    assert_eq!(
        f.ok("kb.item.list", json!({"scope":"workspace"}))["total"],
        1
    );
    assert_eq!(
        f.service
            .model_search(model_session(), json!({"query":"New model knowledge"}))
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let rejected = f
        .service
        .model_proposal_create_new(model_session(), Uuid::new_v4(), args)
        .unwrap();
    f.ok("kb.proposal.reject", json!({"scope":"workspace","proposal_id":rejected["proposal_id"],"expected_revision":1,"reason":"not needed"}));
    assert_eq!(
        f.ok("kb.item.list", json!({"scope":"workspace"}))["total"],
        1
    );
}

#[test]
fn model_new_proposal_rejects_overrides_incomplete_fields_and_foreign_categories() {
    let f = fixture();
    let category = f.category("Validation", None).0;
    let args = new_args(category);
    let mut invalid = Vec::new();
    for (key, value) in [
        ("scope", json!("global")),
        ("subject", json!("forged")),
        ("target_item_id", json!(Uuid::new_v4())),
        ("base_revision", json!(1)),
        ("operation_id", json!(Uuid::new_v4())),
        ("category_id", json!(Uuid::nil())),
    ] {
        let mut v = args.clone();
        v[key] = value;
        invalid.push(v);
    }
    for key in ["title", "body", "process", "structure", "relation_summary"] {
        let mut v = args.clone();
        v["candidate"].as_object_mut().unwrap().remove(key);
        invalid.push(v);
    }
    for key in ["title", "process", "structure", "relation_summary"] {
        let mut v = args.clone();
        v["candidate"][key] = json!(" \n ");
        invalid.push(v);
    }
    for (key, value) in [
        ("status", json!("active")),
        ("category_id", json!(category)),
        ("evidence", json!([])),
        ("relations", json!([])),
        ("body", json!("中".repeat(2731))),
        ("confidence", json!(1.1)),
    ] {
        let mut v = args.clone();
        v["candidate"][key] = value;
        invalid.push(v);
    }
    for v in invalid {
        assert!(
            f.service
                .model_proposal_create_new(model_session(), Uuid::new_v4(), v)
                .is_err()
        );
    }
    assert!(
        f.service
            .model_proposal_create_new(model_session(), Uuid::nil(), args.clone())
            .is_err()
    );
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let global = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"foreign-category-secret"}),
    );
    let mut foreign = args.clone();
    foreign["category_id"] = global["category"]["id"].clone();
    let error = f
        .service
        .model_proposal_create_new(model_session(), Uuid::new_v4(), foreign)
        .unwrap_err();
    assert_eq!(static_code(&error), "kb_category_not_found");
    assert!(!format!("{error:?}").contains("foreign-category-secret"));
    // Existing update entry point remains strict; missing target/base is not new mode.
    assert!(
        f.service
            .model_proposal_create(model_session(), Uuid::new_v4(), args)
            .is_err()
    );
    assert_eq!(
        f.ok("kb.proposal.list", json!({"scope":"workspace"}))["total"],
        0
    );
}

#[test]
fn model_new_proposal_reopens_without_duplicate_and_archive_prevents_approval() {
    let f = fixture();
    let category = f.category("Durable", None).0;
    let args = new_args(category);
    let operation = Uuid::new_v4();
    let created = f
        .service
        .model_proposal_create_new(model_session(), operation, args.clone())
        .unwrap();
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    } = f;
    drop(service);
    drop(storage);
    let storage = Arc::new(Mutex::new(
        Storage::open(&_root.path().join("data"), &workspace).unwrap(),
    ));
    let service = KbService::new(
        storage.clone(),
        &workspace,
        KbLimits::default(),
        protected_roots,
    )
    .unwrap();
    assert_eq!(
        service
            .model_proposal_create_new(model_session(), operation, args.clone())
            .unwrap(),
        created
    );
    storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    let approve =
        json!({"scope":"workspace","proposal_id":created["proposal_id"],"expected_revision":1});
    assert_eq!(
        static_code(
            &service
                .handle("kb.proposal.approve", approve.clone(), SUBJECT)
                .unwrap_err()
        ),
        "kb_scope_archived"
    );
    assert!(
        service
            .model_proposal_create_new(model_session(), Uuid::new_v4(), args)
            .is_err()
    );
    storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, false)
        .unwrap();
    assert_eq!(
        service
            .handle("kb.proposal.approve", approve, SUBJECT)
            .unwrap()["item"]["id"],
        created["target"]
    );
}

#[test]
fn model_new_proposal_capacity_failure_rolls_back_proposal_and_operation() {
    let f = fixture_with(KbLimits {
        max_total_bytes: 1024,
        max_item_bytes: 1024,
        evidence_max_bytes: 512,
        ..KbLimits::default()
    });
    let category = f.category("Capacity", None).0;
    let mut args = new_args(category);
    args["candidate"]["body"] = json!("x".repeat(2000));
    let operation = Uuid::new_v4();
    assert!(
        f.service
            .model_proposal_create_new(model_session(), operation, args.clone())
            .is_err()
    );
    assert_eq!(
        f.ok("kb.proposal.list", json!({"scope":"workspace"}))["total"],
        0
    );
    assert_eq!(
        f.ok("kb.item.list", json!({"scope":"workspace"}))["total"],
        0
    );
    args["candidate"]["body"] = json!("");
    assert!(
        f.service
            .model_proposal_create_new(model_session(), operation, args)
            .is_ok()
    );
}
