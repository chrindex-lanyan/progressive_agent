use super::*;

fn legacy() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE workspaces (
             id TEXT PRIMARY KEY NOT NULL, canonical_path BLOB UNIQUE NOT NULL,
             lifecycle TEXT NOT NULL DEFAULT 'active' CHECK(lifecycle IN ('active','archived')),
             revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>0));
         CREATE TABLE sessions (id TEXT PRIMARY KEY,workspace_id TEXT NOT NULL REFERENCES workspaces(id),title TEXT);
         CREATE TABLE workspace_actions (operation_id TEXT PRIMARY KEY,workspace_id TEXT NOT NULL REFERENCES workspaces(id),result_json TEXT);
         INSERT INTO workspaces VALUES ('11111111-1111-4111-8111-111111111111',x'2f6f6c64','archived',7);
         INSERT INTO sessions VALUES ('session','11111111-1111-4111-8111-111111111111','original');
         INSERT INTO workspace_actions VALUES ('archive','11111111-1111-4111-8111-111111111111','receipt');
         PRAGMA user_version=21;"
    ).unwrap();
    db
}

#[test]
fn fixed_worker_identity_is_used_on_creation_and_cannot_replace_a_saved_id() {
    let mut db = legacy();
    migrate(&mut db).unwrap();
    let old: Uuid = "11111111-1111-4111-8111-111111111111".parse().unwrap();
    let assigned = Uuid::new_v4();
    assert!(resolve(&mut db, b"/old", Some(assigned)).is_err());
    assert_eq!(resolve(&mut db, b"/old", Some(old)).unwrap(), old);
    assert!(resolve(&mut db, b"/new", Some(assigned)).is_err());
    // A freshly provisioned store can bind exactly the requested UUID under
    // the same transaction that creates its path binding.
    db.execute_batch("DELETE FROM workspace_actions; DELETE FROM sessions; DELETE FROM workspace_bindings; DELETE FROM workspaces;").unwrap();
    assert_eq!(resolve(&mut db, b"/new", Some(assigned)).unwrap(), assigned);
    assert_eq!(resolve(&mut db, b"/new", Some(assigned)).unwrap(), assigned);
}

#[test]
fn workspace_identity_v21_migration_preserves_children_archive_and_selection() {
    let mut db = legacy();
    migrate(&mut db).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap(),
        22
    );
    let row: (String, u64) = db
        .query_row("SELECT lifecycle,revision FROM workspaces", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(row, ("archived".into(), 7));
    assert_eq!(
        db.query_row("SELECT result_json FROM workspace_actions", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "receipt"
    );
    assert!(
        db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query([])
            .unwrap()
            .next()
            .unwrap()
            .is_none()
    );
    let old = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
    assert_eq!(resolve(&mut db, b"/old", None).unwrap(), old);
    db.execute(
        "INSERT INTO workspaces(id,canonical_path) VALUES (?1,?2)",
        params![Uuid::new_v4().to_string(), b"/old"],
    )
    .unwrap();
    assert!(
        db.execute(
            "UPDATE workspaces SET lifecycle='active' WHERE id=?1",
            [old.to_string()]
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE workspace_bindings SET canonical_path=x'2f626164'",
            []
        )
        .is_err()
    );
    assert_eq!(resolve(&mut db, b"/old", None).unwrap(), old);
}

#[test]
fn workspace_identity_failed_migration_rolls_back_schema_and_reenables_foreign_keys() {
    let mut db = legacy();
    let before: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='workspaces'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM workspaces; PRAGMA foreign_keys=ON;")
        .unwrap();
    assert!(
        migrate(&mut db)
            .unwrap_err()
            .to_string()
            .contains("foreign key")
    );
    assert_eq!(
        db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, u32>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap(),
        21
    );
    assert_eq!(
        db.query_row(
            "SELECT sql FROM sqlite_schema WHERE name='workspaces'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        before
    );
    assert_eq!(db.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('workspace_bindings','workspaces_v22','workspaces_one_active_path')",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(
        db.query_row("SELECT title FROM sessions", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "original"
    );
}

#[test]
fn workspace_identity_unknown_schema_objects_are_never_silently_dropped() {
    for ddl in [
        "CREATE INDEX custom_workspace_index ON workspaces(revision)",
        "CREATE TRIGGER custom_workspace_trigger AFTER UPDATE ON workspaces BEGIN SELECT 1; END",
        "ALTER TABLE workspaces ADD COLUMN custom_workspace_column TEXT",
    ] {
        let mut db = legacy();
        db.execute_batch(ddl).unwrap();
        assert!(
            migrate(&mut db)
                .unwrap_err()
                .to_string()
                .contains("unknown")
        );
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            21
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, u32>(0))
                .unwrap(),
            1
        );
    }
}

#[test]
fn workspace_identity_missing_or_corrupt_selection_never_creates_another_identity() {
    let mut db = legacy();
    migrate(&mut db).unwrap();
    db.execute("DELETE FROM workspace_bindings", []).unwrap();
    assert!(
        resolve(&mut db, b"/old", None)
            .unwrap_err()
            .to_string()
            .contains("selection is missing")
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM workspaces", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    let new = resolve(&mut db, b"/new", None).unwrap();
    assert_eq!(resolve(&mut db, b"/new", None).unwrap(), new);
    db.execute_batch("PRAGMA foreign_keys=OFF; UPDATE workspace_bindings SET workspace_id='11111111-1111-4111-8111-111111111111'; PRAGMA foreign_keys=ON;").unwrap();
    assert!(
        resolve(&mut db, b"/new", None)
            .unwrap_err()
            .to_string()
            .contains("does not match")
    );
}
