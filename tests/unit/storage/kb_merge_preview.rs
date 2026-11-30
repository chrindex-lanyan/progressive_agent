use super::*;
use crate::kb::KbService;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

fn preview_fixture() -> (tempfile::TempDir, Arc<Mutex<Storage>>, KbService, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    for path in [&data, &workspace] {
        std::fs::create_dir(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let store = Arc::new(Mutex::new(Storage::open(&data, &workspace).unwrap()));
    let service =
        KbService::new(store.clone(), &workspace, KbLimits::default(), vec![data]).unwrap();
    let category = service
        .handle(
            "kb.category.create",
            json!({"name":"Preview"}),
            "preview-test",
        )
        .unwrap();
    let item = service
        .handle(
            "kb.item.create",
            json!({"category_id":category["category"]["id"],
        "title":"Source", "body":"before", "process":"steps", "structure":"parts",
        "relation_summary":"links", "status":"active"}),
            "preview-test",
        )
        .unwrap();
    let id = serde_json::from_value(item["item"]["id"].clone()).unwrap();
    (root, store, service, id)
}

struct ConcurrentWrite {
    writer: Connection,
    item: Uuid,
    fired: bool,
    error: Option<String>,
}

unsafe extern "C" fn change_before_capacity(
    context: *mut c_void,
    action: c_int,
    table: *const c_char,
    _column: *const c_char,
    _database: *const c_char,
    _trigger: *const c_char,
) -> c_int {
    // The fixture owns this boxed context until the authorizer is removed.
    let change = unsafe { &mut *context.cast::<ConcurrentWrite>() };
    if action == rusqlite::ffi::SQLITE_READ
        && !table.is_null()
        && !change.fired
        && unsafe { CStr::from_ptr(table) }.to_bytes() == b"kb_revisions"
    {
        change.fired = true;
        // A separate WAL connection commits after source collection and before
        // the final usage query. Without an explicit read transaction, preview
        // mixes the old source digest with this new capacity.
        if let Err(error) = change.writer.execute(
            "UPDATE kb_items SET body=?1,revision=revision+1 WHERE id=?2",
            params!["after".repeat(100), change.item.to_string()],
        ) {
            change.error = Some(error.to_string());
        }
    }
    rusqlite::ffi::SQLITE_OK
}

#[test]
fn merge_preview_capacity_and_source_use_one_snapshot_during_a_concurrent_commit() {
    let (root, shared, service, item) = preview_fixture();
    let before = service
        .handle("kb.merge.preview", json!({}), "preview-test")
        .unwrap();
    let mut change = Box::new(ConcurrentWrite {
        writer: Connection::open(root.path().join("data/storage.sqlite3")).unwrap(),
        item,
        fired: false,
        error: None,
    });
    let store = shared.lock().unwrap();
    assert!(store.db.is_autocommit());
    let installed = unsafe {
        rusqlite::ffi::sqlite3_set_authorizer(
            store.db.handle(),
            Some(change_before_capacity),
            (&mut *change as *mut ConcurrentWrite).cast(),
        )
    };
    assert_eq!(installed, rusqlite::ffi::SQLITE_OK);
    let result = store.kb_merge_preview(KbScope::Workspace, None, None, &KbLimits::default());
    let removed = unsafe {
        rusqlite::ffi::sqlite3_set_authorizer(store.db.handle(), None, std::ptr::null_mut())
    };
    assert_eq!(removed, rusqlite::ffi::SQLITE_OK);
    assert!(store.db.is_autocommit());
    assert!(
        change.fired,
        "fixture must commit between source and capacity reads"
    );
    assert_eq!(change.error, None);
    let during = result.unwrap();
    assert_eq!(during["source_digest"], before["source_digest"]);
    assert_eq!(during["capacity"], before["capacity"]);
    let after = store
        .kb_merge_preview(KbScope::Workspace, None, None, &KbLimits::default())
        .unwrap();
    assert_ne!(after["source_digest"], before["source_digest"]);
    assert_eq!(
        after["capacity"]["used_bytes"].as_u64().unwrap(),
        before["capacity"]["used_bytes"].as_u64().unwrap() + 494
    );
}

#[test]
fn merge_preview_errors_release_the_snapshot_and_leave_subsequent_writes_available() {
    let (_root, shared, service, item) = preview_fixture();
    let before = service
        .handle("kb.merge.preview", json!({}), "preview-test")
        .unwrap();
    {
        let store = shared.lock().unwrap();
        let result = store.kb_merge_preview(
            KbScope::Workspace,
            None,
            Some(&MergeUpdateOptions {
                source_item_ids: Some(vec![Uuid::new_v4()]),
                ..Default::default()
            }),
            &KbLimits::default(),
        );
        assert!(result.is_err());
        assert!(store.db.is_autocommit());
    }
    service
        .handle(
            "kb.item.update",
            json!({"id":item,"expected_revision":1,"body":"after"}),
            "preview-test",
        )
        .unwrap();
    let after = service
        .handle("kb.merge.preview", json!({}), "preview-test")
        .unwrap();
    assert_ne!(after["source_digest"], before["source_digest"]);
}
