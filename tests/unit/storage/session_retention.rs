use super::*;
use crate::bundle::{ExportOptions, RedactionMode};
use std::os::unix::fs::symlink;
use tokio_util::sync::CancellationToken;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "retirement record")
        .unwrap()
        .id;
    (root, data, workspace, storage, session)
}
fn delete(storage: &mut Storage, session: Uuid) {
    storage
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
}
fn write_archive(storage: &Storage, session: Uuid, path: &Path, mode: RedactionMode) -> Vec<u8> {
    let built = crate::bundle::build_export(
        storage,
        session,
        ExportOptions { redaction: mode },
        &CancellationToken::new(),
    )
    .unwrap();
    let mut file = private_file(path).unwrap();
    file.write_all(&built.bytes).unwrap();
    file.sync_all().unwrap();
    built.bytes
}
fn note(storage: &mut Storage, session: Uuid) {
    assert!(matches!(
        storage.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"action":"retention_fixture","note":"new durable fact"})
        }),
        AppendOutcome::Committed(_)
    ));
}
fn freeze(storage: &mut Storage, session: Uuid) {
    use crate::providers::chat::{self, ProviderConfig};
    let config = ProviderConfig::default();
    let system = storage.put_asset(b"retirement frozen system").unwrap();
    let tools = storage.put_asset(b"[]").unwrap();
    let clock = json!({"utc":"2026-01-01T00:00:00Z","elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let body=chat::build_request(&config,&[json!({"role":"system","content":format!("retirement frozen system\nFrozen step clock (informational, not authority): {clock}")})],&[]).unwrap();
    let debug = storage
        .put_asset(&serde_json::to_vec(&body).unwrap())
        .unwrap();
    assert!(matches!(storage.append(EventDraft{event_id:Uuid::new_v4(),session_id:session,kind:"request.snapshot".into(),
        created_at:now_timestamp(),payload:json!({"projection_version":1,"provider_config":config,"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),
        "generation":Uuid::new_v4(),"purpose":"main","input_ids":[],"tool_name_mapping":{"file_read":"file.read","file_write":"file.write","command_execute":"command.execute","help":"help"},
        "system_asset":system,"tools_asset":tools,"tool_registry_asset":tools,"step_clock":clock,"context_event_ids":[],"request_sha256":debug.sha256,"request_body_asset":debug})}),AppendOutcome::Committed(_)));
}

#[test]
fn session_retention_preflight_current_full_record_is_read_only_and_never_authorizes_purge() {
    let (root, data, workspace, mut storage, session) = fixture();
    freeze(&mut storage, session);
    delete(&mut storage, session);
    let archive = root.path().join("record.zip");
    let bytes = write_archive(&storage, session, &archive, RedactionMode::Full);
    let journal = fs::read(storage.journal_path(session)).unwrap();
    drop(storage);
    let first = run(&data, session, Some(&archive)).unwrap();
    assert_eq!(first["checks_passed"], true);
    assert_eq!(first["archive"]["full_record_verified"], true);
    assert_eq!(
        first["archive"]["archive_sha256"],
        format!("{:x}", Sha256::digest(&bytes))
    );
    assert_eq!(first["source_mutated"], false);
    assert_eq!(first["purge_available"], false);
    assert_eq!(first["deletion_authority"], false);
    assert!(!first["assets"].as_array().unwrap().is_empty());
    assert_eq!(run(&data, session, Some(&archive)).unwrap(), first);
    assert!(!data.join("maintenance").exists());
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.session_metadata(session).unwrap().lifecycle,
        SessionLifecycle::Deleted
    );
    assert_eq!(fs::read(storage.journal_path(session)).unwrap(), journal);
    assert_eq!(fs::read(archive).unwrap(), bytes);
}

#[test]
fn session_retention_preflight_missing_archive_and_live_session_report_blockers() {
    let (_root, data, _workspace, storage, session) = fixture();
    drop(storage);
    let report = run(&data, session, None).unwrap();
    assert_eq!(report["checks_passed"], false);
    assert!(report["archive"].is_null());
    let blockers = report["blockers"].as_array().unwrap();
    assert!(blockers.contains(&json!("preservation_evidence_required")));
    assert!(blockers.contains(&json!("session_not_deleted")));
    assert!(blockers.contains(&json!("session_not_stopped")));
    assert!(!data.join("maintenance").exists());
}

#[test]
fn session_retention_preflight_rejects_stale_state_even_when_journal_cutoff_is_unchanged() {
    for event_change in [false, true] {
        let (root, data, _workspace, mut storage, session) = fixture();
        delete(&mut storage, session);
        let archive = root.path().join("record.zip");
        write_archive(&storage, session, &archive, RedactionMode::Full);
        if event_change {
            note(&mut storage, session);
        } else {
            storage
                .set_control(session, ControlFlag::BudgetExhausted, true)
                .unwrap();
        }
        drop(storage);
        assert!(run(&data, session, Some(&archive)).is_err());
        assert!(!data.join("maintenance").exists());
    }
}

#[test]
fn session_retention_preflight_rejects_wrong_session_redacted_and_corrupt_archives() {
    let (root, data, _workspace, mut storage, session) = fixture();
    let other = storage
        .create_session(Uuid::new_v4(), "another")
        .unwrap()
        .id;
    delete(&mut storage, session);
    let wrong = root.path().join("wrong.zip");
    write_archive(&storage, other, &wrong, RedactionMode::Full);
    let redacted = root.path().join("metadata.zip");
    write_archive(&storage, session, &redacted, RedactionMode::MetadataOnly);
    let broken = root.path().join("broken.zip");
    let mut bytes = write_archive(&storage, session, &broken, RedactionMode::Full);
    bytes[0] ^= 255;
    fs::write(&broken, bytes).unwrap();
    drop(storage);
    for path in [wrong, redacted, broken] {
        assert!(run(&data, session, Some(&path)).is_err());
    }
    assert!(!data.join("maintenance").exists());
}

#[test]
fn session_retention_preflight_requires_complete_mandatory_archive_dependencies() {
    let (root, data, _workspace, mut storage, session) = fixture();
    freeze(&mut storage, session);
    delete(&mut storage, session);
    let archive = root.path().join("incomplete.zip");
    let bytes = write_archive(&storage, session, &archive, RedactionMode::Full);
    drop(storage);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let manifest: Value = serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
    let required = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["required"] == true && e["name"].as_str().unwrap().starts_with("assets/"))
        .unwrap()["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut removed = false;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).unwrap();
        if file.name() == required {
            removed = true;
            continue;
        }
        writer
            .start_file(
                file.name(),
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        std::io::copy(&mut file, &mut writer).unwrap();
    }
    assert!(removed);
    fs::write(&archive, writer.finish().unwrap().into_inner()).unwrap();
    assert!(run(&data, session, Some(&archive)).is_err());
}

#[test]
fn session_retention_preflight_rejects_inside_linked_and_oversized_archive_files() {
    let (root, data, _workspace, mut storage, session) = fixture();
    delete(&mut storage, session);
    let archive = root.path().join("record.zip");
    let bytes = write_archive(&storage, session, &archive, RedactionMode::Full);
    drop(storage);
    let link = root.path().join("linked.zip");
    symlink(&archive, &link).unwrap();
    assert!(run(&data, session, Some(&link)).is_err());
    fs::remove_file(&link).unwrap();
    fs::hard_link(&archive, &link).unwrap();
    assert!(run(&data, session, Some(&link)).is_err());
    fs::remove_file(&link).unwrap();
    let inside = data.join("saved-record.zip");
    private_file(&inside).unwrap().write_all(&bytes).unwrap();
    assert!(
        run(&data, session, Some(&inside))
            .unwrap_err()
            .to_string()
            .contains("outside")
    );
    fs::remove_file(&inside).unwrap();
    let large = root.path().join("large.zip");
    private_file(&large)
        .unwrap()
        .set_len(crate::bundle::MAX_BUNDLE_BYTES as u64 + 1)
        .unwrap();
    assert!(
        run(&data, session, Some(&large))
            .unwrap_err()
            .to_string()
            .contains("limit")
    );
}

#[test]
fn session_retention_preflight_requires_lock_recovery_and_known_identity() {
    let (root, data, _workspace, storage, session) = fixture();
    assert!(
        run(&data, session, None)
            .unwrap_err()
            .to_string()
            .contains("instance lock")
    );
    drop(storage);
    assert!(run(&data, Uuid::nil(), None).is_err());
    assert!(run(&data, Uuid::new_v4(), None).is_err());
    let missing = root.path().join("missing");
    assert!(run(&missing, session, None).is_err());
    assert!(!missing.exists());
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    db.execute("UPDATE operations SET state='prepared'", [])
        .unwrap();
    drop(db);
    assert!(
        run(&data, session, None)
            .unwrap_err()
            .to_string()
            .contains("recovery")
    );
}

#[test]
fn session_retention_preflight_flags_team_business_and_unresolved_effects_outside_archive() {
    let (root, data, _workspace, mut storage, session) = fixture();
    storage.ensure_team(session).unwrap();
    storage
        .set_control(session, ControlFlag::NeedsReview, true)
        .unwrap();
    delete(&mut storage, session);
    let archive = root.path().join("record.zip");
    write_archive(&storage, session, &archive, RedactionMode::Full);
    drop(storage);
    let report = run(&data, session, Some(&archive)).unwrap();
    assert_eq!(report["archive"]["full_record_verified"], true);
    assert_eq!(report["checks_passed"], false);
    assert_eq!(report["business_state"]["teams"], 1);
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("additional_business_state_outside_record_archive"))
    );
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("unresolved_effects_require_review"))
    );
}
