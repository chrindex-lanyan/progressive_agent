use super::*;
#[path = "job_notifications.rs"]
mod job_notification_tests;
use super::legacy_schema;
use crate::plan::PlanItemInput;
use tempfile::TempDir;

#[path = "images.rs"]
mod image_tests;
#[path = "questions.rs"]
mod question_tests;

fn setup() -> (TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    (root, data, workspace)
}

#[test]
fn unsigned_event_encoding_matches_legacy_canonical_bytes() {
    let mut buffer = vec![0xff; 4096];
    for schema_version in [1, 2] {
        let mut event = JournalEvent {
            schema_version,
            event_id: Uuid::from_u128(0xa1b2),
            session_id: Uuid::from_u128(0xc3d4),
            seq: "1".into(),
            kind: "session.created".into(),
            created_at: "2025-12-01T03:04:05.006Z".into(),
            payload: serde_json::from_str(
                r#"{"雪":[{"z":-0.0,"a":"引号\"、反斜杠\\、控制符\n\t\u0000\u001f"},true,null,false],
                    "a":[9223372036854775807,18446744073709551615,-9223372036854775808,
                         1.0,1e-200,1.7976931348623157e308,[],{}],"\\键":"🙂"}"#,
            )
            .unwrap(),
            checksum: (schema_version == 2).then(|| "excluded checksum".into()),
        };
        let mut unsigned = event.clone();
        unsigned.checksum = None;
        let expected =
            serde_json::to_vec(&canonical_value(&serde_json::to_value(unsigned).unwrap())).unwrap();
        encode_unsigned_event(&event, &mut buffer).unwrap();
        assert_eq!(buffer, expected);
        let digest = event_digest_into(&event, &mut buffer).unwrap();
        assert_eq!(digest, format!("{:x}", Sha256::digest(&expected)));

        event.checksum = (schema_version == 2).then_some(digest);
        validate_event(&event, &mut buffer).unwrap();
        event.payload["雪"][0]["a"] = json!("tampered");
        if schema_version == 2 {
            assert_eq!(
                validate_event(&event, &mut buffer).unwrap_err().to_string(),
                "event checksum mismatch"
            );
        }
    }
}

#[test]
fn failed_schema_read_keeps_persisted_read_only_permission_and_revision() {
    use crate::permission::PermissionMode;

    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "restricted")
        .unwrap()
        .id;
    let record = store
        .apply_session_action(
            session,
            Uuid::new_v4(),
            SessionAction::SetPermissionMode {
                mode: PermissionMode::ReadOnly,
                expected_revision: 0,
                confirm_dangerous: false,
            },
        )
        .unwrap();
    let revision = record.metadata.revision;
    store.deny_schema_version_pragma();
    assert_eq!(
        store.session_metadata(session).unwrap_err().code,
        crate::wire::STORAGE_ERROR
    );
    let operation = Uuid::new_v4();
    assert_eq!(
        store
            .apply_session_action(
                session,
                operation,
                SessionAction::SetPrompt {
                    prompt: Some("ordinary edit".into()),
                    mode: crate::prompts::PromptMode::Override,
                },
            )
            .unwrap_err()
            .code,
        crate::wire::STORAGE_ERROR
    );
    assert!(store.session_action_status(operation).unwrap().is_none());
    // The fixture denies only PRAGMA, so verify the actual row without that read.
    let (mode, stored_revision, prompt): (String, u64, Option<String>) = store
        .db
        .query_row(
            "SELECT permission_mode,revision,system_prompt FROM session_metadata WHERE session_id=?1",
            [session.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (mode.as_str(), stored_revision, prompt),
        ("read-only", revision, None)
    );
}

fn same<T: Serialize>(left: &T, right: &T) {
    assert_eq!(
        serde_json::to_value(left).unwrap(),
        serde_json::to_value(right).unwrap()
    );
}

fn draft(session: Uuid, kind: &str, payload: Value) -> EventDraft {
    EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: kind.into(),
        created_at: now_timestamp(),
        payload,
    }
}

fn committed(storage: &mut Storage, draft: EventDraft) -> JournalEvent {
    match storage.append(draft) {
        AppendOutcome::Committed(event) => event,
        other => panic!("expected committed, got {other:?}"),
    }
}

fn plan_input(title: &str, status: Option<&str>) -> PlanItemInput {
    PlanItemInput {
        id: None,
        title: title.into(),
        detail: String::new(),
        status: status.map(str::to_owned),
        depends_on: Vec::new(),
        revision: None,
        blocked_reason: None,
        waiting_for: None,
        unblock_condition: None,
    }
}

#[test]
fn plan_v6_fields_blocked_validation_completed_and_metadata() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "plan v6")
        .unwrap()
        .id;
    let empty = storage.plan(session).unwrap();
    assert_eq!(empty.revision, 0);
    assert_eq!(empty.reminder_interval_sec, 600);
    assert!(empty.last_reminded_at.is_none());
    assert!(empty.last_checked_turn_id.is_none());

    let blocked_input: PlanItemInput = serde_json::from_value(json!({
        "id": Uuid::new_v4(),
        "title": "waiting on operator",
        "detail": "needs an external decision",
        "status": "blocked",
        "blocked_reason": "approval missing",
        "waiting_on": "operator",
        "unblock_condition": "operator approves"
    }))
    .unwrap();
    assert_eq!(blocked_input.waiting_for.as_deref(), Some("operator"));

    let plan = storage
        .set_plan(session, Some(0), &[blocked_input])
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.reminder_interval_sec, 600);
    assert!(
        plan.last_reminded_at.is_none(),
        "a fully explained blocked node is waiting, not actionable"
    );
    assert!(plan.last_checked_turn_id.is_none());
    let blocked = &plan.items[0];
    assert_eq!(blocked.detail, "needs an external decision");
    assert_eq!(blocked.order_index, 0);
    assert_eq!(blocked.blocked_reason.as_deref(), Some("approval missing"));
    assert_eq!(blocked.waiting_for.as_deref(), Some("operator"));
    assert_eq!(
        blocked.unblock_condition.as_deref(),
        Some("operator approves")
    );
    assert!(blocked.completed_at.is_none());

    // blocked requires a reason; a rejected full replacement keeps the
    // previous plan and revision intact.
    let missing = plan_input("blocked missing fields", Some("blocked"));
    assert_eq!(
        storage
            .set_plan(session, Some(1), &[missing])
            .unwrap_err()
            .code,
        -32602
    );
    assert_eq!(storage.plan(session).unwrap().revision, 1);
    assert_eq!(storage.plan(session).unwrap().items[0].id, blocked.id);

    // Non-blocked items clear all three fields even if supplied.
    let blocked_id = blocked.id;
    let mut pending = plan_input("pending", Some("pending"));
    pending.id = Some(blocked_id);
    pending.blocked_reason = Some("stale".into());
    pending.waiting_for = Some("stale".into());
    pending.unblock_condition = Some("stale".into());
    let plan = storage.set_plan(session, Some(1), &[pending]).unwrap();
    assert_eq!(plan.revision, 2);
    assert!(plan.items[0].blocked_reason.is_none());
    assert!(plan.items[0].waiting_for.is_none());
    assert!(plan.items[0].unblock_condition.is_none());

    // done sets completed_at; keeping done preserves it; leaving done clears it.
    let mut done = plan_input("done", Some("done"));
    done.id = Some(blocked_id);
    let plan = storage.set_plan(session, Some(2), &[done.clone()]).unwrap();
    let first_completed = plan.items[0].completed_at.clone().unwrap();
    assert!(!first_completed.is_empty());
    let plan = storage.set_plan(session, Some(3), &[done]).unwrap();
    assert_eq!(
        plan.items[0].completed_at.as_deref(),
        Some(first_completed.as_str())
    );
    let mut in_progress = plan_input("again", Some("in_progress"));
    in_progress.id = Some(blocked_id);
    let plan = storage.set_plan(session, Some(4), &[in_progress]).unwrap();
    assert!(plan.items[0].completed_at.is_none());

    // Reminder metadata is independent of plan revision and is not reset by a
    // later ongoing set.
    storage
        .db
        .execute(
            "UPDATE session_plans SET last_reminded_at='2026-01-01T00:00:00Z',
                    last_checked_turn_id='turn-1' WHERE session_id=?1",
            [session.to_string()],
        )
        .unwrap();
    let plan = storage.plan(session).unwrap();
    assert_eq!(plan.revision, 5);
    assert_eq!(
        plan.last_reminded_at.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(plan.last_checked_turn_id.as_deref(), Some("turn-1"));
    let mut update = plan_input("updated", Some("pending"));
    update.id = Some(blocked_id);
    let plan = storage.set_plan(session, Some(5), &[update]).unwrap();
    assert_eq!(plan.revision, 6);
    assert_eq!(
        plan.last_reminded_at.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(plan.last_checked_turn_id.as_deref(), Some("turn-1"));
    assert_eq!(plan.reminder_interval_sec, 600);
}

#[test]
fn plan_actionable_baseline_transitions_reset_on_new_actionable_work() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "baseline")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    let mut pending = plan_input("pending", Some("pending"));
    pending.id = Some(id);
    let plan = storage
        .set_plan(session, Some(0), &[pending.clone()])
        .unwrap();
    let first = plan
        .last_reminded_at
        .clone()
        .expect("empty -> pending seeds");
    let plan = storage.set_plan(session, Some(1), &[pending]).unwrap();
    assert_eq!(
        plan.last_reminded_at.as_deref(),
        Some(first.as_str()),
        "continuous pending edits keep the baseline"
    );

    let mut blocked = plan_input("blocked", Some("blocked"));
    blocked.id = Some(id);
    blocked.blocked_reason = Some("external".into());
    blocked.waiting_for = Some("operator".into());
    blocked.unblock_condition = Some("approved".into());
    let plan = storage.set_plan(session, Some(2), &[blocked]).unwrap();
    assert_eq!(plan.last_reminded_at.as_deref(), Some(first.as_str()));
    storage
        .db
        .execute(
            "UPDATE session_plans SET last_reminded_at='sentinel-blocked' WHERE session_id=?1",
            [session.to_string()],
        )
        .unwrap();
    let mut pending2 = plan_input("pending again", Some("pending"));
    pending2.id = Some(id);
    let plan = storage.set_plan(session, Some(3), &[pending2]).unwrap();
    assert_ne!(
        plan.last_reminded_at.as_deref(),
        Some("sentinel-blocked"),
        "valid blocked -> pending resets the baseline"
    );

    let mut done = plan_input("done", Some("done"));
    done.id = Some(id);
    let plan = storage.set_plan(session, Some(4), &[done]).unwrap();
    assert!(
        plan.last_reminded_at.is_some(),
        "non-actionable plans preserve the old baseline"
    );
    storage
        .db
        .execute(
            "UPDATE session_plans SET last_reminded_at='sentinel-done' WHERE session_id=?1",
            [session.to_string()],
        )
        .unwrap();
    let mut after_done = plan_input("after done", Some("pending"));
    after_done.id = Some(id);
    let plan = storage.set_plan(session, Some(5), &[after_done]).unwrap();
    assert_ne!(
        plan.last_reminded_at.as_deref(),
        Some("sentinel-done"),
        "done -> pending resets the baseline"
    );

    let empty_session = storage
        .create_session(Uuid::new_v4(), "empty baseline")
        .unwrap()
        .id;
    assert!(
        storage
            .plan(empty_session)
            .unwrap()
            .last_reminded_at
            .is_none()
    );
    let plan = storage
        .set_plan(
            empty_session,
            Some(0),
            &[plan_input("new", Some("pending"))],
        )
        .unwrap();
    assert!(
        plan.last_reminded_at.is_some(),
        "empty -> pending seeds a baseline"
    );
}

#[test]
fn v5_plan_migrates_to_v9_without_fabricating_blocked_or_completed() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "v5 plan")
        .unwrap()
        .id;
    let pending = plan_input("pending", Some("pending"));
    let mut done = plan_input("done", Some("done"));
    done.id = Some(Uuid::new_v4());
    let blocked_id = Uuid::new_v4();
    let mut blocked = plan_input("old blocked", Some("blocked"));
    blocked.id = Some(blocked_id);
    blocked.blocked_reason = Some("old reason".into());
    blocked.waiting_for = Some("old waiter".into());
    blocked.unblock_condition = Some("old condition".into());
    let plan = storage
        .set_plan(session, Some(0), &[pending, done, blocked])
        .unwrap();
    let done_id = plan.items[1].id;
    assert!(plan.items[1].completed_at.is_some());
    legacy_schema::demote_schema_to(&storage.db, 5,
            "DROP TABLE tasknode_reminder_occurrences; DROP TABLE tasknode_wakes;
             ALTER TABLE plan_items DROP COLUMN completed_at;
             ALTER TABLE plan_items DROP COLUMN unblock_condition;
             ALTER TABLE plan_items DROP COLUMN waiting_for;
             ALTER TABLE plan_items DROP COLUMN blocked_reason;
             ALTER TABLE plan_items DROP COLUMN detail;
             ALTER TABLE session_plans DROP COLUMN last_checked_turn_id;
             ALTER TABLE session_plans DROP COLUMN last_reminded_at;
             ALTER TABLE session_plans DROP COLUMN reminder_interval_sec;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=5;",
        )
        .unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let plan = storage.plan(session).unwrap();
    let other = storage.create_session(Uuid::new_v4(), "other").unwrap().id;
    let view = storage.team_view(session).unwrap();
    assert!(view.team.is_none());
    assert_eq!(view.plan, plan);
    assert!(storage.team_view(other).unwrap().plan.items.is_empty());
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.reminder_interval_sec, 600);
    assert!(
        plan.last_reminded_at.is_some(),
        "an old actionable plan gets a migration baseline"
    );
    assert!(plan.last_checked_turn_id.is_none());
    assert_eq!(plan.items.len(), 3);
    assert_eq!(plan.items[0].title, "pending");
    assert_eq!(plan.items[0].detail, "");
    assert_eq!(plan.items[0].order_index, 0);
    assert_eq!(plan.items[1].id, done_id);
    assert_eq!(plan.items[1].status, "done");
    assert!(
        plan.items[1].completed_at.is_none(),
        "old v5 done rows must not fabricate completion time"
    );
    assert_eq!(plan.items[2].id, blocked_id);
    assert_eq!(plan.items[2].status, "blocked");
    assert!(
        plan.items[2].blocked_reason.is_none()
            && plan.items[2].waiting_for.is_none()
            && plan.items[2].unblock_condition.is_none(),
        "old v5 blocked rows must not fabricate missing fields"
    );
    let wake_tables: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'
             AND name IN ('tasknode_wakes','tasknode_reminder_occurrences')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(wake_tables, 2);
}

#[test]
fn schema9_migrates_v3_without_rewriting_history_or_user_inputs() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let op = Uuid::new_v4();
    let session = storage.create_session(op, "v3").unwrap();
    let input = storage
        .enqueue_input(session.id, Uuid::new_v4(), "original")
        .unwrap();
    let serialized = serde_json::to_value(&input).unwrap();
    assert!(serialized.get("origin").is_none());
    let legacy: InputRecord = serde_json::from_value(serialized.clone()).unwrap();
    assert_eq!(legacy.origin, InputOrigin::User);
    let bytes = fs::read(storage.journal_path(session.id)).unwrap();
    legacy_schema::demote_schema_to(&storage.db, 3, "DROP TABLE verification_aliases; DROP TABLE business_audits;
            DROP TABLE session_metadata; ALTER TABLE inputs DROP COLUMN origin; DROP TABLE team_member_runs; DROP TABLE tasknode_reminder_occurrences; DROP TABLE tasknode_wakes; DROP TABLE plan_items; DROP TABLE session_plans; DROP TABLE board_locks; DROP TABLE board_history; DROP TABLE board_entries; DROP TABLE team_task_dependencies; DROP TABLE team_tasks; DROP TABLE team_messages; DROP TABLE team_members; DROP TABLE teams; DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=3;").unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 2);
    assert_eq!(fs::read(storage.journal_path(session.id)).unwrap(), bytes);
    same(
        &session,
        &storage
            .create_session_with_selection(op, "v3", None)
            .unwrap(),
    );
    assert_eq!(
        serde_json::to_value(&storage.list_inputs(session.id).unwrap()[0]).unwrap(),
        serialized
    );
    assert_eq!(storage.session_metadata(session.id).unwrap().revision, 0);
    assert_eq!(
        storage.session_metadata(session.id).unwrap().lifecycle,
        SessionLifecycle::Active
    );
}

#[test]
fn lifecycle_is_independent_restorable_and_old_actions_do_not_reapply() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let create_op = Uuid::new_v4();
    let session = storage.create_session(create_op, "lifecycle").unwrap();
    storage
        .set_session_status(session.id, "needs_review")
        .unwrap();
    for flag in [
        ControlFlag::UserStopped,
        ControlFlag::BudgetExhausted,
        ControlFlag::NeedsReview,
    ] {
        storage.set_control(session.id, flag, true).unwrap();
    }
    let controls = storage.controls_versioned(session.id).unwrap();
    let input = storage
        .enqueue_input(session.id, Uuid::new_v4(), "queued before archive")
        .unwrap();
    let snapshot = committed(
        &mut storage,
        draft(
            session.id,
            "request.snapshot",
            json!({"input_ids":[input.id]}),
        ),
    );
    let asset = storage.put_asset(b"preserved").unwrap();
    let archive = storage
        .apply_session_action(session.id, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    assert_eq!(archive.metadata.revision, 1);
    assert_eq!(
        storage.get_session(session.id).unwrap().status,
        "needs_review"
    );
    assert!(storage.list_sessions().unwrap().is_empty());
    assert_eq!(storage.list_all_sessions().unwrap().len(), 1);
    assert_eq!(storage.list_sessions_lifecycle(None).unwrap().len(), 1);
    assert_eq!(
        storage
            .list_sessions_lifecycle(Some(SessionLifecycle::Archived))
            .unwrap()
            .len(),
        1
    );
    assert!(
        storage
            .enqueue_input(session.id, Uuid::new_v4(), "new")
            .is_err()
    );
    same(
        &input,
        &storage
            .enqueue_input(session.id, input.operation_id, &input.content)
            .unwrap(),
    );
    assert!(storage.create_run(session.id, Uuid::new_v4()).is_err());
    assert!(
        storage
            .consume_inputs(session.id, &[input.id], snapshot.event_id)
            .is_err()
    );
    assert!(matches!(
        storage.append(draft(session.id, "tool.started", json!({}))),
        AppendOutcome::RejectedBeforeWrite(_)
    ));
    assert!(
        storage
            .apply_session_action(
                session.id,
                Uuid::new_v4(),
                SessionAction::SetPrompt {
                    prompt: Some("x".into()),
                    mode: crate::prompts::PromptMode::Override,
                }
            )
            .is_err()
    );
    storage
        .apply_session_action(session.id, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    assert_eq!(storage.read_asset(&asset).unwrap(), b"preserved");
    assert!(!storage.events(session.id, 0, 1000).unwrap().is_empty());
    storage
        .apply_session_action(session.id, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    same(
        &archive,
        &storage
            .apply_session_action(session.id, archive.operation_id, SessionAction::Archive)
            .unwrap(),
    );
    assert_eq!(
        storage.session_metadata(session.id).unwrap().lifecycle,
        SessionLifecycle::Active
    );
    assert_eq!(storage.session_metadata(session.id).unwrap().revision, 3);
    assert_eq!(
        storage.controls_versioned(session.id).unwrap().revision,
        controls.revision
    );
    same(&storage.controls(session.id).unwrap(), &controls.controls);
    same(
        &session,
        &storage.create_session(create_op, "lifecycle").unwrap(),
    );
    assert!(
        storage
            .apply_session_action(session.id, archive.operation_id, SessionAction::Delete)
            .is_err()
    );
    drop(storage);
    let scans = crate::storage::journal_scan_count_for_test();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(crate::storage::journal_scan_count_for_test() - scans, 1);
    assert_eq!(storage.session_metadata(session.id).unwrap().revision, 3);
    same(&storage.controls(session.id).unwrap(), &controls.controls);
    assert_eq!(
        storage
            .session_action_status(archive.operation_id)
            .unwrap()
            .unwrap(),
        archive
    );
}

#[test]
fn all_new_session_actions_reject_active_and_waiting_runs() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage.create_session(Uuid::new_v4(), "busy").unwrap().id;
    let run = storage.create_run(sid, Uuid::new_v4()).unwrap();
    for status in ["active", "waiting_approval"] {
        storage.update_run(run.id, status, 0, 0, None).unwrap();
        for action in [
            SessionAction::Archive,
            SessionAction::Delete,
            SessionAction::Restore,
            SessionAction::SelectModel {
                selection: ModelSelection {
                    provider_id: "p".into(),
                    model_id: "m".into(),
                },
            },
            SessionAction::SetPrompt {
                prompt: None,
                mode: crate::prompts::PromptMode::Override,
            },
        ] {
            assert!(
                storage
                    .apply_session_action(sid, Uuid::new_v4(), action)
                    .is_err()
            );
        }
    }
    assert_eq!(storage.session_metadata(sid).unwrap().revision, 0);
    assert_eq!(storage.events(sid, 0, 1000).unwrap().len(), 1);
}

// Build a separate pre-rollout creation operation, without rewriting even a
// synthetic journal. Production recovery and validation must accept its bytes.
impl Storage {
    pub(crate) fn seed_unmarked_test_session(
        &mut self,
        template: Uuid,
        operation: Uuid,
    ) -> SessionInfo {
        let mut old = self.operation_for_session(template).unwrap().unwrap();
        let mut session: SessionInfo =
            serde_json::from_value(old.event.payload["session"].clone()).unwrap();
        session.id = Uuid::new_v4();
        old.id = operation;
        old.session_id = session.id;
        old.event_id = Uuid::new_v4();
        old.state = "prepared".into();
        old.event.session_id = session.id;
        old.event.event_id = old.event_id;
        old.event.payload["operation_id"] = json!(operation);
        old.event.payload["session"] = json!(session);
        old.event
            .payload
            .as_object_mut()
            .unwrap()
            .remove("tool_description_version");
        old.event.checksum = Some(event_digest(&old.event).unwrap());
        self.prepare(&session, &old, false, false).unwrap();
        self.finish_operation(&old).unwrap()
    }
}

#[test]
fn tool_label_generations_survive_creation_retry_and_reopen_without_rewriting() {
    let (_temp, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let operations = [Uuid::new_v4(), Uuid::new_v4()];
    let new = store.create_session(operations[0], "fixture").unwrap();
    let old = store.seed_unmarked_test_session(new.id, operations[1]);
    let frozen = [new.id, old.id].map(|id| fs::read(store.journal_path(id)).unwrap());
    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    for ((session, op), bytes) in [new.id, old.id].into_iter().zip(operations).zip(frozen) {
        assert_eq!(store.create_session(op, "fixture").unwrap().id, session);
        assert_eq!(fs::read(store.journal_path(session)).unwrap(), bytes);
        let events = store.events(session, 0, 3).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].payload.get("tool_description_version"),
            (session == new.id).then_some(&json!(2))
        );
    }
}

#[test]
fn workspace_note_snapshot_survives_prepared_creation_recovery_and_retry() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let path = store
        .prepare_workspace_note_dir()
        .unwrap()
        .join(crate::workspace_note::FILE_NAME);
    fs::write(&path, "启动时的备忘").unwrap();
    let operation = Uuid::new_v4();
    let digest = creation_digest(store.workspace_id, "test", None).unwrap();
    let (session, prepared) = store
        .new_session_operation(operation, "test".into(), None, true, false, digest)
        .unwrap();
    store.prepare(&session, &prepared, false, false).unwrap();
    drop(store);

    fs::write(&path, " \n ").unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        store.create_session(operation, "test").unwrap().id,
        session.id
    );
    let first = &store.events(session.id, 0, 1).unwrap()[0];
    assert!(!first.payload.to_string().contains("启动时的备忘"));
    let asset = serde_json::from_value(first.payload["workspace_note_asset"].clone()).unwrap();
    assert_eq!(store.read_asset(&asset).unwrap(), "启动时的备忘".as_bytes());
    let blank = store.create_session(Uuid::new_v4(), "blank").unwrap();
    assert!(
        store.events(blank.id, 0, 1).unwrap()[0]
            .payload
            .get("workspace_note_asset")
            .is_none()
    );
}

#[test]
fn selection_creation_is_frozen_and_none_keeps_legacy_digest() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let selection = ModelSelection {
        provider_id: "provider_1".into(),
        model_id: "model.v-2".into(),
    };
    let operation = Uuid::new_v4();
    let session = storage
        .create_session_with_selection(operation, "chosen", Some(selection.clone()))
        .unwrap();
    assert_eq!(
        storage.session_metadata(session.id).unwrap().selection,
        Some(selection.clone())
    );
    assert!(storage.create_session(operation, "chosen").is_err());
    let next = ModelSelection {
        provider_id: "other".into(),
        model_id: "m".into(),
    };
    storage
        .apply_session_action(
            session.id,
            Uuid::new_v4(),
            SessionAction::SelectModel {
                selection: next.clone(),
            },
        )
        .unwrap();
    let before = fs::read(storage.journal_path(session.id)).unwrap();
    same(
        &session,
        &storage
            .create_session_with_selection(operation, "chosen", Some(selection.clone()))
            .unwrap(),
    );
    assert!(
        storage
            .create_session_with_selection(operation, "chosen", Some(next.clone()))
            .is_err()
    );
    assert_eq!(
        storage.session_metadata(session.id).unwrap().selection,
        Some(next)
    );
    assert_eq!(fs::read(storage.journal_path(session.id)).unwrap(), before);
    let legacy_op = Uuid::new_v4();
    let legacy = storage
        .create_session_with_selection(legacy_op, "legacy", None)
        .unwrap();
    let frozen = storage.find_operation(legacy_op).unwrap().unwrap();
    assert_eq!(
        frozen.digest,
        semantic_digest(storage.workspace_id, "legacy").unwrap()
    );
    assert!(frozen.event.payload.get("selection").is_none());
    same(
        &legacy,
        &storage.create_session(legacy_op, "legacy").unwrap(),
    );
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    same(
        &session,
        &storage
            .create_session_with_selection(operation, "chosen", Some(selection))
            .unwrap(),
    );
}

#[test]
fn selection_prompt_limits_empty_override_and_debug_redaction() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage
        .create_session(Uuid::new_v4(), "settings")
        .unwrap()
        .id;
    for id in [
        "".to_owned(),
        "a".repeat(129),
        "with space".into(),
        "非ASCII".into(),
        "slash/model".into(),
    ] {
        assert!(
            storage
                .create_session_with_selection(
                    Uuid::new_v4(),
                    "bad",
                    Some(ModelSelection {
                        provider_id: id,
                        model_id: "m".into()
                    })
                )
                .is_err()
        );
    }
    storage
        .apply_session_action(
            sid,
            Uuid::new_v4(),
            SessionAction::SelectModel {
                selection: ModelSelection {
                    provider_id: "a".repeat(128),
                    model_id: "_a.b-c".into(),
                },
            },
        )
        .unwrap();
    let secret = "private-system-prompt";
    let action = SessionAction::SetPrompt {
        prompt: Some(secret.into()),
        mode: crate::prompts::PromptMode::Override,
    };
    assert!(!format!("{action:?}").contains(secret));
    let record = storage
        .apply_session_action(sid, Uuid::new_v4(), action)
        .unwrap();
    assert!(!format!("{record:?}").contains(secret));
    assert!(!format!("{:?}", record.metadata).contains(secret));
    assert!(serde_json::to_string(&record).unwrap().contains(secret));
    assert!(!format!("{:?}", action_draft(&record)).contains(secret));
    assert!(
        !format!(
            "{:?}",
            storage.event_status(sid, record.event_id).unwrap().unwrap()
        )
        .contains(secret)
    );
    let append_operation = Uuid::new_v4();
    let append_action = SessionAction::SetPrompt {
        prompt: Some("session suffix".into()),
        mode: crate::prompts::PromptMode::Append,
    };
    let appended = storage
        .apply_session_action(sid, append_operation, append_action.clone())
        .unwrap();
    assert_eq!(
        appended.metadata.prompt_mode,
        crate::prompts::PromptMode::Append
    );
    assert_eq!(
        appended.metadata.system_prompt.as_deref(),
        Some("session suffix")
    );
    same(
        &appended,
        &storage
            .apply_session_action(sid, append_operation, append_action)
            .unwrap(),
    );
    assert!(
        storage
            .apply_session_action(
                sid,
                append_operation,
                SessionAction::SetPrompt {
                    prompt: Some("session suffix".into()),
                    mode: crate::prompts::PromptMode::Override,
                },
            )
            .is_err()
    );
    storage
        .apply_session_action(
            sid,
            Uuid::new_v4(),
            SessionAction::SetPrompt {
                prompt: Some(String::new()),
                mode: crate::prompts::PromptMode::Override,
            },
        )
        .unwrap();
    let empty = storage.session_metadata(sid).unwrap();
    assert_eq!(empty.system_prompt, Some(String::new()));
    assert_eq!(empty.prompt_mode, crate::prompts::PromptMode::Override);
    storage
        .apply_session_action(
            sid,
            Uuid::new_v4(),
            SessionAction::SetPrompt {
                prompt: None,
                mode: crate::prompts::PromptMode::Override,
            },
        )
        .unwrap();
    let cleared = storage.session_metadata(sid).unwrap();
    assert_eq!(cleared.system_prompt, None);
    assert_eq!(cleared.prompt_mode, crate::prompts::PromptMode::Override);
    assert!(
        storage
            .apply_session_action(
                sid,
                Uuid::new_v4(),
                SessionAction::SetPrompt {
                    prompt: None,
                    mode: crate::prompts::PromptMode::Append,
                },
            )
            .is_err()
    );
    storage
        .apply_session_action(
            sid,
            Uuid::new_v4(),
            SessionAction::SetPrompt {
                prompt: Some("\0".repeat(MAX_INPUT_BYTES)),
                mode: crate::prompts::PromptMode::Override,
            },
        )
        .unwrap();
    assert!(
        storage
            .apply_session_action(
                sid,
                Uuid::new_v4(),
                SessionAction::SetPrompt {
                    prompt: Some("x".repeat(MAX_INPUT_BYTES + 1)),
                    mode: crate::prompts::PromptMode::Override,
                }
            )
            .is_err()
    );
    for kind in [
        "session.archived",
        "session.deleted",
        "session.restored",
        "session.settings.changed",
    ] {
        assert_eq!(event_impact(kind), Some("audit_only"));
    }
}

#[test]
fn legacy_prompt_json_defaults_to_override() {
    let session = Uuid::new_v4();
    let metadata: SessionMetadata = serde_json::from_value(json!({
        "session_id": session,
        "lifecycle": "active",
        "selection": null,
        "system_prompt": "legacy body",
        "revision": 0
    }))
    .unwrap();
    assert_eq!(metadata.prompt_mode, crate::prompts::PromptMode::Override);
    assert_eq!(metadata.system_prompt.as_deref(), Some("legacy body"));
    let action: SessionAction = serde_json::from_value(json!({
        "type": "set_prompt",
        "prompt": "legacy body"
    }))
    .unwrap();
    assert!(matches!(
        action,
        SessionAction::SetPrompt {
            mode: crate::prompts::PromptMode::Override,
            ..
        }
    ));
}

#[test]
fn v16_prompt_metadata_migrates_without_changing_override_body() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "v16 prompt")
        .unwrap()
        .id;
    storage
        .apply_session_action(
            session,
            Uuid::new_v4(),
            SessionAction::SetPrompt {
                prompt: Some("legacy override".into()),
                mode: crate::prompts::PromptMode::Override,
            },
        )
        .unwrap();
    legacy_schema::demote_schema_to(&storage.db, 16,
            "ALTER TABLE session_metadata DROP COLUMN prompt_mode;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=16;",
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let metadata = storage.session_metadata(session).unwrap();
    assert_eq!(metadata.system_prompt.as_deref(), Some("legacy override"));
    assert_eq!(metadata.prompt_mode, crate::prompts::PromptMode::Override);
}

#[test]
fn pre_v17_prompt_audits_recover_prepared_and_completed_without_rewriting_history() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "legacy audit")
        .unwrap()
        .id;
    let operation = Uuid::new_v4();
    let mut metadata = storage.session_metadata(session).unwrap();
    metadata.system_prompt = Some("legacy override".into());
    metadata.prompt_mode = crate::prompts::PromptMode::Override;
    metadata.revision = 1;
    let record = SessionActionRecord {
        operation_id: operation,
        session_id: session,
        action: SessionAction::SetPrompt {
            prompt: Some("legacy override".into()),
            mode: crate::prompts::PromptMode::Override,
        },
        metadata,
        event_id: Uuid::new_v4(),
        created_at: now_timestamp(),
    };
    let mut result = serde_json::to_value(&record).unwrap();
    result["action"].as_object_mut().unwrap().remove("mode");
    result["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("prompt_mode");
    let mut draft = serde_json::to_value(action_draft(&record)).unwrap();
    draft["payload"]["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("prompt_mode");
    let owner = storage.workspace_id;
    let tx = storage.db.transaction().unwrap();
    tx.execute(
        "UPDATE session_metadata SET system_prompt='legacy override',prompt_mode='override',revision=1
         WHERE session_id=?1",
        [session.to_string()],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO business_audits(
            operation_id,workspace_id,session_id,kind,event_id,result_json,draft_json,state)
         VALUES (?1,?2,?3,'session_action',?4,?5,?6,'prepared')",
        params![
            operation.to_string(),
            owner.to_string(),
            session.to_string(),
            record.event_id.to_string(),
            serde_json::to_string(&result).unwrap(),
            serde_json::to_string(&draft).unwrap()
        ],
    )
    .unwrap();
    tx.commit().unwrap();
    drop(storage);

    for _ in 0..2 {
        let storage = Storage::open(&data, &workspace).unwrap();
        let metadata = storage.session_metadata(session).unwrap();
        assert_eq!(metadata.system_prompt.as_deref(), Some("legacy override"));
        assert_eq!(metadata.prompt_mode, crate::prompts::PromptMode::Override);
        let events = storage.events(session, 0, 100).unwrap();
        let changed = events
            .iter()
            .find(|event| event.kind == "session.settings.changed")
            .unwrap();
        assert!(changed.payload["metadata"].get("prompt_mode").is_none());
        assert_eq!(
            changed.payload["metadata"]["system_prompt"],
            "legacy override"
        );
    }
    let storage = Storage::open(&data, &workspace).unwrap();
    let mut tampered = draft;
    tampered["payload"]["metadata"]["revision"] = json!(2);
    storage
        .db
        .execute(
            "UPDATE business_audits SET draft_json=?1 WHERE operation_id=?2",
            params![
                serde_json::to_string(&tampered).unwrap(),
                operation.to_string()
            ],
        )
        .unwrap();
    drop(storage);
    assert!(Storage::open(&data, &workspace).is_err());
}

#[test]
fn new_v17_override_prepared_draft_cannot_drop_prompt_mode_as_legacy() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "new audit")
        .unwrap()
        .id;
    let operation = Uuid::new_v4();
    let mut metadata = storage.session_metadata(session).unwrap();
    metadata.system_prompt = Some("new override".into());
    metadata.prompt_mode = crate::prompts::PromptMode::Override;
    metadata.revision = 1;
    let record = SessionActionRecord {
        operation_id: operation,
        session_id: session,
        action: SessionAction::SetPrompt {
            prompt: Some("new override".into()),
            mode: crate::prompts::PromptMode::Override,
        },
        metadata,
        event_id: Uuid::new_v4(),
        created_at: now_timestamp(),
    };
    let result = serde_json::to_value(&record).unwrap();
    assert!(result["metadata"].get("prompt_mode").is_some());
    let mut draft = serde_json::to_value(action_draft(&record)).unwrap();
    draft["payload"]["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("prompt_mode");
    let owner = storage.workspace_id;
    let tx = storage.db.transaction().unwrap();
    tx.execute(
        "UPDATE session_metadata SET system_prompt='new override',prompt_mode='override',revision=1
         WHERE session_id=?1",
        [session.to_string()],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO business_audits(
            operation_id,workspace_id,session_id,kind,event_id,result_json,draft_json,state)
         VALUES (?1,?2,?3,'session_action',?4,?5,?6,'prepared')",
        params![
            operation.to_string(),
            owner.to_string(),
            session.to_string(),
            record.event_id.to_string(),
            serde_json::to_string(&result).unwrap(),
            serde_json::to_string(&draft).unwrap()
        ],
    )
    .unwrap();
    tx.commit().unwrap();
    drop(storage);
    assert!(Storage::open(&data, &workspace).is_err());
}

fn unknown_result(storage: &mut Storage, sid: Uuid, call: Uuid) -> JournalEvent {
    committed(
        storage,
        draft(
            sid,
            "tool.result",
            json!({"call_id":call,"effect":"unknown","status":"outcome_unknown","message":{"role":"tool","content":"unchanged primary"}}),
        ),
    )
}

#[test]
fn verification_preserves_primary_controls_and_single_operator_inbox() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage
        .create_session(Uuid::new_v4(), "verification")
        .unwrap()
        .id;
    let call = Uuid::new_v4();
    let primary = unknown_result(&mut storage, sid, call);
    for flag in [
        ControlFlag::UserStopped,
        ControlFlag::NeedsReview,
        ControlFlag::BudgetExhausted,
    ] {
        storage.set_control(sid, flag, true).unwrap();
    }
    let controls = storage.controls_versioned(sid).unwrap();
    let before = fs::read(storage.journal_path(sid)).unwrap();
    let op = Uuid::new_v4();
    let evidence = "  private evidence\noperator checked the machine  ";
    let record = storage
        .record_verification(
            sid,
            op,
            call,
            primary.event_id,
            VerificationResolution::ConfirmedCompleted,
            evidence,
        )
        .unwrap();
    assert_eq!(record.evidence, evidence);
    assert!(!format!("{record:?}").contains(evidence));
    assert!(!format!("{:?}", verification_draft(&record)).contains(evidence));
    assert!(
        !format!(
            "{:?}",
            storage.event_status(sid, record.event_id).unwrap().unwrap()
        )
        .contains(evidence)
    );
    assert_eq!(
        storage.list_verifications(sid).unwrap(),
        vec![record.clone()]
    );
    assert_eq!(
        storage.verification_status(sid, op).unwrap(),
        Some(record.clone())
    );
    same(
        &primary,
        &storage
            .event_status(sid, primary.event_id)
            .unwrap()
            .unwrap(),
    );
    assert!(
        fs::read(storage.journal_path(sid))
            .unwrap()
            .starts_with(&before)
    );
    let inputs = storage.pending_inputs(sid).unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, record.input_id);
    assert_eq!(inputs[0].origin, InputOrigin::OperatorVerification);
    assert!(
        inputs[0]
            .content
            .contains("Harness-recorded operator verification")
    );
    assert!(inputs[0].content.ends_with(evidence));
    assert!(!format!("{:?}", inputs[0]).contains(evidence));
    assert_eq!(
        serde_json::to_value(&inputs[0]).unwrap()["origin"],
        "operator_verification"
    );
    assert!(storage.enqueue_input(sid, op, &inputs[0].content).is_err());
    assert_eq!(
        storage
            .record_verification(sid, op, call, primary.event_id, record.resolution, evidence)
            .unwrap(),
        record
    );
    let alias = Uuid::new_v4();
    assert_eq!(
        storage
            .record_verification(
                sid,
                alias,
                call,
                primary.event_id,
                record.resolution,
                evidence
            )
            .unwrap(),
        record
    );
    assert_eq!(
        storage.verification_status(sid, alias).unwrap(),
        Some(record.clone())
    );
    assert!(
        storage
            .enqueue_input(sid, alias, "cannot reuse alias")
            .is_err()
    );
    assert!(
        storage
            .record_verification(
                sid,
                alias,
                call,
                primary.event_id,
                VerificationResolution::ConfirmedNotExecuted,
                evidence
            )
            .is_err()
    );
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                primary.event_id,
                record.resolution,
                "different evidence"
            )
            .is_err()
    );
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                primary.event_id,
                VerificationResolution::ConfirmedNotExecuted,
                evidence
            )
            .is_err()
    );
    assert_eq!(storage.pending_inputs(sid).unwrap().len(), 1);
    assert_eq!(
        storage
            .events(sid, 0, 1000)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "tool.late_evidence")
            .count(),
        1
    );
    assert_eq!(
        storage.controls_versioned(sid).unwrap().revision,
        controls.revision
    );
    same(&controls.controls, &storage.controls(sid).unwrap());
    storage
        .set_control(sid, ControlFlag::UserStopped, false)
        .unwrap();
    assert_eq!(
        storage
            .record_verification(sid, op, call, primary.event_id, record.resolution, evidence)
            .unwrap(),
        record
    );
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                primary.event_id,
                record.resolution,
                evidence
            )
            .is_err()
    );
    storage
        .set_control(sid, ControlFlag::UserStopped, true)
        .unwrap();
    // Both audit and primary must come from the checked stream even if the
    // disposable index needs rebuilding on this same startup.
    storage.db.execute("DELETE FROM event_index", []).unwrap();
    drop(storage);
    let scans = crate::storage::journal_scan_count_for_test();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(crate::storage::journal_scan_count_for_test() - scans, 1);
    assert_eq!(
        storage
            .record_verification(
                sid,
                alias,
                call,
                primary.event_id,
                record.resolution,
                evidence
            )
            .unwrap(),
        record
    );
    assert_eq!(storage.pending_inputs(sid).unwrap().len(), 1);
    same(
        &primary,
        &storage
            .event_status(sid, primary.event_id)
            .unwrap()
            .unwrap(),
    );
}

#[test]
fn verification_rejects_known_results_wrong_identity_and_missing_fences() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage.create_session(Uuid::new_v4(), "fences").unwrap().id;
    let call = Uuid::new_v4();
    let primary = unknown_result(&mut storage, sid, call);
    let resolution = VerificationResolution::ConfirmedNotExecuted;
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                primary.event_id,
                resolution,
                "checked"
            )
            .is_err()
    );
    storage
        .set_control(sid, ControlFlag::UserStopped, true)
        .unwrap();
    let run = storage.create_run(sid, Uuid::new_v4()).unwrap();
    for status in ["active", "waiting_approval"] {
        storage.update_run(run.id, status, 0, 0, None).unwrap();
        assert!(
            storage
                .record_verification(
                    sid,
                    Uuid::new_v4(),
                    call,
                    primary.event_id,
                    resolution,
                    "checked"
                )
                .is_err()
        );
    }
    storage.update_run(run.id, "stopped", 0, 0, None).unwrap();
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                Uuid::new_v4(),
                primary.event_id,
                resolution,
                "checked"
            )
            .is_err()
    );
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                Uuid::new_v4(),
                resolution,
                "checked"
            )
            .is_err()
    );
    for payload in [
        json!({"call_id":call,"effect":"completed","status":"completed"}),
        json!({"call_id":call,"nested":{"effect":"unknown"}}),
        json!({"call_id":call,"effect":"none","status":"failed"}),
    ] {
        let event = committed(&mut storage, draft(sid, "tool.result", payload));
        assert!(
            storage
                .record_verification(
                    sid,
                    Uuid::new_v4(),
                    call,
                    event.event_id,
                    resolution,
                    "checked"
                )
                .is_err()
        );
    }
    let fake = committed(
        &mut storage,
        draft(
            sid,
            "audit.note",
            json!({"call_id":call,"effect":"unknown"}),
        ),
    );
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                fake.event_id,
                resolution,
                "checked"
            )
            .is_err()
    );
    for evidence in [" \n".to_owned(), "x".repeat(16 * 1024 + 1)] {
        assert!(
            storage
                .record_verification(
                    sid,
                    Uuid::new_v4(),
                    call,
                    primary.event_id,
                    resolution,
                    &evidence
                )
                .is_err()
        );
    }
    let normal = storage
        .enqueue_input(sid, Uuid::new_v4(), "ordinary")
        .unwrap();
    assert!(
        storage
            .record_verification(
                sid,
                normal.operation_id,
                call,
                primary.event_id,
                resolution,
                "checked"
            )
            .is_err()
    );
    storage
        .apply_session_action(sid, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    assert!(
        storage
            .record_verification(
                sid,
                Uuid::new_v4(),
                call,
                primary.event_id,
                resolution,
                "checked"
            )
            .is_err()
    );
    assert!(storage.list_verifications(sid).unwrap().is_empty());
    storage
        .apply_session_action(sid, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    storage
        .record_verification(
            sid,
            Uuid::new_v4(),
            call,
            primary.event_id,
            resolution,
            &"x".repeat(16 * 1024),
        )
        .unwrap();
    // The status-only legacy spelling is explicitly accepted, not recursively inferred.
    let other_call = Uuid::new_v4();
    let event = committed(
        &mut storage,
        draft(
            sid,
            "tool.result",
            json!({"call_id":other_call,"status":"unknown"}),
        ),
    );
    storage
        .record_verification(
            sid,
            Uuid::new_v4(),
            other_call,
            event.event_id,
            resolution,
            "status-only unknown",
        )
        .unwrap();
}

#[test]
fn business_metadata_and_verification_are_workspace_scoped() {
    let (root, data, workspace) = setup();
    let other_workspace = root.path().join("other-workspace");
    fs::create_dir(&other_workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let creation = Uuid::new_v4();
    let sid = storage.create_session(creation, "first").unwrap().id;
    let call = Uuid::new_v4();
    let primary = unknown_result(&mut storage, sid, call);
    storage
        .set_control(sid, ControlFlag::UserStopped, true)
        .unwrap();
    let verification = storage
        .record_verification(
            sid,
            Uuid::new_v4(),
            call,
            primary.event_id,
            VerificationResolution::ConfirmedCompleted,
            "checked",
        )
        .unwrap();
    let action = storage
        .apply_session_action(sid, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &other_workspace).unwrap();
    assert!(storage.list_all_sessions().unwrap().is_empty());
    assert!(storage.session_metadata(sid).is_err());
    assert!(storage.list_verifications(sid).is_err());
    assert!(storage.session_action_status(action.operation_id).is_err());
    assert!(
        storage
            .verification_status(sid, verification.operation_id)
            .is_err()
    );
    assert!(
        storage
            .apply_session_action(sid, Uuid::new_v4(), SessionAction::Restore)
            .is_err()
    );
    assert!(storage.create_session(creation, "first").is_err());
    let other = storage.create_session(Uuid::new_v4(), "second").unwrap().id;
    assert!(
        storage
            .apply_session_action(other, action.operation_id, SessionAction::Archive)
            .is_err()
    );
    assert!(
        storage
            .record_verification(
                other,
                verification.operation_id,
                call,
                primary.event_id,
                verification.resolution,
                "checked"
            )
            .is_err()
    );
    assert!(
        storage
            .enqueue_input(other, verification.operation_id, "checked")
            .is_err()
    );
    assert!(
        storage
            .create_session(action.operation_id, "collision")
            .is_err()
    );
    assert!(
        storage
            .create_session(verification.operation_id, "collision")
            .is_err()
    );
    assert_eq!(storage.list_all_sessions().unwrap().len(), 1);
}

#[test]
fn prepared_session_action_before_append_recovers_once() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage
        .create_session(Uuid::new_v4(), "prepared action")
        .unwrap()
        .id;
    let path = storage.journal_path(sid);
    let saved = path.with_extension("saved");
    let before = fs::read(&path).unwrap();
    fs::rename(&path, &saved).unwrap();
    let op = Uuid::new_v4();
    assert!(
        storage
            .apply_session_action(sid, op, SessionAction::Archive)
            .is_err()
    );
    assert!(storage.is_poisoned());
    let audit = storage.find_business_audit(op).unwrap().unwrap();
    assert_eq!(audit.state, "prepared");
    let frozen: SessionActionRecord = decode_business(&audit.result_json).unwrap();
    fs::rename(&saved, &path).unwrap();
    drop(storage);
    let mut final_bytes = Vec::new();
    for index in 0..3 {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        assert_eq!(
            storage.session_action_status(op).unwrap(),
            Some(frozen.clone())
        );
        assert_eq!(
            storage
                .apply_session_action(sid, op, SessionAction::Archive)
                .unwrap(),
            frozen
        );
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(&before));
        assert_eq!(storage.events(sid, 0, 1000).unwrap().len(), 2);
        if index == 0 {
            final_bytes = bytes;
        } else {
            assert_eq!(bytes, final_bytes);
        }
    }
}

#[test]
fn prepared_verification_before_append_recovers_from_another_workspace() {
    let (root, data, workspace) = setup();
    let other = root.path().join("other-recovery-workspace");
    fs::create_dir(&other).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage
        .create_session(Uuid::new_v4(), "prepared inbox")
        .unwrap()
        .id;
    let call = Uuid::new_v4();
    let primary = unknown_result(&mut storage, sid, call);
    storage
        .set_control(sid, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .set_control(sid, ControlFlag::NeedsReview, true)
        .unwrap();
    let frozen = VerificationRecord {
        operation_id: Uuid::new_v4(),
        session_id: sid,
        call_id: call,
        primary_event_id: primary.event_id,
        resolution: VerificationResolution::ConfirmedNotExecuted,
        evidence: "operator verified no effect".into(),
        created_at: now_timestamp(),
        event_id: Uuid::new_v4(),
        input_id: Uuid::new_v4(),
    };
    let owner = storage.workspace_id;
    // Exact crash cut after the trusted SQL transaction, before append.
    let tx = storage.db.transaction().unwrap();
    tx.execute("INSERT INTO business_audits(operation_id,workspace_id,session_id,kind,call_id,event_id,result_json,draft_json,state)
            VALUES (?1,?2,?3,'verification',?4,?5,?6,?7,'prepared')",params![frozen.operation_id.to_string(),owner.to_string(),sid.to_string(),
            call.to_string(),frozen.event_id.to_string(),serde_json::to_string(&frozen).unwrap(),serde_json::to_string(&verification_draft(&frozen)).unwrap()]).unwrap();
    tx.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin) VALUES (?1,?2,?3,?4,?5,'operator_verification')",
            params![frozen.input_id.to_string(),sid.to_string(),frozen.operation_id.to_string(),verification_content(&frozen),frozen.created_at]).unwrap();
    tx.commit().unwrap();
    let before = fs::read(storage.journal_path(sid)).unwrap();
    drop(storage);
    let storage = Storage::open(&data, &other).unwrap();
    assert!(storage.list_all_sessions().unwrap().is_empty());
    assert!(storage.session_metadata(sid).is_err());
    drop(storage);
    let mut bytes = Vec::new();
    for round in 0..3 {
        let storage = Storage::open(&data, &workspace).unwrap();
        assert_eq!(
            storage
                .verification_status(sid, frozen.operation_id)
                .unwrap(),
            Some(frozen.clone())
        );
        assert_eq!(storage.pending_inputs(sid).unwrap().len(), 1);
        assert_eq!(storage.pending_inputs(sid).unwrap()[0].id, frozen.input_id);
        assert!(storage.list_runs(sid).unwrap().is_empty());
        assert!(
            storage.controls(sid).unwrap().user_stopped
                && storage.controls(sid).unwrap().needs_review
        );
        let current = fs::read(storage.journal_path(sid)).unwrap();
        assert!(current.starts_with(&before));
        assert_eq!(storage.events(sid, 0, 1000).unwrap().len(), 3);
        if round == 0 {
            bytes = current;
        } else {
            assert_eq!(current, bytes);
        }
    }
}

#[test]
fn prepared_verification_after_append_recovers_once_without_requeue() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let sid = storage
        .create_session(Uuid::new_v4(), "prepared verification")
        .unwrap()
        .id;
    let call = Uuid::new_v4();
    let primary = unknown_result(&mut storage, sid, call);
    storage
        .set_control(sid, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .set_control(sid, ControlFlag::NeedsReview, true)
        .unwrap();
    storage.db.execute_batch("CREATE TRIGGER fail_business_complete BEFORE UPDATE OF state ON business_audits
            WHEN NEW.state='completed' BEGIN SELECT RAISE(ABORT,'injected completion failure'); END;").unwrap();
    let op = Uuid::new_v4();
    assert!(
        storage
            .record_verification(
                sid,
                op,
                call,
                primary.event_id,
                VerificationResolution::ConfirmedCompleted,
                "cutpoint evidence"
            )
            .is_err()
    );
    assert!(storage.is_poisoned());
    let audit = storage.find_business_audit(op).unwrap().unwrap();
    assert_eq!(audit.state, "prepared");
    let frozen: VerificationRecord = decode_business(&audit.result_json).unwrap();
    let before = fs::read(storage.journal_path(sid)).unwrap();
    storage
        .db
        .execute_batch("DROP TRIGGER fail_business_complete;")
        .unwrap();
    drop(storage);
    for _ in 0..3 {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        assert_eq!(
            storage
                .record_verification(
                    sid,
                    op,
                    call,
                    primary.event_id,
                    frozen.resolution,
                    &frozen.evidence
                )
                .unwrap(),
            frozen
        );
        assert_eq!(storage.list_inputs(sid).unwrap().len(), 1);
        assert_eq!(storage.list_inputs(sid).unwrap()[0].id, frozen.input_id);
        assert_eq!(storage.events(sid, 0, 1000).unwrap().len(), 3);
        assert_eq!(fs::read(storage.journal_path(sid)).unwrap(), before);
        assert!(storage.controls(sid).unwrap().user_stopped);
        assert!(storage.controls(sid).unwrap().needs_review);
    }
}

#[test]
fn frozen_business_metadata_and_completed_audit_tampering_fail_closed() {
    for tamper in 0..4 {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let sid = storage.create_session(Uuid::new_v4(), "tamper").unwrap().id;
        let action = storage
            .apply_session_action(sid, Uuid::new_v4(), SessionAction::Archive)
            .unwrap();
        match tamper {
            0 => {
                storage
                    .db
                    .execute(
                        "UPDATE session_metadata SET lifecycle='active' WHERE session_id=?1",
                        [sid.to_string()],
                    )
                    .unwrap();
            }
            1 => {
                storage
                    .db
                    .execute(
                        "UPDATE business_audits SET draft_json='{}' WHERE operation_id=?1",
                        [action.operation_id.to_string()],
                    )
                    .unwrap();
            }
            2 => {
                // Consistent SQL evidence still has to match the physical journal.
                let mut altered = action.clone();
                altered.created_at = "2000-01-01T00:00:00Z".into();
                storage.db.execute(
                    "UPDATE business_audits SET result_json=?1,draft_json=?2 WHERE operation_id=?3",
                    params![serde_json::to_string(&altered).unwrap(),
                        serde_json::to_string(&action_draft(&altered)).unwrap(),
                        action.operation_id.to_string()],
                ).unwrap();
            }
            _ => {
                storage
                    .db
                    .execute(
                        "DELETE FROM business_audits WHERE operation_id=?1",
                        [action.operation_id.to_string()],
                    )
                    .unwrap();
            }
        }
        drop(storage);
        assert!(Storage::open(&data, &workspace).is_err());
    }
}

#[test]
fn generic_append_idempotence_restart_and_frozen_creation() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let operation = Uuid::new_v4();
    let session = storage.create_session(operation, "M1").unwrap();
    let creation_bytes = fs::read(storage.journal_path(session.id)).unwrap();
    let input = draft(
        session.id,
        "user.message",
        json!({"text":" hello ","authority":"not a grant"}),
    );
    let event = committed(&mut storage, input.clone());
    assert_eq!(event.seq, "2");
    assert_eq!(event.schema_version, 2);
    assert_eq!(event.checksum.as_ref().unwrap().len(), 64);
    same(&event, &committed(&mut storage, input.clone()));
    let mut changed = input.clone();
    changed.created_at = "2000-01-01T00:00:00Z".into();
    assert!(matches!(
        storage.append(changed),
        AppendOutcome::RejectedBeforeWrite(RpcError { code: CONFLICT, .. })
    ));
    let second = storage.create_session(Uuid::new_v4(), "second").unwrap();
    let mut foreign = input.clone();
    foreign.session_id = second.id;
    assert!(matches!(
        storage.append(foreign),
        AppendOutcome::RejectedBeforeWrite(RpcError { code: CONFLICT, .. })
    ));
    storage.set_session_status(session.id, "running").unwrap();
    same(&session, &storage.create_session(operation, "M1").unwrap());
    assert_eq!(storage.get_session(session.id).unwrap().status, "running");
    assert!(
        fs::read(storage.journal_path(session.id))
            .unwrap()
            .starts_with(&creation_bytes)
    );
    storage.db.execute("DELETE FROM event_index", []).unwrap();
    same(
        &event,
        &storage
            .event_status(session.id, event.event_id)
            .unwrap()
            .unwrap(),
    );
    storage.db.execute_batch("DROP TABLE event_index").unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    same(&event, &committed(&mut storage, input));
    same(&session, &storage.create_session(operation, "M1").unwrap());
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 2);
    assert_eq!(
        storage.events(session.id, 1, 1).unwrap()[0].event_id,
        event.event_id
    );
    assert!(
        storage
            .event_status(session.id, Uuid::new_v4())
            .unwrap()
            .is_none()
    );
}

#[test]
fn event_kinds_and_before_write_rejection_do_not_change_history() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "kinds").unwrap();
    for kind in [
        "user.message",
        "request.snapshot",
        "model.request.started",
        "model.response",
        "model.failed",
        "run.started",
        "run.finished",
        "run.interrupted",
        "tool.intent",
        "tool.started",
        "tool.result",
        "tool.late_evidence",
        "approval.requested",
        "approval.decided",
        "control.stop",
        "control.resume",
        "audit.note",
        "session.exported",
    ] {
        committed(&mut storage, draft(session.id, kind, json!({})));
    }
    let before = fs::read(storage.journal_path(session.id)).unwrap();
    for invalid in [
        draft(session.id, "future.effect", json!({"impact":"audit_only"})),
        draft(session.id, "session.created", json!({})),
        draft(session.id, "audit.note", Value::Null),
        draft(
            session.id,
            "audit.note",
            json!({"too_large":"x".repeat(MAX_LINE_BYTES)}),
        ),
    ] {
        assert!(matches!(
            storage.append(invalid),
            AppendOutcome::RejectedBeforeWrite(_)
        ));
    }
    assert_eq!(fs::read(storage.journal_path(session.id)).unwrap(), before);
    assert!(!storage.is_poisoned());
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 19);
}

#[test]
fn index_failure_after_write_is_indeterminate_and_restart_reconciles_once() {
    for budget in [0, StorageSettings::default().journal_cache_max_bytes] {
        check_indeterminate_append(budget);
    }
}

fn check_indeterminate_append(budget: usize) {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    storage.journal_cache_max_bytes = budget;
    let session = storage
        .create_session(Uuid::new_v4(), "index failure")
        .unwrap();
    let input = draft(session.id, "tool.result", json!({"outcome":"unknown"}));
    storage
        .db
        .execute_batch(
            "CREATE TRIGGER fail_event_index BEFORE INSERT ON event_index BEGIN
            SELECT RAISE(ABORT, 'injected index failure'); END;",
        )
        .unwrap();
    match storage.append(input.clone()) {
        AppendOutcome::Indeterminate { event_id, error } => {
            assert_eq!(event_id, input.event_id);
            assert_eq!(error.code, STORAGE_ERROR);
        }
        other => panic!("write must be indeterminate: {other:?}"),
    }
    assert!(storage.is_poisoned());
    assert!(storage.event_status(session.id, input.event_id).is_err());
    assert!(matches!(
        storage.append(input.clone()),
        AppendOutcome::Indeterminate { .. }
    ));
    storage
        .db
        .execute_batch("DROP TRIGGER fail_event_index")
        .unwrap();
    let bytes = fs::read(storage.journal_path(session.id)).unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let event = storage
        .event_status(session.id, input.event_id)
        .unwrap()
        .unwrap();
    same(&event, &committed(&mut storage, input));
    assert_eq!(fs::read(storage.journal_path(session.id)).unwrap(), bytes);
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 2);
}

#[test]
fn generic_checksum_corruption_and_lost_acknowledged_suffix_are_not_repaired() {
    for case in 0..5 {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage.create_session(Uuid::new_v4(), "checksum").unwrap();
        let path = storage.journal_path(session.id);
        let prefix = fs::read(&path).unwrap();
        let mut event = committed(
            &mut storage,
            draft(session.id, "model.response", json!({"text":"original"})),
        );
        drop(storage);
        let mut bytes = prefix;
        match case {
            0 => {
                event.payload["text"] = json!("corrupt");
            }
            1 => {
                event.checksum = None;
            }
            2 => {
                event.kind = "unknown.effect".into();
                event.checksum = Some(event_digest(&event).unwrap());
            }
            _ => {}
        }
        if case < 3 {
            bytes.extend(serde_json::to_vec(&event).unwrap());
            bytes.extend_from_slice(b"\n{partial");
        } else if case == 4 {
            let encoded = serde_json::to_vec(&event).unwrap();
            bytes.extend_from_slice(&encoded[..encoded.len() / 2]);
        }
        fs::write(&path, &bytes).unwrap();
        assert!(Storage::open(&data, &workspace).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(fs::read_dir(path.parent().unwrap()).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|extension| extension != "bin")
        }));
    }
}

#[test]
fn unconfirmed_complete_tail_is_not_reported_committed_until_restart_barriers() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "unconfirmed")
        .unwrap();
    let mut event = JournalEvent {
        schema_version: 2,
        event_id: Uuid::new_v4(),
        session_id: session.id,
        seq: "2".into(),
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({}),
        checksum: None,
    };
    event.checksum = Some(event_digest(&event).unwrap());
    let mut line = serde_json::to_vec(&event).unwrap();
    line.push(b'\n');
    OpenOptions::new()
        .append(true)
        .open(storage.journal_path(session.id))
        .unwrap()
        .write_all(&line)
        .unwrap();
    assert!(storage.event_status(session.id, event.event_id).is_err());
    let retry = EventDraft {
        event_id: event.event_id,
        session_id: session.id,
        kind: event.kind.clone(),
        created_at: event.created_at.clone(),
        payload: event.payload.clone(),
    };
    assert!(matches!(
        storage.append(retry.clone()),
        AppendOutcome::Indeterminate { .. }
    ));
    assert!(storage.is_poisoned());
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    same(
        &event,
        &storage
            .event_status(session.id, event.event_id)
            .unwrap()
            .unwrap(),
    );
    same(&event, &committed(&mut storage, retry));
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 2);
}

#[test]
fn every_run_terminal_and_denied_approval_are_irreversible() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "terminals").unwrap();
    for status in [
        "completed",
        "failed",
        "stopped",
        "interrupted",
        "needs_review",
    ] {
        let id = Uuid::new_v4();
        storage.create_run(session.id, id).unwrap();
        let terminal = storage.update_run(id, status, 1, 1, Some("final")).unwrap();
        same(
            &terminal,
            &storage.update_run(id, status, 1, 1, Some("final")).unwrap(),
        );
        assert!(storage.update_run(id, "active", 1, 1, None).is_err());
        assert!(storage.update_run(id, status, 0, 1, Some("final")).is_err());
        assert!(
            storage
                .update_run(id, status, 1, 1, Some("changed"))
                .is_err()
        );
    }
    let id = Uuid::new_v4();
    storage
        .create_approval(id, session.id, Uuid::new_v4(), json!({}))
        .unwrap();
    let denied = storage.decide_approval(id, false, "denied").unwrap();
    same(
        &denied,
        &storage.decide_approval(id, false, "retry").unwrap(),
    );
    assert!(storage.decide_approval(id, true, "reverse").is_err());
}

#[test]
fn generic_partial_tail_is_evidenced_but_never_reconstructed() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "partial").unwrap();
    committed(
        &mut storage,
        draft(session.id, "audit.note", json!({"note":"safe"})),
    );
    let path = storage.journal_path(session.id);
    let before = fs::read(&path).unwrap();
    drop(storage);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{partial generic")
        .unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 2);
    let evidence: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
        .collect();
    assert_eq!(evidence.len(), 1);
    assert_eq!(fs::read(&evidence[0]).unwrap(), b"{partial generic");
}

#[test]
fn interrupted_asset_publication_recovers_without_accepting_external_links() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let reference = storage.put_asset(b"immutable published asset").unwrap();
    let target = storage.asset_directory().join(&reference.sha256);
    let pending = storage
        .asset_directory()
        .join(format!(".pending-{}", Uuid::new_v4()));
    fs::hard_link(&target, &pending).unwrap();
    let unpublished = storage
        .asset_directory()
        .join(format!(".pending-{}", Uuid::new_v4()));
    private_file(&unpublished)
        .unwrap()
        .write_all(b"partial write")
        .unwrap();
    drop(storage);

    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert!(!pending.exists());
    assert!(!unpublished.exists());
    assert_eq!(
        storage.read_asset(&reference).unwrap(),
        b"immutable published asset"
    );
    same(
        &reference,
        &storage.put_asset(b"immutable published asset").unwrap(),
    );
    assert!(!storage.poison_flag().load(Ordering::Acquire));
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.read_asset(&reference).unwrap(),
        b"immutable published asset"
    );
    #[cfg(any(unix, windows))]
    {
        let outside = data.join("external-link");
        fs::hard_link(&target, &outside).unwrap();
        assert!(storage.read_asset(&reference).is_err());
        drop(storage);
        let mut storage = Storage::open(&data, &workspace).unwrap();
        assert!(storage.put_asset(b"immutable published asset").is_err());
        assert!(outside.exists());
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (&target, storage);
}

#[cfg(unix)]
#[test]
fn pending_asset_recovery_refuses_unrelated_inodes_symlinks_and_external_links() {
    for case in ["wrong_inode", "symlink", "external_link"] {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let reference = storage.put_asset(b"published").unwrap();
        let target = storage.asset_directory().join(&reference.sha256);
        let pending = storage
            .asset_directory()
            .join(format!(".pending-{}", Uuid::new_v4()));
        let outside = data.join("external-link");
        match case {
            "wrong_inode" => {
                private_file(&outside)
                    .unwrap()
                    .write_all(b"published")
                    .unwrap();
                fs::hard_link(&outside, &pending).unwrap();
            }
            "symlink" => std::os::unix::fs::symlink(&target, &pending).unwrap(),
            "external_link" => {
                fs::hard_link(&target, &pending).unwrap();
                fs::hard_link(&target, &outside).unwrap();
            }
            _ => unreachable!(),
        }
        drop(storage);
        assert!(Storage::open(&data, &workspace).is_err(), "{case}");
        assert!(fs::symlink_metadata(&pending).is_ok());
        assert_eq!(fs::read(&target).unwrap(), b"published");
    }
}

#[test]
fn asset_roundtrip_integrity_limits_and_workspace_isolation() {
    let (root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let bytes = b"immutable request snapshot";
    let reference = storage.put_asset(bytes).unwrap();
    same(&reference, &storage.put_asset(bytes).unwrap());
    assert_eq!(storage.read_asset(&reference).unwrap(), bytes);
    let empty = storage.put_asset(b"").unwrap();
    assert!(storage.read_asset(&empty).unwrap().is_empty());
    assert!(storage.put_asset(&vec![0; MAX_ASSET_BYTES + 1]).is_err());
    assert!(
        storage
            .read_asset(&AssetRef {
                sha256: "../storage.sqlite3".into(),
                bytes: 0
            })
            .is_err()
    );
    let mut wrong = reference.clone();
    wrong.bytes += 1;
    assert!(storage.read_asset(&wrong).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(storage.asset_directory().join(&reference.sha256))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.read_asset(&reference).unwrap(), bytes);
    fs::write(
        storage.asset_directory().join(&reference.sha256),
        vec![b'x'; bytes.len()],
    )
    .unwrap();
    assert!(storage.read_asset(&reference).is_err());
    drop(storage);
    let other = root.path().join("other");
    fs::create_dir(&other).unwrap();
    let storage = Storage::open(&data, &other).unwrap();
    assert!(storage.read_asset(&empty).is_err());
}

#[test]
fn input_deduplication_preserves_raw_text_and_snapshot_consumption_is_atomic() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "inputs").unwrap();
    let operation = Uuid::new_v4();
    let first = storage
        .enqueue_input(session.id, operation, "  raw\n ")
        .unwrap();
    assert_eq!(first.content, "  raw\n ");
    same(
        &first,
        &storage
            .enqueue_input(session.id, operation, "  raw\n ")
            .unwrap(),
    );
    assert_eq!(
        storage
            .enqueue_input(session.id, operation, "raw")
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert!(
        storage
            .enqueue_input(session.id, Uuid::new_v4(), " \n\t")
            .is_err()
    );
    assert!(
        storage
            .enqueue_input(session.id, Uuid::new_v4(), &"x".repeat(MAX_INPUT_BYTES + 1))
            .is_err()
    );
    let second = storage
        .enqueue_input(session.id, Uuid::new_v4(), "second")
        .unwrap();
    assert!(
        storage
            .consume_inputs(session.id, &[first.id], Uuid::new_v4())
            .is_err()
    );
    let snapshot = committed(
        &mut storage,
        draft(
            session.id,
            "request.snapshot",
            json!({"input_ids":[first.id,second.id]}),
        ),
    );
    storage
        .consume_inputs(session.id, &[first.id], snapshot.event_id)
        .unwrap();
    storage
        .consume_inputs(session.id, &[first.id], snapshot.event_id)
        .unwrap();
    let another = committed(
        &mut storage,
        draft(
            session.id,
            "request.snapshot",
            json!({"input_ids":[first.id,second.id]}),
        ),
    );
    assert!(
        storage
            .consume_inputs(session.id, &[second.id, first.id], another.event_id)
            .is_err()
    );
    assert_eq!(storage.pending_inputs(session.id).unwrap()[0].id, second.id);
    assert_eq!(
        storage.list_inputs(session.id).unwrap()[0].consumed_by,
        Some(snapshot.event_id)
    );
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.pending_inputs(session.id).unwrap().len(), 1);
    assert_eq!(
        storage.list_inputs(session.id).unwrap()[0].content,
        "  raw\n "
    );
}

#[test]
fn archived_input_recovery_only_repairs_verified_snapshot_gaps() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "input recovery")
        .unwrap()
        .id;
    let first = storage
        .enqueue_input(session, Uuid::new_v4(), "already consumed")
        .unwrap();
    let second = storage
        .enqueue_input(session, Uuid::new_v4(), "snapshot committed first")
        .unwrap();
    let queued = storage
        .enqueue_input(session, Uuid::new_v4(), "still queued")
        .unwrap();
    let snapshot = committed(
        &mut storage,
        draft(
            session,
            "request.snapshot",
            json!({"input_ids":[first.id,second.id,second.id]}),
        ),
    );
    let empty_snapshot = committed(
        &mut storage,
        draft(session, "request.snapshot", json!({"input_ids":[]})),
    );
    storage
        .consume_inputs(session, &[first.id], snapshot.event_id)
        .unwrap();
    storage
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    drop(storage);

    let mut storage = Storage::open(&data, &workspace).unwrap();
    let events = storage.events(session, 0, 32).unwrap();
    assert_eq!(
        storage.session_metadata(session).unwrap().lifecycle,
        SessionLifecycle::Archived
    );
    assert_eq!(
        storage
            .consume_inputs(session, &[second.id], snapshot.event_id)
            .unwrap_err()
            .code,
        CONFLICT
    );
    for wrong in [empty_snapshot.event_id, Uuid::new_v4()] {
        storage
            .db
            .execute(
                "UPDATE inputs SET consumed_by=?1 WHERE id=?2",
                params![wrong.to_string(), queued.id.to_string()],
            )
            .unwrap();
        assert_eq!(
            storage
                .reconcile_input_consumption(session)
                .unwrap_err()
                .code,
            CONFLICT
        );
        let rows = storage.list_inputs(session).unwrap();
        assert_eq!(rows[0].consumed_by, Some(snapshot.event_id));
        assert_eq!(
            rows[1].consumed_by, None,
            "a corrupt consumer must prevent partial repair"
        );
        assert_eq!(rows[2].consumed_by, Some(wrong));
    }
    storage
        .db
        .execute(
            "UPDATE inputs SET consumed_by=NULL WHERE id=?1",
            [queued.id.to_string()],
        )
        .unwrap();
    storage.reconcile_input_consumption(session).unwrap();
    let rows = storage.list_inputs(session).unwrap();
    assert_eq!(rows[0].consumed_by, Some(snapshot.event_id));
    assert_eq!(rows[1].consumed_by, Some(snapshot.event_id));
    assert_eq!(rows[2].consumed_by, None);
    let writes = storage.db.total_changes();
    storage.reconcile_input_consumption(session).unwrap();
    assert_eq!(
        storage.db.total_changes(),
        writes,
        "settled recovery must not rewrite SQL"
    );
    same(&events, &storage.events(session, 0, 32).unwrap());
}

#[test]
fn input_recovery_refuses_missing_rows_conflicting_snapshots_and_invalid_lists() {
    let (_root, data, workspace) = setup();
    for invalid in [
        "missing row",
        "conflicting snapshot",
        "missing list",
        "null list",
    ] {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "invalid input recovery")
            .unwrap()
            .id;
        let input = storage
            .enqueue_input(session, Uuid::new_v4(), "pending")
            .unwrap();
        committed(
            &mut storage,
            draft(session, "request.snapshot", json!({"input_ids":[input.id]})),
        );
        let (payload, code) = match invalid {
            "missing row" => (json!({"input_ids":[Uuid::new_v4()]}), CONFLICT),
            "conflicting snapshot" => (json!({"input_ids":[input.id]}), CONFLICT),
            "missing list" => (json!({}), -32602),
            "null list" => (json!({"input_ids":null}), -32602),
            _ => unreachable!(),
        };
        committed(&mut storage, draft(session, "request.snapshot", payload));
        assert_eq!(
            storage
                .reconcile_input_consumption(session)
                .unwrap_err()
                .code,
            code
        );
        assert_eq!(storage.list_inputs(session).unwrap()[0].consumed_by, None);
    }
}

#[test]
fn versioned_controls_reject_stale_and_equal_snapshots_after_reopen() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "CAS controls")
        .unwrap()
        .id;
    assert_eq!(storage.controls_versioned(session).unwrap().revision, 0);
    let newest = VersionedControls {
        revision: 12,
        controls: SessionControls {
            user_stopped: true,
            budget_exhausted: true,
            needs_review: true,
        },
    };
    assert!(
        storage
            .commit_controls_if_newer(session, newest.clone())
            .unwrap()
    );
    for revision in [11, 12] {
        assert!(
            !storage
                .commit_controls_if_newer(
                    session,
                    VersionedControls {
                        revision,
                        controls: SessionControls::default(),
                    }
                )
                .unwrap()
        );
    }
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let loaded = storage.controls_versioned(session).unwrap();
    assert_eq!(loaded.revision, newest.revision);
    same(&loaded.controls, &newest.controls);
    // Compatibility callers preserve unrelated flags and advance SQL ordering.
    storage
        .set_control(session, ControlFlag::BudgetExhausted, false)
        .unwrap();
    let loaded = storage.controls_versioned(session).unwrap();
    assert_eq!(loaded.revision, 13);
    assert!(loaded.controls.user_stopped && loaded.controls.needs_review);
    assert!(!loaded.controls.budget_exhausted);
    assert!(!storage.commit_controls_if_newer(session, newest).unwrap());
    assert!(
        storage
            .commit_controls_if_newer(
                session,
                VersionedControls {
                    revision: 14,
                    controls: loaded.controls.clone(),
                }
            )
            .unwrap()
    );
    for revision in [0, u64::MAX] {
        assert!(
            storage
                .commit_controls_if_newer(
                    session,
                    VersionedControls {
                        revision,
                        controls: SessionControls::default(),
                    }
                )
                .is_err()
        );
    }
    assert_eq!(storage.controls_versioned(session).unwrap().revision, 14);
}

#[test]
fn v2_controls_migrate_to_database_v3_without_rewriting_v2_events() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "v2 migration")
        .unwrap()
        .id;
    committed(
        &mut storage,
        draft(session, "audit.note", json!({"before":"migration"})),
    );
    storage
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .set_control(session, ControlFlag::BudgetExhausted, true)
        .unwrap();
    storage
        .set_control(session, ControlFlag::NeedsReview, true)
        .unwrap();
    let path = storage.journal_path(session);
    let original = fs::read(&path).unwrap();
    legacy_schema::demote_schema_to(&storage.db, 2,
            "CREATE TABLE session_controls_v2 (
                session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id),
                user_stopped INTEGER NOT NULL DEFAULT 0 CHECK(user_stopped IN (0,1)),
                budget_exhausted INTEGER NOT NULL DEFAULT 0 CHECK(budget_exhausted IN (0,1)),
                needs_review INTEGER NOT NULL DEFAULT 0 CHECK(needs_review IN (0,1))
             );
             INSERT INTO session_controls_v2 SELECT session_id,user_stopped,budget_exhausted,needs_review FROM session_controls;
             DROP TABLE session_controls;
             ALTER TABLE session_controls_v2 RENAME TO session_controls;
             DROP TABLE verification_aliases; DROP TABLE business_audits; DROP TABLE session_metadata;
             ALTER TABLE inputs DROP COLUMN origin;
             DROP TABLE team_member_runs; DROP TABLE tasknode_reminder_occurrences; DROP TABLE tasknode_wakes; DROP TABLE plan_items; DROP TABLE session_plans; DROP TABLE board_locks; DROP TABLE board_history; DROP TABLE board_entries; DROP TABLE team_task_dependencies; DROP TABLE team_tasks; DROP TABLE team_messages; DROP TABLE team_members; DROP TABLE teams; DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=2;",
        ).unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let version: u32 = storage
        .db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, DATABASE_SCHEMA_VERSION);
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(fs::read(&path).unwrap(), original);
    let loaded = storage.controls_versioned(session).unwrap();
    assert_eq!(loaded.revision, 0);
    assert!(
        loaded.controls.user_stopped
            && loaded.controls.budget_exhausted
            && loaded.controls.needs_review
    );
    assert!(
        storage
            .commit_controls_if_newer(
                session,
                VersionedControls {
                    revision: 1,
                    controls: loaded.controls,
                }
            )
            .unwrap()
    );
    let event = committed(
        &mut storage,
        draft(session, "audit.note", json!({"after":"migration"})),
    );
    assert_eq!(event.schema_version, 2);
    assert!(fs::read(&path).unwrap().starts_with(&original));
    assert!(
        storage
            .events(session, 0, 1000)
            .unwrap()
            .iter()
            .all(|event| event.schema_version == 2)
    );
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.controls_versioned(session).unwrap().revision, 1);
}

#[test]
fn controls_update_independently_and_runs_never_resume_on_open() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "controls").unwrap();
    let defaults = storage.controls(session.id).unwrap();
    assert!(!defaults.user_stopped && !defaults.budget_exhausted && !defaults.needs_review);
    storage
        .set_control(session.id, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .set_control(session.id, ControlFlag::BudgetExhausted, true)
        .unwrap();
    storage
        .set_control(session.id, ControlFlag::NeedsReview, true)
        .unwrap();
    let controls = storage
        .set_control(session.id, ControlFlag::BudgetExhausted, false)
        .unwrap();
    assert!(controls.user_stopped && controls.needs_review && !controls.budget_exhausted);
    let id = Uuid::new_v4();
    let run = storage.create_run(session.id, id).unwrap();
    same(&run, &storage.create_run(session.id, id).unwrap());
    assert_eq!(
        storage
            .create_run(session.id, Uuid::new_v4())
            .unwrap_err()
            .code,
        CONFLICT
    );
    storage
        .update_run(id, "waiting_approval", 1, 2, None)
        .unwrap();
    assert!(storage.update_run(id, "active", 0, 2, None).is_err());
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.list_runs(session.id).unwrap()[0].status,
        "waiting_approval"
    );
    assert!(storage.controls(session.id).unwrap().user_stopped);
    let terminal = storage
        .update_run(id, "interrupted", 1, 2, Some("restart"))
        .unwrap();
    assert!(terminal.finished_at.is_some());
    same(
        &terminal,
        &storage
            .update_run(id, "interrupted", 1, 2, Some("restart"))
            .unwrap(),
    );
    assert!(
        storage
            .update_run(id, "completed", 1, 2, Some("restart"))
            .is_err()
    );
    assert!(
        storage
            .update_run(id, "interrupted", 2, 2, Some("restart"))
            .is_err()
    );
    assert!(storage.update_run(id, "active", 1, 2, None).is_err());
    storage.create_run(session.id, Uuid::new_v4()).unwrap();
}

#[test]
fn approvals_are_immutable_unique_and_never_restore_grants() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "approval").unwrap();
    let id = Uuid::new_v4();
    let call = Uuid::new_v4();
    let request = json!({"tool":"write","arguments":{"path":"file"}});
    let approval = storage
        .create_approval(id, session.id, call, request.clone())
        .unwrap();
    same(
        &approval,
        &storage
            .create_approval(id, session.id, call, request.clone())
            .unwrap(),
    );
    assert!(
        storage
            .create_approval(Uuid::new_v4(), session.id, call, request.clone())
            .is_err()
    );
    assert!(
        storage
            .create_approval(id, session.id, call, json!({"changed":true}))
            .is_err()
    );
    let decided = storage
        .decide_approval(id, true, "explicit consent")
        .unwrap();
    same(
        &decided,
        &storage
            .decide_approval(id, true, "retry must not rewrite reason")
            .unwrap(),
    );
    assert_eq!(
        storage
            .decide_approval(id, false, "reverse")
            .unwrap_err()
            .code,
        CONFLICT
    );
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    same(&decided, &storage.list_approvals(session.id).unwrap()[0]);
    assert!(
        storage
            .decide_approval(id, false, "reverse after restart")
            .is_err()
    );
    assert!(storage.list_runs(session.id).unwrap().is_empty());
    storage
        .db
        .execute(
            "UPDATE approvals SET request_json='{}' WHERE id=?1",
            [id.to_string()],
        )
        .unwrap();
    assert!(storage.list_approvals(session.id).is_err());
}

#[test]
fn v1_migration_keeps_creation_bytes_and_legacy_operation_identity() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let (session, operation) = prepared(&mut storage);
    storage.finish_operation(&operation).unwrap();
    let path = storage.journal_path(session.id);
    let original = fs::read(&path).unwrap();
    assert!(
        !String::from_utf8(original.clone())
            .unwrap()
            .contains("checksum")
    );
    legacy_schema::demote_schema_to(&storage.db, 1, "DROP TABLE verification_aliases; DROP TABLE business_audits; DROP TABLE session_metadata;
            DROP TABLE event_index; DROP TABLE journal_heads; DROP TABLE input_documents; DROP TABLE inputs;
            DROP TABLE session_controls; DROP TABLE runs; DROP TABLE approvals; DROP TABLE team_member_runs; DROP TABLE tasknode_reminder_occurrences; DROP TABLE tasknode_wakes; DROP TABLE plan_items; DROP TABLE session_plans; DROP TABLE board_locks; DROP TABLE board_history; DROP TABLE board_entries; DROP TABLE team_task_dependencies; DROP TABLE team_tasks; DROP TABLE team_messages; DROP TABLE team_members; DROP TABLE teams; DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=1;").unwrap();
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    same(
        &session,
        &storage.create_session(operation.id, "recover").unwrap(),
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    committed(
        &mut storage,
        draft(session.id, "audit.note", json!({"migration":"ok"})),
    );
    assert!(fs::read(&path).unwrap().starts_with(&original));
    assert_eq!(
        storage.events(session.id, 0, 1000).unwrap()[0].schema_version,
        1
    );
    storage
        .enqueue_input(session.id, Uuid::new_v4(), "after migration")
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 2);
    assert_eq!(storage.pending_inputs(session.id).unwrap().len(), 1);
}

#[test]
fn m1_queries_and_mutations_are_workspace_scoped() {
    let (root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "isolation").unwrap();
    let input = storage
        .enqueue_input(session.id, Uuid::new_v4(), "secret")
        .unwrap();
    let run = storage.create_run(session.id, Uuid::new_v4()).unwrap();
    let approval = storage
        .create_approval(Uuid::new_v4(), session.id, Uuid::new_v4(), json!({}))
        .unwrap();
    let event = committed(&mut storage, draft(session.id, "audit.note", json!({})));
    drop(storage);
    let other = root.path().join("other");
    fs::create_dir(&other).unwrap();
    let mut storage = Storage::open(&data, &other).unwrap();
    assert_eq!(storage.list_inputs(session.id).unwrap_err().code, NOT_FOUND);
    assert_eq!(
        storage.pending_inputs(session.id).unwrap_err().code,
        NOT_FOUND
    );
    assert_eq!(
        storage
            .enqueue_input(session.id, input.operation_id, "secret")
            .unwrap_err()
            .code,
        NOT_FOUND
    );
    assert_eq!(storage.controls(session.id).unwrap_err().code, NOT_FOUND);
    assert_eq!(
        storage
            .set_control(session.id, ControlFlag::UserStopped, false)
            .unwrap_err()
            .code,
        NOT_FOUND
    );
    assert_eq!(storage.list_runs(session.id).unwrap_err().code, NOT_FOUND);
    assert_eq!(
        storage
            .update_run(run.id, "completed", 0, 0, None)
            .unwrap_err()
            .code,
        NOT_FOUND
    );
    assert_eq!(
        storage.list_approvals(session.id).unwrap_err().code,
        NOT_FOUND
    );
    assert_eq!(
        storage
            .decide_approval(approval.id, true, "foreign")
            .unwrap_err()
            .code,
        NOT_FOUND
    );
    assert_eq!(
        storage
            .event_status(session.id, event.event_id)
            .unwrap_err()
            .code,
        NOT_FOUND
    );
}

#[test]
fn create_restart_preserves_session_workspace_and_event_identity() {
    let (_root, data, workspace) = setup();
    let operation = Uuid::new_v4();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let session = storage.create_session(operation, "  Example  ").unwrap();
    assert_eq!(session.title, "Example");
    assert_eq!(session.status, "idle");
    let event = storage.events(session.id, 0, 100).unwrap().remove(0);
    assert_eq!(event.seq, "1");
    assert_eq!(
        serde_json::to_value(&event).unwrap()["type"],
        "session.created"
    );
    drop(storage);
    let mut storage = Storage::open(&data, &workspace.join(".")).unwrap();
    same(&session, &storage.get_session(session.id).unwrap());
    same(
        &session,
        &storage.create_session(operation, "Example").unwrap(),
    );
    same(&event, &storage.events(session.id, 0, 100).unwrap()[0]);
    assert_eq!(storage.list_sessions().unwrap().len(), 1);
}

#[test]
fn operation_retries_are_idempotent_and_parameter_changes_conflict() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let operation = Uuid::new_v4();
    let session = storage.create_session(operation, " \t ").unwrap();
    assert_eq!(session.title, "Untitled");
    same(
        &session,
        &storage.create_session(operation, "Untitled").unwrap(),
    );
    assert_eq!(
        storage
            .create_session(operation, "changed")
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(storage.list_sessions().unwrap().len(), 1);
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 1);
    assert!(
        storage
            .create_session(Uuid::new_v4(), &"界".repeat(512))
            .is_ok()
    );
    assert_eq!(
        storage
            .create_session(Uuid::new_v4(), &"界".repeat(513))
            .unwrap_err()
            .code,
        -32602
    );
}

#[cfg(unix)]
#[test]
fn instance_lock_releases_duplicate_handles_on_drop() {
    let (_root, data, workspace) = setup();
    let storage = Storage::open(&data, &workspace).unwrap();
    // dup has the same flock lifetime semantics as the descriptor inherited
    // during another thread's fork-before-exec window.
    let inherited = storage._lock.0.try_clone().unwrap();
    drop(storage);
    let reopened = Storage::open(&data, &workspace).unwrap();
    drop(inherited);
    assert!(Storage::open(&data, &workspace).is_err());
    drop(reopened);
    assert!(Storage::open(&data, &workspace).is_ok());
}

#[test]
fn lock_is_exclusive_and_released_on_drop() {
    let (_root, data, workspace) = setup();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(Storage::open(&data, &workspace).is_err());
    drop(storage);
    assert!(Storage::open(&data, &workspace).is_ok());
}

#[test]
fn future_database_schema_is_rejected() {
    let (_root, data, workspace) = setup();
    let storage = Storage::open(&data, &workspace).unwrap();
    storage
        .db
        .pragma_update(None, "user_version", DATABASE_SCHEMA_VERSION + 1)
        .unwrap();
    drop(storage);
    let error = Storage::open(&data, &workspace).err().unwrap();
    assert!(format!("{error:#}").contains("unsupported storage schema"));
}

#[test]
fn incomplete_tail_is_quarantined_without_duplicate_event() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let operation = Uuid::new_v4();
    let session = storage.create_session(operation, "tail").unwrap();
    let path = storage.journal_path(session.id);
    let original = fs::read(&path).unwrap();
    drop(storage);
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"{\"schema_version\":").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    same(
        &session,
        &storage.create_session(operation, "tail").unwrap(),
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 1);
    let partials: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "bin"))
        .collect();
    assert_eq!(partials.len(), 1);
    assert_eq!(fs::read(&partials[0]).unwrap(), b"{\"schema_version\":");
}

#[test]
fn complete_bad_line_is_rejected_without_modification() {
    for bad in [b"not JSON\n".as_slice(), b"{}\n".as_slice()] {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage.create_session(Uuid::new_v4(), "bad").unwrap();
        let path = storage.journal_path(session.id);
        drop(storage);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(bad).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let before = fs::read(&path).unwrap();
        assert!(Storage::open(&data, &workspace).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}

#[test]
fn unknown_sessions_pagination_and_workspace_isolation() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let unknown = Uuid::new_v4();
    assert_eq!(storage.get_session(unknown).unwrap_err().code, NOT_FOUND);
    assert_eq!(storage.events(unknown, 0, 10).unwrap_err().code, NOT_FOUND);
    let operation = Uuid::new_v4();
    let session = storage.create_session(operation, "page").unwrap();
    assert_eq!(storage.events(session.id, 0, 1).unwrap().len(), 1);
    assert!(storage.events(session.id, 1, 1000).unwrap().is_empty());
    assert!(
        storage
            .events(session.id, u64::MAX, 1000)
            .unwrap()
            .is_empty()
    );
    assert!(storage.events(session.id, 0, 0).unwrap().is_empty());
    assert_eq!(
        storage.events(session.id, 0, 1001).unwrap_err().code,
        -32602
    );
    drop(storage);
    let second = workspace.parent().unwrap().join("other-workspace");
    fs::create_dir(&second).unwrap();
    let mut storage = Storage::open(&data, &second).unwrap();
    assert!(storage.list_sessions().unwrap().is_empty());
    assert_eq!(storage.get_session(session.id).unwrap_err().code, NOT_FOUND);
    assert_eq!(
        storage.create_session(operation, "page").unwrap_err().code,
        CONFLICT
    );
}

// Simulates the durable SQL cut point without a production fault switch.
fn prepared(storage: &mut Storage) -> (SessionInfo, Operation) {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    let session = SessionInfo {
        id: Uuid::new_v4(),
        workspace_id: storage.workspace_id,
        title: "recover".into(),
        status: "idle".into(),
        created_at: now.clone(),
        updated_at: now.clone(),
        interactive: true,
    };
    let id = Uuid::new_v4();
    let event = JournalEvent {
        schema_version: 1,
        event_id: Uuid::new_v4(),
        session_id: session.id,
        seq: "1".into(),
        kind: "session.created".into(),
        created_at: now,
        payload: json!({"operation_id": id, "session": session}),
        checksum: None,
    };
    let operation = Operation {
        id,
        workspace_id: session.workspace_id,
        digest: semantic_digest(session.workspace_id, &session.title).unwrap(),
        session_id: session.id,
        event_id: event.event_id,
        state: "prepared".into(),
        event,
    };
    storage.prepare(&session, &operation, true, false).unwrap();
    (session, operation)
}

#[test]
fn prepared_cut_points_recover_original_event_exactly_once() {
    // No journal, partial append, complete append before operation completion.
    for cut in 0..3 {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let (session, operation) = prepared(&mut storage);
        let path = storage.journal_path(session.id);
        let mut bytes = serde_json::to_vec(&operation.event).unwrap();
        bytes.push(b'\n');
        if cut > 0 {
            private_dir(path.parent().unwrap()).unwrap();
            let mut file = private_file(&path).unwrap();
            let written = if cut == 1 {
                &bytes[..bytes.len() / 2]
            } else {
                &bytes[..]
            };
            file.write_all(written).unwrap();
            file.sync_all().unwrap();
        }
        drop(storage);
        let mut storage = Storage::open(&data, &workspace).unwrap();
        same(
            &session,
            &storage.create_session(operation.id, "recover").unwrap(),
        );
        assert!(storage.team_mode(session.id).unwrap());
        same(
            &operation.event,
            &storage.events(session.id, 0, 1000).unwrap()[0],
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(
            storage.find_operation(operation.id).unwrap().unwrap().state,
            "completed"
        );
        drop(storage);
        let storage = Storage::open(&data, &workspace).unwrap();
        assert_eq!(storage.events(session.id, 0, 1000).unwrap().len(), 1);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn malformed_identity_sequence_schema_and_duplicate_are_rejected() {
    for case in 0..5 {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage.create_session(Uuid::new_v4(), "corrupt").unwrap();
        let path = storage.journal_path(session.id);
        let mut event = storage.events(session.id, 0, 1).unwrap().remove(0);
        drop(storage);
        match case {
            0 => event.session_id = Uuid::new_v4(),
            1 => event.seq = "01".into(),
            2 => event.schema_version = SCHEMA_VERSION + 1,
            3 => event.payload = json!({"unexpected": true}),
            _ => {}
        }
        let mut bytes = serde_json::to_vec(&event).unwrap();
        bytes.push(b'\n');
        if case == 4 {
            let duplicate = bytes.clone();
            bytes.extend_from_slice(&duplicate);
        }
        fs::write(&path, bytes).unwrap();
        assert!(Storage::open(&data, &workspace).is_err());
    }
}

#[test]
fn oversized_journal_line_is_rejected_without_unbounded_read() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "size").unwrap();
    let path = storage.journal_path(session.id);
    drop(storage);
    fs::write(&path, vec![b'x'; MAX_LINE_BYTES + 1]).unwrap();
    assert!(Storage::open(&data, &workspace).is_err());
    assert_eq!(
        fs::metadata(path).unwrap().len(),
        (MAX_LINE_BYTES + 1) as u64
    );
}

#[test]
fn shared_poison_guard_is_instance_scoped_and_never_restored_from_metadata() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "shared guard")
        .unwrap();
    let guard = storage.poison_flag();
    assert!(Arc::ptr_eq(&guard, &storage.poison_flag()));
    assert!(!guard.load(Ordering::Acquire));
    assert!(!storage.is_poisoned());
    guard.store(true, Ordering::Release);
    assert!(storage.is_poisoned());
    assert_eq!(
        storage.get_session(session.id).unwrap_err().code,
        STORAGE_ERROR
    );
    assert_eq!(
        storage.put_asset(b"must not persist").unwrap_err().code,
        STORAGE_ERROR
    );
    drop(storage);
    let reopened = Storage::open(&data, &workspace).unwrap();
    assert!(!Arc::ptr_eq(&guard, &reopened.poison_flag()));
    assert!(guard.load(Ordering::Acquire));
    assert!(!reopened.is_poisoned());
    assert_eq!(reopened.get_session(session.id).unwrap().id, session.id);
}

#[test]
fn filesystem_failure_poison_reports_prepared_and_recovers_on_restart() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let guard = storage.poison_flag();
    let sessions = data.join("sessions");
    let parked = data.join("parked-sessions");
    fs::rename(&sessions, &parked).unwrap();
    fs::write(&sessions, b"not a directory").unwrap();
    let id = Uuid::new_v4();
    let error = storage
        .create_session(id, "recover failed append")
        .unwrap_err();
    assert_eq!(error.code, STORAGE_ERROR);
    let detail = error.data.unwrap();
    assert_eq!(detail["operation_id"], id.to_string());
    assert_eq!(detail["certainty"], "prepared_or_committed");
    let operation = storage.find_operation(id).unwrap().unwrap();
    assert_eq!(operation.state, "prepared");
    assert!(storage.is_poisoned());
    assert!(guard.load(Ordering::Acquire));
    assert_eq!(storage.list_sessions().unwrap_err().code, STORAGE_ERROR);
    assert_eq!(
        storage
            .create_session(id, "recover failed append")
            .unwrap_err()
            .code,
        STORAGE_ERROR
    );
    drop(storage);
    // Opening creates a new process guard, but unrepaired recovery must still fail.
    assert!(Storage::open(&data, &workspace).is_err());
    assert!(guard.load(Ordering::Acquire));
    fs::remove_file(&sessions).unwrap();
    fs::rename(&parked, &sessions).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert!(!storage.is_poisoned());
    assert!(!Arc::ptr_eq(&guard, &storage.poison_flag()));
    assert!(guard.load(Ordering::Acquire));
    let recovered = storage.create_session(id, "recover failed append").unwrap();
    assert_eq!(recovered.id, operation.session_id);
    same(
        &operation.event,
        &storage.events(recovered.id, 0, 1000).unwrap()[0],
    );
    assert_eq!(storage.list_sessions().unwrap().len(), 1);
}

#[test]
fn corrupt_body_before_incomplete_tail_is_not_truncated() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "bad body").unwrap();
    let path = storage.journal_path(session.id);
    let mut event = storage.events(session.id, 0, 1).unwrap().remove(0);
    drop(storage);
    event.payload = json!({"wrong": true});
    let mut bytes = serde_json::to_vec(&event).unwrap();
    bytes.extend_from_slice(b"\n{partial");
    fs::write(&path, &bytes).unwrap();
    assert!(Storage::open(&data, &workspace).is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn completed_operation_missing_event_is_not_silently_recreated() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "missing").unwrap();
    let path = storage.journal_path(session.id);
    drop(storage);
    fs::remove_file(&path).unwrap();
    assert!(Storage::open(&data, &workspace).is_err());
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn private_permissions_and_broad_existing_directory_rejection() {
    use std::os::unix::fs::PermissionsExt;
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "private").unwrap();
    let journal = storage.journal_path(session.id);
    for directory in [
        data.clone(),
        data.join("sessions"),
        journal.parent().unwrap().to_path_buf(),
    ] {
        assert_eq!(
            fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    for file in [
        data.join(DATABASE_NAME),
        data.join("storage.sqlite3-wal"),
        data.join("storage.sqlite3-shm"),
        data.join("instance.lock"),
        journal,
    ] {
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(storage);
    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Storage::open(&data, &workspace).is_err());
    assert_eq!(
        fs::metadata(data).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[cfg(unix)]
#[test]
fn cold_catalog_uses_observed_sidecar_metadata_after_writer_close() {
    let (_root, data, workspace) = setup();
    let workspace = workspace.canonicalize().unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "cold catalog")
        .unwrap();
    let observed = ["-wal", "-shm"].map(|suffix| {
        let path = data.join(format!("{DATABASE_NAME}{suffix}"));
        let metadata = fs::symlink_metadata(&path).unwrap();
        (path, metadata)
    });
    let list = || {
        read_workbench_session_page(
            &data,
            &workspace,
            session.workspace_id,
            ListSessionPage {
                limit: None,
                lifecycle: None,
                query: None,
                cursor: None,
            },
        )
        .unwrap()
        .unwrap()
        .0
    };
    let before_close = list();
    assert_eq!(before_close["sessions"][0]["id"], json!(session.id));
    drop(storage);
    for (path, metadata) in observed {
        assert_eq!(
            fs::symlink_metadata(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        // The privacy check uses the earlier observation, not the now-absent path.
        check_private_file_metadata(&path, &metadata).unwrap();
    }
    assert_eq!(list(), before_close);
}

#[cfg(unix)]
#[test]
fn cold_catalog_keeps_sidecar_type_and_single_link_checks() {
    let (_root, data, workspace) = setup();
    drop(Storage::open(&data, &workspace).unwrap());
    let sidecar = data.join(format!("{DATABASE_NAME}-journal"));
    fs::create_dir(&sidecar).unwrap();
    assert!(
        open::open_readonly_database(&data)
            .unwrap_err()
            .to_string()
            .contains("expected a real file")
    );
    fs::remove_dir(&sidecar).unwrap();
    let ordinary = data.join("ordinary-file");
    private_file(&ordinary).unwrap();
    fs::hard_link(&ordinary, &sidecar).unwrap();
    assert!(
        open::open_readonly_database(&data)
            .unwrap_err()
            .to_string()
            .contains("refusing multiply linked storage file")
    );
}

fn m5a_selection() -> ModelSelection {
    ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    }
}

#[test]
fn m5a_duplicate_finish_and_late_record_first_wins_without_second_assistant() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a late")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", None, "alpha")
        .unwrap();
    let run = storage
        .start_member_run(session, member.id, None, "late input")
        .unwrap();
    let first = storage
        .finish_member_run(session, run.id, member.id, "first answer", "stop", None)
        .unwrap();
    assert_eq!(first.status, "completed");
    let second = storage
        .finish_member_run(session, run.id, member.id, "second answer", "stop", None)
        .unwrap();
    assert_eq!(second.status, "completed");
    assert!(
        storage
            .record_late_success(session, run.id, member.id, "late answer", "stop")
            .unwrap()
    );
    assert!(
        !storage
            .record_late_success(session, run.id, member.id, "second late", "stop")
            .unwrap()
    );
    let messages = storage.messages(session, Some(member.id), 100).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, "first answer");
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, None);
    let late: String = storage
        .db
        .query_row(
            "SELECT late_output FROM team_member_runs WHERE id=?1",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(late, "late answer");
    let late_count: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE id=?1 AND late_at IS NOT NULL",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(late_count, 1);
}

#[test]
fn m5a_stop_already_stopped_still_cleans_and_keeps_one_completion() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a stop twice")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", None, "alpha")
        .unwrap();
    let run = storage
        .start_member_run(session, member.id, None, "stop me")
        .unwrap();
    storage.stop_member(session, member.id).unwrap();
    let team_id = storage.team(session).unwrap().unwrap().id;
    storage
        .db
        .execute(
            "INSERT INTO board_locks(id,team_id,entry_key,mode,lock_token,owner_member_id,expires_at,created_at)
             VALUES (?1,?2,'stale','write',?3,?4,'2100-01-01T00:00:00Z',?5)",
            params![
                Uuid::new_v4().to_string(),
                team_id.to_string(),
                Uuid::new_v4().to_string(),
                member.id.to_string(),
                now_timestamp()
            ],
        )
        .unwrap();
    storage.stop_member(session, member.id).unwrap();
    let locks: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM board_locks WHERE owner_member_id=?1",
            [member.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(locks, 0);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "stopped");
    assert_eq!(completions[0].task_id, None);
    let messages = storage.messages(session, Some(member.id), 100).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].status, "failed");
    let run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_kind.as_deref(), Some("cancelled"));
}

#[test]
fn v13_team_message_send_is_idempotent_and_input_is_atomic() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "team message operation")
        .unwrap()
        .id;
    let team = storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let operation = Uuid::new_v4();
    let outcome = storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "hello leader",
            Some(operation),
        )
        .unwrap();
    assert!(outcome.leader_directed);
    assert_eq!(outcome.message.id, operation);
    let input = storage.list_inputs(session).unwrap();
    assert_eq!(input.len(), 1);
    assert_eq!(input[0].id, operation);
    assert_eq!(input[0].operation_id, operation);
    assert_eq!(input[0].origin, InputOrigin::TeamMessage);
    assert_eq!(input[0].content, "hello leader");
    assert_eq!(input[0].created_at, outcome.message.created_at);
    assert_eq!(
        storage
            .send_message_with_operation(
                session,
                Some(member.id),
                Some(team.leader_member_id),
                "hello leader",
                Some(operation),
            )
            .unwrap()
            .message,
        outcome.message
    );
    assert_eq!(storage.messages(session, None, 100).unwrap().len(), 1);
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);
    let reused = storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "different content",
            Some(operation),
        )
        .unwrap_err();
    assert_eq!(
        reused.data.as_ref().unwrap()["code"],
        "team_message_operation_reused"
    );
    let missing = storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "missing operation",
            None,
        )
        .unwrap_err();
    assert_eq!(missing.code, -32602);
    let ordinary = storage
        .send_message(
            session,
            Some(team.leader_member_id),
            Some(member.id),
            "ordinary",
        )
        .unwrap();
    assert!(
        !storage
            .list_inputs(session)
            .unwrap()
            .iter()
            .any(|input| input.id == ordinary.id)
    );
}

#[test]
fn v13_team_message_input_failure_rolls_back_the_message() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "team message atomic")
        .unwrap()
        .id;
    let team = storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .db
        .execute_batch(
            "CREATE TRIGGER fail_team_input BEFORE INSERT ON inputs
             BEGIN SELECT RAISE(FAIL,'input fault'); END;",
        )
        .unwrap();
    let operation = Uuid::new_v4();
    assert!(
        storage
            .send_message_with_operation(
                session,
                Some(member.id),
                Some(team.leader_member_id),
                "atomic",
                Some(operation),
            )
            .is_err()
    );
    let messages: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_messages WHERE id=?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let inputs: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM inputs WHERE id=?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(messages, 0);
    assert_eq!(inputs, 0);
}

#[test]
fn v12_inputs_migrate_to_v13_with_rowid_consumed_by_and_index() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "v13 inputs")
        .unwrap()
        .id;
    legacy_schema::demote_schema_to(&storage.db, 12,
            "DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; DROP INDEX inputs_session;
             ALTER TABLE inputs RENAME TO inputs_v13_keep;
             CREATE TABLE inputs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification'))
             );
             INSERT INTO inputs(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,
                    CASE origin WHEN 'team_message' THEN 'user' ELSE origin END
                FROM inputs_v13_keep;
             DROP TABLE inputs_v13_keep;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=12;",
        )
        .unwrap();
    let operation = Uuid::new_v4();
    storage
        .db
        .execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
             VALUES (?1,?2,?3,'legacy',?4,?5,'user')",
            params![
                Uuid::new_v4().to_string(),
                session.to_string(),
                operation.to_string(),
                "2026-01-01T00:00:00Z",
                Uuid::new_v4().to_string()
            ],
        )
        .unwrap();
    let operator_id = Uuid::new_v4();
    let operator_operation = Uuid::new_v4();
    let operator_created = "2025-12-31T23:59:59.123456Z";
    let operator_content = "operator 原文 with spaces  ";
    storage
        .db
        .execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
             VALUES (?1,?2,?3,?4,?5,NULL,'operator_verification')",
            params![
                operator_id.to_string(),
                session.to_string(),
                operator_operation.to_string(),
                operator_content,
                operator_created
            ],
        )
        .unwrap();
    let rowid_before: i64 = storage
        .db
        .query_row(
            "SELECT rowid FROM inputs WHERE operation_id=?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let row = storage
        .db
        .query_row(
            "SELECT rowid,consumed_by,origin FROM inputs WHERE operation_id=?1",
            [operation.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, rowid_before);
    assert!(row.1.is_some());
    assert_eq!(row.2, "user");
    let fk: i64 = storage
        .db
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .unwrap();
    assert_eq!(fk, 1);
    let operator = storage
        .db
        .query_row(
            "SELECT id,operation_id,content,created_at,consumed_by,origin FROM inputs WHERE id=?1",
            [operator_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(operator.0, operator_id.to_string());
    assert_eq!(operator.1, operator_operation.to_string());
    assert_eq!(operator.2, operator_content);
    assert_eq!(operator.3, operator_created);
    assert!(operator.4.is_none());
    assert_eq!(operator.5, "operator_verification");
    assert!(
        storage
            .db
            .execute(
                "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
             VALUES (?1,?2,?3,'duplicate operation',?4,'user')",
                params![
                    Uuid::new_v4().to_string(),
                    session.to_string(),
                    operator_operation.to_string(),
                    operator_created
                ],
            )
            .is_err()
    );
    assert!(
        storage
            .db
            .execute(
                "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
             VALUES (?1,?2,?3,'bad session',?4,'user')",
                params![
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    operator_created
                ],
            )
            .is_err()
    );
    let index: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='inputs_session'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index, 1);
    assert!(
        storage
            .db
            .execute(
                "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                 VALUES (?1,?2,?3,'bad',?4,'not_an_origin')",
                params![
                    Uuid::new_v4().to_string(),
                    session.to_string(),
                    Uuid::new_v4().to_string(),
                    "2026-01-01T00:00:00Z"
                ],
            )
            .is_err()
    );
}

#[test]
fn v13_team_message_operation_blocks_cross_business_reuse_both_directions() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "team operation isolation")
        .unwrap()
        .id;
    let team = storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let nonleader_operation = Uuid::new_v4();
    storage
        .send_message_with_operation(
            session,
            Some(team.leader_member_id),
            Some(member.id),
            "ordinary delivery",
            Some(nonleader_operation),
        )
        .unwrap();
    let user_reuse = storage
        .enqueue_input(session, nonleader_operation, "reuse as user")
        .unwrap_err();
    assert_eq!(user_reuse.code, CONFLICT);
    assert_eq!(
        storage
            .list_inputs(session)
            .unwrap()
            .iter()
            .filter(|input| input.operation_id == nonleader_operation)
            .count(),
        0
    );
    assert_eq!(
        storage
            .messages(session, None, 100)
            .unwrap()
            .iter()
            .filter(|message| message.id == nonleader_operation)
            .count(),
        1
    );

    let user_operation = Uuid::new_v4();
    storage
        .enqueue_input(session, user_operation, "real user input")
        .unwrap();
    let team_reuse = storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "reuse team",
            Some(user_operation),
        )
        .unwrap_err();
    assert_eq!(
        team_reuse.data.as_ref().unwrap()["code"],
        "team_message_operation_reused"
    );
    assert_eq!(
        storage
            .messages(session, None, 100)
            .unwrap()
            .iter()
            .filter(|message| message.id == user_operation)
            .count(),
        0
    );

    let creation_operation = Uuid::new_v4();
    storage
        .create_session(creation_operation, "created operation")
        .unwrap();
    let creation_reuse = storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "reuse creation",
            Some(creation_operation),
        )
        .unwrap_err();
    assert_eq!(
        creation_reuse.data.as_ref().unwrap()["code"],
        "team_message_operation_reused"
    );
    assert_eq!(
        storage
            .messages(session, None, 100)
            .unwrap()
            .iter()
            .filter(|message| message.id == creation_operation)
            .count(),
        0
    );

    let team_creation_operation = Uuid::new_v4();
    storage
        .send_message_with_operation(
            session,
            Some(team.leader_member_id),
            Some(member.id),
            "occupied before creation",
            Some(team_creation_operation),
        )
        .unwrap();
    let creation_blocked = storage
        .create_session(team_creation_operation, "must not be created")
        .unwrap_err();
    assert_eq!(creation_blocked.code, CONFLICT);
    assert!(
        storage
            .find_operation(team_creation_operation)
            .unwrap()
            .is_none()
    );
}

#[test]
fn v12_illegal_origin_aborts_v13_and_preserves_the_original_file() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "illegal origin")
        .unwrap()
        .id;
    let good = Uuid::new_v4();
    let poison = Uuid::new_v4();
    legacy_schema::demote_schema_to(&storage.db, 12, &format!(
            "DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; DROP INDEX inputs_session;
             ALTER TABLE inputs RENAME TO inputs_saved;
             CREATE TABLE inputs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification'))
             );
             INSERT INTO inputs(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,
                    CASE origin WHEN 'team_message' THEN 'user' ELSE origin END
                FROM inputs_saved;
             DROP TABLE inputs_saved;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                VALUES ('{good}','{session}','{good}','good row','2026-01-01T00:00:00Z','user');
             PRAGMA ignore_check_constraints=ON;
             INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                VALUES ('{poison}','{session}','{poison}','poison row','2026-01-01T00:00:01Z','poison_origin');
             PRAGMA ignore_check_constraints=OFF;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=12;"
        ))
        .unwrap();
    drop(storage);
    for _ in 0..2 {
        let error = match Storage::open(&data, &workspace) {
            Ok(_) => panic!("illegal origin migration unexpectedly succeeded"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("constraint") || error.contains("CHECK"),
            "unexpected migration error: {error}"
        );
        let connection = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 12, "failed migration must not advance the header");
        let poison_value: (String, String) = connection
            .query_row(
                "SELECT content,origin FROM inputs WHERE id=?1",
                [poison.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(poison_value, ("poison row".into(), "poison_origin".into()));
        let good_value: String = connection
            .query_row(
                "SELECT origin FROM inputs WHERE id=?1",
                [good.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(good_value, "user");
        let leftover: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='inputs_v13'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0, "rollback must remove the half-migration table");
        drop(connection);
    }
}

#[test]
fn v13_inputs_and_historical_completions_migrate_to_v14_without_backfill() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "v14 migration")
        .unwrap()
        .id;
    let team = storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", None, "alpha")
        .unwrap();
    let manual = storage
        .start_member_run(session, member.id, None, "manual")
        .unwrap();
    storage
        .complete_member_run(session, manual.id, member.id, "old answer", "stop", None)
        .unwrap();
    let operation = Uuid::new_v4();
    storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "legacy team input",
            Some(operation),
        )
        .unwrap();
    let rowid: i64 = storage
        .db
        .query_row(
            "SELECT rowid FROM inputs WHERE id=?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    legacy_schema::demote_schema_to(&storage.db, 13,
            "DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; DROP INDEX inputs_session;
             ALTER TABLE inputs RENAME TO inputs_v14_keep;
             CREATE TABLE inputs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification','team_message'))
             );
             INSERT INTO inputs(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin FROM inputs_v14_keep;
             DROP TABLE inputs_v14_keep;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=13;",
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let migrated = storage.list_inputs(session).unwrap();
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0].origin, InputOrigin::TeamMessage);
    let migrated_rowid: i64 = storage
        .db
        .query_row(
            "SELECT rowid FROM inputs WHERE id=?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated_rowid, rowid);
    let completion = storage.completion_list(session, 10).unwrap().remove(0);
    assert_eq!(completion.notice_input_id, None);
    let fresh = Uuid::new_v4();
    storage
        .db
        .execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
             VALUES (?1,?2,?1,'completion origin accepted','2026-01-01T00:00:00Z','team_completion')",
            params![fresh.to_string(), session.to_string()],
        )
        .unwrap();
    storage
        .db
        .execute("DELETE FROM inputs WHERE id=?1", [fresh.to_string()])
        .unwrap();
    let default_origin = Uuid::new_v4();
    storage
        .db
        .execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at)
             VALUES (?1,?2,?1,'default origin','2026-01-01T00:00:00Z')",
            params![default_origin.to_string(), session.to_string()],
        )
        .unwrap();
    assert_eq!(
        storage
            .list_inputs(session)
            .unwrap()
            .into_iter()
            .find(|row| row.id == default_origin)
            .unwrap()
            .origin,
        InputOrigin::User
    );
}

#[test]
fn v13_illegal_origin_aborts_v14_and_preserves_the_original_file() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "v14 illegal origin")
        .unwrap()
        .id;
    let good = Uuid::new_v4();
    let poison = Uuid::new_v4();
    legacy_schema::demote_schema_to(&storage.db, 13, &format!(
            "DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; DROP INDEX inputs_session;
             ALTER TABLE inputs RENAME TO inputs_v14_saved;
             CREATE TABLE inputs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification','team_message'))
             );
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                VALUES ('{good}','{session}','{good}','good row','2026-01-01T00:00:00Z','team_message');
             PRAGMA ignore_check_constraints=ON;
             INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                VALUES ('{poison}','{session}','{poison}','poison row','2026-01-01T00:00:01Z','poison_origin');
             PRAGMA ignore_check_constraints=OFF;
             DROP TABLE inputs_v14_saved;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=13;"
        ))
        .unwrap();
    drop(storage);
    for _ in 0..2 {
        assert!(Storage::open(&data, &workspace).is_err());
        let connection = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 13);
        let origin: String = connection
            .query_row(
                "SELECT origin FROM inputs WHERE id=?1",
                [poison.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin, "poison_origin");
    }
}

#[test]
fn t35_illegal_origin_aborts_v15_and_preserves_the_original_file() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "t35 illegal origin")
        .unwrap()
        .id;
    let good = Uuid::new_v4();
    let poison = Uuid::new_v4();
    legacy_schema::demote_schema_to(&storage.db, 14, &format!(
            "DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; DROP INDEX inputs_session;
             ALTER TABLE inputs RENAME TO inputs_v15_saved;
             CREATE TABLE inputs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification','team_message','team_completion'))
             );
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                VALUES ('{good}','{session}','{good}','good row','2026-01-01T00:00:00Z','user');
             PRAGMA ignore_check_constraints=ON;
             INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                VALUES ('{poison}','{session}','{poison}','poison row','2026-01-01T00:00:01Z','poison_origin');
             PRAGMA ignore_check_constraints=OFF;
             DROP TABLE inputs_v15_saved;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=14;"
        ))
        .unwrap();
    drop(storage);
    for _ in 0..2 {
        assert!(Storage::open(&data, &workspace).is_err());
        let connection = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 14);
        let origin: String = connection
            .query_row(
                "SELECT origin FROM inputs WHERE id=?1",
                [poison.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin, "poison_origin");
        let debris: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='inputs_v15'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(debris, 0);
    }
}

#[test]
fn background_jobs_v18_output_cursor_limits_cancel_and_recovery() {
    use base64::Engine;
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let session = storage
        .create_session(Uuid::new_v4(), "background jobs")
        .unwrap()
        .id;
    let job = Uuid::new_v4();
    let request = json!({"call_id":job,"name":"job.start","arguments":{"scripts":[]}});
    let (created, existing) = storage
        .create_background_job(job, session, request.clone())
        .unwrap();
    assert!(!existing);
    assert_eq!(created.status, "starting");
    let (duplicate, existing) = storage
        .create_background_job(job, session, request.clone())
        .unwrap();
    assert!(existing);
    assert_eq!(duplicate.id, job);
    assert_eq!(storage.list_background_jobs(session).unwrap().len(), 1);
    assert!(
        storage
            .create_background_job(job, session, json!({"different":true}))
            .is_err()
    );
    storage.mark_background_running(job).unwrap();
    let first = storage
        .append_background_output(job, "stdout", 0, b"first\n")
        .unwrap();
    let second = storage
        .append_background_output(job, "stderr", 0, b"warning\n")
        .unwrap();
    let third = storage
        .append_background_output(job, "stdout", 6, b"second\n")
        .unwrap();
    assert!(first < second && second < third);
    let page = storage.background_job_output(session, job, 0, 1).unwrap();
    assert_eq!(page.chunks.len(), 1);
    assert_eq!(page.next_seq, first);
    assert!(page.has_more);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&page.chunks[0].data_base64)
            .unwrap(),
        b"first\n"
    );
    let rest = storage
        .background_job_output(session, job, first, 2)
        .unwrap();
    assert_eq!(rest.chunks.len(), 2);
    assert_eq!(rest.next_seq, third);
    assert!(!rest.has_more);
    assert_eq!(rest.output_bytes, 21);
    let empty = storage
        .background_job_output(session, job, third, 32)
        .unwrap();
    assert!(empty.chunks.is_empty());
    assert_eq!(empty.next_seq, third);
    assert!(!empty.has_more);
    storage
        .request_background_cancel(job, "user_cancelled")
        .unwrap();
    let finished = storage.finish_background_job(
        job, "cancelled", "unknown", None,
        json!({"code":"cancelled","business_success":false,"reaped":true,"output_complete":true}),
        false,
    ).unwrap();
    assert_eq!(finished.status, "cancelled");
    assert_eq!(finished.reason.as_deref(), Some("user_cancelled"));
    assert!(finished.finished_at.is_some());
    let unchanged = storage
        .finish_background_job(
            job,
            "completed",
            "confirmed",
            Some("wrong"),
            json!({"reaped":true}),
            false,
        )
        .unwrap();
    assert_eq!(unchanged.status, "cancelled");
    assert_eq!(unchanged.reason, finished.reason);

    let mut active = Vec::new();
    for _ in 0..4 {
        let id = Uuid::new_v4();
        storage
            .create_background_job(id, session, json!({"call_id":id}))
            .unwrap();
        active.push(id);
    }
    let overflow = storage.create_background_job(Uuid::new_v4(), session, json!({"overflow":true}));
    assert_eq!(overflow.unwrap_err().code, CONFLICT);
    for id in active {
        storage
            .finish_background_job(
                id,
                "completed",
                "confirmed",
                None,
                json!({"business_success":true,"reaped":true,"output_complete":true}),
                false,
            )
            .unwrap();
    }
    let interrupted = Uuid::new_v4();
    storage
        .create_background_job(interrupted, session, json!({"call_id":interrupted}))
        .unwrap();
    storage.mark_background_running(interrupted).unwrap();
    storage
        .append_background_output(interrupted, "stdout", 0, b"before crash\n")
        .unwrap();
    let columns: Vec<String> = storage
        .db
        .prepare("PRAGMA table_info(background_jobs)")
        .unwrap()
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        !columns
            .iter()
            .any(|column| column.eq_ignore_ascii_case("pid"))
    );
    // A v17 fixture cannot contain the v35 machine-input origin. Historical
    // terminals had no notification outbox; retain the jobs, remove these notices.
    storage
        .db
        .execute("DELETE FROM inputs WHERE origin='job_completion'", [])
        .unwrap();
    // Simulate a downgraded/current-table fixture as the historical migration
    // tests do: v18 creation must be reentrant and preserve the job for recovery.
    legacy_schema::demote_schema_to(&storage.db, 17, "DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=17;").unwrap();
    drop(storage);

    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let recovered = storage.background_job(session, interrupted).unwrap();
    assert_eq!(recovered.status, "interrupted");
    assert_eq!(recovered.effect, "unknown");
    assert_eq!(recovered.reason.as_deref(), Some("core_restarted"));
    assert_eq!(recovered.result.as_ref().unwrap()["reaped"], false);
    assert_eq!(recovered.output_bytes, 13);
    assert!(recovered.output_truncated);
    assert_eq!(recovered.result.as_ref().unwrap()["output_complete"], false);
    let events = storage.events(session, 0, 1000).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "job.finished"
                && event.payload["job_id"] == json!(interrupted))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .filter(|event| event.kind.starts_with("job."))
            .all(|event| crate::journal::event_impact(&event.kind) == Some("audit_only"))
    );
}

#[test]
fn background_recovery_checks_terminal_evidence_before_repairing_missing_start() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "conflicting job")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    storage.db.execute(
        "INSERT INTO background_jobs(id,session_id,status,effect,request_json,created_at,updated_at)
         VALUES (?1,?2,'running','none','{}',?3,?3)",
        params![id.to_string(),session.to_string(),now_timestamp()],
    ).unwrap();
    committed(
        &mut storage,
        draft(
            session,
            "job.finished",
            json!({"job_id":id,"status":"completed"}),
        ),
    );
    let path = storage.journal_path(session);
    let before = fs::read(&path).unwrap();
    drop(storage);
    for _ in 0..2 {
        let err = Storage::open(&data, &workspace)
            .err()
            .expect("contradictory terminal event");
        assert!(format!("{err:#}").contains("already has a terminal audit"));
        assert!(
            fs::read(&path).unwrap() == before,
            "failed recovery wrote a synthetic start"
        );
    }
}

#[test]
fn background_recovery_is_workspace_scoped_and_repairs_missing_audit() {
    let (_root, data, workspace_a) = setup();
    let workspace_b = _root.path().join("workspace-b");
    fs::create_dir(&workspace_b).unwrap();
    let operation = Uuid::new_v4();
    let active = Uuid::new_v4();
    let completed = Uuid::new_v4();
    let now = now_timestamp();
    let mut storage = Storage::open(&data, &workspace_a).unwrap();
    let session = storage
        .create_session(operation, "workspace A jobs")
        .unwrap()
        .id;
    for (id, status, effect, result) in [
        (active, "running", "none", None),
        (
            completed,
            "completed",
            "confirmed",
            Some(
                json!({"business_success":true,"spawned":true,"reaped":true,"output_complete":true}),
            ),
        ),
    ] {
        storage.db.execute(
            "INSERT INTO background_jobs(id,session_id,status,effect,request_json,result_json,created_at,updated_at,finished_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?7,?8)",
            params![id.to_string(),session.to_string(),status,effect,
                json!({"call_id":id,"name":"job.start"}).to_string(),
                result.map(|value|value.to_string()),now,if status=="completed"{Some(now.clone())}else{None}],
        ).unwrap();
    }
    drop(storage);

    let other = Storage::open(&data, &workspace_b).unwrap();
    let status: String = other
        .db
        .query_row(
            "SELECT status FROM background_jobs WHERE id=?1",
            [active.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "running");
    assert!(other.background_job(session, active).is_err());
    drop(other);

    let storage = Storage::open(&data, &workspace_a).unwrap();
    let interrupted = storage.background_job(session, active).unwrap();
    assert_eq!(interrupted.status, "interrupted");
    assert_eq!(interrupted.result.unwrap()["spawned"], Value::Null);
    let completed_record = storage.background_job(session, completed).unwrap();
    assert_eq!(completed_record.status, "completed");
    let events = storage.events(session, 0, 1000).unwrap();
    for (id, kind) in [
        (active, "job.started"),
        (active, "job.finished"),
        (completed, "job.started"),
        (completed, "job.finished"),
    ] {
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == kind && event.payload["job_id"] == json!(id))
                .count(),
            1,
            "missing {kind} for {id}"
        );
    }
    drop(storage);
    let scans = crate::storage::journal_scan_count_for_test();
    let reopened = Storage::open(&data, &workspace_a).unwrap();
    // One startup pass plus one streaming job check for both jobs.
    assert_eq!(crate::storage::journal_scan_count_for_test() - scans, 2);
    assert_eq!(
        reopened.events(session, 0, 1000).unwrap().len(),
        events.len()
    );
}

#[test]
fn job_list_projects_remote_summary_without_script_previews() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "remote jobs")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    storage
        .create_background_job(
            id,
            session,
            json!({
                "name":"job.start","source":"ssh","summary":"build","plan_hash":"hash",
                "arguments":{"scripts":["not part of summary"]},
            }),
        )
        .unwrap();
    let active = storage.list_background_jobs(session).unwrap().remove(0);
    assert_eq!(
        active.request,
        json!({"name":"job.start","source":"ssh","summary":"build","plan_hash":"hash"})
    );
    assert!(active.result.is_none());
    let result = json!({"code":"exit","business_success":false,"spawned":true,"reaped":true,
        "output_complete":true,"artifacts":[{"kind":"log"}],
        "scripts":[{"exit_code":0},{"exit_code":3,"stderr":"x".repeat(16_384)}]});
    storage
        .finish_background_job(id, "failed", "confirmed", None, result.clone(), false)
        .unwrap();
    let job = storage.list_background_jobs(session).unwrap().remove(0);
    assert_eq!(
        job.result.unwrap(),
        json!({"code":"exit","business_success":false,"spawned":true,"reaped":true,
        "output_complete":true,"artifacts":[{"kind":"log"}],"exit_code":3})
    );
    assert_eq!(
        storage.background_job(session, id).unwrap().result,
        Some(result)
    );
}

#[test]
fn background_retention_prunes_only_terminal_and_list_omits_full_request() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "job retention")
        .unwrap()
        .id;
    let active = Uuid::new_v4();
    storage
        .create_background_job(
            active,
            session,
            json!({"name":"job.start","summary":"active"}),
        )
        .unwrap();
    let mut first_terminal = None;
    for index in 0..64 {
        let id = Uuid::new_v4();
        if index == 0 {
            first_terminal = Some(id);
        }
        storage.create_background_job(id,session,json!({"name":"job.start","summary":"bounded",
            "arguments":{"scripts":[{"executor":"sh","args":["secret argv"]}],"env":{"TOKEN":"not-in-list"}}})).unwrap();
        storage.finish_background_job(id,"completed","confirmed",None,
            json!({"business_success":true,"spawned":true,"reaped":true,"output_complete":true}),false).unwrap();
        // This fixture exercises retention of already-read terminal history.
        let observed = storage.background_job(session, id).unwrap();
        job_notification_tests::receipt(
            &mut storage,
            session,
            &observed,
            "tool.result",
            false,
            "completed",
        );
        storage.reconcile_job_notice_reads(session).unwrap();
    }
    let jobs = storage.list_background_jobs(session).unwrap();
    assert_eq!(jobs.len(), 64);
    assert!(jobs.iter().any(|job| job.id == active));
    assert!(!jobs.iter().any(|job| Some(job.id) == first_terminal));
    assert!(
        jobs.iter()
            .all(|job| job.request.get("arguments").is_none())
    );
    assert!(jobs.iter().all(|job| job.request["summary"].is_string()));
    assert_eq!(
        storage.background_job(session, active).unwrap().status,
        "starting"
    );
}

#[test]
fn background_active_limit_is_scoped_to_the_open_workspace() {
    let (_root, data, workspace_a) = setup();
    let workspace_b = _root.path().join("workspace-b");
    fs::create_dir(&workspace_b).unwrap();
    let mut storage = Storage::open(&data, &workspace_a).unwrap();
    let session_a = storage
        .create_session(Uuid::new_v4(), "workspace A active jobs")
        .unwrap()
        .id;
    for _ in 0..4 {
        let id = Uuid::new_v4();
        storage
            .create_background_job(id, session_a, json!({"call_id":id,"name":"job.start"}))
            .unwrap();
        storage.mark_background_running(id).unwrap();
    }
    drop(storage);

    let mut other = Storage::open(&data, &workspace_b).unwrap();
    let session_b = other
        .create_session(Uuid::new_v4(), "workspace B new job")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    other
        .create_background_job(id, session_b, json!({"call_id":id,"name":"job.start"}))
        .unwrap();
    let a_active: i64 = other
        .db
        .query_row(
            "SELECT COUNT(*) FROM background_jobs WHERE session_id=?1 AND status='running'",
            [session_a.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(a_active, 4);
}

#[test]
fn background_cancelling_job_cannot_be_rewritten_as_completed() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "cancel wins")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    storage
        .create_background_job(id, session, json!({"call_id":id,"name":"job.start"}))
        .unwrap();
    storage.mark_background_running(id).unwrap();
    storage
        .request_background_cancel(id, "user_cancelled")
        .unwrap();
    let job = storage
        .finish_background_job(
            id,
            "completed",
            "confirmed",
            None,
            json!({"business_success":true,"spawned":true,"reaped":true,"output_complete":true}),
            false,
        )
        .unwrap();
    assert_eq!(job.status, "cancelled");
    assert_eq!(job.reason.as_deref(), Some("user_cancelled"));
    assert_eq!(job.result.as_ref().unwrap()["business_success"], true);
}

#[test]
fn background_natural_exit_racing_cancel_keeps_the_process_receipt() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "exit wins")
        .unwrap()
        .id;
    for exit in [0, 7] {
        let id = Uuid::new_v4();
        storage
            .create_background_job(id, session, json!({"name":"job.start","call_id":id}))
            .unwrap();
        storage.mark_background_running(id).unwrap();
        storage
            .request_background_cancel(id, "user_cancelled")
            .unwrap();
        let reason = (exit != 0).then_some("nonzero_exit");
        let job = storage
            .finish_background_job(
                id,
                "completed",
                "confirmed",
                reason,
                json!({"business_success":exit==0,"spawned":true,"reaped":true,
                "scripts":[{"exit_code":exit,"reaped":true}],"output_complete":true}),
                false,
            )
            .unwrap();
        assert_eq!(job.status, "completed");
        assert_eq!(job.reason.as_deref(), reason);
        let notice: Value =
            serde_json::from_str(&storage.background_job_notice(session, id).unwrap().1).unwrap();
        assert_eq!(notice["status"], "completed");
        assert_eq!(notice["reason"], json!(reason));
    }
}

#[test]
fn background_oversized_request_cannot_leave_a_job_without_a_start_event() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "large start")
        .unwrap()
        .id;
    let request = json!({"name":"job.start","args":"x".repeat(MAX_LINE_BYTES-100)});
    assert!(
        storage
            .create_background_job(Uuid::new_v4(), session, request)
            .is_err()
    );
    assert!(storage.list_background_jobs(session).unwrap().is_empty());
    drop(storage);
    Storage::open(&data, &workspace).unwrap();
}

#[test]
fn background_oversized_result_audit_is_bounded_listed_and_reopenable() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "oversized background result")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    storage
        .create_background_job(id, session, json!({"call_id":id,"name":"job.start"}))
        .unwrap();
    storage.mark_background_running(id).unwrap();
    let result = json!({
        "code":"completed","business_success":true,"spawned":true,"reaped":true,
        "output_complete":true,"scripts":[{"stdout":"\0".repeat(180_000),"reaped":true}],
        "artifacts":[]
    });
    let encoded = serde_json::to_vec(&result).unwrap();
    assert!(encoded.len() > 1_048_576);
    let job = storage
        .finish_background_job(id, "completed", "confirmed", None, result.clone(), false)
        .unwrap();
    assert_eq!(
        job.result.as_ref().unwrap()["scripts"][0]["stdout"],
        result["scripts"][0]["stdout"]
    );

    let events = storage.events(session, 0, 1000).unwrap();
    let finished = events
        .iter()
        .find(|event| event.kind == "job.finished" && event.payload["job_id"] == json!(id))
        .unwrap();
    assert!(serde_json::to_vec(finished).unwrap().len() < 1_048_576);
    assert_eq!(
        finished.payload["result"]["audit_projection"],
        "bounded_result_v1"
    );
    assert_eq!(
        finished.payload["result"]["full_result_bytes"],
        encoded.len()
    );
    assert_eq!(
        finished.payload["result"]["full_result_sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(finished.payload["result"]["reaped"], true);
    assert!(finished.payload["result"].get("scripts").is_none());

    let listed = storage.list_background_jobs(session).unwrap();
    assert_eq!(listed[0].result.as_ref().unwrap()["reaped"], true);
    assert!(listed[0].result.as_ref().unwrap().get("scripts").is_none());
    let full = storage.background_job(session, id).unwrap();
    assert!(full.result.as_ref().unwrap().get("scripts").is_some());
    drop(storage);

    let reopened = Storage::open(&data, &workspace).unwrap();
    let after = reopened.events(session, 0, 1000).unwrap();
    assert_eq!(after.len(), events.len());
    assert_eq!(
        after
            .iter()
            .find(|event| event.event_id == finished.event_id)
            .unwrap()
            .payload,
        finished.payload
    );
}

#[test]
fn background_cancelling_reap_failure_remains_failed_unknown() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "cancel reaping unknown")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    storage
        .create_background_job(id, session, json!({"call_id":id,"name":"job.start"}))
        .unwrap();
    storage.mark_background_running(id).unwrap();
    storage
        .request_background_cancel(id, "user_cancelled")
        .unwrap();
    let job = storage
        .finish_background_job(
            id,
            "failed",
            "unknown",
            Some("process_reap_timeout"),
            json!({"code":"process_reap_timeout","business_success":false,
                "spawned":true,"reaped":false,"output_complete":false}),
            true,
        )
        .unwrap();
    assert_eq!(job.status, "failed");
    assert_eq!(job.effect, "unknown");
    assert_eq!(job.reason.as_deref(), Some("process_reap_timeout"));
    assert_eq!(job.result.as_ref().unwrap()["reaped"], false);
    let events = storage.events(session, 0, 1000).unwrap();
    let finished = events
        .iter()
        .find(|event| event.kind == "job.finished" && event.payload["job_id"] == json!(id))
        .unwrap();
    assert_eq!(finished.payload["status"], "failed");
    assert_eq!(finished.payload["result"]["reaped"], false);
}

#[test]
fn background_legacy_full_finished_audit_remains_compatible() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "legacy full background audit")
        .unwrap()
        .id;
    let id = Uuid::new_v4();
    let now = now_timestamp();
    let request = json!({"call_id":id,"name":"job.start"});
    let result = json!({"business_success":true,"spawned":true,"reaped":true,
        "output_complete":true,"scripts":[{"stdout":"\0".repeat(90_000)}],"artifacts":[]});
    storage.db.execute(
        "INSERT INTO background_jobs(id,session_id,status,effect,request_json,result_json,created_at,updated_at,finished_at)
         VALUES (?1,?2,'completed','confirmed',?3,?4,?5,?5,?5)",
        params![id.to_string(),session.to_string(),request.to_string(),result.to_string(),now],
    ).unwrap();
    committed(
        &mut storage,
        draft(
            session,
            "job.started",
            json!({"job_id":id,"session_id":session,"status":"starting","request":request}),
        ),
    );
    let legacy = json!({"job_id":id,"session_id":session,"status":"completed","effect":"confirmed",
        "reason":null,"result":result,"output_bytes":0,"output_truncated":false,
        "created_at":now,"updated_at":now,"finished_at":now});
    // Simulate a durable tail beyond one page with a stale SQL index. Write
    // in one pass instead of revalidating the growing fixture on every append.
    let path = storage.journal_path(session);
    drop(storage);
    let mut tail = std::io::BufWriter::new(OpenOptions::new().append(true).open(&path).unwrap());
    let mut push = |seq: u64, kind: &str, payload: Value| {
        let mut event = JournalEvent {
            schema_version: SCHEMA_VERSION,
            event_id: Uuid::new_v4(),
            session_id: session,
            seq: seq.to_string(),
            kind: kind.into(),
            created_at: now.clone(),
            payload,
            checksum: None,
        };
        event.checksum = Some(event_digest(&event).unwrap());
        serde_json::to_writer(&mut tail, &event).unwrap();
        tail.write_all(b"\n").unwrap();
        event
    };
    for seq in 3..=1000 {
        push(seq, "audit.note", json!({}));
    }
    let finished = push(1001, "job.finished", legacy);
    tail.flush().unwrap();
    drop(tail);
    let bytes = serde_json::to_vec(&finished).unwrap().len();
    assert!(bytes > 1_048_576 / 2 && bytes < 1_048_576);
    assert!(finished.payload["result"]["scripts"].is_array());
    let before = fs::read(&path).unwrap();
    let scans = journal_scan_count_for_test();
    let reopened = Storage::open(&data, &workspace).unwrap();
    assert_eq!(journal_scan_count_for_test() - scans, 2);
    assert!(fs::read(&path).unwrap() == before);
    assert_eq!(
        reopened.background_job(session, id).unwrap().status,
        "completed"
    );
    let events = reopened.events(session, 1000, 1000).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events
            .iter()
            .find(|event| event.event_id == finished.event_id)
            .unwrap()
            .payload,
        finished.payload
    );
}

#[test]
fn automatic_title_is_once_only_and_recovers_from_verified_journal() {
    let (_temp, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let create = Uuid::new_v4();
    let auto = store
        .create_session_with_title_input(create, None, None, true)
        .unwrap()
        .id;
    let named = store.create_session(Uuid::new_v4(), "Untitled").unwrap().id;
    let legacy = store
        .create_session(Uuid::new_v4(), "Legacy custom title")
        .unwrap()
        .id;
    let quiet = store
        .create_session_with_title_input(Uuid::new_v4(), None, None, false)
        .unwrap()
        .id;
    let archived = store
        .create_session_with_title_input(Uuid::new_v4(), None, None, true)
        .unwrap()
        .id;
    store
        .apply_session_action(archived, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    for other in [named, legacy, quiet, archived] {
        assert!(matches!(
            store.append(draft(other, TITLE_EVENT, json!({"title":"not allowed"}))),
            AppendOutcome::RejectedBeforeWrite(_)
        ));
    }
    assert!(
        store
            .create_session_with_title_input(create, Some("Untitled"), None, true)
            .is_err()
    );
    assert!(matches!(
        store.append(draft(auto, TITLE_EVENT, json!({"title":"a".repeat(81)}))),
        AppendOutcome::RejectedBeforeWrite(_)
    ));
    assert!(matches!(
        store.append(draft(auto, TITLE_EVENT, json!({"title":"<b>Durable</b>"}))),
        AppendOutcome::Committed(_)
    ));
    assert!(matches!(
        store.append(draft(auto, TITLE_EVENT, json!({"title":"not twice"}))),
        AppendOutcome::RejectedBeforeWrite(_)
    ));
    // Simulate journal sync succeeding just before the SQLite receipt/title transaction.
    let interrupted = store
        .create_session_with_title_input(Uuid::new_v4(), None, None, true)
        .unwrap()
        .id;
    let mut update = JournalEvent {
        schema_version: SCHEMA_VERSION,
        event_id: Uuid::new_v4(),
        session_id: interrupted,
        seq: "2".into(),
        kind: TITLE_EVENT.into(),
        created_at: now_timestamp(),
        payload: json!({"title":"Recovered topic"}),
        checksum: None,
    };
    update.checksum = Some(event_digest(&update).unwrap());
    let mut file = OpenOptions::new()
        .append(true)
        .open(store.journal_path(interrupted))
        .unwrap();
    writeln!(file, "{}", serde_json::to_string(&update).unwrap()).unwrap();
    file.sync_all().unwrap();
    drop(file);
    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        store.get_session(interrupted).unwrap().title,
        "Recovered topic"
    );
    assert_eq!(store.get_session(auto).unwrap().title, "<b>Durable</b>");
    assert!(!store.automatic_title_pending(auto).unwrap());
    let listed = store
        .session_list_page(ListSessionPage {
            limit: Some(10),
            lifecycle: None,
            query: Some("durable".into()),
            cursor: None,
        })
        .unwrap();
    assert_eq!(listed["sessions"][0]["id"], json!(auto));
    assert_eq!(listed["sessions"][0]["title"], "<b>Durable</b>");
    assert_eq!(
        store.events(auto, 0, 20).unwrap()[0].payload["session"]["title"],
        "Untitled"
    );
}

#[test]
fn repeated_asset_publication_rechecks_changed_content() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let original = b"frozen tool registry";
    let reference = store.put_asset(original).unwrap();
    let path = store.asset_directory().join(&reference.sha256);
    assert_eq!(store.put_asset(original).unwrap().sha256, reference.sha256);
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, vec![0; original.len()]).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert!(store.put_asset(original).is_err());
    assert!(store.is_poisoned());
}
