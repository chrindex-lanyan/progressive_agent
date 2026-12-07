use super::*;

fn delete(f: &Fixture, item: Uuid, revision: u64, operation: Uuid) -> Value {
    f.ok(
        "kb.item.delete",
        json!({"id":item,"expected_revision":revision,
        "confirm":true,"operation_id":operation}),
    )
}

#[test]
fn item_delete_invalidates_each_surviving_endpoint_once_and_replays_without_bumping() {
    let f = fixture();
    let category = f.category("Delete endpoints", None).0;
    let removed = f.item(category, "Removed", "body", "active").0;
    let a = f.item(category, "A", "alpha", "active").0;
    let b = f.item(category, "B", "draft beta", "draft").0;
    let c = f.item(category, "C", "unrelated", "active").0;
    for (from, to, kind, direction) in [
        (removed, a, "association", "forward"),
        (a, removed, "evolution", "reverse"),
        (removed, a, "dependency", "reverse"),
        (removed, b, "association", "bidirectional"),
        (c, a, "association", "forward"),
    ] {
        add_relation(&f, from, to, kind, direction, "p", "s", 0.5, &[]);
    }
    let before_a = item_revision(&f, a);
    let before_b = item_revision(&f, b);
    let before_c = f.ok("kb.item.get", json!({"id":c}));
    let old = f.ok(
        "kb.proposal.create",
        json!({"target_item_id":a,
        "base_revision":before_a,"candidate":{"body":"pending"},"reason":"before deletion"}),
    );
    let operation = Uuid::new_v4();
    let revision = item_revision(&f, removed);
    let result = delete(&f, removed, revision, operation);
    assert_eq!(result["deleted"], true);
    assert_eq!(
        static_code(&f.err("kb.item.get", json!({"id":removed}))),
        "kb_item_not_found"
    );
    for (id, before, count) in [(a, before_a, 3), (b, before_b, 1)] {
        let detail = f.ok("kb.item.get", json!({"id":id}));
        assert_eq!(detail["item"]["revision"], before + 1);
        assert_eq!(
            detail["item"]["revisions"][0]["change_summary"],
            "relation.removed"
        );
        assert_eq!(
            detail["item"]["revisions"][0]["changed"],
            json!({"deleted_item_id":removed,"removed_relations":count})
        );
        assert!(
            detail["item"]["relations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["from_item_id"] != json!(removed) && r["to_item_id"] != json!(removed))
        );
    }
    assert_eq!(f.ok("kb.item.get", json!({"id":c})), before_c);
    let a_after = f.ok("kb.item.get", json!({"id":a}));
    let b_after = f.ok("kb.item.get", json!({"id":b}));
    assert_eq!(delete(&f, removed, revision, operation), result);
    assert_eq!(f.ok("kb.item.get", json!({"id":a})), a_after);
    assert_eq!(f.ok("kb.item.get", json!({"id":b})), b_after);
    let denied = f.err(
        "kb.proposal.approve",
        json!({"proposal_id":old["proposal"]["id"],"expected_revision":1}),
    );
    assert_eq!(static_code(&denied), "kb_proposal_base_mismatch");
    assert_eq!(f.ok("kb.item.get", json!({"id":a})), a_after);
    assert_eq!(
        f.ok(
            "kb.proposal.get",
            json!({"proposal_id":old["proposal"]["id"]})
        )["proposal"]["status"],
        "pending_review"
    );
}

#[test]
fn item_delete_revision_conflict_and_archive_leave_neighbors_and_operation_untouched() {
    let f = fixture();
    let category = f.category("Delete denial", None).0;
    let a = f.item(category, "A", "a", "active").0;
    let b = f.item(category, "B", "b", "active").0;
    add_relation(&f, a, b, "association", "forward", "p", "s", 0.5, &[]);
    let before_a = f.ok("kb.item.get", json!({"id":a}));
    let before_b = f.ok("kb.item.get", json!({"id":b}));
    let operation = Uuid::new_v4();
    let mut args = json!({"id":a,"expected_revision":1,"confirm":true,"operation_id":operation});
    assert_eq!(
        static_code(&f.err("kb.item.delete", args.clone())),
        "kb_revision_mismatch"
    );
    args["expected_revision"] = before_a["item"]["revision"].clone();
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    assert_eq!(
        static_code(&f.err("kb.item.delete", args.clone())),
        "kb_scope_archived"
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":a})), before_a);
    assert_eq!(f.ok("kb.item.get", json!({"id":b})), before_b);
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, false)
        .unwrap();
    // Old databases may already contain this ID from a retired model operation.
    let db = rusqlite::Connection::open(f._root.path().join("data/storage.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO kb_ops(operation_id,scope_id,kind,digest,result_json,created_at)
         SELECT ?1,scope_id,'kb.model.item.delete','legacy','{}','2020-01-01'
         FROM kb_scopes WHERE kind='workspace'",
        [operation.to_string()],
    )
    .unwrap();
    assert_eq!(
        static_code(&f.err("kb.item.delete", args.clone())),
        "kb_operation_reused"
    );
    args["operation_id"] = json!(Uuid::new_v4());
    f.ok("kb.item.delete", args);
    assert_eq!(
        item_revision(&f, b),
        before_b["item"]["revision"].as_u64().unwrap() + 1
    );
}
