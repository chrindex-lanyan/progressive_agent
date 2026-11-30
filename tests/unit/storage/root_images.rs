use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn normalized() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[40, 80, 120]).unwrap();
        writer.finish().unwrap();
    }
    bytes
}
fn sealed() -> (RootImageRecord, BoundRootImage, Vec<u8>) {
    let (mut record, mut history) = crate::root_images::tests::fixture();
    let png = normalized();
    record.width = 1;
    record.height = 1;
    record.normalized_sha256 = crate::compaction::digest(&png);
    record.normalized_bytes = png.len() as u64;
    history[6].payload["root_image"] = json!(record);
    let result = record.result();
    history[6].payload["message"]["content"] = json!(
        json!({
            "status":"completed","effect":"read","result":result,"artifacts":[]
        })
        .to_string()
    );
    let encoded = serde_json::to_vec(&result).unwrap();
    history[5].payload["result_bytes"] = json!(encoded.len());
    history[5].payload["result_sha256"] = json!(crate::compaction::digest(&encoded));
    let binding = crate::root_images::verify_root_image_bindings(
        record.workspace_id,
        record.session_id,
        &history,
        &crate::root_images::tests::read_test_asset,
    )
    .unwrap()
    .into_values()
    .next()
    .unwrap();
    (record, binding, png)
}
#[test]
fn private_image_io_is_call_specific_no_overwrite_and_outside_generic_assets() {
    let temporary = tempfile::tempdir().unwrap();
    fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let (record, bound, png) = sealed();
    linux::put(temporary.path(), bound.private_ref(), &png, &|| Ok(())).unwrap();
    assert_eq!(
        Storage::read_private_root_image_at(temporary.path(), &bound, &|| Ok(())).unwrap(),
        png
    );
    assert!(
        linux::put(temporary.path(), bound.private_ref(), b"different", &|| Ok(
            ()
        ))
        .is_err()
    );
    assert_eq!(
        Storage::read_private_root_image_at(temporary.path(), &bound, &|| Ok(())).unwrap(),
        png
    );
    assert!(!temporary.path().join("assets").exists());
    assert!(
        temporary
            .path()
            .join(record.private_ref().unwrap().relative_path())
            .is_file()
    );
}
#[test]
fn private_image_io_rejects_symlinks_hardlinks_bytes_and_cancel_before_open() {
    let temporary = tempfile::tempdir().unwrap();
    fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let (_, bound, png) = sealed();
    linux::put(temporary.path(), bound.private_ref(), &png, &|| Ok(())).unwrap();
    let path = temporary.path().join(bound.private_ref().relative_path());
    let alias = temporary.path().join("alias");
    fs::hard_link(&path, &alias).unwrap();
    assert!(Storage::read_private_root_image_at(temporary.path(), &bound, &|| Ok(())).is_err());
    fs::remove_file(&alias).unwrap();
    let target = temporary.path().join("target");
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    assert!(Storage::read_private_root_image_at(temporary.path(), &bound, &|| Ok(())).is_err());
    fs::remove_file(&path).unwrap();
    fs::rename(&target, &path).unwrap();
    let mut corrupt = png;
    corrupt.push(0);
    fs::write(&path, corrupt).unwrap();
    assert!(Storage::read_private_root_image_at(temporary.path(), &bound, &|| Ok(())).is_err());
    let error = Storage::read_private_root_image_at(
        Path::new("/nonexistent/private-image"),
        &bound,
        &|| Err(RpcError::new(CONFLICT, "cancel before IO")),
    )
    .unwrap_err();
    assert_eq!(error.message, "cancel before IO");
}
#[test]
fn private_image_orphan_gc_and_schema26_fence_keep_namespaces_distinct() {
    let temporary = tempfile::tempdir().unwrap();
    let data = temporary.path().join("data");
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "private orphan")
        .unwrap()
        .id;
    let (mut record, _, png) = sealed();
    record.workspace_id = store.workspace_id;
    record.session_id = session;
    let mut digest = Sha256::new();
    digest.update(b"progressive-agent/workspace-root/v1\0");
    digest.update(store.workspace_id.as_bytes());
    digest.update(record.root.root_path.as_bytes());
    record.root.root_id = Uuid::from_bytes(digest.finalize()[..16].try_into().unwrap());
    store
        .put_private_root_image(&record, &png, &|| Ok(()))
        .unwrap();
    let ordinary = store.put_asset(&png).unwrap();
    assert_eq!(store.read_asset(&ordinary).unwrap(), png);
    let report = retention::inspect_snapshot(&mut store).unwrap();
    assert_eq!(report["private_root_images"].as_array().unwrap().len(), 1);
    assert_eq!(report["private_root_images"][0]["retained_by"], json!([]));
    let plan = report["plan_id"].as_str().unwrap().to_owned();
    drop(store);
    let swept = retention::run(&data, Some(&plan)).unwrap();
    assert_eq!(swept["removed_private_root_images"], 1);
    assert!(
        !data
            .join(record.private_ref().unwrap().relative_path())
            .exists()
    );
    // Reopen from the schema preceding the private-image format fence. Compare
    // definitions, not the order later migrations registered their objects.
    let db = Connection::open(data.join("storage.sqlite3")).unwrap();
    let schema = |db: &Connection| -> String {
        db.query_row(
            "SELECT group_concat(sql,';') FROM (
                 SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name
             )",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let before = schema(&db);
    legacy_schema::demote_schema_to(&db, 25, "PRAGMA user_version=25;").unwrap();
    drop(db);
    let reopened = Storage::open(&data, &workspace).unwrap();
    assert_eq!(reopened.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(before, schema(&reopened.db));
}

#[test]
fn private_gc_rechecks_the_named_inode_after_reading_before_unlink() {
    let temporary = tempfile::tempdir().unwrap();
    let data = temporary.path().join("data");
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "orphan swap")
        .unwrap()
        .id;
    let (mut record, _, png) = sealed();
    record.workspace_id = store.workspace_id;
    record.session_id = session;
    let mut digest = Sha256::new();
    digest.update(b"progressive-agent/workspace-root/v1\0");
    digest.update(store.workspace_id.as_bytes());
    digest.update(record.root.root_path.as_bytes());
    record.root.root_id = Uuid::from_bytes(digest.finalize()[..16].try_into().unwrap());
    store
        .put_private_root_image(&record, &png, &|| Ok(()))
        .unwrap();
    let report = retention::inspect_snapshot(&mut store).unwrap();
    let plan = report["plan_id"].as_str().unwrap().to_owned();
    let target = data.join(record.private_ref().unwrap().relative_path());
    let old = temporary.path().join("original-private-file");
    let switched = target.clone();
    let replacement = png.clone();
    drop(store);
    let result = retention::test_before_private_remove(
        &data,
        move || {
            fs::rename(&switched, &old).unwrap();
            fs::write(&switched, replacement).unwrap();
            fs::set_permissions(&switched, fs::Permissions::from_mode(0o600)).unwrap();
        },
        || retention::run(&data, Some(&plan)),
    );
    assert!(result.is_err());
    assert_eq!(fs::read(target).unwrap(), png);
}
