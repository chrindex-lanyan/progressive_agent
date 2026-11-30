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

fn loaded_documents() -> Vec<crate::document_uploads::LoadedDocument> {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    [DocumentFormat::Docx, DocumentFormat::Pdf]
        .into_iter()
        .map(|format| {
            let bytes = format!("immutable test {}", format.as_str()).into_bytes();
            LoadedDocument {
                upload_id: Uuid::new_v4(),
                format,
                sha256: crate::compaction::digest(&bytes),
                bytes: Arc::new(bytes),
            }
        })
        .collect()
}

#[test]
fn document_upload_migrates_schema24_and_pages_stable_inputs_without_provider() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "documents")
        .unwrap()
        .id;
    let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    let old = store
        .enqueue_input(session, Uuid::new_v4(), "existing text")
        .unwrap();
    store
        .db
        .execute_batch(
            "DROP TRIGGER attachment_grants_session_inactive;
        DROP TRIGGER attachment_grants_session_retirement;
        DROP TRIGGER attachment_grants_workspace_inactive;
        DROP TABLE attachment_grants;
        DROP TRIGGER session_history_grants_session_retired;
        DROP TRIGGER session_history_grants_workspace_retired;
        DROP TABLE session_history_grants;
        DROP TABLE session_team_modes;
        DROP TABLE IF EXISTS team_task_claims;
        DROP INDEX IF EXISTS team_task_claims_team;
        DROP TABLE input_documents;
        DROP INDEX inputs_session_id_identity;
        PRAGMA user_version=24;",
        )
        .unwrap();
    assert!(store.list_inputs(session).unwrap()[0].documents.is_empty());
    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(store.schema_version(), DATABASE_SCHEMA_VERSION);
    let old_after = store.list_inputs(session).unwrap().remove(0);
    same(&old, &old_after);
    assert!(
        serde_json::to_value(old_after)
            .unwrap()
            .get("documents")
            .is_none()
    );

    let loaded = loaded_documents();
    let operation = Uuid::new_v4();
    let prepared = store
        .prepare_loaded_attachment_input(session, operation, "two documents", &[], &loaded)
        .unwrap();
    let saved = store
        .persist_loaded_attachment_input(prepared, &[], &loaded)
        .unwrap();
    let id = saved.documents[0].document_id;
    assert!(
        store
            .bind_consumed_input_document(session, id, &|| Ok(()))
            .is_err()
    );
    assert!(store.document_upload_was_used(loaded[0].upload_id).unwrap());
    let page = |store: &Storage, value: Value| {
        store.input_documents_page(serde_json::from_value(value).unwrap())
    };
    let first = page(&store, json!({"session_id":session,"limit":1})).unwrap();
    assert_eq!(
        first["items"][0],
        json!({"input_id":saved.id,"operation_id":operation,
        "consumed_by":null,"document":saved.documents[0]})
    );
    let cursor = first["next_cursor"].clone();
    assert!(page(&store, json!({"session_id":other,"cursor":cursor})).is_err());
    let later = loaded_documents();
    let prepared = store
        .prepare_loaded_attachment_input(session, Uuid::new_v4(), "later", &[], &later[..1])
        .unwrap();
    store
        .persist_loaded_attachment_input(prepared, &[], &later[..1])
        .unwrap();
    let last = page(&store, json!({"session_id":session,"cursor":cursor})).unwrap();
    assert_eq!(last["items"][0]["document"], json!(saved.documents[1]));
    assert_eq!(last["items"].as_array().unwrap().len(), 1);
    assert!(last["next_cursor"].is_null());
    store
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    let archived = page(&store, json!({"session_id":session})).unwrap();
    assert_eq!(archived["items"].as_array().unwrap().len(), 3);
    assert_eq!(
        store
            .read_requested_asset(&saved.documents[0].asset)
            .unwrap(),
        *loaded[0].bytes
    );
}

#[test]
fn consumed_document_requires_exact_main_snapshot_and_current_session() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "consume").unwrap().id;
    let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    let loaded = loaded_documents();
    let operation = Uuid::new_v4();
    let prepared = store
        .prepare_loaded_attachment_input(session, operation, "document text", &[], &loaded)
        .unwrap();
    let saved = store
        .persist_loaded_attachment_input(prepared, &[], &loaded)
        .unwrap();
    let id = saved.documents[0].document_id;
    let creator = Uuid::new_v4();
    let check = || Ok(());
    assert!(
        store
            .create_document_grant(session, other, id, creator, &check)
            .is_err()
    );
    let source_step = Uuid::new_v4();
    let mut source = draft(
        session,
        "user.message",
        json!({
            "input_id":saved.id,"operation_id":operation,"step_id":source_step,
            "origin":"user","rendering_version":1,"timezone":"UTC","created_at":saved.created_at,
            "original_content":saved.content,"documents":saved.documents,
        }),
    );
    source.event_id = saved.id;
    committed(&mut store, source);
    let wrong = committed(
        &mut store,
        draft(
            session,
            "request.snapshot",
            json!({
                "purpose":"approval","input_ids":[saved.id],"step_id":source_step,
            }),
        ),
    );
    assert!(
        store
            .consume_inputs(session, &[saved.id], wrong.event_id)
            .is_err()
    );
    assert!(store.list_inputs(session).unwrap()[0].consumed_by.is_none());
    let main = committed(
        &mut store,
        draft(
            session,
            "request.snapshot",
            json!({
                "purpose":"main","input_ids":[saved.id],"step_id":Uuid::new_v4(),
            }),
        ),
    );
    store
        .consume_inputs(session, &[saved.id], main.event_id)
        .unwrap();
    assert!(
        store
            .bind_consumed_input_document(other, id, &|| Ok(()))
            .is_err()
    );
    assert!(
        store
            .bind_consumed_input_document(session, loaded[0].upload_id, &|| Ok(()))
            .is_err()
    );
    let bound = store
        .bind_consumed_input_document(session, id, &|| Ok(()))
        .unwrap();
    assert_eq!(bound.consumed_by, main.event_id);
    assert_eq!(
        store.read_bound_input_document(&bound, &|| Ok(())).unwrap(),
        *loaded[0].bytes
    );
    let grant = store
        .create_document_grant(session, other, id, creator, &check)
        .unwrap();
    assert_eq!(
        store
            .create_document_grant(session, other, id, creator, &check)
            .unwrap(),
        grant
    );
    assert_eq!(
        store.list_document_grants(session).unwrap(),
        vec![grant.clone()]
    );
    assert_eq!(
        store.list_document_grants(other).unwrap(),
        vec![grant.clone()]
    );
    assert!(
        store
            .prepare_document_grant_read(session, grant.grant_id, &check)
            .is_err()
    );
    let prepared = store
        .prepare_document_grant_read(other, grant.grant_id, &check)
        .unwrap();
    assert_eq!(prepared.grant(), &grant);
    prepared
        .verify_source(&|asset| store.read_asset(asset))
        .unwrap();
    store.recheck_document_grant_read(&prepared).unwrap();
    assert!(
        store
            .check_input_document_asset_scope(other, &grant.reference)
            .is_err()
    );
    store
        .check_input_document_asset_scope(session, &grant.reference)
        .unwrap();
    assert!(!serde_json::to_string(&grant).unwrap().contains("upload"));
    assert!(store.revoke_document_grant(other, grant.grant_id).unwrap());
    assert!(store.recheck_document_grant_read(&prepared).is_err());
    assert!(
        store
            .prepare_document_grant_read(other, grant.grant_id, &check)
            .is_err()
    );
    let grant = store
        .create_document_grant(session, other, id, creator, &check)
        .unwrap();
    let prepared = store
        .prepare_document_grant_read(other, grant.grant_id, &check)
        .unwrap();
    store
        .apply_session_action(other, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    store
        .apply_session_action(other, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    assert!(
        store
            .prepare_document_grant_read(other, grant.grant_id, &check)
            .is_err()
    );
    assert!(store.recheck_document_grant_read(&prepared).is_err());
    assert!(store.list_document_grants(other).unwrap().is_empty());
    let cancelled = || Err(RpcError::new(crate::wire::NOT_READY, "test cancelled"));
    assert_eq!(
        store
            .read_bound_input_document(&bound, &cancelled)
            .unwrap_err()
            .message,
        "test cancelled"
    );
    store
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    assert!(store.read_bound_input_document(&bound, &|| Ok(())).is_err());
}

#[test]
fn attachment_batch_second_sql_failure_rolls_back_both_types_and_keeps_reused_asset() {
    use crate::images::{self, InputImageSource, LoadedImage};
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "atomic attachments")
        .unwrap()
        .id;
    let bytes = images::tests::png_bytes(2, 3, false);
    let reused = store.put_asset(&bytes).unwrap();
    let image = LoadedImage {
        source: InputImageSource::upload(Uuid::new_v4()),
        info: images::inspect(&bytes).unwrap(),
        bytes: Arc::new(bytes),
    };
    let documents = loaded_documents();
    store
        .db
        .execute_batch(
            "CREATE TRIGGER reject_second_input_document BEFORE INSERT ON input_documents
        WHEN NEW.ordinal=1 BEGIN SELECT RAISE(ABORT,'test forced second attachment failure'); END;",
        )
        .unwrap();
    let prepared = store
        .prepare_loaded_attachment_input(
            session,
            Uuid::new_v4(),
            "mixed",
            std::slice::from_ref(&image),
            &documents,
        )
        .unwrap();
    let result = store.persist_loaded_attachment_input(prepared, &[image], &documents);
    assert!(matches!(
        result,
        Err(AttachmentPersistError::DefiniteRejected(_))
    ));
    for table in ["inputs", "input_documents"] {
        let count: u64 = store
            .db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    assert!(store.asset_directory().join(reused.sha256).is_file());
    assert!(
        documents
            .iter()
            .all(|document| !store.asset_directory().join(&document.sha256).exists())
    );
}

#[test]
fn first_document_precommit_contract_refuses_an_active_run_before_any_asset() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "contract").unwrap().id;
    let run = Uuid::new_v4();
    store.create_run(session, run).unwrap();
    let error = store.check_first_document_contract(session).unwrap_err();
    assert_eq!(
        error.data.unwrap()["code"],
        "document_upload_submit_rejected"
    );
    assert!(store.list_inputs(session).unwrap().is_empty());
    assert!(!store.asset_directory().exists());
    store.update_run(run, "completed", 0, 0, None).unwrap();
    store.check_first_document_contract(session).unwrap();
}

#[test]
fn first_document_precommit_reads_the_frozen_protected_tool_registry() {
    use crate::providers::chat::{Profile, ProviderConfig};
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let plain = store
        .create_session(Uuid::new_v4(), "ordinary profile")
        .unwrap()
        .id;
    let protected = store
        .create_session(Uuid::new_v4(), "protected profile")
        .unwrap()
        .id;
    let tools = json!([{"type":"function","function":{"name":"document.inspect",
        "parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}]);
    let tool_registry = store
        .put_asset(&serde_json::to_vec(&tools).unwrap())
        .unwrap();
    for (session, reasoning_effort) in [(plain, None), (protected, Some("low".to_owned()))] {
        let config = ProviderConfig {
            profile: Profile::OpenAiResponses,
            reasoning_effort,
            ..Default::default()
        };
        committed(
            &mut store,
            draft(
                session,
                "request.snapshot",
                json!({
                    "purpose":"main","input_ids":[],"provider_config":config,"tool_registry_asset":tool_registry,
                }),
            ),
        );
    }
    store.check_first_document_contract(plain).unwrap();
    let error = store.check_first_document_contract(protected).unwrap_err();
    assert_eq!(
        error.data.unwrap()["code"],
        "document_upload_submit_rejected"
    );
    assert!(store.list_inputs(protected).unwrap().is_empty());
}

#[test]
fn preservation_requires_one_exact_document_consumer_and_recovers_null_gap() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "preserved documents")
        .unwrap()
        .id;
    let loaded = loaded_documents();
    let operation = Uuid::new_v4();
    let prepared = store
        .prepare_loaded_attachment_input(session, operation, "document text", &[], &loaded)
        .unwrap();
    let mut input = store
        .persist_loaded_attachment_input(prepared, &[], &loaded)
        .unwrap();
    let mut source = draft(
        session,
        "user.message",
        json!({
            "input_id":input.id,"operation_id":operation,"origin":"user","rendering_version":1,
            "timezone":"UTC","created_at":input.created_at,"original_content":input.content,
            "documents":input.documents,
        }),
    );
    source.event_id = input.id;
    let source = committed(&mut store, source);
    let snapshot = committed(
        &mut store,
        draft(
            session,
            "request.snapshot",
            json!({
                "purpose":"main","input_ids":[input.id],
            }),
        ),
    );
    let check = |input: &InputRecord, history: &[JournalEvent]| {
        super::super::input_documents::verify_history(
            session,
            std::slice::from_ref(input),
            history,
            &|asset| store.read_asset(asset),
            &mut |asset| store.read_asset(asset).map(|_| ()),
        )
    };
    check(&input, &[source.clone(), snapshot.clone()]).unwrap();
    input.consumed_by = Some(snapshot.event_id);
    check(&input, &[source.clone(), snapshot.clone()]).unwrap();
    let mut repeated = snapshot.clone();
    repeated.payload["input_ids"] = json!([input.id, input.id]);
    assert!(check(&input, &[source.clone(), repeated]).is_err());
    let mut other = snapshot.clone();
    other.event_id = Uuid::new_v4();
    other.seq = (snapshot.seq.parse::<u64>().unwrap() + 1).to_string();
    assert!(check(&input, &[source.clone(), snapshot.clone(), other]).is_err());
    input.consumed_by = None;
    assert!(check(&input, std::slice::from_ref(&snapshot)).is_err());
    let mut wrong_purpose = snapshot.clone();
    wrong_purpose.payload["purpose"] = json!("approval");
    assert!(check(&input, &[source.clone(), wrong_purpose]).is_err());
    let mut malformed = snapshot;
    malformed.payload["input_ids"] = json!([input.id, "not a UUID"]);
    assert!(check(&input, &[source, malformed]).is_err());
}
