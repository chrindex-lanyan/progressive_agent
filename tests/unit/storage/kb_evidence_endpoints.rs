use super::*;

#[test]
fn evidence_removal_late_failure_rolls_back_links_owner_neighbor_and_audit() {
    let limits = KbLimits {
        revision_retention: 1,
        ..KbLimits::default()
    };
    let (root, mut store, _, category) = setup(limits);
    let mut ids = Vec::new();
    for title in ["owner", "neighbor"] {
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
    let evidence = store
        .kb_add_evidence(
            KbScope::Workspace,
            ids[0],
            crate::kb::NewEvidence {
                kind: crate::kb::KbEvidenceKind::Manual,
                locator: "fixture".into(),
                excerpt: "quote".into(),
                captured_at: "2026-11-09T00:00:00Z".into(),
            },
            None,
            "actor",
            &limits,
            None,
        )
        .unwrap()["evidence"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    store
        .kb_create_relation(
            KbScope::Workspace,
            &RelationCreateArgs {
                scope: KbScope::Workspace,
                from_item_id: ids[1],
                to_item_id: ids[0],
                relation_type: KbRelationType::Association,
                direction: KbDirection::Forward,
                process_note: "p".into(),
                structure_note: "s".into(),
                confidence: 0.5,
                evidence_ids: vec![evidence],
                operation_id: None,
            },
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let before: Vec<_> = ids
        .iter()
        .map(|id| {
            serde_json::to_value(store.kb_get_item(KbScope::Workspace, *id, false).unwrap())
                .unwrap()
        })
        .collect();
    let revision = store
        .kb_get_item(KbScope::Workspace, ids[0], false)
        .unwrap()
        .summary
        .revision;
    let audit = store.kb_test_audits(KbScope::Workspace).unwrap();
    store.db.execute_batch("CREATE TEMP TRIGGER fail_remove_audit BEFORE INSERT ON kb_audits WHEN NEW.action='evidence.remove' BEGIN SELECT RAISE(ABORT,'injected removal audit failure'); END;").unwrap();
    assert_eq!(
        store
            .kb_remove_evidence(
                KbScope::Workspace,
                evidence,
                Some(revision),
                "actor",
                &limits
            )
            .unwrap_err()
            .code,
        crate::wire::STORAGE_ERROR
    );
    store
        .db
        .execute_batch("DROP TRIGGER fail_remove_audit;")
        .unwrap();
    drop(store);
    let mut store =
        Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    for (id, expected) in ids.iter().zip(&before) {
        assert_eq!(
            serde_json::to_value(store.kb_get_item(KbScope::Workspace, *id, false).unwrap())
                .unwrap(),
            *expected
        );
    }
    assert_eq!(store.kb_test_audits(KbScope::Workspace).unwrap(), audit);
    let full = KbLimits {
        max_total_bytes: 1,
        max_item_bytes: 1,
        evidence_max_bytes: 1,
        revision_retention: 1,
    };
    full.validate().unwrap();
    store
        .kb_remove_evidence(KbScope::Workspace, evidence, Some(revision), "actor", &full)
        .unwrap();
    let neighbor = store
        .kb_get_item(KbScope::Workspace, ids[1], false)
        .unwrap();
    assert_eq!(neighbor.summary.revision, 3);
    assert_eq!(neighbor.revisions.len(), 1);
    assert!(neighbor.relations[0].evidence_ids.is_empty());
    assert_eq!(neighbor.summary.status, KbItemStatus::Active);
}
