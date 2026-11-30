use super::*;

#[test]
fn item_delete_late_sql_failure_rolls_back_neighbors_relations_and_operation() {
    let limits = KbLimits::default();
    let (root, mut store, scope, category) = setup(limits);
    let mut ids = Vec::new();
    for title in ["remove", "keep a", "keep b"] {
        ids.push(item_id(
            &store
                .kb_create_item(
                    KbScope::Workspace,
                    &item_args(
                        KbScope::Workspace,
                        category,
                        title,
                        "body",
                        KbItemStatus::Active,
                    ),
                    "actor",
                    &limits,
                    None,
                )
                .unwrap(),
        ));
    }
    storage_add_relation(&mut store, KbScope::Workspace, ids[0], ids[1]);
    storage_add_relation(&mut store, KbScope::Workspace, ids[2], ids[0]);
    let revision = store
        .kb_get_item(KbScope::Workspace, ids[0], false)
        .unwrap()
        .summary
        .revision;
    let before: Vec<_> = ids
        .iter()
        .map(|id| {
            serde_json::to_value(store.kb_get_item(KbScope::Workspace, *id, false).unwrap())
                .unwrap()
        })
        .collect();
    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.delete",
        digest: "delete-rollback-fixture".into(),
    };
    let audit_before = store.kb_test_audits(KbScope::Workspace).unwrap();
    let ops_before = store.kb_test_ops_count().unwrap();
    store
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER fail_item_delete BEFORE DELETE ON kb_items
        BEGIN SELECT RAISE(ABORT, 'injected late delete failure'); END;",
        )
        .unwrap();
    let error = store
        .kb_delete_item(
            KbScope::Workspace,
            ids[0],
            revision,
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap_err();
    assert_eq!(error.code, crate::wire::STORAGE_ERROR);
    // Inspect the raw connection after a storage error, then reopen before retry.
    let count: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_relations WHERE scope_id=?1",
            [scope.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
    store
        .db
        .execute_batch("DROP TRIGGER fail_item_delete;")
        .unwrap();
    drop(store);
    let mut store =
        Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    for (id, before) in ids.iter().zip(before) {
        assert_eq!(
            serde_json::to_value(store.kb_get_item(KbScope::Workspace, *id, false).unwrap())
                .unwrap(),
            before
        );
    }
    assert_eq!(
        store.kb_test_audits(KbScope::Workspace).unwrap(),
        audit_before
    );
    assert_eq!(store.kb_test_ops_count().unwrap(), ops_before);
    store
        .kb_delete_item(
            KbScope::Workspace,
            ids[0],
            revision,
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();
    for id in &ids[1..] {
        assert_eq!(
            store
                .kb_get_item(KbScope::Workspace, *id, false)
                .unwrap()
                .summary
                .revision,
            3
        );
    }
}

#[test]
fn item_delete_at_capacity_still_records_neighbor_change_with_retention() {
    let limits = KbLimits {
        revision_retention: 1,
        ..KbLimits::default()
    };
    let (_root, mut store, _, category) = setup(limits);
    let mut ids = Vec::new();
    for title in ["delete", "keep"] {
        ids.push(item_id(
            &store
                .kb_create_item(
                    KbScope::Workspace,
                    &item_args(
                        KbScope::Workspace,
                        category,
                        title,
                        "body",
                        KbItemStatus::Active,
                    ),
                    "actor",
                    &limits,
                    None,
                )
                .unwrap(),
        ));
    }
    storage_add_relation(&mut store, KbScope::Workspace, ids[0], ids[1]);
    let full = KbLimits {
        max_total_bytes: 1,
        max_item_bytes: 1,
        evidence_max_bytes: 1,
        revision_retention: 1,
    };
    full.validate().unwrap();
    assert!(
        store
            .kb_summary(KbScope::Workspace, &full)
            .unwrap()
            .usage
            .full
    );
    store
        .kb_delete_item(KbScope::Workspace, ids[0], 2, "actor", &full, None)
        .unwrap();
    let keep = store
        .kb_get_item(KbScope::Workspace, ids[1], false)
        .unwrap();
    assert_eq!(keep.summary.revision, 3);
    assert_eq!(keep.revisions.len(), 1);
    assert_eq!(keep.revisions[0].change_summary, "relation.removed");
    assert!(keep.relations.is_empty());
}
