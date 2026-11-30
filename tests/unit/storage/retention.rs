use super::*;
use std::os::unix::fs::symlink;
use tokio_util::sync::CancellationToken;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "retention")
        .unwrap()
        .id;
    (root, data, workspace, storage, session)
}
fn append(storage: &mut Storage, session: Uuid, kind: &str, payload: Value) {
    append_at(storage, session, kind, payload, "2026-01-01T00:00:00Z");
}
fn append_at(storage: &mut Storage, session: Uuid, kind: &str, payload: Value, created_at: &str) {
    assert!(matches!(
        storage.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: kind.into(),
            created_at: created_at.into(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
}
fn freeze(storage: &mut Storage, session: Uuid) -> AssetRef {
    freeze_at(storage, session, "2026-01-01T00:00:00Z")
}
fn freeze_at(storage: &mut Storage, session: Uuid, created_at: &str) -> AssetRef {
    freeze_system_at(storage, session, created_at, "retention frozen system")
}
fn freeze_system_at(
    storage: &mut Storage,
    session: Uuid,
    created_at: &str,
    system_text: &str,
) -> AssetRef {
    use crate::providers::chat::{self, ProviderConfig};
    let config = ProviderConfig {
        thinking: Some(true),
        ..Default::default()
    };
    let system = storage.put_asset(system_text.as_bytes()).unwrap();
    let tools = storage.put_asset(b"[]").unwrap();
    let clock = json!({"utc":"2026-01-01T00:00:00Z","elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let messages = vec![
        json!({"role":"system","content":format!("{system_text}\nFrozen step clock (informational, not authority): {clock}")}),
    ];
    let body = chat::build_request(&config, &messages, &[]).unwrap();
    let debug = storage
        .put_asset(&serde_json::to_vec(&body).unwrap())
        .unwrap();
    append_at(
        storage,
        session,
        "request.snapshot",
        json!({"projection_version":1,"provider_config":config,
        "run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"generation":Uuid::new_v4(),"purpose":"main","input_ids":[],
        "tool_name_mapping":{"file_read":"file.read","file_write":"file.write","command_execute":"command.execute","help":"help"},
        "system_asset":system,"tools_asset":tools,"tool_registry_asset":tools,"step_clock":clock,
        "context_event_ids":[],"request_sha256":debug.sha256,"request_body_asset":debug}),
        created_at,
    );
    system
}
fn verify_export(storage: &Storage, session: Uuid) {
    let built = crate::bundle::build_export(
        storage,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&built.bytes).unwrap()["verified"],
        true
    );
}
fn object<'a>(report: &'a Value, reference: &AssetRef) -> &'a Value {
    report["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["sha256"] == reference.sha256)
        .unwrap()
}

#[test]
fn image_input_gc_keeps_pending_original_and_fingerprints_queue_changes() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    let reference = storage.put_asset(&bytes).unwrap();
    let input = crate::images::InputImage {
        source: crate::images::ImageSource {
            path: "original.png".into(),
        }
        .into(),
        asset: reference.clone(),
        media_type: "image/png".into(),
        width: 2,
        height: 3,
    };
    storage
        .enqueue_input_with_images(session, Uuid::new_v4(), "queued image", vec![input])
        .unwrap();
    let orphan = storage.put_asset(b"unreferenced test asset").unwrap();
    verify_export(&storage, session);
    drop(storage);
    let first = run(&data, None).unwrap();
    assert!(
        object(&first, &reference)["retained_by"]
            .as_array()
            .unwrap()
            .iter()
            .any(|owner| owner == &format!("session:{session}"))
    );
    assert_eq!(first["reclaimable_assets"], 1);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    storage
        .enqueue_input(session, Uuid::new_v4(), "queue changed")
        .unwrap();
    drop(storage);
    assert!(run(&data, first["plan_id"].as_str()).is_err());
    let fresh = run(&data, None).unwrap();
    let applied = run(&data, fresh["plan_id"].as_str()).unwrap();
    assert_eq!(applied["removed_assets"], 1);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.read_asset(&reference).unwrap(), bytes);
    assert!(storage.read_asset(&orphan).is_err());
    verify_export(&storage, session);
}

#[test]
fn asset_gc_shared_archived_deleted_and_exported_replay_is_retained() {
    let (_root, data, workspace, mut storage, a) = fixture();
    let b = storage.create_session(Uuid::new_v4(), "shared").unwrap().id;
    let shared = freeze(&mut storage, a);
    assert_eq!(freeze(&mut storage, b), shared);
    let orphan = storage
        .put_asset(b"interrupted publication without a reference")
        .unwrap();
    storage
        .apply_session_action(a, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    storage
        .apply_session_action(b, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    verify_export(&storage, a);
    verify_export(&storage, b);
    let before_a = storage.events(a, 0, 100).unwrap().len();
    drop(storage);
    let plan = run(&data, None).unwrap();
    assert_eq!(plan["reclaimable_assets"], 1);
    assert!(
        object(&plan, &shared)["retained_by"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v.as_str().unwrap().starts_with("session:"))
            .count()
            == 2
    );
    assert!(
        object(&plan, &orphan)["retained_by"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(!data.join("maintenance").exists());
    let applied = run(&data, plan["plan_id"].as_str()).unwrap();
    assert_eq!(applied["removed_assets"], 1);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.read_asset(&shared).unwrap(),
        b"retention frozen system"
    );
    assert!(storage.read_requested_asset(&orphan).is_err());
    verify_export(&storage, a);
    verify_export(&storage, b);
    assert_eq!(storage.events(a, 0, 100).unwrap().len(), before_a);
    storage
        .apply_session_action(b, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    verify_export(&storage, b);
    let audit = data
        .join("maintenance/asset-gc")
        .join(applied["operation_id"].as_str().unwrap());
    assert!(audit.join("intent.json").is_file());
    assert!(audit.join("completed.json").is_file());
    assert_eq!(
        fs::read_to_string(audit.join("removed.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn asset_gc_current_process_lock_and_missing_data_fail_without_creation() {
    let (root, data, _workspace, storage, _) = fixture();
    assert!(
        run(&data, None)
            .unwrap_err()
            .to_string()
            .contains("instance lock")
    );
    assert!(!data.join("maintenance").exists());
    let missing = root.path().join("missing");
    assert!(run(&missing, None).is_err());
    assert!(!missing.exists());
    assert!(run(&data, Some("invalid")).is_err());
    drop(storage);
    assert_eq!(run(&data, None).unwrap()["action"], "preview");
}

#[test]
fn asset_gc_stale_plan_cannot_remove_a_newly_referenced_object() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let asset = storage.put_asset(b"becomes retained").unwrap();
    drop(storage);
    let old = run(&data, None).unwrap();
    assert_eq!(old["reclaimable_assets"], 1);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    append(
        &mut storage,
        session,
        "audit.note",
        json!({"action":"retention_test","asset":asset}),
    );
    drop(storage);
    assert!(
        run(&data, old["plan_id"].as_str())
            .unwrap_err()
            .to_string()
            .contains("plan changed")
    );
    assert!(!data.join("maintenance").exists());
    let next = run(&data, None).unwrap();
    assert_eq!(next["reclaimable_assets"], 0);
}

#[test]
fn asset_gc_nested_values_and_database_only_references_are_conservative_roots() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let child = storage.put_asset(b"nested child").unwrap();
    let parent = storage
        .put_asset(
            &serde_json::to_vec(&json!({"content":json!({"asset":child}).to_string()})).unwrap(),
        )
        .unwrap();
    // An unconsumed input is SQLite-owned and has no user.message journal yet.
    storage
        .enqueue_input(
            session,
            Uuid::new_v4(),
            &json!({"asset":parent}).to_string(),
        )
        .unwrap();
    let orphan_child = storage.put_asset(b"orphan child").unwrap();
    let orphan_parent = storage
        .put_asset(&serde_json::to_vec(&json!({"asset":orphan_child})).unwrap())
        .unwrap();
    drop(storage);
    let plan = run(&data, None).unwrap();
    assert!(
        !object(&plan, &child)["retained_by"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !object(&plan, &parent)["retained_by"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(plan["reclaimable_assets"], 2);
    run(&data, plan["plan_id"].as_str()).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&child).is_ok());
    assert!(storage.read_asset(&parent).is_ok());
    assert!(storage.read_requested_asset(&orphan_parent).is_err());
    assert!(storage.read_requested_asset(&orphan_child).is_err());
}

#[test]
fn asset_gc_other_workspaces_do_not_require_existing_workspace_paths() {
    let (root, data, workspace, mut storage, session) = fixture();
    let required = freeze(&mut storage, session);
    drop(storage);
    let second = root.path().join("second");
    fs::create_dir(&second).unwrap();
    let mut storage = Storage::open(&data, &second).unwrap();
    let orphan = storage.put_asset(b"other workspace orphan").unwrap();
    let second_id = storage.workspace_id;
    drop(storage);
    fs::remove_dir(&second).unwrap();
    let plan = run(&data, None).unwrap();
    assert_eq!(plan["workspaces"], 2);
    assert_eq!(plan["reclaimable_assets"], 1);
    run(&data, plan["plan_id"].as_str()).unwrap();
    assert!(
        !data
            .join("assets")
            .join(second_id.to_string())
            .join(orphan.sha256)
            .exists()
    );
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&required).is_ok());
    verify_export(&storage, session);
}

#[test]
fn asset_gc_missing_replay_asset_or_unsettled_journal_blocks_sweep() {
    let (_root, data, _workspace, mut storage, session) = fixture();
    let required = freeze(&mut storage, session);
    let path = storage.asset_directory().join(&required.sha256);
    let orphan = storage.put_asset(b"preserve while broken").unwrap();
    let orphan_path = storage.asset_directory().join(orphan.sha256);
    drop(storage);
    fs::remove_file(path).unwrap();
    assert!(run(&data, None).is_err());
    assert!(orphan_path.exists());
    assert!(!data.join("maintenance").exists());
    let (_root, data, _workspace, storage, session) = fixture();
    let journal = storage.journal_path(session);
    drop(storage);
    let mut file = OpenOptions::new().append(true).open(&journal).unwrap();
    file.write_all(b"{partial").unwrap();
    drop(file);
    let bytes = fs::read(&journal).unwrap();
    assert!(run(&data, None).is_err());
    assert_eq!(fs::read(journal).unwrap(), bytes);
}

#[test]
fn asset_gc_corrupt_linked_pending_and_unknown_assets_are_never_removed() {
    for kind in [
        "corrupt",
        "symlink",
        "hardlink",
        "pending",
        "unknown_workspace",
    ] {
        let (root, data, _workspace, mut storage, _) = fixture();
        let asset = storage.put_asset(b"intact").unwrap();
        let path = storage.asset_directory().join(asset.sha256);
        let directory = storage.asset_directory();
        drop(storage);
        match kind {
            "corrupt" => fs::write(&path, b"broken").unwrap(),
            "symlink" => {
                let outside = root.path().join("outside");
                fs::rename(&path, &outside).unwrap();
                symlink(outside, &path).unwrap();
            }
            "hardlink" => fs::hard_link(&path, root.path().join("outside")).unwrap(),
            "pending" => fs::rename(
                &path,
                directory.join(format!(".pending-{}", Uuid::new_v4())),
            )
            .unwrap(),
            "unknown_workspace" => fs::rename(
                &directory,
                directory.parent().unwrap().join(Uuid::new_v4().to_string()),
            )
            .unwrap(),
            _ => unreachable!(),
        }
        assert!(run(&data, None).is_err(), "{kind}");
        assert!(!data.join("maintenance").exists());
    }
}

#[test]
fn asset_gc_future_schema_refused_and_preview_does_not_migrate() {
    let (_root, data, _workspace, storage, _) = fixture();
    storage
        .db
        .pragma_update(None, "user_version", DATABASE_SCHEMA_VERSION + 1)
        .unwrap();
    drop(storage);
    assert!(
        run(&data, None)
            .unwrap_err()
            .to_string()
            .contains("schema 20")
    );
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    assert_eq!(
        db.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
            .unwrap(),
        DATABASE_SCHEMA_VERSION + 1
    );
    assert!(!data.join("maintenance").exists());
}

#[test]
fn asset_gc_interrupted_sweep_keeps_intent_and_fresh_scan_finishes_remaining_only() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let required = freeze(&mut storage, session);
    for bytes in [b"orphan one".as_slice(), b"orphan two".as_slice()] {
        storage.put_asset(bytes).unwrap();
    }
    drop(storage);
    let plan = run(&data, None).unwrap();
    assert_eq!(plan["reclaimable_assets"], 2);
    assert!(run_inner(&data, plan["plan_id"].as_str(), Some(1)).is_err());
    let audit = fs::read_dir(data.join("maintenance/asset-gc"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(audit.join("intent.json").is_file());
    assert!(!audit.join("completed.json").exists());
    let next = run(&data, None).unwrap();
    assert_eq!(next["reclaimable_assets"], 1);
    assert_eq!(next["unfinished_sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(
        run(&data, next["plan_id"].as_str()).unwrap()["removed_assets"],
        1
    );
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&required).is_ok());
    verify_export(&storage, session);
}

#[test]
fn asset_gc_audit_parent_symlink_cannot_write_outside_data() {
    let (root, data, _workspace, mut storage, _) = fixture();
    let asset = storage.put_asset(b"preserve").unwrap();
    let path = storage.asset_directory().join(asset.sha256);
    drop(storage);
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let plan = run(&data, None).unwrap();
    symlink(&outside, data.join("maintenance")).unwrap();
    assert!(run(&data, plan["plan_id"].as_str()).is_err());
    assert!(path.exists());
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}

#[test]
fn asset_gc_job_and_member_tool_assets_keep_their_database_owners() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let job_asset = storage.put_asset(b"background output").unwrap();
    let job = Uuid::new_v4();
    storage
        .create_background_job(job, session, json!({"call_id":job,"name":"job.start"}))
        .unwrap();
    storage
        .finish_background_job(
            job,
            "completed",
            "confirmed",
            None,
            json!({"spawned":true,"reaped":true,"business_success":true,"output_complete":true,
        "artifacts":[{"asset":job_asset,"media_type":"text/plain"}]}),
            false,
        )
        .unwrap();
    let member_asset = storage.put_asset(b"member output").unwrap();
    let selection = ModelSelection {
        provider_id: "fixture".into(),
        model_id: "fixture".into(),
    };
    let member = storage
        .create_member(session, "reader", Some(&selection), "inspect")
        .unwrap();
    let limits = json!({"max_steps":8,"max_tool_calls":8,"max_requests":8,"max_turn_seconds":1800,"context_budget_tokens":32768,
        "empty_reply_limit":3,"model_retry_limit":2,"approval_timeout_seconds":86400,"compaction":{"enabled":false}});
    let run_id = Uuid::new_v4();
    storage
        .start_member_tool_run_with_id(
            session,
            run_id,
            member.id,
            Some(&selection),
            "read",
            None,
            None,
            &limits,
        )
        .unwrap();
    storage
        .prepare_member_step(
            session,
            run_id,
            member.id,
            1,
            &json!({"model":"fixture"}),
            &selection,
            &json!([]),
            None,
        )
        .unwrap();
    let call = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run_id,
            member.id,
            1,
            call,
            "fixture-read",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run_id,
            member.id,
            1,
            call,
            "fixture-plan",
            "allow",
            "read",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run_id, member.id, 1, call, None)
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run_id,
            member.id,
            1,
            call,
            &json!({"status":"completed","effect":"read","result":{},
        "artifacts":[{"asset":member_asset,"media_type":"text/plain"}]}),
            "read",
            false,
            None,
        )
        .unwrap();
    storage.put_asset(b"unpublished tool output").unwrap();
    drop(storage);
    let plan = run(&data, None).unwrap();
    assert_eq!(plan["reclaimable_assets"], 1);
    assert!(
        object(&plan, &job_asset)["retained_by"]
            .as_array()
            .unwrap()
            .contains(&json!(format!("job:{job}")))
    );
    assert!(
        object(&plan, &member_asset)["retained_by"]
            .as_array()
            .unwrap()
            .contains(&json!(format!("member_tool:{call}")))
    );
    run(&data, plan["plan_id"].as_str()).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&job_asset).is_ok());
    assert!(storage.read_asset(&member_asset).is_ok());
    let member_path = storage.asset_directory().join(&member_asset.sha256);
    drop(storage);
    fs::remove_file(member_path).unwrap();
    assert!(
        run(&data, None)
            .unwrap_err()
            .to_string()
            .contains("referenced asset is missing")
    );
}

#[test]
fn asset_gc_recovery_evidence_and_escaped_json_references_are_preserved() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let recovered = storage
        .put_asset(b"evidence retained after partial recovery")
        .unwrap();
    let escaped = storage.put_asset(b"escaped digest text").unwrap();
    let text = format!(
        "{{\"sha256\":\"{}\"}}",
        escaped
            .sha256
            .chars()
            .map(|c| format!("\\u{:04x}", c as u32))
            .collect::<String>()
    );
    storage
        .enqueue_input(session, Uuid::new_v4(), &text)
        .unwrap();
    let evidence = storage
        .journal_path(session)
        .parent()
        .unwrap()
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(evidence)
        .unwrap();
    file.write_all(
        format!(
            "{{\"asset\":{},\"partial\":",
            serde_json::to_string(&recovered).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    drop(file);
    storage.put_asset(b"unreferenced").unwrap();
    drop(storage);
    let plan = run(&data, None).unwrap();
    assert_eq!(plan["reclaimable_assets"], 1);
    assert!(
        object(&plan, &recovered)["retained_by"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().starts_with("recovery:"))
    );
    run(&data, plan["plan_id"].as_str()).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&recovered).is_ok());
    assert!(storage.read_asset(&escaped).is_ok());
}

const DEBUG_CUTOFF: &str = "2026-06-01T00:00:00Z";
fn debug_ref(storage: &Storage, session: Uuid) -> AssetRef {
    let events = storage.events(session, 0, 100).unwrap();
    serde_json::from_value(
        events
            .iter()
            .rev()
            .find(|e| e.kind == "request.snapshot")
            .unwrap()
            .payload["request_body_asset"]
            .clone(),
    )
    .unwrap()
}
fn age_debug(storage: &Storage, reference: &AssetRef, at: &str) {
    let time: std::time::SystemTime = chrono::DateTime::parse_from_rfc3339(at)
        .unwrap()
        .with_timezone(&Utc)
        .into();
    File::options()
        .write(true)
        .open(storage.asset_directory().join(&reference.sha256))
        .unwrap()
        .set_modified(time)
        .unwrap();
}
fn debug_gc(data: &Path, plan: Option<&str>) -> Result<Value> {
    run_with_debug_cutoff(data, plan, Some(DEBUG_CUTOFF))
}
fn snapshot_variant(storage: &mut Storage, session: Uuid, field: &str, value: Value) {
    let events = storage.events(session, 0, 100).unwrap();
    let mut payload = events
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot")
        .unwrap()
        .payload
        .clone();
    for key in ["run_id", "step_id", "generation"] {
        payload[key] = json!(Uuid::new_v4());
    }
    payload[field] = value;
    append(storage, session, "request.snapshot", payload);
}

#[test]
fn asset_gc_debug_policy_expires_only_after_explicit_plan_and_keeps_exact_replay() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let required = freeze(&mut storage, session);
    let debug = debug_ref(&storage, session);
    age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
    let journal = storage.journal_path(session);
    let history = fs::read(&journal).unwrap();
    let before = crate::bundle::build_export(
        &storage,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let original = crate::bundle::verify_bundle(&before.bytes).unwrap();
    drop(storage);
    let default = run(&data, None).unwrap();
    assert_eq!(default["reclaimable_assets"], 0);
    assert_eq!(default["debug_before"], Value::Null);
    let plan = debug_gc(&data, None).unwrap();
    assert_eq!(plan["reclaimable_assets"], 1);
    assert_eq!(plan["debug_before"], DEBUG_CUTOFF);
    assert!(
        object(&plan, &debug)["retained_by"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(!data.join("maintenance").exists());
    assert!(run(&data, plan["plan_id"].as_str()).is_err());
    assert!(debug_gc(&data, default["plan_id"].as_str()).is_err());
    let applied = debug_gc(&data, plan["plan_id"].as_str()).unwrap();
    assert_eq!(applied["removed_assets"], 1);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&required).is_ok());
    assert!(storage.read_asset(&debug).is_err());
    assert_eq!(fs::read(&journal).unwrap(), history);
    let after = crate::bundle::build_export(
        &storage,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = crate::bundle::verify_bundle(&after.bytes).unwrap();
    assert_eq!(report["replay"], original["replay"]);
    assert_eq!(report["warnings"].as_array().unwrap().len(), 1);
    assert!(crate::bundle::verify_bundle(&before.bytes).is_ok());
    drop(storage);
    assert_eq!(
        run(&data, None).unwrap()["missing_optional_debug"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn asset_gc_debug_recent_consumers_and_recent_file_times_still_pin_shared_content() {
    for same_session in [true, false] {
        let (_root, data, _workspace, mut storage, session) = fixture();
        freeze(&mut storage, session);
        let debug = debug_ref(&storage, session);
        age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
        let consumer = if same_session {
            session
        } else {
            storage.create_session(Uuid::new_v4(), "recent").unwrap().id
        };
        freeze_at(&mut storage, consumer, "2026-06-02T00:00:00Z");
        assert_eq!(debug_ref(&storage, consumer), debug);
        drop(storage);
        let plan = debug_gc(&data, None).unwrap();
        assert_eq!(plan["reclaimable_assets"], 0);
        assert!(
            !object(&plan, &debug)["retained_by"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    for modified in ["2026-06-01T00:00:00Z", "2026-06-02T00:00:00Z"] {
        let (_root, data, _workspace, mut storage, session) = fixture();
        freeze(&mut storage, session);
        let debug = debug_ref(&storage, session);
        age_debug(&storage, &debug, modified);
        drop(storage);
        assert_eq!(debug_gc(&data, None).unwrap()["reclaimable_assets"], 0);
    }
}

#[test]
fn asset_gc_debug_required_same_bytes_and_unrelated_snapshot_metadata_remain_roots() {
    for metadata_only in [true, false] {
        let (_root, data, _workspace, mut storage, session) = fixture();
        freeze(&mut storage, session);
        let debug = debug_ref(&storage, session);
        age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
        if metadata_only {
            snapshot_variant(
                &mut storage,
                session,
                "selection",
                json!({"provider_id":debug.sha256,"model_id":"fixture"}),
            );
        } else {
            let bytes = storage.read_asset(&debug).unwrap();
            let other = storage
                .create_session(Uuid::new_v4(), "required shared system")
                .unwrap()
                .id;
            assert_eq!(
                freeze_system_at(
                    &mut storage,
                    other,
                    "2026-01-01T00:00:00Z",
                    std::str::from_utf8(&bytes).unwrap()
                ),
                debug
            );
        }
        drop(storage);
        let report = debug_gc(&data, None).unwrap();
        assert!(
            !object(&report, &debug)["retained_by"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn asset_gc_debug_sql_recovery_journal_and_indirect_references_stay_conservative() {
    for kind in ["input", "journal", "recovery", "asset"] {
        let (_root, data, _workspace, mut storage, session) = fixture();
        freeze(&mut storage, session);
        let debug = debug_ref(&storage, session);
        age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
        match kind {
            "input" => {
                storage
                    .enqueue_input(session, Uuid::new_v4(), &debug.sha256)
                    .unwrap();
            }
            "journal" => append(
                &mut storage,
                session,
                "audit.note",
                json!({"action":"debug_keep","asset":debug}),
            ),
            "recovery" => {
                let path = storage
                    .journal_path(session)
                    .parent()
                    .unwrap()
                    .join(format!("events.partial-{}.bin", Uuid::new_v4()));
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)
                    .unwrap();
                file.write_all(debug.sha256.as_bytes()).unwrap();
                file.sync_all().unwrap();
            }
            "asset" => {
                let outer = storage
                    .put_asset(
                        serde_json::to_string(&json!({"asset":debug}))
                            .unwrap()
                            .as_bytes(),
                    )
                    .unwrap();
                storage
                    .enqueue_input(session, Uuid::new_v4(), &outer.sha256)
                    .unwrap();
            }
            _ => unreachable!(),
        }
        drop(storage);
        let report = debug_gc(&data, None).unwrap();
        assert!(
            !object(&report, &debug)["retained_by"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{kind}: {report}"
        );
        assert_eq!(report["reclaimable_assets"], 0);
    }
}

#[test]
fn asset_gc_debug_missing_optional_is_reported_but_missing_required_blocks() {
    let (_root, data, _workspace, mut storage, session) = fixture();
    let required = freeze(&mut storage, session);
    let debug = debug_ref(&storage, session);
    let required_path = storage.asset_directory().join(&required.sha256);
    fs::remove_file(storage.asset_directory().join(&debug.sha256)).unwrap();
    storage
        .put_asset(b"orphan must survive required corruption")
        .unwrap();
    drop(storage);
    for report in [run(&data, None).unwrap(), debug_gc(&data, None).unwrap()] {
        assert_eq!(
            report["missing_optional_debug"].as_array().unwrap().len(),
            1
        );
        assert_eq!(report["missing_optional_debug"][0]["sha256"], debug.sha256);
    }
    fs::remove_file(required_path).unwrap();
    assert!(run(&data, None).is_err());
    assert!(debug_gc(&data, None).is_err());
    assert!(!data.join("maintenance").exists());
}

#[test]
fn asset_gc_debug_invalid_present_bytes_or_reference_length_refuses_all_sweeping() {
    for corrupt in [true, false] {
        let (_root, data, _workspace, mut storage, session) = fixture();
        freeze(&mut storage, session);
        let mut debug = debug_ref(&storage, session);
        age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
        let path = storage.asset_directory().join(&debug.sha256);
        if corrupt {
            fs::write(&path, b"changed bytes").unwrap();
        } else {
            debug.bytes += 1;
            snapshot_variant(&mut storage, session, "request_body_asset", json!(debug));
        }
        drop(storage);
        assert!(debug_gc(&data, None).is_err());
        assert!(path.exists());
        assert!(!data.join("maintenance").exists());
    }
}

#[test]
fn asset_gc_debug_request_mismatch_cannot_release_its_diagnostic() {
    let (_root, data, _workspace, mut storage, session) = fixture();
    freeze(&mut storage, session);
    let debug = debug_ref(&storage, session);
    age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
    snapshot_variant(
        &mut storage,
        session,
        "request_sha256",
        json!("0".repeat(64)),
    );
    let path = storage.asset_directory().join(&debug.sha256);
    drop(storage);
    assert!(run(&data, None).is_ok());
    assert!(
        debug_gc(&data, None)
            .unwrap_err()
            .to_string()
            .contains("exact replay")
    );
    assert!(path.exists());
    assert!(!data.join("maintenance").exists());
}

#[test]
fn asset_gc_debug_cutoff_is_canonical_validated_and_bound_even_with_no_candidates() {
    let (root, data, _workspace, storage, _session) = fixture();
    drop(storage);
    let plan = debug_gc(&data, None).unwrap();
    let alias = run_with_debug_cutoff(&data, None, Some("2026-06-01T08:00:00+08:00")).unwrap();
    assert_eq!(plan["plan_id"], alias["plan_id"]);
    assert!(
        run_with_debug_cutoff(
            &data,
            plan["plan_id"].as_str(),
            Some("2026-05-01T00:00:00Z")
        )
        .is_err()
    );
    assert!(run(&data, plan["plan_id"].as_str()).is_err());
    for value in [
        "",
        "2026-06-01",
        "9999-01-01T00:00:00Z",
        "2025-12-31T23:59:60Z",
    ] {
        assert!(
            run_with_debug_cutoff(&data, None, Some(value)).is_err(),
            "{value}"
        );
    }
    let absent = root.path().join("absent");
    assert!(run_with_debug_cutoff(&absent, None, Some("invalid")).is_err());
    assert!(!absent.exists());
    assert!(!data.join("maintenance").exists());
}

#[test]
fn asset_gc_debug_changed_file_age_invalidates_plan_and_interrupted_missing_copy_recovers() {
    let (_root, data, workspace, mut storage, session) = fixture();
    freeze(&mut storage, session);
    let debug = debug_ref(&storage, session);
    age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
    drop(storage);
    let plan = debug_gc(&data, None).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    age_debug(&storage, &debug, "2026-01-03T00:00:00Z");
    drop(storage);
    assert!(debug_gc(&data, plan["plan_id"].as_str()).is_err());
    assert!(!data.join("maintenance").exists());
    let fresh = debug_gc(&data, None).unwrap();
    assert!(
        run_with_policy(
            &data,
            fresh["plan_id"].as_str(),
            Some(1),
            debug_cutoff(Some(DEBUG_CUTOFF)).unwrap()
        )
        .is_err()
    );
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&debug).is_err());
    verify_export(&storage, session);
    drop(storage);
    let resumed = debug_gc(&data, None).unwrap();
    assert_eq!(resumed["unfinished_sweeps"].as_array().unwrap().len(), 1);
    assert_eq!(
        resumed["missing_optional_debug"].as_array().unwrap().len(),
        1
    );
    assert_eq!(resumed["reclaimable_assets"], 0);
    let done = debug_gc(&data, resumed["plan_id"].as_str()).unwrap();
    assert_eq!(done["removed_assets"], 0);
}

#[test]
fn asset_gc_debug_expiration_still_allows_backup_restore_and_record_retirement() {
    let (root, data, workspace, mut storage, session) = fixture();
    freeze(&mut storage, session);
    let debug = debug_ref(&storage, session);
    age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
    drop(storage);
    let plan = debug_gc(&data, None).unwrap();
    debug_gc(&data, plan["plan_id"].as_str()).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    storage
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let built = crate::bundle::build_export(
        &storage,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let archive = root.path().join("record.zip");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&archive)
        .unwrap();
    file.write_all(&built.bytes).unwrap();
    file.sync_all().unwrap();
    drop(file);
    drop(storage);
    let copy = root.path().join("backup");
    let restored = root.path().join("restored");
    for (command, args) in [
        (
            "backup",
            vec![
                "--data-dir",
                data.to_str().unwrap(),
                "--output",
                copy.to_str().unwrap(),
            ],
        ),
        (
            "restore",
            vec![
                "--backup",
                copy.to_str().unwrap(),
                "--output",
                restored.to_str().unwrap(),
            ],
        ),
    ] {
        let output = std::process::Command::new("python3")
            .arg("-B")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
            .arg(command)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let restored_store = Storage::open(&restored, &workspace).unwrap();
    assert!(restored_store.read_asset(&debug).is_err());
    verify_export(&restored_store, session);
    drop(restored_store);
    let backup_report =
        crate::storage::retire_session(&data, session, None, Some(&copy), None).unwrap();
    assert_eq!(backup_report["backup"]["current_data_verified"], true);
    let preview =
        crate::storage::retire_session(&data, session, Some(&archive), None, None).unwrap();
    assert_eq!(preview["retirement_available"], true);
    let result = crate::storage::retire_session(
        &data,
        session,
        Some(&archive),
        None,
        preview["plan_id"].as_str(),
    )
    .unwrap();
    assert_eq!(result["cleanup_completed"], true);
}

#[test]
fn asset_gc_recovery_truncated_unicode_asset_mentions_preserve_expired_diagnostics() {
    for slashes in [1, 2, 4] {
        let (_root, data, workspace, mut storage, session) = fixture();
        freeze(&mut storage, session);
        let debug = debug_ref(&storage, session);
        age_debug(&storage, &debug, "2026-01-02T00:00:00Z");
        let orphan = storage.put_asset(b"unrelated orphan").unwrap();
        let encoded = debug
            .sha256
            .chars()
            .map(|c| format!("{}u{:04x}", "\\".repeat(slashes), c as u32))
            .collect::<String>();
        let bytes = format!("{{\"unfinished\":\"{encoded}");
        let path = storage
            .journal_path(session)
            .parent()
            .unwrap()
            .join(format!("events.partial-{}.bin", Uuid::new_v4()));
        let mut file = private_file(&path).unwrap();
        file.write_all(bytes.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        drop(storage);
        for preview in [run(&data, None).unwrap(), debug_gc(&data, None).unwrap()] {
            assert_eq!(preview["reclaimable_assets"], 1);
            assert!(
                object(&preview, &debug)["retained_by"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(format!("recovery:{session}")))
            );
        }
        let plan = debug_gc(&data, None).unwrap();
        debug_gc(&data, plan["plan_id"].as_str()).unwrap();
        let storage = Storage::open(&data, &workspace).unwrap();
        assert!(storage.read_asset(&debug).is_ok());
        assert!(storage.read_asset(&orphan).is_err());
        verify_export(&storage, session);
        assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
    }
}
