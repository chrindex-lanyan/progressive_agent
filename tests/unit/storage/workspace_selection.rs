use super::*;
use crate::kb::{KbLimits, KbScope};
use crate::workspace_settings::WorkspaceSettings;
use std::os::unix::fs::symlink;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let path = root.path().join("workspace");
    fs::create_dir(&path).unwrap();
    let mut storage = Storage::open(&data, &path).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "original")
        .unwrap()
        .id;
    (root, data, path, storage, session)
}
fn lifecycle(storage: &mut Storage, archived: bool) -> std::result::Result<Value, RpcError> {
    let args = WorkspaceActionArgs {
        workspace_id: storage.workspace_id,
        operation_id: Uuid::new_v4(),
        expected_revision: storage.workspace_info()?["revision"].as_u64().unwrap(),
        confirm: true,
    };
    let changed = storage.change_workspace(args, archived, "operator")?;
    if let Some(guard) = changed.guard {
        guard.finish()?;
    }
    Ok(changed.response)
}
fn apply(data: &Path, action: WorkspaceIdentityAction<'_>) -> Value {
    let preview = run(data, Some(action), None).unwrap();
    run(data, Some(action), preview["plan_id"].as_str()).unwrap()
}
fn create(data: &Path, path: &Path) -> Uuid {
    serde_json::from_value(apply(data, WorkspaceIdentityAction::New(path))["workspace_id"].clone())
        .unwrap()
}

#[test]
fn workspace_identity_new_keeps_old_history_assets_kb_and_project_separate() {
    let (_root, data, path, mut storage, session) = fixture();
    let old = storage.workspace_id;
    storage.kb_ensure_scope(KbScope::Workspace).unwrap();
    storage
        .kb_create_category(
            KbScope::Workspace,
            None,
            "Original",
            "operator",
            &KbLimits::default(),
            None,
        )
        .unwrap();
    let asset = storage.put_asset(b"original asset").unwrap();
    assert!(matches!(
        storage.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"action":"identity_fixture","asset":asset})
        }),
        AppendOutcome::Committed(_)
    ));
    fs::write(path.join("keep.txt"), b"project bytes").unwrap();
    let journal = fs::read(storage.journal_path(session)).unwrap();
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let settings = WorkspaceSettings::new(&data, &path);
    settings.save(path.to_str().unwrap(), Some(0)).unwrap();
    let overlay = fs::read(settings.path()).unwrap();
    let preview = run(&data, Some(WorkspaceIdentityAction::New(&path)), None).unwrap();
    assert_eq!(preview["workspace_id"], Value::Null);
    assert_eq!(
        run(&data, None, None).unwrap()["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!data.join("maintenance").exists());
    let report = run(
        &data,
        Some(WorkspaceIdentityAction::New(&path)),
        preview["plan_id"].as_str(),
    )
    .unwrap();
    let fresh: Uuid = serde_json::from_value(report["workspace_id"].clone()).unwrap();
    assert_ne!(fresh, old);
    let mut storage = Storage::open(&data, &path).unwrap();
    assert_eq!(storage.workspace_id, fresh);
    assert!(storage.list_all_sessions().unwrap().is_empty());
    assert!(storage.get_session(session).is_err());
    assert!(storage.read_asset(&asset).is_err());
    storage.kb_ensure_scope(KbScope::Workspace).unwrap();
    assert!(
        storage
            .kb_list_categories(KbScope::Workspace)
            .unwrap()
            .is_empty()
    );
    drop(storage);
    let gc = retention::run(&data, None).unwrap();
    retention::run(&data, gc["plan_id"].as_str()).unwrap();
    apply(&data, WorkspaceIdentityAction::Select(old));
    let storage = Storage::open(&data, &path).unwrap();
    assert_eq!(storage.workspace_id, old);
    assert!(!storage.workspace_gate.is_active());
    assert_eq!(storage.get_session(session).unwrap().title, "original");
    assert_eq!(fs::read(storage.journal_path(session)).unwrap(), journal);
    assert_eq!(storage.read_asset(&asset).unwrap(), b"original asset");
    assert_eq!(
        storage
            .kb_list_categories(KbScope::Workspace)
            .unwrap()
            .len(),
        1
    );
    let export = crate::bundle::build_export(
        &storage,
        session,
        Default::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&export.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(fs::read(path.join("keep.txt")).unwrap(), b"project bytes");
    assert_eq!(fs::read(settings.path()).unwrap(), overlay);
}

#[test]
fn workspace_identity_restore_conflict_preserves_archive_until_other_identity_is_archived() {
    let (_root, data, path, mut storage, session) = fixture();
    let old = storage.workspace_id;
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let fresh = create(&data, &path);
    apply(&data, WorkspaceIdentityAction::Select(old));
    let mut storage = Storage::open(&data, &path).unwrap();
    let before = storage.workspace_info().unwrap();
    let error = lifecycle(&mut storage, false).unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert!(error.message.contains("another active identity"));
    assert_eq!(storage.workspace_info().unwrap(), before);
    assert!(storage.create_session(Uuid::new_v4(), "blocked").is_err());
    drop(storage);
    apply(&data, WorkspaceIdentityAction::Select(fresh));
    let mut storage = Storage::open(&data, &path).unwrap();
    assert_eq!(storage.workspace_id, fresh);
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    apply(&data, WorkspaceIdentityAction::Select(old));
    let mut storage = Storage::open(&data, &path).unwrap();
    lifecycle(&mut storage, false).unwrap();
    assert!(storage.workspace_gate.is_active());
    assert!(storage.controls(session).unwrap().user_stopped);
    assert_eq!(
        storage.workspace_list(Some("active")).unwrap()["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        storage.workspace_list(Some("archived")).unwrap()["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn workspace_identity_selection_round_trip_invalidates_old_confirmation() {
    let (_root, data, path, mut storage, _) = fixture();
    let old = storage.workspace_id;
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let fresh = create(&data, &path);
    apply(&data, WorkspaceIdentityAction::Select(old));
    let preview = run(&data, Some(WorkspaceIdentityAction::Select(fresh)), None).unwrap();
    apply(&data, WorkspaceIdentityAction::Select(fresh));
    apply(&data, WorkspaceIdentityAction::Select(old));
    assert!(
        run(
            &data,
            Some(WorkspaceIdentityAction::Select(fresh)),
            preview["plan_id"].as_str()
        )
        .unwrap_err()
        .to_string()
        .contains("plan changed")
    );
    let report = apply(&data, WorkspaceIdentityAction::Select(old));
    assert_eq!(report["action"], "already_selected");
    let storage = Storage::open(&data, &path).unwrap();
    assert_eq!(storage.workspace_id, old);
    assert!(!storage.workspace_gate.is_active());
}

#[test]
fn workspace_identity_replaced_root_and_overlay_invalidate_preview_without_new_rows() {
    let (root, data, path, mut storage, _) = fixture();
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let action = WorkspaceIdentityAction::New(&path);
    let preview = run(&data, Some(action), None).unwrap();
    fs::rename(&path, root.path().join("old-directory")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(
        run(&data, Some(action), preview["plan_id"].as_str())
            .unwrap_err()
            .to_string()
            .contains("plan changed")
    );
    let preview = run(&data, Some(action), None).unwrap();
    WorkspaceSettings::new(&data, &path)
        .save(path.to_str().unwrap(), Some(0))
        .unwrap();
    assert!(
        run(&data, Some(action), preview["plan_id"].as_str())
            .unwrap_err()
            .to_string()
            .contains("plan changed")
    );
    assert_eq!(
        run(&data, None, None).unwrap()["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!data.join("maintenance").exists());
}

#[test]
fn workspace_identity_locks_active_paths_invalid_actions_and_old_schema_fail_closed() {
    let (root, data, path, storage, _) = fixture();
    assert!(
        run(&data, None, None)
            .unwrap_err()
            .to_string()
            .contains("instance lock")
    );
    drop(storage);
    assert!(
        run(&data, Some(WorkspaceIdentityAction::New(&path)), None)
            .unwrap_err()
            .to_string()
            .contains("active workspace")
    );
    for action in [
        WorkspaceIdentityAction::Select(Uuid::nil()),
        WorkspaceIdentityAction::Select(Uuid::new_v4()),
        WorkspaceIdentityAction::New(Path::new("relative")),
    ] {
        assert!(run(&data, Some(action), None).is_err());
    }
    assert!(run(&data, None, Some(&"0".repeat(64))).is_err());
    let absent = root.path().join("absent-data");
    assert!(run(&absent, None, None).is_err());
    assert!(!absent.exists());
    assert!(!data.join("maintenance").exists());
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    db.pragma_update(None, "user_version", 21).unwrap();
    drop(db);
    assert!(
        run(&data, None, None)
            .unwrap_err()
            .to_string()
            .contains("require schema 22")
    );
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap(),
        21
    );
}

#[test]
fn workspace_identity_audit_or_transaction_failure_never_publishes_new_binding() {
    let (root, data, path, mut storage, _) = fixture();
    let old = storage.workspace_id;
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let action = WorkspaceIdentityAction::New(&path);
    let preview = run(&data, Some(action), None).unwrap();
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, data.join("maintenance")).unwrap();
    assert!(run(&data, Some(action), preview["plan_id"].as_str()).is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(data.join("maintenance")).unwrap();
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    db.execute_batch("CREATE TRIGGER fail_selection BEFORE UPDATE ON workspace_bindings BEGIN SELECT RAISE(ABORT,'injected selection failure'); END;").unwrap();
    drop(db);
    assert!(run(&data, Some(action), preview["plan_id"].as_str()).is_err());
    let report = run(&data, None, None).unwrap();
    assert_eq!(report["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(report["bindings"][0]["workspace_id"], json!(old));
}

#[test]
fn workspace_identity_commit_without_completion_is_resolved_without_duplicate_identity() {
    let (_root, data, path, mut storage, _) = fixture();
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let action = WorkspaceIdentityAction::New(&path);
    let preview = run(&data, Some(action), None).unwrap();
    assert!(
        run_inner(&data, Some(action), preview["plan_id"].as_str(), true)
            .unwrap_err()
            .to_string()
            .contains("after workspace identity commit")
    );
    let report = run(&data, None, None).unwrap();
    assert_eq!(report["workspaces"].as_array().unwrap().len(), 2);
    let selected = report["bindings"][0]["workspace_id"].clone();
    let audit = fs::read_dir(data.join("maintenance/workspace-identities"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let intent: Value =
        serde_json::from_slice(&fs::read(audit.join("intent.json")).unwrap()).unwrap();
    assert_eq!(intent["workspace_id"], selected);
    assert!(!audit.join("completed.json").exists());
    assert!(run(&data, Some(action), preview["plan_id"].as_str()).is_err());
    let storage = Storage::open(&data, &path).unwrap();
    assert_eq!(json!(storage.workspace_id), selected);
    assert!(storage.list_all_sessions().unwrap().is_empty());
}

#[test]
fn workspace_identity_relocation_of_unselected_archive_preserves_other_path_selection() {
    let (root, data, path, mut storage, session) = fixture();
    let old = storage.workspace_id;
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let fresh = create(&data, &path);
    let relocated = root.path().join("old-project");
    fs::create_dir(&relocated).unwrap();
    let preview = workspace_relocation::run(&data, Some((old, &relocated)), None).unwrap();
    workspace_relocation::run(&data, Some((old, &relocated)), preview["plan_id"].as_str()).unwrap();
    let storage = Storage::open(&data, &path).unwrap();
    assert_eq!(storage.workspace_id, fresh);
    assert!(storage.get_session(session).is_err());
    drop(storage);
    let storage = Storage::open(&data, &relocated).unwrap();
    assert_eq!(storage.workspace_id, old);
    assert!(!storage.workspace_gate.is_active());
    assert_eq!(storage.get_session(session).unwrap().id, session);
    drop(storage);
    assert!(retention::run(&data, None).is_ok());
}

#[test]
fn workspace_identity_inventory_and_selection_revision_limits_prevent_partial_changes() {
    let (_root, data, path, mut storage, _) = fixture();
    let old = storage.workspace_id;
    lifecycle(&mut storage, true).unwrap();
    drop(storage);
    let fresh = create(&data, &path);
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    db.execute(
        "UPDATE workspace_bindings SET revision=9223372036854775807",
        [],
    )
    .unwrap();
    drop(db);
    assert!(
        run(&data, Some(WorkspaceIdentityAction::Select(old)), None)
            .unwrap_err()
            .to_string()
            .contains("revision exhausted")
    );
    assert_eq!(
        apply(&data, WorkspaceIdentityAction::Select(fresh))["action"],
        "already_selected"
    );
    let mut db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    let tx = db.transaction().unwrap();
    for i in 0..9999 {
        tx.execute(
            "INSERT INTO workspaces(id,canonical_path,lifecycle) VALUES (?1,?2,'archived')",
            params![
                Uuid::new_v4().to_string(),
                format!("/unselected/{i}").as_bytes()
            ],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);
    assert!(
        run(&data, None, None)
            .unwrap_err()
            .to_string()
            .contains("inventory exceeds bound")
    );
}
