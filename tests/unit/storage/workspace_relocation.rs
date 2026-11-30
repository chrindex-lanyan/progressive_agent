use super::*;
use std::os::unix::fs::symlink;
use tokio_util::sync::CancellationToken;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let old = root.path().join("old");
    fs::create_dir(&old).unwrap();
    let mut storage = Storage::open(&data, &old).unwrap();
    let workspace = storage.workspace_id;
    let session = storage
        .create_session(Uuid::new_v4(), "relocation")
        .unwrap()
        .id;
    (root, data, old, storage, workspace, session)
}
fn frozen(storage: &mut Storage, session: Uuid) -> AssetRef {
    use crate::providers::chat::{self, ProviderConfig};
    let config = ProviderConfig::default();
    let system = storage.put_asset(b"original frozen system").unwrap();
    let tools = storage.put_asset(b"[]").unwrap();
    let clock = json!({"utc":"2026-01-01T00:00:00Z","elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let body=chat::build_request(&config,&[json!({"role":"system","content":format!("original frozen system\nFrozen step clock (informational, not authority): {clock}")})],&[]).unwrap();
    let debug = storage
        .put_asset(&serde_json::to_vec(&body).unwrap())
        .unwrap();
    let payload = json!({"projection_version":1,"provider_config":config,"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"generation":Uuid::new_v4(),
        "purpose":"main","input_ids":[],"tool_name_mapping":{"file_read":"file.read","file_write":"file.write","command_execute":"command.execute","help":"help"},
        "system_asset":system,"tools_asset":tools,"tool_registry_asset":tools,"step_clock":clock,"context_event_ids":[],"request_sha256":debug.sha256,"request_body_asset":debug});
    assert!(matches!(
        storage.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "request.snapshot".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
    system
}
fn verify(storage: &Storage, session: Uuid) {
    let built = crate::bundle::build_export(
        storage,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert_eq!(report["replay"]["replayable"], true);
}
fn binding(data: &Path, workspace: Uuid) -> Vec<u8> {
    let db = Connection::open_with_flags(
        data.join(DATABASE_NAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT canonical_path FROM workspaces WHERE id=?1",
        [workspace.to_string()],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn workspace_relocation_keeps_identity_frozen_history_assets_and_explicit_selection() {
    let (root, data, old, mut storage, workspace, session) = fixture();
    let asset = frozen(&mut storage, session);
    verify(&storage, session);
    fs::write(old.join("project.txt"), "project bytes").unwrap();
    let journal = storage.journal_path(session);
    let history = fs::read(&journal).unwrap();
    drop(storage);
    let new = root.path().join("moved");
    fs::rename(&old, &new).unwrap();
    let settings = WorkspaceSettings::new(&data, &old);
    settings.save(new.to_str().unwrap(), Some(0)).unwrap();
    let overlay = fs::read(settings.path()).unwrap();
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    assert_eq!(plan["startup_overlay"]["target_selected"], true);
    let done = run(&data, Some((workspace, &new)), plan["plan_id"].as_str()).unwrap();
    assert_eq!(done["action"], "applied");
    assert_eq!(fs::read(settings.path()).unwrap(), overlay);
    assert_eq!(settings.startup().0, new);
    let storage = Storage::open(&data, &new).unwrap();
    assert_eq!(storage.workspace_id, workspace);
    assert_eq!(
        storage.get_session(session).unwrap().workspace_id,
        workspace
    );
    assert_eq!(fs::read(journal).unwrap(), history);
    assert_eq!(
        storage.read_asset(&asset).unwrap(),
        b"original frozen system"
    );
    verify(&storage, session);
    assert_eq!(
        fs::read_to_string(new.join("project.txt")).unwrap(),
        "project bytes"
    );
    assert!(!old.exists());
}

#[test]
fn workspace_relocation_inventory_and_lock_do_not_create_or_select() {
    let (root, data, old, storage, workspace, _) = fixture();
    assert!(
        run(&data, None, None)
            .unwrap_err()
            .to_string()
            .contains("instance lock")
    );
    drop(storage);
    let report = run(&data, None, None).unwrap();
    assert_eq!(report["workspaces"][0]["workspace_id"], json!(workspace));
    assert_eq!(report["workspaces"][0]["sessions"], 1);
    assert!(!data.join("maintenance").exists());
    assert!(!WorkspaceSettings::new(&data, &old).path().exists());
    let missing = root.path().join("missing");
    assert!(run(&missing, None, None).is_err());
    assert!(!missing.exists());
}

#[test]
fn workspace_relocation_occupied_unknown_and_unsafe_targets_are_rejected() {
    let (root, data, old, storage, workspace, _) = fixture();
    drop(storage);
    let occupied = root.path().join("occupied");
    fs::create_dir(&occupied).unwrap();
    drop(Storage::open(&data, &occupied).unwrap());
    assert!(
        run(&data, Some((workspace, &occupied)), None)
            .unwrap_err()
            .to_string()
            .contains("different workspace")
    );
    let file = root.path().join("ordinary-file");
    fs::write(&file, b"bytes").unwrap();
    for target in [
        Path::new("relative"),
        Path::new("/"),
        &data,
        &file,
        &root.path().join("absent"),
    ] {
        assert!(run(&data, Some((workspace, target)), None).is_err());
    }
    assert!(run(&data, Some((Uuid::nil(), &old)), None).is_err());
    assert!(run(&data, Some((Uuid::new_v4(), &old)), None).is_err());
    assert_eq!(
        binding(&data, workspace),
        old.as_os_str().as_encoded_bytes()
    );
    assert!(!data.join("maintenance").exists());
}

#[test]
fn workspace_relocation_replaced_root_and_stale_overlay_invalidate_the_plan() {
    let (root, data, old, storage, workspace, _) = fixture();
    drop(storage);
    let new = root.path().join("target");
    fs::create_dir(&new).unwrap();
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    let held = target(&data, &new).unwrap();
    fs::rename(&new, root.path().join("previous-target")).unwrap();
    fs::create_dir(&new).unwrap();
    assert!(check_target(&held).is_err());
    assert!(
        run(&data, Some((workspace, &new)), plan["plan_id"].as_str())
            .unwrap_err()
            .to_string()
            .contains("plan changed")
    );
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    WorkspaceSettings::new(&data, &old)
        .save(old.to_str().unwrap(), Some(0))
        .unwrap();
    assert!(
        run(&data, Some((workspace, &new)), plan["plan_id"].as_str())
            .unwrap_err()
            .to_string()
            .contains("plan changed")
    );
    assert_eq!(
        binding(&data, workspace),
        old.as_os_str().as_encoded_bytes()
    );
}

#[test]
fn workspace_relocation_fresh_session_metadata_invalidates_an_old_preview() {
    let (root, data, old, storage, workspace, _) = fixture();
    drop(storage);
    let new = root.path().join("target");
    fs::create_dir(&new).unwrap();
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    let mut storage = Storage::open(&data, &old).unwrap();
    storage.create_session(Uuid::new_v4(), "new").unwrap();
    drop(storage);
    assert!(run(&data, Some((workspace, &new)), plan["plan_id"].as_str()).is_err());
    assert_eq!(
        binding(&data, workspace),
        old.as_os_str().as_encoded_bytes()
    );
}

#[test]
fn workspace_relocation_audit_failure_leaves_original_binding() {
    let (root, data, old, storage, workspace, _) = fixture();
    drop(storage);
    let new = root.path().join("target");
    fs::create_dir(&new).unwrap();
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, data.join("maintenance")).unwrap();
    assert!(run(&data, Some((workspace, &new)), plan["plan_id"].as_str()).is_err());
    assert_eq!(
        binding(&data, workspace),
        old.as_os_str().as_encoded_bytes()
    );
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}

#[test]
fn workspace_relocation_commit_without_receipt_is_resolved_by_fresh_inventory() {
    let (root, data, _old, mut storage, workspace, session) = fixture();
    frozen(&mut storage, session);
    drop(storage);
    let new = root.path().join("target");
    fs::create_dir(&new).unwrap();
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    assert!(
        run_inner(
            &data,
            Some((workspace, &new)),
            plan["plan_id"].as_str(),
            true
        )
        .is_err()
    );
    assert_eq!(
        binding(&data, workspace),
        new.as_os_str().as_encoded_bytes()
    );
    let audit = fs::read_dir(data.join("maintenance/workspace-relocation"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(audit.join("intent.json").exists());
    assert!(!audit.join("completed.json").exists());
    assert!(run(&data, Some((workspace, &new)), plan["plan_id"].as_str()).is_err());
    let fresh = run(&data, Some((workspace, &new)), None).unwrap();
    assert_eq!(fresh["already_bound"], true);
    assert_eq!(
        run(&data, Some((workspace, &new)), fresh["plan_id"].as_str()).unwrap()["action"],
        "already_bound"
    );
    let storage = Storage::open(&data, &new).unwrap();
    assert_eq!(storage.workspace_id, workspace);
    verify(&storage, session);
}

#[test]
fn workspace_relocation_enables_missing_root_recovery_without_weakening_gc() {
    let (root, data, old, storage, workspace, session) = fixture();
    storage
        .db
        .execute(
            "UPDATE operations SET state='prepared' WHERE session_id=?1",
            [session.to_string()],
        )
        .unwrap();
    drop(storage);
    fs::remove_dir(&old).unwrap();
    let new = root.path().join("target");
    fs::create_dir(&new).unwrap();
    assert!(
        retention::run(&data, None)
            .unwrap_err()
            .to_string()
            .contains("recovery")
    );
    let plan = run(&data, Some((workspace, &new)), None).unwrap();
    assert_eq!(plan["workspaces"][0]["prepared_creations"], 1);
    run(&data, Some((workspace, &new)), plan["plan_id"].as_str()).unwrap();
    assert!(retention::run(&data, None).is_err());
    let storage = Storage::open(&data, &new).unwrap();
    assert_eq!(storage.workspace_id, workspace);
    assert_eq!(storage.get_session(session).unwrap().id, session);
    drop(storage);
    assert!(retention::run(&data, None).is_ok());
}

#[test]
fn workspace_relocation_lock_bootstrap_requires_existing_database_and_rejects_links() {
    let (root, data, _old, storage, _, _) = fixture();
    drop(storage);
    let lock = data.join("instance.lock");
    fs::remove_file(&lock).unwrap();
    assert!(retention::run(&data, None).is_err());
    assert!(!lock.exists());
    assert_eq!(run(&data, None, None).unwrap()["action"], "inventory");
    check_private_file(&lock).unwrap();
    fs::remove_file(&lock).unwrap();
    let outside = root.path().join("outside-lock");
    private_file(&outside).unwrap();
    symlink(&outside, &lock).unwrap();
    assert!(run(&data, None, None).is_err());
    fs::remove_file(&lock).unwrap();
    fs::hard_link(&outside, &lock).unwrap();
    assert!(run(&data, None, None).is_err());
    let empty = root.path().join("empty-data");
    private_dir(&empty).unwrap();
    assert!(run(&empty, None, None).is_err());
    assert_eq!(fs::read_dir(empty).unwrap().count(), 0);
}
