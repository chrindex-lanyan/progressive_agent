use super::*;

fn args(id: Uuid, revision: u64) -> Value {
    json!({"id":id,"expected_revision":revision,"reason":"remove outdated knowledge"})
}

#[test]
fn model_delete_preview_is_bounded_exact_and_has_no_side_effects() {
    let f = fixture();
    let category = f.category("Delete preview", None).0;
    let target = f
        .item(
            category,
            &"界".repeat(170),
            "body must not enter approval",
            "active",
        )
        .0;
    let neighbor = f.item(category, "Neighbor", "unchanged", "active").0;
    add_evidence(
        &f,
        target,
        "manual",
        "private locator",
        "private excerpt",
        None,
    );
    add_relation(
        &f,
        target,
        neighbor,
        "association",
        "forward",
        "p",
        "s",
        0.5,
        &[],
    );
    add_relation(
        &f,
        neighbor,
        target,
        "evolution",
        "reverse",
        "p",
        "s",
        0.5,
        &[],
    );
    let revision = item_revision(&f, target);
    let before = f.ok("kb.item.get", json!({"id":target}));
    let prepared = f
        .service
        .model_item_delete_prepare(model_session(), args(target, revision))
        .unwrap();
    assert_eq!(prepared.impact["title"], "界".repeat(128));
    assert_eq!(prepared.impact["title_truncated"], true);
    assert_eq!(prepared.impact["evidence_count"], 1);
    assert_eq!(prepared.impact["relation_count"], 2);
    assert_eq!(prepared.impact["affected_endpoints"], 1);
    assert_eq!(prepared.impact["revision"], revision);
    assert!(serde_json::to_vec(&prepared.impact).unwrap().len() < 1024);
    assert!(!prepared.impact.to_string().contains("private"));
    assert!(!prepared.impact.to_string().contains("body must"));
    assert_eq!(f.ok("kb.item.get", json!({"id":target})), before);
    assert!(
        f.service
            .model_item_delete_prepare(model_session(), args(target, revision - 1))
            .is_err()
    );
}

#[test]
fn model_delete_rejects_overrides_drafts_foreign_targets_and_invalid_arguments() {
    let f = fixture();
    let category = f.category("Delete isolation", None).0;
    let target = f.item(category, "Active", "body", "active").0;
    let draft = f.item(category, "Draft", "body", "draft").0;
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let gc = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Global"}),
    );
    let global=f.ok("kb.item.create",json!({"scope":"global","category_id":gc["category"]["id"],"title":"secret","body":"private","process":"p","structure":"s","relation_summary":"r","status":"active"}));
    let foreign = global["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    for id in [draft, foreign, Uuid::new_v4()] {
        let op = Uuid::new_v4();
        assert!(
            f.service
                .model_item_delete_prepare(model_session(), args(id, 1))
                .is_err()
        );
        let err = f
            .service
            .model_item_delete(model_session(), op, args(id, 1))
            .unwrap_err();
        assert_eq!(static_code(&err), "kb_item_not_found");
    }
    let valid = args(target, 1);
    for (field, value) in [
        ("scope", json!("workspace")),
        ("subject", json!("forged")),
        ("confirm", json!(true)),
        ("operation_id", json!(Uuid::new_v4())),
        ("expected_revision", json!(0)),
        ("expected_revision", json!(u64::MAX)),
        ("id", json!(Uuid::nil())),
        ("reason", json!(" ")),
        ("reason", json!("x".repeat(MAX_PROPOSAL_REASON_BYTES + 1))),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        assert!(
            f.service
                .model_item_delete_prepare(model_session(), invalid.clone())
                .is_err(),
            "{field}"
        );
        assert!(
            f.service
                .model_item_delete(model_session(), Uuid::new_v4(), invalid)
                .is_err(),
            "{field}"
        );
    }
    assert!(
        f.service
            .model_item_delete(model_session(), Uuid::nil(), valid)
            .is_err()
    );
    assert_eq!(f.ok("kb.item.list", json!({}))["total"], 2);
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":foreign})),
        global
    );
}

#[test]
fn model_delete_rechecks_archive_and_version_and_replays_independent_operation() {
    let f = fixture();
    let category = f.category("Delete replay", None).0;
    let target = f.item(category, "Old", "body", "active").0;
    let neighbor = f.item(category, "Neighbor", "keep", "active").0;
    add_relation(
        &f,
        target,
        neighbor,
        "association",
        "forward",
        "p",
        "s",
        0.5,
        &[],
    );
    let op = Uuid::new_v4();
    let session = model_session();
    let old = args(target, item_revision(&f, target));
    f.service
        .model_item_delete_prepare(session, old.clone())
        .unwrap();
    f.ok(
        "kb.item.update",
        json!({"id":target,"expected_revision":old["expected_revision"],"body":"new"}),
    );
    let err = f.service.model_item_delete(session, op, old).unwrap_err();
    assert_eq!(static_code(&err), "kb_revision_mismatch");
    let current = args(target, item_revision(&f, target));
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    assert!(
        f.service
            .model_item_delete_prepare(session, current.clone())
            .is_err()
    );
    assert_eq!(
        static_code(
            &f.service
                .model_item_delete(session, op, current.clone())
                .unwrap_err()
        ),
        "kb_scope_archived"
    );
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, false)
        .unwrap();
    let result = f
        .service
        .model_item_delete(session, op, current.clone())
        .unwrap();
    assert_eq!(result["deleted"], true);
    let keep = f.ok("kb.item.get", json!({"id":neighbor}));
    assert_eq!(keep["item"]["revision"], 3);
    assert_eq!(
        keep["item"]["revisions"][0]["actor"],
        format!("model:session:{session}")
    );
    assert_eq!(
        f.service
            .model_item_delete(session, op, current.clone())
            .unwrap(),
        result
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":neighbor})), keep);
    assert!(
        f.service
            .model_item_delete_prepare(session, current.clone())
            .is_err()
    );
    let mut changed = current.clone();
    changed["reason"] = json!("different purpose");
    assert_eq!(
        static_code(
            &f.service
                .model_item_delete(session, op, changed)
                .unwrap_err()
        ),
        "kb_operation_reused"
    );
    assert_eq!(
        static_code(
            &f.service
                .model_item_delete(Uuid::new_v4(), op, current.clone())
                .unwrap_err()
        ),
        "kb_operation_reused"
    );
    assert_eq!(static_code(&f.err("kb.item.delete",json!({"id":target,"expected_revision":current["expected_revision"],"confirm":true,"operation_id":op}))),"kb_operation_reused");
}
