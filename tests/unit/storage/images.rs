use super::*;
use crate::images::{ImageSource, InputImage};

fn image(store: &mut Storage) -> InputImage {
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    InputImage {
        source: ImageSource {
            path: "images/original.png".into(),
        }
        .into(),
        asset: store.put_asset(&bytes).unwrap(),
        media_type: "image/png".into(),
        width: 2,
        height: 3,
    }
}

#[test]
fn disk_usage_counts_inline_and_external_tool_artifacts_once_before_runtime_assets() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "usage").unwrap().id;
    let original = image(&mut store);
    store
        .enqueue_input_with_images(session, Uuid::new_v4(), "describe", vec![original.clone()])
        .unwrap();
    let foreground = store.put_asset(&vec![b'x'; 32 * 1024]).unwrap();
    let external = store.put_asset(b"external output").unwrap();
    let background = store.put_asset(b"background output").unwrap();
    let unrelated = store.put_asset(b"not a tool artifact").unwrap();
    let message = |assets: &[&AssetRef]| {
        let entries: Vec<_> = assets
            .iter()
            .map(|a| json!({"asset":a,"media_type":"text/plain"}))
            .collect();
        let content = json!({
            "status":"completed", "effect":"read", "artifacts":entries,
            "result":{"artifacts":[{"asset":unrelated}]}
        });
        json!({"role":"tool","content":content.to_string()})
    };
    let inline = message(&[&foreground, &original.asset]);
    let stored = message(&[&external, &original.asset]);
    let envelope = store.put_asset(stored.to_string().as_bytes()).unwrap();
    for (kind, payload) in [
        ("request.snapshot", json!({"prompt_asset":external})),
        (
            "tool.result",
            json!({"status":"completed","effect":"read","message":inline}),
        ),
        (
            "tool.result",
            json!({"status":"completed","effect":"read","message_asset":envelope}),
        ),
        (
            "job.finished",
            json!({"result":{"artifacts":[{"asset":background},{"asset":original.asset}]}}),
        ),
    ] {
        committed(&mut store, draft(session, kind, payload));
    }
    let usage = store
        .prepare_disk_usage(session)
        .unwrap()
        .measure(|| false)
        .unwrap();
    let referenced = original.asset.bytes + foreground.bytes + external.bytes + background.bytes;
    assert_eq!(usage["referenced_asset_count"], 4);
    assert_eq!(usage["referenced_asset_bytes"], referenced);
    assert_eq!(usage["runtime_asset_count"], 1);
    assert_eq!(usage["runtime_asset_bytes"], envelope.bytes);
    assert_eq!(
        usage["estimated_bytes"],
        usage["journal_bytes"].as_u64().unwrap() + referenced + envelope.bytes
    );
}

#[test]
fn disk_usage_reports_interrupted_scan_and_counts_previews_above_display_limit() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "large tool preview")
        .unwrap()
        .id;
    let original = store.put_asset(&vec![b'a'; 2 * 1024 * 1024]).unwrap();
    let content = json!({
        "status":"completed", "effect":"read",
        "result":{"preview":"a".repeat(1024 * 1024)},
        "artifacts":[{"asset":original,"media_type":"text/plain; charset=utf-8"}]
    });
    let message = json!({"role":"tool","content":content.to_string()});
    let envelope = store.put_asset(message.to_string().as_bytes()).unwrap();
    let event = committed(
        &mut store,
        draft(
            session,
            "tool.result",
            json!({
                "status":"completed","effect":"read","message_asset":envelope
            }),
        ),
    );
    assert_eq!(
        transcript_artifacts("file.read", &event, &message)["items"],
        json!([])
    );

    // Stop after session.created, before the journal's only tool result.
    let mut checks = 0;
    let partial = store
        .prepare_disk_usage(session)
        .unwrap()
        .measure(|| {
            checks += 1;
            checks > 1
        })
        .unwrap();
    let scanned = partial["scanned_journal_bytes"].as_u64().unwrap();
    assert!(scanned > 0 && scanned < partial["journal_bytes"].as_u64().unwrap());
    assert_eq!(partial["referenced_asset_count"], 0);
    assert_eq!(partial["referenced_assets_complete"], false);
    assert_eq!(partial["runtime_assets_complete"], false);

    let full = store
        .prepare_disk_usage(session)
        .unwrap()
        .measure(|| false)
        .unwrap();
    assert_eq!(full["referenced_assets_complete"], true);
    assert_eq!(full["runtime_assets_complete"], true);
    assert_eq!(full["referenced_asset_count"], 1);
    assert_eq!(full["referenced_asset_bytes"], original.bytes);
    assert_eq!(full["runtime_asset_bytes"], envelope.bytes);
}

#[test]
fn image_input_migration_old_inputs_idempotence_and_reopen_preserve_original_asset() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "images").unwrap().id;
    let plain = store
        .enqueue_input(session, Uuid::new_v4(), "existing text")
        .unwrap();
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("images")
            .is_none()
    );
    super::legacy_schema::demote_schema_to(&store.db, 23, "ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=23;")
        .unwrap();
    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(store.schema_version(), DATABASE_SCHEMA_VERSION);
    assert!(store.list_inputs(session).unwrap()[0].images.is_empty());
    let original = image(&mut store);
    let operation = Uuid::new_v4();
    let record = store
        .enqueue_input_with_images(session, operation, "describe", vec![original.clone()])
        .unwrap();
    let retry = store
        .existing_image_input(
            session,
            operation,
            "describe",
            std::slice::from_ref(&original.source),
        )
        .unwrap()
        .unwrap();
    assert_eq!(retry.id, record.id);
    let mut changed = original.clone();
    changed.width = 4;
    assert!(
        store
            .enqueue_input_with_images(session, operation, "describe", vec![changed])
            .is_err()
    );
    assert!(store.enqueue_input(session, operation, "describe").is_err());
    assert!(
        store
            .existing_image_input(
                session,
                operation,
                "changed",
                std::slice::from_ref(&original.source)
            )
            .is_err()
    );
    let second = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    assert!(
        store
            .existing_image_input(
                second,
                operation,
                "describe",
                std::slice::from_ref(&original.source)
            )
            .is_err()
    );
    drop(store);
    let store = Storage::open(&data, &workspace).unwrap();
    let inputs = store.list_inputs(session).unwrap();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].images == vec![original.clone()]);
    assert_eq!(
        store.read_asset(&original.asset).unwrap(),
        crate::images::tests::png_bytes(2, 3, false)
    );
    assert!(!format!("{:?}", inputs[1]).contains("original.png"));
}

#[test]
fn image_input_rejects_invalid_persisted_metadata_origin_and_missing_original() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "image validation")
        .unwrap()
        .id;
    let original = image(&mut store);
    let mut missing = original.clone();
    let oversized = (0..4)
        .map(|index| {
            let mut value = original.clone();
            value.source = ImageSource {
                path: format!("{}{index}", "\"".repeat(4095)),
            }
            .into();
            value
        })
        .collect();
    let error = store
        .enqueue_input_with_images(session, Uuid::new_v4(), "large metadata", oversized)
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(!store.is_poisoned());
    missing.asset.sha256 = "a".repeat(64);
    assert!(
        store
            .enqueue_input_with_images(session, Uuid::new_v4(), "missing", vec![missing])
            .is_err()
    );
    let record = store
        .enqueue_input_with_images(session, Uuid::new_v4(), "image", vec![original.clone()])
        .unwrap();
    for value in [
        json!([{"url":"https://example.invalid/image.png"}]),
        json!([{
        "source":{"path":"../outside.png"},"asset":original.asset,"media_type":"image/png","width":2,"height":3}]),
    ] {
        store
            .db
            .execute(
                "UPDATE inputs SET images_json=?1 WHERE id=?2",
                params![value.to_string(), record.id.to_string()],
            )
            .unwrap();
        assert!(store.list_inputs(session).is_err());
    }
    store
        .db
        .execute(
            "UPDATE inputs SET images_json=?1,origin='operator_verification' WHERE id=?2",
            params![json!([original]).to_string(), record.id.to_string()],
        )
        .unwrap();
    assert!(store.list_inputs(session).is_err());
}

#[test]
fn image_upload_input_definite_insert_failure_reclaims_only_new_assets() {
    use crate::images::{self, InputImageSource, LoadedImage};

    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "upload rollback")
        .unwrap()
        .id;
    let operation = Uuid::new_v4();
    store
        .enqueue_input(session, operation, "existing input")
        .unwrap();
    let reused = images::tests::png_bytes(2, 3, false);
    let fresh = images::tests::png_bytes(3, 2, false);
    let reused_asset = store.put_asset(&reused).unwrap();
    let fresh_asset = images::reference(&fresh);
    let loaded = [reused, fresh]
        .into_iter()
        .map(|bytes| LoadedImage {
            source: InputImageSource::upload(Uuid::new_v4()),
            info: images::inspect(&bytes).unwrap(),
            bytes: Arc::new(bytes),
        })
        .collect::<Vec<_>>();
    // Bypass runtime preflight to force a definite SQLite failure.
    let prepared = store
        .prepare_loaded_image_input(session, operation, "duplicate", &loaded)
        .unwrap();
    assert!(store.persist_loaded_image_input(prepared, &loaded).is_err());
    assert!(store.asset_directory().join(reused_asset.sha256).exists());
    assert!(!store.asset_directory().join(fresh_asset.sha256).exists());
}
