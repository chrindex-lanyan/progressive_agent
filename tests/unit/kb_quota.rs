use super::*;

fn fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE workspaces(id TEXT PRIMARY KEY); INSERT INTO workspaces VALUES('w'),('w2');").unwrap();
    db.execute_batch(crate::kb::schema_sql()).unwrap();
    db.execute_batch(crate::kb::merge_schema_sql()).unwrap();
    db.execute_batch(
        "INSERT INTO kb_scopes(scope_id,kind,workspace_id,created_at) VALUES
            ('workspace','workspace','w','now'),('another','workspace','w2','now'),('global','global',NULL,'now');
         INSERT INTO kb_categories VALUES('existing','workspace',NULL,'existing','existing',1,1,'now','now');"
    ).unwrap();
    db
}

fn category(db: &Connection, id: &str, scope: &str) {
    db.execute(
        "INSERT INTO kb_categories VALUES(?1,?2,NULL,?1,?1,1,1,'now','now')",
        (id, scope),
    )
    .unwrap();
}

#[test]
fn kb_quota_keeps_old_data_readable_and_rolls_back_all_effects() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    install(&tx).unwrap();
    tx.commit().unwrap();
    let old = status(&db, "workspace").unwrap();
    assert_eq!(old.limit_bytes, 100 * MIB);
    assert_eq!(status(&db, "another").unwrap().limit_bytes, 100 * MIB);
    assert_eq!(status(&db, "global").unwrap().limit_bytes, 500 * MIB);
    set_limit(&db, "workspace", old.estimated_bytes - 1).unwrap();

    let tx = begin(&mut db).unwrap();
    category(&tx, "global-ok-if-alone", "global");
    category(&tx, "workspace-too-large", "workspace");
    tx.execute(
        "INSERT INTO kb_ops VALUES('op','workspace','category.create','digest','{}','now')",
        [],
    )
    .unwrap();
    assert!(tx.commit().is_err());
    assert_eq!(
        status(&db, "workspace").unwrap().estimated_bytes,
        old.estimated_bytes
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM kb_categories", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM kb_ops", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );

    let tx = begin(&mut db).unwrap();
    category(&tx, "independent-global", "global");
    category(&tx, "independent-workspace", "another");
    tx.commit().unwrap();
    let tx = begin(&mut db).unwrap();
    tx.execute("DELETE FROM kb_categories WHERE id='existing'", [])
        .unwrap();
    tx.commit().unwrap();
    assert!(status(&db, "workspace").unwrap().estimated_bytes < old.estimated_bytes);
}

#[test]
fn kb_quota_tracks_utf8_updates_cascades_and_vacuum() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    install(&tx).unwrap();
    install(&tx).unwrap();
    tx.commit().unwrap();
    let before = status(&db, "workspace").unwrap();
    db.execute_batch(
        "INSERT INTO kb_items VALUES('item','workspace','existing','title','body','','','',0.1,'draft',1,'actor','now','now');
         INSERT INTO kb_item_related_labels VALUES('item','label','label');"
    ).unwrap();
    let with_item = status(&db, "workspace").unwrap();
    db.execute("UPDATE kb_items SET body='体' WHERE id='item'", [])
        .unwrap();
    // 3 UTF-8 bytes instead of 4; one table copy plus the five FTS proxy copies.
    assert_eq!(
        status(&db, "workspace").unwrap().estimated_bytes,
        with_item.estimated_bytes - 6
    );
    db.execute_batch("VACUUM; DELETE FROM kb_items WHERE id='item';")
        .unwrap();
    assert_eq!(status(&db, "workspace").unwrap(), before);
}

#[test]
fn kb_quota_applies_to_service_writes_and_allows_archive_and_delete() {
    use crate::kb::{KbLimits, KbService};
    use crate::storage::Storage;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&data).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    use std::os::unix::fs::PermissionsExt;
    for path in [&data, &workspace] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let store = Arc::new(Mutex::new(Storage::open(&data, &workspace).unwrap()));
    let service = KbService::new(store, &workspace, KbLimits::default(), vec![data]).unwrap();
    let call = |method, params| service.handle(method, params, "quota-test");
    let category = call(
        "kb.category.create",
        json!({"scope":"workspace","name":"cat"}),
    )
    .unwrap();
    let category_id = &category["category"]["id"];
    let item = call("kb.item.create", json!({"scope":"workspace","category_id":category_id,"title":"existing","body":"body","process":"p","structure":"s","relation_summary":"r","confidence":0.5,"status":"draft"})).unwrap();
    let id = &item["item"]["id"];
    let tag = call(
        "kb.tag.create",
        json!({"scope":"workspace","name":"existing-tag"}),
    )
    .unwrap();
    let before = service.storage_usage(KbScope::Workspace).unwrap();
    let summary = call("kb.observe.summary", json!({"scope":"workspace"})).unwrap();
    assert_eq!(summary["storage"], json!(before));
    service
        .set_storage_limit(KbScope::Workspace, before.estimated_bytes - 1)
        .unwrap();
    let rejected = call("kb.item.create", json!({"scope":"workspace","category_id":category_id,"title":"too large","body":"must roll back","process":"p","structure":"s","relation_summary":"r","confidence":0.5,"status":"draft"})).unwrap_err();
    assert_eq!(rejected.data.unwrap()["code"], "kb_storage_quota_exceeded");
    assert_eq!(
        service
            .storage_usage(KbScope::Workspace)
            .unwrap()
            .estimated_bytes,
        before.estimated_bytes
    );
    call(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    )
    .unwrap();
    call("kb.item.get", json!({"scope":"workspace","id":id})).unwrap();
    call(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true}),
    )
    .unwrap();
    call(
        "kb.item.archive",
        json!({"scope":"workspace","id":id,"expected_revision":1}),
    )
    .unwrap();
    call(
        "kb.tag.delete",
        json!({"scope":"workspace","id":tag["tag"]["id"],"expected_revision":1}),
    )
    .unwrap();
}

#[test]
fn kb_quota_nested_insert_trigger_charges_actual_row() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    install(&tx).unwrap();
    tx.commit().unwrap();
    db.execute_batch("CREATE TEMP TRIGGER fixture_rewrites_insert AFTER INSERT ON kb_items BEGIN
        UPDATE kb_items SET body='actual stored body' WHERE id=NEW.id; END;
        INSERT INTO kb_items VALUES('nested','workspace','existing','title','original','','','',0.1,'draft',1,'actor','now','now');
        DROP TRIGGER fixture_rewrites_insert;").unwrap();
    let nested_usage = status(&db, "workspace").unwrap();
    db.execute_batch("DELETE FROM kb_items WHERE id='nested';
        INSERT INTO kb_items VALUES('nested','workspace','existing','title','actual stored body','','','',0.1,'draft',1,'actor','now','now');").unwrap();
    assert_eq!(status(&db, "workspace").unwrap(), nested_usage);
}

#[test]
fn kb_quota_schema_validation_checks_definition_not_just_name() {
    let expected = expected_schema_objects().unwrap();
    assert!(
        expected
            .iter()
            .any(|object| object.1 == "kb_items_quota_insert")
    );
    let spoof = (
        "trigger".to_owned(),
        "kb_items_quota_insert".to_owned(),
        "kb_items".to_owned(),
        Some(
            "CREATE TRIGGER kb_items_quota_insert AFTER INSERT ON kb_items BEGIN SELECT 1; END"
                .to_owned(),
        ),
    );
    assert!(!expected.contains(&spoof));
}

#[test]
fn content_quota_ignores_bounded_ledger_rows() {
    let mut db = fixture();
    let tx = db.transaction().unwrap();
    install(&tx).unwrap();
    tx.commit().unwrap();
    let before = status(&db, "workspace").unwrap();
    assert_eq!(before.ledger_bytes, 0);

    // Ledger rows are still charged row by row for reporting, but they are not
    // content: they must never consume the content quota.
    let receipt = "x".repeat(64 * 1024);
    db.execute(
        "INSERT INTO kb_ops VALUES('ledger-op','workspace','category.create','digest',?1,'now')",
        [&receipt],
    )
    .unwrap();
    db.execute(
        "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
         VALUES('ledger-audit',NULL,'workspace',NULL,'item.create','actor','{}','digest','now')",
        [],
    )
    .unwrap();
    let with_ledger = status(&db, "workspace").unwrap();
    assert!(with_ledger.ledger_bytes > before.ledger_bytes);
    assert_eq!(
        with_ledger.estimated_bytes, before.estimated_bytes,
        "ledger rows must not change content usage"
    );
    let total: i64 = db
        .query_row(
            "SELECT bytes FROM kb_quota_totals WHERE scope_id='workspace'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        total,
        with_ledger.estimated_bytes + with_ledger.ledger_bytes,
        "the raw total keeps attributing both kinds of rows"
    );
    assert_eq!(status(&db, "another").unwrap().ledger_bytes, 0);

    // Content headroom is smaller than the already charged ledger: the charged
    // total is over the limit, yet a content write that fits still commits.
    let content_limit = with_ledger.estimated_bytes + 4096;
    set_limit(&db, "workspace", content_limit).unwrap();
    let tx = begin(&mut db).unwrap();
    category(&tx, "fits-beside-ledger", "workspace");
    tx.commit().unwrap();
    let after = status(&db, "workspace").unwrap();
    assert!(after.estimated_bytes > with_ledger.estimated_bytes);
    assert!(after.estimated_bytes <= content_limit);
    assert!(
        after.estimated_bytes + after.ledger_bytes > content_limit,
        "the ledger alone would have blocked this write"
    );

    // Content growth past the limit is still rejected as before.
    set_limit(&db, "workspace", after.estimated_bytes - 1).unwrap();
    let tx = begin(&mut db).unwrap();
    category(&tx, "too-large", "workspace");
    assert!(tx.commit().is_err());
    assert_eq!(
        status(&db, "workspace").unwrap().estimated_bytes,
        after.estimated_bytes
    );
}
