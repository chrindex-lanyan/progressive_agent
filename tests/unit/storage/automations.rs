use super::*;
use crate::storage::SaveAutomation;
use chrono::{DateTime, Utc};

fn time(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}
fn definition(session: Uuid) -> SaveAutomation {
    SaveAutomation {
        id: Uuid::new_v4(),
        session_id: session,
        expected_revision: 0,
        title: "daily check".into(),
        prompt: "Inspect the workspace".into(),
        due_at: "2026-11-08T08:00:00+08:00".into(),
        interval_seconds: Some(60),
        timezone: "Asia/Shanghai".into(),
        enabled: true,
    }
}

#[test]
fn automation_crud_cas_pause_delete_and_validation() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "schedule").unwrap().id;
    let args = definition(session);
    let a = s.automation_save(args.clone()).unwrap();
    assert_eq!(a.due_at, "2026-11-08T00:00:00.000Z");
    assert_eq!(s.automation_save(args.clone()).unwrap().revision, 1);
    let mut changed = args.clone();
    changed.prompt = "new task".into();
    assert_eq!(
        s.automation_save(changed.clone()).unwrap_err().code,
        CONFLICT
    );
    changed.expected_revision = 1;
    assert_eq!(s.automation_save(changed).unwrap().revision, 2);
    assert_eq!(
        s.automation_control(session, a.id, 1, false, false)
            .unwrap_err()
            .code,
        CONFLICT
    );
    s.automation_control(session, a.id, 2, false, false)
        .unwrap();
    assert!(
        !s.automation_claim(session, a.id, 3, time("2026-11-09T00:00:00Z"), None)
            .unwrap()
    );
    let resumed = s.automation_control(session, a.id, 3, true, false).unwrap();
    assert_eq!(resumed.revision, 4);
    s.automation_control(session, a.id, 4, false, true).unwrap();
    assert!(s.automation_list(session).unwrap().is_empty());
    assert!(
        !s.automation_claim(session, a.id, 4, time("2026-11-09T00:00:00Z"), None)
            .unwrap()
    );
    assert_eq!(s.automation_save(args.clone()).unwrap_err().code, CONFLICT);
    for prompt in ["", "  ", "/stop", "/compact", "/bogus"] {
        let mut invalid = definition(session);
        invalid.prompt = prompt.into();
        assert!(s.automation_save(invalid).is_err());
    }
    for interval in [0, 59, 31_536_001] {
        let mut invalid = definition(session);
        invalid.interval_seconds = Some(interval);
        assert!(s.automation_save(invalid).is_err());
    }
    let mut invalid = definition(session);
    invalid.due_at = "not a date".into();
    assert!(s.automation_save(invalid).is_err());
    assert!(!s.is_poisoned());
}

#[test]
fn automation_claim_coalesces_missed_intervals_and_survives_restart_once() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "schedule").unwrap().id;
    let a = s.automation_save(definition(session)).unwrap();
    let now = time("2026-11-08T01:00:30Z");
    assert!(
        s.automation_claim(session, a.id, a.revision, now, None)
            .unwrap()
    );
    assert_eq!(
        s.automation_get(session, a.id)
            .unwrap()
            .next_due_at
            .as_deref(),
        Some("2026-11-08T01:01:00.000Z")
    );
    let before = s.pending_inputs(session).unwrap().remove(0);
    drop(s);
    let mut s = Storage::open(&data, &workspace).unwrap();
    assert!(
        !s.automation_claim(session, a.id, a.revision, now, None)
            .unwrap()
    );
    assert_eq!(s.pending_inputs(session).unwrap().len(), 1);
    assert_eq!(s.pending_inputs(session).unwrap()[0].id, before.id);
    assert!(
        s.automation_due(time("2026-11-08T02:00:00Z"))
            .unwrap()
            .is_empty(),
        "no overlapping occurrence while queued"
    );
    let run = Uuid::new_v4();
    s.automation_start_inputs(session, &[before.id], run)
        .unwrap();
    assert_eq!(
        s.automation_runs(session, a.id, 0, 20).unwrap()[0].status,
        "running"
    );
    assert!(
        s.automation_finish_run(session, run, "failed", Some("budget_exhausted"))
            .unwrap()
    );
    assert!(!s.automation_get(session, a.id).unwrap().enabled);
    assert_eq!(
        s.automation_runs(session, a.id, 0, 20).unwrap()[0]
            .reason
            .as_deref(),
        Some("budget_exhausted")
    );
    assert!(
        !s.automation_finish_run(session, run, "completed", None)
            .unwrap()
    );
    assert_eq!(
        s.automation_runs(session, a.id, 0, 20).unwrap()[0].status,
        "needs_attention"
    );
}

#[test]
fn automation_claim_is_atomic_and_pause_after_claim_keeps_receipt() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "schedule").unwrap().id;
    let a = s.automation_save(definition(session)).unwrap();
    s.db.execute_batch("CREATE TRIGGER reject_occurrence BEFORE INSERT ON automation_runs BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(
        s.automation_claim(
            session,
            a.id,
            a.revision,
            time("2026-11-08T01:00:00Z"),
            None
        )
        .is_err()
    );
    drop(s);
    let mut s = Storage::open(&data, &workspace).unwrap();
    assert!(s.list_inputs(session).unwrap().is_empty());
    assert_eq!(s.automation_get(session, a.id).unwrap().revision, 1);
    s.db.execute_batch("DROP TRIGGER reject_occurrence")
        .unwrap();
    assert!(
        s.automation_claim(session, a.id, 1, time("2026-11-08T01:00:00Z"), None)
            .unwrap()
    );
    s.automation_control(session, a.id, 2, false, true).unwrap();
    assert_eq!(
        s.automation_runs(session, a.id, 0, 20).unwrap()[0].status,
        "queued"
    );
    assert_eq!(s.pending_inputs(session).unwrap().len(), 1);
}

#[test]
fn automation_stopped_and_missing_model_record_attention_without_inputs() {
    for reason in [None, Some("model_unavailable")] {
        let (_temp, data, workspace) = setup();
        let mut s = Storage::open(&data, &workspace).unwrap();
        let session = s.create_session(Uuid::new_v4(), "schedule").unwrap().id;
        let mut args = definition(session);
        args.interval_seconds = None;
        let a = s.automation_save(args).unwrap();
        if reason.is_none() {
            s.commit_controls_if_newer(
                session,
                VersionedControls {
                    revision: 1,
                    controls: SessionControls {
                        user_stopped: true,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        }
        assert!(
            !s.automation_claim(session, a.id, 1, time("2026-11-08T01:00:00Z"), reason)
                .unwrap()
        );
        assert!(s.pending_inputs(session).unwrap().is_empty());
        let r = s.automation_runs(session, a.id, 0, 20).unwrap().remove(0);
        assert_eq!(r.status, "needs_attention");
        assert_eq!(r.reason.as_deref(), Some(reason.unwrap_or("user_stopped")));
        assert!(r.input_id.is_none());
        let a = s.automation_get(session, a.id).unwrap();
        assert!(!a.enabled);
        assert!(a.next_due_at.is_none());
        assert!(
            s.automation_control(session, a.id, a.revision, true, false)
                .is_err()
        );
    }
}

#[test]
fn automation_schema19_migrates_and_cross_workspace_scheduler_is_scoped() {
    let (temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "legacy").unwrap().id;
    let input = s.enqueue_input(session, Uuid::new_v4(), "old").unwrap();
    super::legacy_schema::demote_schema_to(&s.db, 19,
        "DROP TABLE automation_runs; DROP TABLE automations; DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=19;",
    )
    .unwrap();
    drop(s);
    let mut s = Storage::open(&data, &workspace).unwrap();
    assert_eq!(s.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(s.list_inputs(session).unwrap()[0].id, input.id);
    let a = s.automation_save(definition(session)).unwrap();
    drop(s);
    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    let mut s = Storage::open(&data, &other).unwrap();
    assert!(
        s.automation_due(time("2026-11-08T01:00:00Z"))
            .unwrap()
            .is_empty()
    );
    assert!(s.automation_recovery_runs().unwrap().is_empty());
    let session2 = s.create_session(Uuid::new_v4(), "foreign").unwrap().id;
    let mut collision = definition(session2);
    collision.id = a.id;
    assert_eq!(s.automation_save(collision).unwrap_err().code, CONFLICT);
    assert!(!s.is_poisoned());
}

#[test]
fn automation_busy_sessions_do_not_starve_other_due_schedules() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    for _ in 0..18 {
        let session = s.create_session(Uuid::new_v4(), "busy").unwrap().id;
        s.automation_save(definition(session)).unwrap();
        s.enqueue_input(session, Uuid::new_v4(), "existing user task")
            .unwrap();
    }
    let session = s.create_session(Uuid::new_v4(), "idle").unwrap().id;
    let a = s.automation_save(definition(session)).unwrap();
    let due = s.automation_due(time("2026-11-08T01:00:00Z")).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, a.id);
}

#[test]
fn automation_editing_content_does_not_rearm_an_already_claimed_due_time() {
    for interval in [None, Some(60)] {
        let (_temp, data, workspace) = setup();
        let mut s = Storage::open(&data, &workspace).unwrap();
        let session = s.create_session(Uuid::new_v4(), "edit").unwrap().id;
        let mut args = definition(session);
        args.interval_seconds = interval;
        let a = s.automation_save(args.clone()).unwrap();
        s.automation_claim(session, a.id, 1, time("2026-11-08T01:00:00Z"), None)
            .unwrap();
        let claimed = s.automation_get(session, a.id).unwrap();
        args.expected_revision = claimed.revision;
        args.title = "renamed".into();
        args.enabled = claimed.enabled;
        let edited = s.automation_save(args.clone()).unwrap();
        assert_eq!(edited.next_due_at, claimed.next_due_at);
        if interval.is_none() {
            args.expected_revision = edited.revision;
            args.enabled = true;
            assert_eq!(s.automation_save(args.clone()).unwrap_err().code, CONFLICT);
            args.due_at = "2026-11-10T00:00:00Z".into();
            assert!(s.automation_save(args).unwrap().enabled);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn automation_real_storage_backup_restores_definitions_and_receipts() {
    let (temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "backup").unwrap().id;
    let a = s.automation_save(definition(session)).unwrap();
    s.automation_claim(session, a.id, 1, time("2026-11-08T01:00:00Z"), None)
        .unwrap();
    let before = s.automation_runs(session, a.id, 0, 20).unwrap();
    drop(s);
    let backup = temp.path().join("backup");
    let restored = temp.path().join("restored");
    for args in [
        vec![
            "backup",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            backup.to_str().unwrap(),
        ],
        vec![
            "restore",
            "--backup",
            backup.to_str().unwrap(),
            "--output",
            restored.to_str().unwrap(),
        ],
    ] {
        let output = std::process::Command::new("python3")
            .args(["-B", "scripts/offline_backup.py"])
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let restored = Storage::open(&restored, &workspace).unwrap();
    assert_eq!(restored.schema_version(), DATABASE_SCHEMA_VERSION);
    same(
        &before,
        &restored.automation_runs(session, a.id, 0, 20).unwrap(),
    );
    assert_eq!(
        restored.pending_inputs(session).unwrap()[0].id,
        before[0].input_id.unwrap()
    );
    assert_eq!(restored.automation_get(session, a.id).unwrap().revision, 2);
}
