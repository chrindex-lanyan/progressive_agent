use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "backup retention")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    storage
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    drop(storage);
    (root, data, workspace, session)
}
fn backup(data: &Path, output: &Path, config: Option<&Path>) {
    let mut command = Command::new("python3");
    command
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(data)
        .arg("--output")
        .arg(output);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
fn inspect(data: &Path, session: Uuid, backup: &Path) -> Result<Value> {
    super::super::session_retention::run_with_backup(data, session, None, Some(backup))
}
fn write(path: &Path, bytes: &[u8]) {
    private_file(path).unwrap().write_all(bytes).unwrap();
}
fn manifest(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path.join(MANIFEST)).unwrap()).unwrap()
}
fn save_manifest(path: &Path, value: &Value) {
    fs::write(path.join(MANIFEST), serde_json::to_vec(value).unwrap()).unwrap();
}
#[test]
fn attachment_grant_backup_rejects_extra_table_trigger() {
    let (_root, data, _workspace, _session) = fixture();
    let db = Connection::open(data.join("storage.sqlite3")).unwrap();
    super::super::attachment_grants::verify_offline(&db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER extra_audit_probe AFTER DELETE ON ATTACHMENT_GRANTS BEGIN SELECT 1; END",
    )
    .unwrap();
    let error = super::super::attachment_grants::verify_offline(&db).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unexpected attachment grant trigger")
    );
}

#[test]
fn session_retention_backup_covers_all_business_state_without_releasing_history() {
    let (root, data, workspace, session) = fixture();
    let copy = root.path().join("backup");
    backup(&data, &copy, None);
    let bytes = fs::read(
        data.join("sessions")
            .join(session.to_string())
            .join("events.jsonl"),
    )
    .unwrap();
    let before = tree(&copy, false).unwrap();
    let report = inspect(&data, session, &copy).unwrap();
    assert_eq!(report["checks_passed"], true);
    assert_eq!(report["archive"], Value::Null);
    assert_eq!(report["backup"]["full_database_backup"], true);
    assert_eq!(report["backup"]["current_data_verified"], true);
    assert_eq!(report["business_state"]["teams"], 1);
    assert_eq!(report["deletion_authority"], false);
    assert_eq!(report["purge_available"], false);
    assert_eq!(inspect(&data, session, &copy).unwrap(), report);
    assert!(tree(&copy, false).unwrap() == before);
    assert!(!data.join("maintenance").exists());
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(fs::read(storage.journal_path(session)).unwrap(), bytes);
    assert_eq!(
        storage.session_metadata(session).unwrap().lifecycle,
        SessionLifecycle::Deleted
    );
}
#[test]
fn offline_backup_semantically_verifies_queued_document_attachments() {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "offline documents")
        .unwrap()
        .id;
    let raw = b"queued attachment original".to_vec();
    let documents = [LoadedDocument {
        upload_id: Uuid::new_v4(),
        format: DocumentFormat::Docx,
        sha256: crate::compaction::digest(&raw),
        bytes: Arc::new(raw),
    }];
    let prepared = store
        .prepare_loaded_attachment_input(session, Uuid::new_v4(), "queued", &[], &documents)
        .unwrap();
    store
        .persist_loaded_attachment_input(prepared, &[], &documents)
        .unwrap();
    store
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    drop(store);
    let copy = root.path().join("backup");
    backup(&data, &copy, None);
    let report = inspect(&data, session, &copy).unwrap();
    assert_eq!(report["backup"]["document_attachments_verified"], 1);
    assert_eq!(report["backup"]["full_database_backup"], true);
}

#[test]
fn session_retention_backup_compares_logical_wal_data_instead_of_sqlite_file_bytes() {
    let (root, data, _workspace, session) = fixture();
    let conn = Connection::open(data.join(DATABASE_NAME)).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; UPDATE workspaces SET revision=revision+1;").unwrap();
    assert!(data.join("storage.sqlite3-wal").metadata().unwrap().len() > 0);
    let copy = root.path().join("backup");
    backup(&data, &copy, None);
    assert_ne!(
        fs::read(data.join(DATABASE_NAME)).unwrap(),
        fs::read(copy.join(DATABASE_NAME)).unwrap()
    );
    assert_eq!(
        inspect(&data, session, &copy).unwrap()["checks_passed"],
        true
    );
}
#[test]
fn session_retention_backup_rejects_stale_or_resigned_different_database() {
    for change in ["source", "backup", "rowid", "sequence"] {
        let (root, data, _workspace, session) = fixture();
        let copy = root.path().join("backup");
        if change == "sequence" {
            let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
            db.execute_batch("CREATE TABLE retention_sequence(id INTEGER PRIMARY KEY AUTOINCREMENT); INSERT INTO retention_sequence DEFAULT VALUES; DELETE FROM retention_sequence;").unwrap();
        }
        backup(&data, &copy, None);
        let path = if change == "source" { &data } else { &copy };
        let conn = Connection::open(path.join(DATABASE_NAME)).unwrap();
        conn.execute_batch(if change == "rowid" {
            "UPDATE workspaces SET rowid=rowid+100"
        } else if change == "sequence" {
            "UPDATE sqlite_sequence SET seq=seq+100"
        } else {
            "UPDATE workspaces SET revision=revision+1"
        })
        .unwrap();
        drop(conn);
        if change != "source" {
            let mut m = manifest(&copy);
            let (hash, bytes) = digest_file(&copy.join(DATABASE_NAME), MAX_FILE_BYTES).unwrap();
            for entry in m["files"].as_array_mut().unwrap() {
                if entry["path"] == DATABASE_NAME {
                    entry["sha256"] = json!(hash);
                    entry["bytes"] = json!(bytes);
                }
            }
            m["sqlite"]["sha256"] = json!(hash);
            m["sqlite"]["bytes"] = json!(bytes);
            m["total_bytes"] = json!(
                m["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["bytes"].as_u64().unwrap())
                    .sum::<u64>()
            );
            save_manifest(&copy, &m);
        }
        assert!(
            inspect(&data, session, &copy)
                .unwrap_err()
                .to_string()
                .contains("logical")
        );
    }
}
#[test]
fn session_retention_backup_rejects_added_changed_and_removed_persisted_files() {
    for change in ["added", "changed", "removed"] {
        let (root, data, _workspace, session) = fixture();
        write(&data.join("workspace-settings.json"), b"{\"version\":1}");
        let copy = root.path().join("backup");
        backup(&data, &copy, None);
        match change {
            "added" => write(&data.join("additional.json"), b"{}"),
            "changed" => {
                fs::write(data.join("workspace-settings.json"), b"{\"version\":2}").unwrap()
            }
            _ => fs::remove_file(data.join("workspace-settings.json")).unwrap(),
        }
        assert!(inspect(&data, session, &copy).is_err(), "{change}");
    }
}
#[test]
fn session_retention_backup_rejects_manifest_tamper_and_unlisted_content() {
    for change in [
        "missing",
        "omitted",
        "hash",
        "path",
        "unknown",
        "duplicate",
        "extra_file",
        "extra_directory",
        "version",
        "limits",
    ] {
        let (root, data, _workspace, session) = fixture();
        let copy = root.path().join("backup");
        backup(&data, &copy, None);
        let mut m = manifest(&copy);
        match change {
            "missing" => {
                fs::remove_file(copy.join(m["files"][0]["path"].as_str().unwrap())).unwrap();
            }
            "omitted" => {
                let entry = m["files"].as_array_mut().unwrap().remove(0);
                fs::remove_file(copy.join(entry["path"].as_str().unwrap())).unwrap();
                m["excluded"] = json!([entry["path"]]);
                m["file_count"] = json!(m["files"].as_array().unwrap().len());
                m["total_bytes"] =
                    json!(m["total_bytes"].as_u64().unwrap() - entry["bytes"].as_u64().unwrap());
            }
            "hash" => m["files"][0]["sha256"] = json!("0".repeat(64)),
            "path" => m["files"][0]["path"] = json!("../escape"),
            "unknown" => m["trusted"] = json!(true),
            "duplicate" => {
                let first = m["files"][0].clone();
                m["files"].as_array_mut().unwrap().push(first);
            }
            "extra_file" => write(&copy.join("unlisted"), b"extra"),
            "extra_directory" => fs::create_dir(copy.join("unlisted")).unwrap(),
            "version" => m["user_version"] = json!(DATABASE_SCHEMA_VERSION + 1),
            _ => m["total_bytes"] = json!(MAX_BYTES + 1),
        }
        save_manifest(&copy, &m);
        assert!(inspect(&data, session, &copy).is_err(), "{change}");
    }
}
#[test]
fn session_retention_backup_rejects_links_special_files_overlap_and_oversized_manifest() {
    for change in [
        "symlink",
        "hardlink",
        "fifo",
        "oversized",
        "mode",
        "inside",
        "ancestor",
    ] {
        let (root, data, _workspace, session) = fixture();
        let copy = root.path().join("backup");
        backup(&data, &copy, None);
        let path = copy.join(MANIFEST);
        match change {
            "symlink" => {
                fs::rename(&path, root.path().join("real")).unwrap();
                symlink(root.path().join("real"), &path).unwrap();
            }
            "hardlink" => {
                fs::hard_link(&path, root.path().join("extra-link")).unwrap();
            }
            "fifo" => {
                fs::remove_file(&path).unwrap();
                assert!(
                    Command::new("mkfifo")
                        .arg(&path)
                        .status()
                        .unwrap()
                        .success()
                );
            }
            "oversized" => {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(MAX_MANIFEST + 1)
                    .unwrap();
            }
            "mode" => fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap(),
            "inside" => {
                fs::rename(&copy, data.join("backup")).unwrap();
                assert!(inspect(&data, session, &data.join("backup")).is_err());
                continue;
            }
            _ => {
                assert!(inspect(&data, session, root.path()).is_err());
                continue;
            }
        }
        assert!(inspect(&data, session, &copy).is_err(), "{change}");
    }
}
#[test]
fn session_retention_backup_matches_exclusions_optional_config_and_restored_provenance() {
    let (root, data, _workspace, session) = fixture();
    write(&data.join("manifest.json"), b"{\"old\":\"provenance\"}");
    write(&data.join("ingress-token"), b"old-secret");
    private_dir(&data.join("nested")).unwrap();
    write(&data.join("nested/manifest.json"), b"{\"persisted\":true}");
    let config = root.path().join("explicit.toml");
    write(&config, b"example=true\n");
    let copy = root.path().join("backup");
    backup(&data, &copy, Some(&config));
    fs::write(data.join("ingress-token"), b"new-secret").unwrap();
    fs::write(
        data.join("manifest.json"),
        b"{\"old\":\"changed provenance\"}",
    )
    .unwrap();
    let report = inspect(&data, session, &copy).unwrap();
    assert_eq!(report["checks_passed"], true);
    assert!(
        report["backup"]["excluded"]
            .as_array()
            .unwrap()
            .contains(&json!("manifest.json"))
    );
    assert!(
        report["backup"]["excluded"]
            .as_array()
            .unwrap()
            .contains(&json!("ingress-token"))
    );
    assert!(copy.join("nested/manifest.json").exists());
    fs::write(data.join("nested/manifest.json"), b"{\"persisted\":false}").unwrap();
    assert!(inspect(&data, session, &copy).is_err());
}
#[test]
fn session_retention_backup_does_not_override_execution_or_review_blockers() {
    let (root, data, workspace, session) = fixture();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    storage
        .set_control(session, ControlFlag::NeedsReview, true)
        .unwrap();
    drop(storage);
    let copy = root.path().join("backup");
    backup(&data, &copy, None);
    let report = inspect(&data, session, &copy).unwrap();
    assert_eq!(report["backup"]["current_data_verified"], true);
    assert_eq!(report["checks_passed"], false);
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("unresolved_effects_require_review"))
    );
}

#[test]
fn session_retention_backup_rejects_same_id_team_assignment_after_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "team rollback")
        .unwrap();
    let member = storage
        .create_member(session.id, "assignee", None, "")
        .unwrap();
    let mut save: crate::team::TaskSave =
        serde_json::from_value(json!({"subject":"synthetic task", "assignment_mode":"manual"}))
            .unwrap();
    let task = storage.save_task(session.id, &save, None).unwrap();
    let journal = storage.journal_path(session.id);
    drop(storage);
    let original_journal = fs::read(&journal).unwrap();
    let copy = root.path().join("backup");
    backup(&data, &copy, None);

    let mut storage = Storage::open(&data, &workspace).unwrap();
    // Check equivalence after opening the fixture writer, so a later mismatch
    // cannot be attributed to opening storage rather than the assignment.
    storage
        .db
        .execute_batch("BEGIN DEFERRED TRANSACTION")
        .unwrap();
    let baseline = verify(&storage, &copy).unwrap();
    assert_eq!(baseline["current_data_verified"], true);
    storage.db.execute_batch("COMMIT").unwrap();

    save.id = Some(task.id);
    save.status = Some("in_progress".into());
    save.owner_member_id = Some(member.id);
    let assigned = storage
        .save_task(session.id, &save, Some(task.revision))
        .unwrap();
    assert_eq!(assigned.id, task.id);
    assert_eq!(assigned.owner_member_id, Some(member.id));
    assert_eq!(assigned.revision, task.revision + 1);
    drop(storage);
    assert_eq!(fs::read(&journal).unwrap(), original_journal);

    let error = inspect(&data, session.id, &copy).unwrap_err();
    assert_eq!(
        error.to_string(),
        "backup database differs from current logical data"
    );

    let read_task = |db: &Connection| -> (String, Option<String>, u64) {
        db.query_row(
            "SELECT task.status, task.owner_member_id, task.revision
             FROM team_tasks task JOIN teams team ON team.id=task.team_id
             JOIN sessions session ON session.id=team.root_session_id
             WHERE session.workspace_id=?1 AND session.id=?2 AND team.id=?3 AND task.id=?4",
            params![
                session.workspace_id.to_string(),
                session.id.to_string(),
                task.team_id.to_string(),
                task.id.to_string()
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    };
    let archived = Connection::open_with_flags(
        copy.join(DATABASE_NAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        read_task(&archived),
        ("pending".into(), None, task.revision)
    );
    drop(archived);

    let current = retention::open_offline(&data).unwrap();
    current
        .db
        .execute_batch("BEGIN DEFERRED TRANSACTION")
        .unwrap();
    assert_eq!(
        read_task(&current.db),
        (
            "in_progress".into(),
            Some(member.id.to_string()),
            assigned.revision
        )
    );
    let artifact = verify_artifact(&current, &copy).unwrap();
    assert_eq!(artifact["manifest_sha256"], baseline["manifest_sha256"]);
    assert_eq!(artifact["database_sha256"], baseline["database_sha256"]);
    assert_eq!(artifact["current_data_verified"], false);
}
