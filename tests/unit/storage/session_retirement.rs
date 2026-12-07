use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;
use tokio_util::sync::CancellationToken;

struct Fixture {
    root: tempfile::TempDir,
    data: PathBuf,
    workspace: PathBuf,
    store: Storage,
    session: Uuid,
    creation: Uuid,
}
fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("keep"), b"project file").unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let creation = Uuid::new_v4();
    let session = store.create_session(creation, "retirement").unwrap().id;
    Fixture {
        root,
        data,
        workspace,
        store,
        session,
        creation,
    }
}
fn ready(store: &mut Storage, session: Uuid) {
    store
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    store
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
}
fn archive(store: &Storage, session: Uuid, path: &Path) {
    let result = crate::bundle::build_export(
        store,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    private_file(path)
        .unwrap()
        .write_all(&result.bytes)
        .unwrap();
}
fn script(args: &[&str]) {
    let output = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn backup(data: &Path, output: &Path) {
    script(&[
        "backup",
        "--data-dir",
        data.to_str().unwrap(),
        "--output",
        output.to_str().unwrap(),
    ]);
}
fn restore(copy: &Path, output: &Path) {
    script(&[
        "restore",
        "--backup",
        copy.to_str().unwrap(),
        "--output",
        output.to_str().unwrap(),
    ]);
}
fn note(store: &mut Storage, session: Uuid, payload: Value) -> Uuid {
    let id = Uuid::new_v4();
    assert!(matches!(
        store.append(EventDraft {
            event_id: id,
            session_id: session,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
    id
}
fn plan(data: &Path, session: Uuid, archive: Option<&Path>, backup: Option<&Path>) -> String {
    let report = run(data, session, archive, backup, None).unwrap();
    assert_eq!(report["checks_passed"], true, "{report}");
    report["plan_id"].as_str().unwrap().to_owned()
}
fn pending(data: &Path, session: Uuid) -> Receipt {
    let store = retention::open_offline(data).unwrap();
    receipt(&store, session).unwrap().unwrap()
}
fn freeze(store: &mut Storage, session: Uuid) -> AssetRef {
    use crate::providers::chat::{self, ProviderConfig};
    let config = ProviderConfig::default();
    let system = store.put_asset(b"shared preserved system").unwrap();
    let tools = store.put_asset(b"[]").unwrap();
    let clock = json!({"utc":"2026-01-01T00:00:00Z","elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let body=chat::build_request(&config,&[json!({"role":"system","content":format!("shared preserved system\nFrozen step clock (informational, not authority): {clock}")})],&[]).unwrap();
    let debug = store
        .put_asset(&serde_json::to_vec(&body).unwrap())
        .unwrap();
    assert!(matches!(store.append(EventDraft{event_id:Uuid::new_v4(),session_id:session,kind:"request.snapshot".into(),created_at:now_timestamp(),
        payload:json!({"projection_version":1,"provider_config":config,"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"generation":Uuid::new_v4(),"purpose":"main","input_ids":[],
        "tool_name_mapping":{"file_read":"file.read","file_write":"file.write","command_execute":"command.execute","help":"help"},
        "system_asset":system,"tools_asset":tools,"tool_registry_asset":tools,"step_clock":clock,"context_event_ids":[],"request_sha256":debug.sha256,"request_body_asset":debug})}),AppendOutcome::Committed(_)));
    system
}
#[test]
fn session_retirement_record_releases_rows_and_journal_but_reserves_retries() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        creation,
    } = fixture();
    let other = store.create_session(Uuid::new_v4(), "retained").unwrap().id;
    let input_op = Uuid::new_v4();
    store.enqueue_input(session, input_op, "own input").unwrap();
    let event = note(
        &mut store,
        session,
        json!({"action":"fixture","note":"old event"}),
    );
    ready(&mut store, session);
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    let original = fs::read(&record).unwrap();
    drop(store);
    let first = run(&data, session, Some(&record), None, None).unwrap();
    assert_eq!(
        first,
        run(&data, session, Some(&record), None, None).unwrap()
    );
    assert!(!data.join("maintenance").exists());
    let result = run(
        &data,
        session,
        Some(&record),
        None,
        first["plan_id"].as_str(),
    )
    .unwrap();
    assert_eq!(result["cleanup_completed"], true);
    assert_eq!(result["assets_collected"], 0);
    assert!(!data.join("sessions").join(session.to_string()).exists());
    assert_eq!(fs::read(&record).unwrap(), original);
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert!(store.get_session(session).is_err());
    assert!(store.get_session(other).is_ok());
    for id in [creation, input_op, event] {
        assert_eq!(
            store.create_session(id, "retry").unwrap_err().code,
            CONFLICT
        );
        assert_eq!(
            store.creation_selection_for_operation(id).unwrap_err().code,
            CONFLICT
        );
        assert_eq!(
            store.enqueue_input(other, id, "retry").unwrap_err().code,
            CONFLICT
        );
    }
    assert!(matches!(
        store.append(EventDraft {
            event_id: event,
            session_id: other,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"action":"retry"})
        }),
        AppendOutcome::RejectedBeforeWrite(_)
    ));
    assert_eq!(
        store
            .db
            .query_row(
                "SELECT count(*) FROM inputs WHERE session_id=?1",
                [session.to_string()],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
        0
    );
    drop(store);
    assert_eq!(
        run(&data, session, None, None, None).unwrap()["action"],
        "already_retired"
    );
    assert_eq!(fs::read(workspace.join("keep")).unwrap(), b"project file");
}
#[test]
fn session_retirement_shared_assets_remain_until_the_last_owner_and_separate_gc() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    let other = store
        .create_session(Uuid::new_v4(), "second owner")
        .unwrap()
        .id;
    let shared = freeze(&mut store, session);
    assert_eq!(shared, freeze(&mut store, other));
    ready(&mut store, session);
    ready(&mut store, other);
    let a = root.path().join("a.zip");
    let b = root.path().join("b.zip");
    archive(&store, session, &a);
    archive(&store, other, &b);
    drop(store);
    let id = plan(&data, session, Some(&a), None);
    run(&data, session, Some(&a), None, Some(&id)).unwrap();
    let gc = retention::run(&data, None).unwrap();
    assert_eq!(gc["reclaimable_assets"], 0);
    let store = Storage::open(&data, &workspace).unwrap();
    assert!(store.read_asset(&shared).is_ok());
    assert!(
        crate::bundle::build_export(&store, other, Default::default(), &CancellationToken::new())
            .is_ok()
    );
    drop(store);
    let id = plan(&data, other, Some(&b), None);
    run(&data, other, Some(&b), None, Some(&id)).unwrap();
    let gc = retention::run(&data, None).unwrap();
    assert!(gc["reclaimable_assets"].as_u64().unwrap() > 0);
    let applied = retention::run(&data, gc["plan_id"].as_str()).unwrap();
    assert!(applied["removed_assets"].as_u64().unwrap() > 0);
    for record in [a, b] {
        assert_eq!(
            crate::bundle::verify_bundle(&fs::read(record).unwrap()).unwrap()["verified"],
            true
        );
    }
}
#[test]
fn session_retirement_backup_covers_team_rows_plans_and_recovery_files() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    let other = store.create_session(Uuid::new_v4(), "keep").unwrap().id;
    store.ensure_team(session).unwrap();
    store
        .db
        .execute(
            "INSERT INTO session_plans(session_id) VALUES(?1)",
            [session.to_string()],
        )
        .unwrap();
    let fragment = store
        .data_dir
        .join("sessions")
        .join(session.to_string())
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    private_file(&fragment)
        .unwrap()
        .write_all(b"recovery evidence")
        .unwrap();
    ready(&mut store, session);
    drop(store);
    let copy = root.path().join("backup");
    backup(&data, &copy);
    let id = plan(&data, session, None, Some(&copy));
    let result = run(&data, session, None, Some(&copy), Some(&id)).unwrap();
    assert_eq!(result["removed_files_this_run"], 2);
    let store = Storage::open(&data, &workspace).unwrap();
    for table in ["teams", "team_members", "session_plans"] {
        assert_eq!(
            store
                .db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, usize>(0))
                .unwrap(),
            0
        );
    }
    assert!(store.get_session(other).is_ok());
    assert!(store.get_session(session).is_err());
    drop(store);
    let restored = root.path().join("before-restore");
    restore(&copy, &restored);
    let store = Storage::open(&restored, &workspace).unwrap();
    assert!(store.get_session(session).is_ok());
    assert!(store.get_session(other).is_ok());
}
#[test]
fn session_retirement_interruptions_require_fresh_explicit_cleanup_and_core_never_unlinks() {
    for (fail_after, fail_completion) in [(Some(0), false), (Some(1), false), (None, true)] {
        let Fixture {
            root,
            data,
            workspace,
            mut store,
            session,
            ..
        } = fixture();
        ready(&mut store, session);
        let record = root.path().join("record.zip");
        archive(&store, session, &record);
        drop(store);
        let id = plan(&data, session, Some(&record), None);
        let error = run_inner(
            &data,
            session,
            Some(&record),
            None,
            Some(&id),
            fail_after,
            false,
            fail_completion,
        )
        .unwrap_err();
        assert!(error.to_string().contains("simulated"), "{error:#}");
        assert_eq!(pending(&data, session).state, "committed");
        assert!(
            retention::run(&data, None)
                .unwrap_err()
                .to_string()
                .contains("unfinished")
        );
        let directory = data.join("sessions").join(session.to_string());
        let before = directory.exists();
        let files = if before {
            fs::read_dir(&directory).unwrap().count()
        } else {
            0
        };
        let store = Storage::open(&data, &workspace).unwrap();
        assert!(store.get_session(session).is_err());
        drop(store);
        assert_eq!(directory.exists(), before);
        if before {
            assert_eq!(fs::read_dir(&directory).unwrap().count(), files);
        }
        assert!(
            run(&data, session, Some(&record), None, Some(&id))
                .unwrap_err()
                .to_string()
                .contains("plan changed")
        );
        let fresh = run(&data, session, Some(&record), None, None).unwrap();
        assert_eq!(fresh["action"], "resume_cleanup");
        run(
            &data,
            session,
            Some(&record),
            None,
            fresh["plan_id"].as_str(),
        )
        .unwrap();
        assert_eq!(pending(&data, session).state, "completed");
        assert!(!directory.exists());
        assert!(retention::run(&data, None).is_ok());
    }
}
#[test]
fn session_retirement_precommit_failure_rolls_back_and_requires_fresh_full_backup() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    drop(store);
    let copy = root.path().join("backup");
    backup(&data, &copy);
    let id = plan(&data, session, None, Some(&copy));
    assert!(
        run_inner(
            &data,
            session,
            None,
            Some(&copy),
            Some(&id),
            None,
            true,
            false
        )
        .unwrap_err()
        .to_string()
        .contains("before commit")
    );
    let store = Storage::open(&data, &workspace).unwrap();
    assert!(store.get_session(session).is_ok());
    assert!(receipt(&store, session).unwrap().is_none());
    drop(store);
    assert!(run(&data, session, None, Some(&copy), Some(&id)).is_err());
    let fresh = root.path().join("fresh-backup");
    backup(&data, &fresh);
    let id = plan(&data, session, None, Some(&fresh));
    run(&data, session, None, Some(&fresh), Some(&id)).unwrap();
}
#[test]
fn session_retirement_pending_backup_restore_rebinds_inodes_and_preserves_original_proof() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    drop(store);
    let original = root.path().join("original");
    backup(&data, &original);
    let id = plan(&data, session, None, Some(&original));
    assert!(
        run_inner(
            &data,
            session,
            None,
            Some(&original),
            Some(&id),
            Some(0),
            false,
            false
        )
        .is_err()
    );
    let pending_copy = root.path().join("pending-copy");
    backup(&data, &pending_copy);
    let restored = root.path().join("restored");
    restore(&pending_copy, &restored);
    let store = Storage::open(&restored, &workspace).unwrap();
    assert!(store.get_session(session).is_err());
    drop(store);
    assert!(
        restored
            .join("sessions")
            .join(session.to_string())
            .join("events.jsonl")
            .exists()
    );
    let resumed = plan(&restored, session, None, Some(&original));
    assert_ne!(resumed, id);
    run(&restored, session, None, Some(&original), Some(&resumed)).unwrap();
    let completed_copy = root.path().join("completed-copy");
    backup(&restored, &completed_copy);
    let again = root.path().join("completed-restored");
    restore(&completed_copy, &again);
    let store = Storage::open(&again, &workspace).unwrap();
    assert!(store.get_session(session).is_err());
    drop(store);
    assert_eq!(
        run(&again, session, None, None, None).unwrap()["action"],
        "already_retired"
    );
    assert_eq!(pending(&data, session).state, "committed");
}
#[test]
fn session_retirement_pending_rejects_changed_extra_linked_files_and_tampered_intent() {
    for tamper in [
        "changed", "extra", "symlink", "hardlink", "intent", "archive",
    ] {
        let Fixture {
            root,
            data,
            workspace: _,
            mut store,
            session,
            ..
        } = fixture();
        ready(&mut store, session);
        let record = root.path().join("record.zip");
        archive(&store, session, &record);
        drop(store);
        let id = plan(&data, session, Some(&record), None);
        assert!(
            run_inner(
                &data,
                session,
                Some(&record),
                None,
                Some(&id),
                Some(0),
                false,
                false
            )
            .is_err()
        );
        let dir = data.join("sessions").join(session.to_string());
        let journal = dir.join("events.jsonl");
        match tamper {
            "changed" => {
                private_file(&journal)
                    .unwrap()
                    .write_all(b"changed")
                    .unwrap();
            }
            "extra" => {
                private_file(&dir.join("unexpected"))
                    .unwrap()
                    .write_all(b"extra")
                    .unwrap();
            }
            "symlink" => {
                let outside = root.path().join("outside");
                fs::write(&outside, b"outside").unwrap();
                fs::remove_file(&journal).unwrap();
                symlink(outside, &journal).unwrap();
            }
            "hardlink" => {
                fs::hard_link(&journal, root.path().join("alias")).unwrap();
            }
            "intent" => {
                let r = pending(&data, session);
                let p = data
                    .join("maintenance/session-retirement")
                    .join(r.operation_id.to_string())
                    .join("intent.json");
                fs::write(p, b"{}").unwrap();
            }
            "archive" => {
                fs::write(&record, b"damaged").unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            run(&data, session, Some(&record), None, None).is_err(),
            "{tamper}"
        );
        assert_eq!(pending(&data, session).state, "committed");
        assert!(dir.exists());
    }
}
#[test]
fn session_retirement_unknown_asset_graph_requires_full_backup_and_audit_does_not_repin_it() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    let child = store.put_asset(b"nested preserved bytes").unwrap();
    let parent = store
        .put_asset(&serde_json::to_vec(&json!({"child":child})).unwrap())
        .unwrap();
    note(
        &mut store,
        session,
        json!({"action":"fixture","asset":parent}),
    );
    ready(&mut store, session);
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    drop(store);
    let blocked = run(&data, session, Some(&record), None, None).unwrap();
    assert_eq!(blocked["checks_passed"], false);
    let missing = blocked["unpreserved_asset_hashes"].as_array().unwrap();
    assert!(missing.contains(&json!(parent.sha256)) && missing.contains(&json!(child.sha256)));
    assert!(
        run(
            &data,
            session,
            Some(&record),
            None,
            blocked["plan_id"].as_str()
        )
        .is_err()
    );
    let copy = root.path().join("backup");
    backup(&data, &copy);
    let id = plan(&data, session, None, Some(&copy));
    run(&data, session, None, Some(&copy), Some(&id)).unwrap();
    let gc = retention::run(&data, None).unwrap();
    assert_eq!(gc["reclaimable_assets"], 2);
    retention::run(&data, gc["plan_id"].as_str()).unwrap();
    let store = Storage::open(&data, &workspace).unwrap();
    assert!(store.read_asset(&child).is_err());
    assert!(store.read_asset(&parent).is_err());
}
#[test]
fn session_retirement_schema_drift_and_external_consumers_remain_blocked_with_valid_backup() {
    for change in ["column", "consumer"] {
        let Fixture {
            root,
            data,
            workspace,
            mut store,
            session,
            ..
        } = fixture();
        if change == "column" {
            store
                .db
                .execute_batch("ALTER TABLE sessions ADD COLUMN extension TEXT")
                .unwrap();
        } else {
            let other = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
            store
                .enqueue_input(
                    other,
                    Uuid::new_v4(),
                    &format!("keep session-{session}.json"),
                )
                .unwrap();
        }
        ready(&mut store, session);
        drop(store);
        let copy = root.path().join("backup");
        backup(&data, &copy);
        let blocked = run(&data, session, None, Some(&copy), None).unwrap();
        assert_eq!(blocked["checks_passed"], false);
        assert!(
            run(
                &data,
                session,
                None,
                Some(&copy),
                blocked["plan_id"].as_str()
            )
            .is_err()
        );
        assert!(!data.join("maintenance").exists());
        let store = Storage::open(&data, &workspace).unwrap();
        assert!(store.get_session(session).is_ok());
    }
}

#[test]
fn session_retention_schema_error_uses_supported_range_without_writing() {
    let fixture = fixture();
    // Only the version marker matters here: the gate runs before session inspection.
    fixture
        .store
        .db
        .pragma_update(None, "user_version", 21)
        .unwrap();
    let journal = fixture.store.journal_path(fixture.session);
    drop(fixture.store);
    let database = fixture.data.join(DATABASE_NAME);
    let database_before = fs::read(&database).unwrap();
    let journal_before = fs::read(&journal).unwrap();

    let preflight = crate::storage::inspect_session_retention(&fixture.data, fixture.session, None)
        .unwrap_err();
    let retirement =
        crate::storage::retire_sessions(&fixture.data, &[fixture.session], None, None, None)
            .unwrap_err();
    assert_eq!(
        [preflight.to_string(), retirement.to_string()],
        [
            format!(
                "session retention preflight requires schema 22 through {DATABASE_SCHEMA_VERSION}; no migration is performed"
            ),
            format!(
                "session retention requires schema 22 through {DATABASE_SCHEMA_VERSION}; no migration is performed"
            ),
        ]
    );
    assert!(
        fs::read(database).unwrap() == database_before,
        "database changed"
    );
    assert_eq!(fs::read(journal).unwrap(), journal_before);
    assert!(!fixture.data.join("maintenance").exists());
}

#[test]
fn session_retirement_schema22_preview_is_readonly_and_core_migrates_without_retiring() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    super::legacy_schema::demote_schema_to(&store.db, 22, "PRAGMA user_version=22;").unwrap();
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    let journal = fs::read(store.journal_path(session)).unwrap();
    drop(store);
    let report = run(&data, session, Some(&record), None, None).unwrap();
    assert_eq!(report["database_schema_version"], 22);
    assert_eq!(report["purge_available"], false);
    assert!(run(&data, session, Some(&record), None, Some(&"0".repeat(64))).is_err());
    assert!(!data.join("maintenance").exists());
    let store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(store.schema_version(), DATABASE_SCHEMA_VERSION);
    assert!(receipt(&store, session).unwrap().is_none());
    assert_eq!(fs::read(store.journal_path(session)).unwrap(), journal);
}

#[test]
fn image_input_schema23_retirement_remains_available_without_offline_migration() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    // Build an actual v23 shape, not a current schema carrying only a v23 header.
    super::legacy_schema::demote_schema_to(&store.db, 23, "PRAGMA user_version=23;").unwrap();
    // The shared helper drops the v28 index definition; v23 had the same name
    // with a predicate that predates the archived column.
    store
        .db
        .execute_batch(
            "CREATE UNIQUE INDEX kb_change_proposals_one_pending
                ON kb_change_proposals(scope_id,target_item_id) WHERE status='pending_review';",
        )
        .unwrap();
    let record = root.path().join("schema23-record.zip");
    archive(&store, session, &record);
    drop(store);
    let id = plan(&data, session, Some(&record), None);
    run(&data, session, Some(&record), None, Some(&id)).unwrap();
    let store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(store.schema_version(), DATABASE_SCHEMA_VERSION);
    assert!(store.get_session(session).is_err());
}
#[test]
fn session_retirement_live_lock_stale_plan_and_invalid_evidence_have_no_deletion() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    assert!(run(&data, session, Some(&record), None, None).is_err());
    drop(store);
    let id = plan(&data, session, Some(&record), None);
    assert!(run(&data, session, Some(&record), None, Some(&"f".repeat(64))).is_err());
    let mut store = Storage::open(&data, &workspace).unwrap();
    store
        .create_session(Uuid::new_v4(), "unrelated new state")
        .unwrap();
    drop(store);
    assert!(
        run(&data, session, Some(&record), None, Some(&id))
            .unwrap_err()
            .to_string()
            .contains("plan changed")
    );
    assert!(!data.join("maintenance").exists());
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(run(&data, session, Some(&record), None, None).is_err());
}

#[test]
fn session_retirement_partial_completion_file_is_not_a_receipt_and_dangling_directory_is_rejected()
{
    let Fixture {
        root,
        data,
        workspace: _,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    drop(store);
    let id = plan(&data, session, Some(&record), None);
    assert!(
        run_inner(
            &data,
            session,
            Some(&record),
            None,
            Some(&id),
            Some(1),
            false,
            false
        )
        .is_err()
    );
    let prior = pending(&data, session);
    let audit = data
        .join("maintenance/session-retirement")
        .join(prior.operation_id.to_string());
    private_file(&audit.join(format!("completion-{}.pending", Uuid::new_v4())))
        .unwrap()
        .write_all(b"{\"partial\":")
        .unwrap();
    let id = plan(&data, session, Some(&record), None);
    run(&data, session, Some(&record), None, Some(&id)).unwrap();
    let directory = data.join("sessions").join(session.to_string());
    symlink(root.path().join("missing"), &directory).unwrap();
    assert!(
        run(&data, session, None, None, None)
            .unwrap_err()
            .to_string()
            .contains("unexpected session files")
    );
}
#[test]
fn session_retirement_resume_verifies_original_backup_contents_after_database_release() {
    let Fixture {
        root,
        data,
        workspace: _,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    drop(store);
    let original = root.path().join("original");
    backup(&data, &original);
    let id = plan(&data, session, None, Some(&original));
    assert!(
        run_inner(
            &data,
            session,
            None,
            Some(&original),
            Some(&id),
            Some(0),
            false,
            false
        )
        .is_err()
    );
    assert!(run(&data, session, None, None, None).is_err());
    let wrong = root.path().join("wrong");
    backup(&data, &wrong);
    assert!(
        run(&data, session, None, Some(&wrong), None)
            .unwrap_err()
            .to_string()
            .contains("differs from committed")
    );
    let moved = root.path().join("moved-original");
    fs::rename(&original, &moved).unwrap();
    let fresh = plan(&data, session, None, Some(&moved));
    let journal = moved
        .join("sessions")
        .join(session.to_string())
        .join("events.jsonl");
    let bytes = fs::read(&journal).unwrap();
    fs::write(&journal, b"changed preserved journal").unwrap();
    assert!(run(&data, session, None, Some(&moved), Some(&fresh)).is_err());
    assert_eq!(pending(&data, session).state, "committed");
    fs::write(&journal, bytes).unwrap();
    run(&data, session, None, Some(&moved), Some(&fresh)).unwrap();
}

#[test]
fn session_retirement_receipt_digests_are_not_live_asset_roots() {
    let Fixture {
        root,
        data,
        workspace,
        mut store,
        session,
        ..
    } = fixture();
    ready(&mut store, session);
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    drop(store);
    let id = plan(&data, session, Some(&record), None);
    run(&data, session, Some(&record), None, Some(&id)).unwrap();
    let prior = pending(&data, session);
    let bytes = fs::read(
        data.join("maintenance/session-retirement")
            .join(prior.operation_id.to_string())
            .join("intent.json"),
    )
    .unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let audit_copy = store.put_asset(&bytes).unwrap();
    assert_eq!(audit_copy.sha256, prior.audit_sha256);
    drop(store);
    let gc = retention::run(&data, None).unwrap();
    assert_eq!(gc["reclaimable_assets"], 1);
    retention::run(&data, gc["plan_id"].as_str()).unwrap();
    assert_eq!(
        run(&data, session, None, None, None).unwrap()["action"],
        "already_retired"
    );
}
#[test]
fn session_retirement_missing_reservation_blocks_pending_cleanup() {
    let Fixture {
        root,
        data,
        workspace: _,
        mut store,
        session,
        creation,
    } = fixture();
    ready(&mut store, session);
    let record = root.path().join("record.zip");
    archive(&store, session, &record);
    drop(store);
    let id = plan(&data, session, Some(&record), None);
    assert!(
        run_inner(
            &data,
            session,
            Some(&record),
            None,
            Some(&id),
            Some(0),
            false,
            false
        )
        .is_err()
    );
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    db.execute(
        "DELETE FROM retired_operation_ids WHERE id=?1",
        [creation.to_string()],
    )
    .unwrap();
    drop(db);
    assert!(
        run(&data, session, Some(&record), None, None)
            .unwrap_err()
            .to_string()
            .contains("reservations")
    );
    assert!(
        data.join("sessions")
            .join(session.to_string())
            .join("events.jsonl")
            .exists()
    );
}

#[test]
fn session_retirement_dependency_edges_belong_to_the_consuming_task_not_its_source() {
    let Fixture {
        root,
        data,
        workspace: _,
        mut store,
        session,
        ..
    } = fixture();
    let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
    let source_team = store.ensure_team(session).unwrap().id;
    let consumer_team = store.ensure_team(consumer).unwrap().id;
    let source_task = Uuid::new_v4();
    let consumer_task = Uuid::new_v4();
    for (task, team) in [(source_task, source_team), (consumer_task, consumer_team)] {
        store.db.execute("INSERT INTO team_tasks(id,team_id,subject,status,created_at,updated_at) VALUES(?1,?2,'dependency fixture','pending',?3,?3)",
            params![task.to_string(),team.to_string(),now_timestamp()]).unwrap();
    }
    store
        .db
        .execute(
            "INSERT INTO team_task_dependencies VALUES(?1,?2)",
            params![consumer_task.to_string(), source_task.to_string()],
        )
        .unwrap();
    ready(&mut store, session);
    drop(store);
    let copy = root.path().join("backup");
    backup(&data, &copy);
    let report = run(&data, session, None, Some(&copy), None).unwrap();
    assert_eq!(report["checks_passed"], false);
    assert_eq!(
        report["dependencies"]["owned_rows"]["team_task_dependencies"],
        0
    );
    assert!(
        report["dependencies"]["external_foreign_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["table"] == "team_task_dependencies")
    );
    assert!(
        run(
            &data,
            session,
            None,
            Some(&copy),
            report["plan_id"].as_str()
        )
        .is_err()
    );
    assert!(!data.join("maintenance").exists());
}

#[test]
fn session_retirement_gc_preserves_legacy_extension_and_unknown_receipt_columns() {
    for version in [22, 23] {
        let Fixture {
            root,
            data,
            workspace,
            mut store,
            session,
            ..
        } = fixture();
        if version == 23 {
            ready(&mut store, session);
            let record = root.path().join("record.zip");
            archive(&store, session, &record);
            drop(store);
            let id = plan(&data, session, Some(&record), None);
            run(&data, session, Some(&record), None, Some(&id)).unwrap();
            store = Storage::open(&data, &workspace).unwrap();
        }
        let reference = store
            .put_asset(b"extension must retain this content")
            .unwrap();
        if version == 22 {
            store.db.execute_batch("DROP TABLE retired_operation_ids; DROP TABLE session_retirements; CREATE TABLE session_retirements(asset TEXT); ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=22;").unwrap();
            store
                .db
                .execute(
                    "INSERT INTO session_retirements VALUES(?1)",
                    [&reference.sha256],
                )
                .unwrap();
        } else {
            store
                .db
                .execute_batch("ALTER TABLE session_retirements ADD COLUMN retained_asset TEXT")
                .unwrap();
            store
                .db
                .execute(
                    "UPDATE session_retirements SET retained_asset=?1",
                    [&reference.sha256],
                )
                .unwrap();
        }
        drop(store);
        let report = retention::run(&data, None).unwrap();
        assert_eq!(report["retained_assets"], 1, "schema {version}: {report}");
        assert_eq!(report["reclaimable_assets"], 0);
    }
}

#[test]
fn session_retirement_declared_but_missing_or_invalid_optional_bytes_are_not_preserved() {
    for variant in ["missing", "invalid"] {
        let Fixture {
            root,
            data,
            workspace: _,
            mut store,
            session,
            ..
        } = fixture();
        freeze(&mut store, session);
        ready(&mut store, session);
        let record = root.path().join("record.zip");
        archive(&store, session, &record);
        drop(store);
        let mut zip =
            zip::ZipArchive::new(std::io::Cursor::new(fs::read(&record).unwrap())).unwrap();
        let manifest: Value =
            serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
        let entry = manifest["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["required"] == false)
            .unwrap();
        let name = entry["name"].as_str().unwrap();
        let hash = entry["sha256"].clone();
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for index in 0..zip.len() {
            let mut file = zip.by_index(index).unwrap();
            if file.name() == name && variant == "missing" {
                continue;
            }
            writer
                .start_file(
                    file.name(),
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            if file.name() == name {
                writer.write_all(b"invalid diagnostic bytes").unwrap();
            } else {
                std::io::copy(&mut file, &mut writer).unwrap();
            }
        }
        let bytes = writer.finish().unwrap().into_inner();
        fs::write(&record, &bytes).unwrap();
        let verified = crate::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(verified["verified"], true);
        assert_eq!(verified["replay"]["replayable"], true);
        assert!(!verified["warnings"].as_array().unwrap().is_empty());
        let report = run(&data, session, Some(&record), None, None).unwrap();
        assert_eq!(report["archive"]["full_record_verified"], true);
        assert_eq!(report["checks_passed"], false);
        assert!(
            !report["archive"]["preserved_asset_hashes"]
                .as_array()
                .unwrap()
                .contains(&hash)
        );
        assert!(
            report["unpreserved_asset_hashes"]
                .as_array()
                .unwrap()
                .contains(&hash)
        );
        assert!(
            run(
                &data,
                session,
                Some(&record),
                None,
                report["plan_id"].as_str()
            )
            .is_err()
        );
        assert!(!data.join("maintenance").exists());
    }
}
