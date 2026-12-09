use super::*;
#[path = "job_notifications.rs"]
mod job_notification_tests;
#[path = "root_access.rs"]
mod root_access_tests;
use super::legacy_schema;
use crate::kb::KbScope;
use crate::plan::PlanItemInput;
use crate::team::{MemberRun, TeamRecoveryReport};
use tempfile::TempDir;

#[path = "history_access.rs"]
mod history_access_tests;

#[path = "history_access_cross_workspace.rs"]
mod history_access_cross_workspace_tests;

#[path = "session_artifacts.rs"]
mod session_artifact_tests;

#[path = "automations.rs"]
mod automation_tests;
#[path = "images.rs"]
mod image_tests;
#[path = "progress.rs"]
mod progress_tests;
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

    // blocked requires all three fields; a rejected full replacement keeps the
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
    let storage = Storage::open(&data, &workspace).unwrap();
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
        self.prepare(&session, &old, false).unwrap();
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
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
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
    for tamper in 0..3 {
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
    let outside = data.join("external-link");
    fs::hard_link(&target, &outside).unwrap();
    assert!(storage.read_asset(&reference).is_err());
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.put_asset(b"immutable published asset").is_err());
    assert!(outside.exists());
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
    storage.prepare(&session, &operation, true).unwrap();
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

#[test]
fn v6_occurrence_rows_migrate_to_v9_with_interval_default_and_reentry() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let session = storage
        .create_session(Uuid::new_v4(), "v7 occurrence migration")
        .unwrap()
        .id;
    let due = "2026-01-01T00:00:00.000000Z";
    let event = Uuid::new_v4();
    let occurrence = storage
        .reserve_occurrence(session, due, due, 0, 300, event, due)
        .unwrap();
    assert_eq!(occurrence.interval_sec, 300);
    legacy_schema::demote_schema_to(&storage.db, 6,
            "ALTER TABLE tasknode_reminder_occurrences DROP COLUMN interval_sec;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=6;",
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let migrated = storage.occurrence(session, due).unwrap().unwrap();
    assert_eq!(migrated.plan_revision, 0);
    assert_eq!(migrated.interval_sec, 600);
    assert_eq!(migrated.event_id, Some(event));
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(
        storage
            .occurrence(session, due)
            .unwrap()
            .unwrap()
            .interval_sec,
        600
    );
}

#[test]
fn v7_database_migrates_to_v9_with_proposal_and_merge_tables_and_reentry() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    storage
        .create_session(Uuid::new_v4(), "v7 proposal migration")
        .unwrap();
    storage.kb_ensure_schema().unwrap();
    storage
        .kb_ensure_scope(crate::kb::KbScope::Workspace)
        .unwrap();
    storage
        .kb_create_category(
            crate::kb::KbScope::Workspace,
            None,
            "legacy category",
            "migration-test",
            &crate::kb::KbLimits::default(),
            None,
        )
        .unwrap();
    let table_count: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='kb_change_proposals'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table_count, 1);
    legacy_schema::demote_schema_to(&storage.db, 7, "DROP TABLE kb_change_proposals; DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=7;")
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let categories = storage
        .kb_list_categories(crate::kb::KbScope::Workspace)
        .unwrap();
    assert!(
        categories
            .iter()
            .any(|category| category.name == "legacy category")
    );
    let table_count: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='kb_change_proposals'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table_count, 1);
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(
        storage
            .kb_list_categories(crate::kb::KbScope::Workspace)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn v8_database_adds_merge_control_tables_without_touching_kb_data() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    storage.kb_ensure_schema().unwrap();
    storage
        .kb_ensure_scope(crate::kb::KbScope::Workspace)
        .unwrap();
    storage
        .kb_create_category(
            crate::kb::KbScope::Workspace,
            None,
            "v8 merge legacy",
            "migration-test",
            &crate::kb::KbLimits::default(),
            None,
        )
        .unwrap();
    legacy_schema::demote_schema_to(&storage.db, 8,
            "DROP TABLE kb_merge_mappings;
             DROP TABLE kb_merge_units;
             DROP TABLE kb_merge_jobs;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=8;",
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let merge_tables: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'
             AND name IN ('kb_merge_jobs','kb_merge_units','kb_merge_mappings')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(merge_tables, 3);
    assert!(
        storage
            .kb_list_categories(crate::kb::KbScope::Workspace)
            .unwrap()
            .iter()
            .any(|category| category.name == "v8 merge legacy")
    );
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(
        storage
            .kb_list_categories(crate::kb::KbScope::Workspace)
            .unwrap()
            .len(),
        1
    );
}

fn m5a_selection() -> ModelSelection {
    ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    }
}

fn m5a_auto_task(subject: &str, blocked_by: Vec<Uuid>) -> crate::team::TaskSave {
    crate::team::TaskSave {
        id: None,
        subject: subject.into(),
        description: String::new(),
        status: None,
        assignment_mode: Some(crate::team::ASSIGNMENT_MODE_AUTO.into()),
        tools: None,
        owner_member_id: None,
        clear_owner: false,
        preferred_member_id: None,
        clear_preferred_member: false,
        preferred_model: None,
        clear_preferred_model: false,
        blocked_by,
        clear_blocked_by: false,
        write_scopes: Vec::new(),
        priority: None,
        revision: None,
    }
}

/// Same shape as m5a_auto_task but explicitly manual: claim_next/claim_task only
/// admit manual tasks, so generic claim/race/history tests use this fixture.
fn m5a_manual_queue_task(subject: &str, blocked_by: Vec<Uuid>) -> crate::team::TaskSave {
    let mut task = m5a_auto_task(subject, blocked_by);
    task.assignment_mode = Some(crate::team::ASSIGNMENT_MODE_MANUAL.into());
    task
}

fn m5a_dispatch_one(
    storage: &mut Storage,
    session: Uuid,
    member_id: Uuid,
) -> (Uuid, Uuid, MemberRun) {
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .expect("auto candidate");
    let run_id = Uuid::new_v4();
    let dispatch_id = Uuid::new_v4();
    let run = storage
        .dispatch_auto_task(
            session,
            run_id,
            dispatch_id,
            "test-epoch",
            candidate.task.id,
            member_id,
            candidate.task.revision,
            &candidate.selection,
            &candidate.input,
        )
        .unwrap()
        .expect("admitted");
    (candidate.task.id, dispatch_id, run)
}

#[test]
fn m5a_restart_recovery_orphans_active_run_and_blocks_task_for_review() {
    let (_root, data, workspace) = setup();
    let (session, task_id, team_id, member_id, run_id, started_revision) = {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "m5a restart")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let task = storage
            .save_task(session, &m5a_auto_task("survive restart", Vec::new()), None)
            .unwrap();
        let (task_id, _dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
        assert_eq!(task_id, task.id);
        let started = storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == task.id)
            .unwrap();
        assert_eq!(started.status, "in_progress");
        assert_eq!(started.owner_member_id, Some(member.id));
        let team_id = storage.team(session).unwrap().unwrap().id;
        storage
            .db
            .execute(
                "INSERT INTO board_locks(id,team_id,entry_key,mode,lock_token,owner_member_id,expires_at,created_at)
                 VALUES (?1,?2,'orphan-lock','write',?3,?4,'2100-01-01T00:00:00Z',?5)",
                params![
                    Uuid::new_v4().to_string(),
                    team_id.to_string(),
                    Uuid::new_v4().to_string(),
                    member.id.to_string(),
                    now_timestamp()
                ],
            )
            .unwrap();
        drop(storage);
        (
            session,
            task_id,
            team_id,
            member.id,
            run.id,
            started.revision,
        )
    };
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let report = storage.recover_team_dispatches("test-epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    assert_eq!(report.orphaned_dispatches, 1);
    assert_eq!(report.completions, 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "orphaned");
    assert_eq!(completions[0].task_id, Some(task_id));
    assert_eq!(completions[0].run_id, run_id);
    let run = storage
        .run_by_id(session, run_id, member_id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_kind.as_deref(), Some("orphaned"));
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == task_id)
        .unwrap();
    assert_eq!(task.status, "blocked");
    assert_eq!(task.owner_member_id, None);
    assert_eq!(task.revision, started_revision + 1);
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none(),
        "a task blocked by startup recovery is never auto-dispatched again"
    );
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE run_id=?1",
            [run_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "orphaned");
    let orphan_locks: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM board_locks WHERE team_id=?1 AND owner_member_id=?2",
            params![team_id.to_string(), member_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(orphan_locks, 0);
    let foreign_key_errors: i64 = storage
        .db
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(foreign_key_errors, 0);
    let blocked_revision = task.revision;
    let completion_id = completions[0].id;
    assert_eq!(
        storage.recover_team_dispatches("test-epoch").unwrap(),
        TeamRecoveryReport::default()
    );
    let repeated = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(repeated.status, "blocked");
    assert_eq!(repeated.owner_member_id, None);
    assert_eq!(repeated.revision, blocked_revision);
    let repeated_completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(repeated_completions.len(), 1);
    assert_eq!(repeated_completions[0].id, completion_id);
    assert_eq!(repeated_completions[0].status, "orphaned");
}

#[test]
fn m5a_recovery_inconsistency_fails_closed_without_partial_repair() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a inconsistent")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("inconsistent", Vec::new()), None)
        .unwrap();
    let (_task_id, _dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_member_runs SET status='completed',finished_at=?1 WHERE id=?2",
            params![now_timestamp(), run.id.to_string()],
        )
        .unwrap();
    let error = storage.recover_team_dispatches("test-epoch").unwrap_err();
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "team_recovery_inconsistent"
    );
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE run_id=?1",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "dispatched");
    assert!(storage.completion_list(session, 10).unwrap().is_empty());
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == task.id)
            .unwrap()
            .status,
        "in_progress"
    );
}

#[test]
fn m5a_save_task_guard_blocks_mutation_while_dispatch_active() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a save guard")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("guarded", Vec::new()), None)
        .unwrap();
    let (_task_id, _dispatch_id, _run) = m5a_dispatch_one(&mut storage, session, member.id);
    let current = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    let mut update = m5a_auto_task("changed", Vec::new());
    update.id = Some(task.id);
    update.assignment_mode = Some(crate::team::ASSIGNMENT_MODE_MANUAL.into());
    update.status = Some("pending".into());
    let error = storage
        .save_task(session, &update, Some(current.revision))
        .unwrap_err();
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert!(
        error.data.as_ref().unwrap()["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "status_not_blocked")
    );
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == task.id)
            .unwrap()
            .status,
        "in_progress"
    );
}

#[test]
fn m5a_v10_fresh_foreign_keys_and_legacy_manual_default() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.schema_version(),
        crate::storage::DATABASE_SCHEMA_VERSION
    );
    assert_eq!(crate::kb::REQUIRED_DATABASE_SCHEMA_VERSION, 6);
    assert_eq!(crate::kb::KB_INDEX_SCHEMA_VERSION, 1);
    let session = storage
        .create_session(Uuid::new_v4(), "m5a schema")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let new_task = storage
        .save_task(
            session,
            &crate::team::TaskSave {
                id: None,
                subject: "omitted assignment".into(),
                description: String::new(),
                status: None,
                assignment_mode: None,
                tools: None,
                owner_member_id: None,
                clear_owner: false,
                preferred_member_id: None,
                clear_preferred_member: false,
                preferred_model: None,
                clear_preferred_model: false,
                blocked_by: Vec::new(),
                clear_blocked_by: false,
                write_scopes: Vec::new(),
                priority: None,
                revision: None,
            },
            None,
        )
        .unwrap();
    assert_eq!(new_task.assignment_mode, "manual");
    let mut invalid = m5a_auto_task("invalid", Vec::new());
    invalid.assignment_mode = Some("queue".into());
    assert_eq!(
        storage.save_task(session, &invalid, None).unwrap_err().code,
        -32602
    );
    let team_id = storage.team(session).unwrap().unwrap().id;
    storage
        .db
        .execute(
            "INSERT INTO team_tasks(id,team_id,subject,description,status,owner_member_id,
             write_scopes_json,priority,revision,created_at,updated_at)
             VALUES (?1,?2,'legacy','','pending',NULL,'[]',0,0,?3,?3)",
            params![
                Uuid::new_v4().to_string(),
                team_id.to_string(),
                now_timestamp()
            ],
        )
        .unwrap();
    let legacy_mode: String = storage
        .db
        .query_row(
            "SELECT assignment_mode FROM team_tasks WHERE subject='legacy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_mode, "manual");
    let foreign_key_errors: i64 = storage
        .db
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(foreign_key_errors, 0);
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.schema_version(),
        crate::storage::DATABASE_SCHEMA_VERSION
    );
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
fn m5a_admission_cas_revision_mismatch_and_no_model_create_nothing() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a admission")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("cas", Vec::new()), None)
        .unwrap();
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    let run_id = Uuid::new_v4();
    let dispatch_id = Uuid::new_v4();
    let admitted = storage
        .dispatch_auto_task(
            session,
            run_id,
            dispatch_id,
            "test-epoch",
            candidate.task.id,
            member.id,
            candidate.task.revision + 1,
            &candidate.selection,
            &candidate.input,
        )
        .unwrap();
    assert!(admitted.is_none());
    assert!(storage.member_runs(session, member.id).unwrap().is_empty());
    let dispatches: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE team_id=?1",
            [storage.team(session).unwrap().unwrap().id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatches, 0);
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|value| value.id == task.id)
            .unwrap()
            .status,
        "pending"
    );

    let no_model_session = storage
        .create_session(Uuid::new_v4(), "m5a no model")
        .unwrap()
        .id;
    storage.ensure_team(no_model_session).unwrap();
    let no_model = storage
        .create_member(no_model_session, "beta", None, "beta")
        .unwrap();
    let next = storage
        .save_task(
            no_model_session,
            &m5a_auto_task("no model", Vec::new()),
            None,
        )
        .unwrap();
    assert!(
        storage
            .auto_dispatch_candidate(no_model_session, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        storage
            .tasks(no_model_session)
            .unwrap()
            .into_iter()
            .find(|value| value.id == next.id)
            .unwrap()
            .status,
        "pending"
    );
    assert!(
        storage
            .member_runs(no_model_session, no_model.id)
            .unwrap()
            .is_empty()
    );
    assert!(storage.member_runs(session, member.id).unwrap().is_empty());
}

#[test]
fn m5a_auto_complete_closes_task_clears_owner_and_late_is_noop() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a auto complete")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("finish me", Vec::new()), None)
        .unwrap();
    let (task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let started = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(started.status, "in_progress");
    assert_eq!(started.owner_member_id, Some(member.id));

    let finalized = storage
        .complete_member_run(session, run.id, member.id, "all done", "stop", None)
        .unwrap();
    assert!(!finalized.late);
    assert_eq!(finalized.completion_status.as_deref(), Some("completed"));
    assert_eq!(finalized.task_status.as_deref(), Some("completed"));
    let completed = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.owner_member_id, None);
    assert_eq!(completed.revision, started.revision + 1);
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "completed");

    let late_success = storage
        .complete_member_run(session, run.id, member.id, "late", "stop", None)
        .unwrap();
    assert!(late_success.late);
    assert_eq!(late_success.task_status.as_deref(), Some("completed"));
    let late_failure = storage
        .fail_member_run_v2(session, run.id, member.id, "provider", "late", None)
        .unwrap();
    assert!(late_failure.late);
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(after.status, "completed");
    assert_eq!(after.owner_member_id, None);
    assert_eq!(after.revision, completed.revision);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    let messages = storage.messages(session, Some(member.id), 100).unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == "assistant")
            .count(),
        1,
        "late/duplicate finalize writes no second assistant message"
    );
}

#[test]
fn m5a_auto_failure_blocks_task_and_only_explicit_requeue_redispatches() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a auto failure")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("fail me", Vec::new()), None)
        .unwrap();
    let (task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let started = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(started.status, "in_progress");
    assert_eq!(started.owner_member_id, Some(member.id));

    let finalized = storage
        .fail_member_run_v2(session, run.id, member.id, "http", "http_status", Some(401))
        .unwrap();
    assert!(!finalized.late);
    assert_eq!(finalized.completion_status.as_deref(), Some("failed"));
    assert_eq!(finalized.task_status.as_deref(), Some("blocked"));
    let blocked = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, started.revision + 1);
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "failed");
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none(),
        "a failed auto task is never requeued or redispatched automatically"
    );

    let late = storage
        .fail_member_run_v2(session, run.id, member.id, "provider", "late", None)
        .unwrap();
    assert!(late.late);
    let still_blocked = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(still_blocked.status, "blocked");
    assert_eq!(still_blocked.revision, blocked.revision);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);

    let mut update = m5a_auto_task("fail me", Vec::new());
    update.id = Some(task_id);
    update.status = Some("pending".into());
    let requeued = storage
        .save_task(session, &update, Some(blocked.revision))
        .unwrap();
    assert_eq!(requeued.status, "pending");
    assert_eq!(requeued.owner_member_id, None);
    assert_eq!(requeued.revision, blocked.revision + 1);
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .expect("explicitly requeued task is dispatchable again");
    assert_eq!(candidate.task.id, task_id);
    let (again_task, again_dispatch, again_run) =
        m5a_dispatch_one(&mut storage, session, member.id);
    assert_eq!(again_task, task_id);
    assert_eq!(again_run.dispatch_id, Some(again_dispatch));
    let second_try = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(second_try.status, "in_progress");
    assert_eq!(second_try.owner_member_id, Some(member.id));
    let done = storage
        .complete_member_run(session, again_run.id, member.id, "second try", "stop", None)
        .unwrap();
    assert!(!done.late);
    assert_eq!(done.task_status.as_deref(), Some("completed"));
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 2);
}

#[test]
fn m5a_auto_finalize_survives_task_predicate_mismatch_and_reads_actual_status() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a task mismatch")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("mismatch", Vec::new()), None)
        .unwrap();
    let (task_id, _dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='cancelled',revision=revision+1,updated_at=?1 WHERE id=?2",
            params![now_timestamp(), task_id.to_string()],
        )
        .unwrap();
    let mismatched = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(mismatched.status, "cancelled");
    assert_eq!(mismatched.owner_member_id, Some(member.id));

    let finalized = storage
        .complete_member_run(session, run.id, member.id, "still done", "stop", None)
        .unwrap();
    assert!(
        !finalized.late,
        "a task CAS mismatch must not turn the finalize late"
    );
    assert_eq!(finalized.completion_status.as_deref(), Some("completed"));
    assert_eq!(finalized.task_status.as_deref(), Some("cancelled"));
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(after.status, "cancelled");
    assert_eq!(after.owner_member_id, Some(member.id));
    assert_eq!(after.revision, mismatched.revision);
    let stored = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "completed");
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
}

#[test]
fn m5a_auto_failure_survives_task_predicate_mismatch_and_reads_actual_status() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a failure mismatch")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(
            session,
            &m5a_auto_task("failure mismatch", Vec::new()),
            None,
        )
        .unwrap();
    let (task_id, _dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='cancelled',revision=revision+1,updated_at=?1 WHERE id=?2",
            params![now_timestamp(), task_id.to_string()],
        )
        .unwrap();
    let mismatched = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(mismatched.status, "cancelled");
    assert_eq!(mismatched.owner_member_id, Some(member.id));

    let finalized = storage
        .fail_member_run_v2(
            session,
            run.id,
            member.id,
            "provider",
            "http_401",
            Some(401),
        )
        .unwrap();
    assert!(
        !finalized.late,
        "a task CAS mismatch must not turn the failure finalize late"
    );
    assert_eq!(finalized.completion_status.as_deref(), Some("failed"));
    assert_eq!(finalized.task_status.as_deref(), Some("cancelled"));
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(
        after.status, "cancelled",
        "the finalizer must not overwrite the row the task predicate no longer matches"
    );
    assert_eq!(after.owner_member_id, Some(member.id));
    assert_eq!(after.revision, mismatched.revision);
    let stored = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "failed");
    assert_eq!(stored.error_kind.as_deref(), Some("provider"));
    assert_eq!(stored.error_code.as_deref(), Some("http_401"));
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "failed");
    assert_eq!(completions[0].task_id, Some(task_id));
    assert_eq!(completions[0].member_id, member.id);
    assert_eq!(completions[0].run_id, run.id);

    let repeated = storage
        .fail_member_run_v2(session, run.id, member.id, "provider", "late", None)
        .unwrap();
    assert!(repeated.late);
    assert_eq!(repeated.completion_status.as_deref(), Some("failed"));
    assert_eq!(repeated.task_status.as_deref(), Some("cancelled"));
    let unchanged = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(unchanged.status, "cancelled");
    assert_eq!(unchanged.owner_member_id, Some(member.id));
    assert_eq!(unchanged.revision, mismatched.revision);
    assert_eq!(
        storage.completion_list(session, 10).unwrap().len(),
        1,
        "a repeated finalize never appends a second completion"
    );
}

#[test]
fn m5a_auto_finalize_rejects_terminal_dispatch_as_late() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a dispatch mismatch")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(
            session,
            &m5a_auto_task("dispatch mismatch", Vec::new()),
            None,
        )
        .unwrap();
    let (task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_task_dispatches SET status='orphaned',finished_at=?1,updated_at=?1 WHERE id=?2",
            params![now_timestamp(), dispatch_id.to_string()],
        )
        .unwrap();

    let finalized = storage
        .complete_member_run(session, run.id, member.id, "late output", "stop", None)
        .unwrap();
    assert!(finalized.late);
    assert_eq!(finalized.completion_status, None);
    assert_eq!(finalized.task_status.as_deref(), Some("in_progress"));
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(task.status, "in_progress");
    assert_eq!(task.owner_member_id, Some(member.id));
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "orphaned");
    let stored = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "running");
    assert!(storage.completion_list(session, 10).unwrap().is_empty());
}

#[test]
fn m5a_auto_failure_rejects_terminal_dispatch_as_late() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a failure dispatch mismatch")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(
            session,
            &m5a_auto_task("failure dispatch mismatch", Vec::new()),
            None,
        )
        .unwrap();
    let (task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let started = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(started.status, "in_progress");
    assert_eq!(started.owner_member_id, Some(member.id));

    // Safety-net window: the terminal dispatch was written without normalizing
    // the run, task, pending message, or completion. This is not a stop path.
    storage
        .db
        .execute(
            "UPDATE team_task_dispatches SET status='cancelled',finished_at=?1,updated_at=?1 WHERE id=?2",
            params![now_timestamp(), dispatch_id.to_string()],
        )
        .unwrap();
    let (cancelled_status, cancelled_finished_at, cancelled_updated_at): (
        String,
        Option<String>,
        String,
    ) = storage
        .db
        .query_row(
            "SELECT status,finished_at,updated_at FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(cancelled_status, "cancelled");
    assert!(cancelled_finished_at.is_some());
    let pending_messages = storage.messages(session, Some(member.id), 100).unwrap();
    assert_eq!(pending_messages.len(), 1);
    assert_eq!(pending_messages[0].role, "user");
    assert_eq!(pending_messages[0].status, "pending");
    assert!(storage.completion_list(session, 10).unwrap().is_empty());
    let running = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(running.status, "running");
    assert_eq!(running.output, None);
    assert_eq!(running.finish_reason, None);
    assert_eq!(running.error_kind, None);
    assert_eq!(running.error_code, None);
    assert_eq!(running.http_status, None);
    assert_eq!(running.finished_at, None);

    let finalized = storage
        .fail_member_run_v2(
            session,
            run.id,
            member.id,
            "provider",
            "http_503",
            Some(503),
        )
        .unwrap();
    assert!(
        finalized.late,
        "a terminal dispatch makes failure finalization late"
    );
    assert_eq!(finalized.completion_id, None);
    assert_eq!(finalized.completion_status, None);
    assert_eq!(finalized.task_status.as_deref(), Some("in_progress"));
    assert_eq!(finalized.run.status, "running");
    assert_eq!(finalized.run.output, None);
    assert_eq!(finalized.run.finish_reason, None);
    assert_eq!(finalized.run.error_kind, None);
    assert_eq!(finalized.run.error_code, None);
    assert_eq!(finalized.run.http_status, None);
    assert_eq!(finalized.run.finished_at, None);

    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(task.status, "in_progress");
    assert_eq!(task.owner_member_id, Some(member.id));
    assert_eq!(task.revision, started.revision);
    let (dispatch_status, dispatch_finished_at, dispatch_updated_at): (
        String,
        Option<String>,
        String,
    ) = storage
        .db
        .query_row(
            "SELECT status,finished_at,updated_at FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(dispatch_status, "cancelled");
    assert_eq!(dispatch_finished_at, cancelled_finished_at);
    assert_eq!(dispatch_updated_at, cancelled_updated_at);
    let stored = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "running");
    assert_eq!(stored.output, None);
    assert_eq!(stored.finish_reason, None);
    assert_eq!(stored.error_kind, None);
    assert_eq!(stored.error_code, None);
    assert_eq!(stored.http_status, None);
    assert_eq!(stored.finished_at, None);
    assert_eq!(stored, run);
    let messages = storage.messages(session, Some(member.id), 100).unwrap();
    assert_eq!(messages, pending_messages);
    assert_eq!(messages[0].status, "pending");
    assert!(storage.completion_list(session, 10).unwrap().is_empty());
}

#[test]
fn m5a_manual_task_linked_success_settles_with_manual_notice() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual task")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let subject = "manual owned";
    let description = "canonical body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member.id, false),
            None,
        )
        .unwrap();
    assert_eq!(task.status, "in_progress");
    assert_eq!(task.owner_member_id, Some(member.id));
    let input = m5a_manual_input(subject, description);

    let run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &input,
            Some(task.id),
            None,
        )
        .unwrap();
    assert_eq!(run.task_id, Some(task.id));
    assert_eq!(run.dispatch_id, None);
    assert_eq!(run.attempt, 1);
    assert!(!run.tools);
    let untouched = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(untouched.status, "in_progress");
    assert_eq!(untouched.owner_member_id, Some(member.id));
    assert_eq!(untouched.revision, task.revision);

    let finalized = storage
        .complete_member_run(session, run.id, member.id, "manual answer", "stop", None)
        .unwrap();
    assert!(!finalized.late);
    assert_eq!(finalized.task_status.as_deref(), Some("completed"));
    assert_eq!(finalized.completion_status.as_deref(), Some("completed"));
    let completion_id = finalized.completion_id.unwrap();
    assert_eq!(finalized.notice_input_id, Some(completion_id));
    let after_success = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(after_success.status, "completed");
    assert_eq!(after_success.owner_member_id, None);
    assert_eq!(after_success.revision, task.revision + 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, Some(task.id));
    assert_eq!(completions[0].status, "completed");
    assert_eq!(completions[0].notice_input_id, Some(completion_id));
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
    assert_eq!(m5a_manual_notice_count(&storage), 1);
    let inputs = storage.list_inputs(session).unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].origin, InputOrigin::TeamManualCompletion);
    let source = storage
        .team_manual_completion_source(session, completion_id)
        .unwrap();
    assert_eq!(source.notice_content(), inputs[0].content);
    assert_eq!(source.attempt, 1);
    let dispatch_count: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [task.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_count, 0);
}

#[test]
fn merge_schema_v11_preserves_v10_units_and_allows_update_action() {
    let (root, data, workspace) = setup();
    let source_id;
    let target_id;
    let job_id = Uuid::new_v4();
    let unit_id = Uuid::new_v4();
    let target_ref = Uuid::new_v4();
    let digest = "a".repeat(64);
    {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        source_id = storage.kb_ensure_scope(KbScope::Workspace).unwrap();
        target_id = storage.kb_ensure_scope(KbScope::Global).unwrap();
        let now = now_timestamp();
        storage
            .db
            .execute(
                "INSERT INTO kb_merge_jobs(id,source_scope_id,target_scope_id,status,
                    plan_digest,source_digest,target_digest,selection_json,summary_json,
                    created_by,created_at,updated_at,cancel_requested,revision)
                 VALUES (?1,?2,?3,'planned',?4,?4,?4,'{}','{}','test',?5,?5,0,1)",
                rusqlite::params![
                    job_id.to_string(),
                    source_id.to_string(),
                    target_id.to_string(),
                    digest,
                    now
                ],
            )
            .unwrap();
        storage
            .db
            .execute(
                "INSERT INTO kb_merge_units(id,job_id,ordinal,kind,action,source_ref,
                    source_digest,target_id,base_target_revision,unit_digest,status)
                 VALUES (?1,?2,0,'item','create',?3,?4,?5,NULL,?4,'pending')",
                rusqlite::params![
                    unit_id.to_string(),
                    job_id.to_string(),
                    Uuid::new_v4().to_string(),
                    digest,
                    target_ref.to_string()
                ],
            )
            .unwrap();
        legacy_schema::demote_schema_to(&storage.db, 10,
                "DROP INDEX IF EXISTS kb_merge_units_job;
                 CREATE TABLE kb_merge_units_v10 (
                    id TEXT PRIMARY KEY NOT NULL,
                    job_id TEXT NOT NULL REFERENCES kb_merge_jobs(id),
                    ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
                    kind TEXT NOT NULL CHECK(kind IN ('item','relation')),
                    action TEXT NOT NULL CHECK(action IN ('create')),
                    source_ref TEXT NOT NULL,
                    source_digest TEXT NOT NULL CHECK(length(source_digest)=64),
                    target_id TEXT NOT NULL,
                    base_target_revision INTEGER CHECK(base_target_revision IS NULL OR base_target_revision >= 1),
                    unit_digest TEXT NOT NULL CHECK(length(unit_digest)=64),
                    status TEXT NOT NULL CHECK(status IN ('pending','applied','skipped','failed','conflict')),
                    applied_revision INTEGER CHECK(applied_revision IS NULL OR applied_revision >= 1),
                    error_code TEXT,
                    applied_at TEXT,
                    UNIQUE(job_id,kind,source_ref),
                    UNIQUE(job_id,ordinal)
                 );
                 INSERT INTO kb_merge_units_v10 SELECT * FROM kb_merge_units;
                 DROP TABLE kb_merge_units;
                 ALTER TABLE kb_merge_units_v10 RENAME TO kb_merge_units;
                 CREATE INDEX kb_merge_units_job ON kb_merge_units(job_id,status,ordinal);
                 DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=10;",
            )
            .unwrap();
    }
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.schema_version(),
        crate::storage::DATABASE_SCHEMA_VERSION
    );
    let (action, source_digest, target_id_saved, base, status): (
        String,
        String,
        String,
        Option<i64>,
        String,
    ) = storage
        .db
        .query_row(
            "SELECT action,source_digest,target_id,base_target_revision,status
                 FROM kb_merge_units WHERE id=?1",
            [unit_id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(action, "create");
    assert_eq!(source_digest, digest);
    assert_eq!(target_id_saved, target_ref.to_string());
    assert_eq!(base, None);
    assert_eq!(status, "pending");
    let unit_sql: String = storage
        .db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='kb_merge_units'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(unit_sql.contains("'update'"));
    let index_exists: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='kb_merge_units_job'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_exists, 1);
    storage
        .db
        .execute(
            "INSERT INTO kb_merge_units(id,job_id,ordinal,kind,action,source_ref,
                source_digest,target_id,base_target_revision,unit_digest,status)
             VALUES (?1,?2,1,'item','update',?3,?4,?5,1,?4,'pending')",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                job_id.to_string(),
                Uuid::new_v4().to_string(),
                digest,
                Uuid::new_v4().to_string()
            ],
        )
        .unwrap();
    assert_eq!(
        storage.schema_version(),
        crate::storage::DATABASE_SCHEMA_VERSION
    );
    drop(root);
}

#[test]
fn m5a_v9_reopen_adds_v10_without_rewriting_existing_task_identity() {
    let (_root, data, workspace) = setup();
    let (session, task_id) = {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage.create_session(Uuid::new_v4(), "m5a v9").unwrap().id;
        storage.ensure_team(session).unwrap();
        let task = storage
            .save_task(
                session,
                &crate::team::TaskSave {
                    id: None,
                    subject: "v9 task".into(),
                    description: "kept".into(),
                    status: None,
                    assignment_mode: None,
                    tools: None,
                    owner_member_id: None,
                    clear_owner: false,
                    preferred_member_id: None,
                    clear_preferred_member: false,
                    preferred_model: None,
                    clear_preferred_model: false,
                    blocked_by: Vec::new(),
                    clear_blocked_by: false,
                    write_scopes: Vec::new(),
                    priority: None,
                    revision: None,
                },
                None,
            )
            .unwrap();
        legacy_schema::demote_schema_to(&storage.db, 9,
                "DROP INDEX IF EXISTS team_tasks_assignment_queue;
                 DROP INDEX IF EXISTS team_member_runs_dispatch;
                 DROP INDEX IF EXISTS team_member_runs_task;
                 DROP TABLE IF EXISTS team_task_dispatches;
                 DROP TABLE IF EXISTS team_completions;
                 ALTER TABLE team_tasks DROP COLUMN assignment_mode;
                 ALTER TABLE team_member_runs DROP COLUMN task_id;
                 ALTER TABLE team_member_runs DROP COLUMN dispatch_id;
                 ALTER TABLE team_member_runs DROP COLUMN attempt;
                 ALTER TABLE team_member_runs DROP COLUMN late_outcome;
                 ALTER TABLE team_member_runs DROP COLUMN late_output;
                 ALTER TABLE team_member_runs DROP COLUMN late_finish_reason;
                 ALTER TABLE team_member_runs DROP COLUMN late_error_kind;
                 ALTER TABLE team_member_runs DROP COLUMN late_error_code;
                 ALTER TABLE team_member_runs DROP COLUMN late_at;
                 DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=9;",
            )
            .unwrap();
        drop(storage);
        (session, task.id)
    };
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.schema_version(),
        crate::storage::DATABASE_SCHEMA_VERSION
    );
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == task_id)
        .unwrap();
    assert_eq!(task.subject, "v9 task");
    assert_eq!(task.description, "kept");
    assert_eq!(task.assignment_mode, "manual");
    let foreign_key_errors: i64 = storage
        .db
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(foreign_key_errors, 0);
}

#[test]
fn m5a_stopping_auto_member_blocks_task_without_automatic_requeue() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a auto stop")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("stop auto", Vec::new()), None)
        .unwrap();
    let (_task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let started = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(started.status, "in_progress");
    assert_eq!(started.owner_member_id, Some(member.id));
    // Keep one active idle worker so the blocked task's non-dispatchability is
    // observable instead of being implied by the stopped worker alone.
    let beta = storage
        .create_member(session, "beta", Some(&m5a_selection()), "beta")
        .unwrap();
    storage.stop_member(session, member.id).unwrap();

    let blocked = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, started.revision + 1);
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none(),
        "a blocked stopped-dispatch task is never requeued automatically"
    );
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "cancelled");
    let run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_kind.as_deref(), Some("cancelled"));
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "stopped");
    assert_eq!(completions[0].task_id, Some(task.id));

    // A stopped/cancelled history is not the admitted single-turn failed
    // class. The requeue is rejected without changing the task or targeting
    // any member.
    let mut requeue = m5a_auto_task("stop auto", Vec::new());
    requeue.id = Some(task.id);
    requeue.status = Some("pending".into());
    let denied = storage
        .save_task(session, &requeue, Some(blocked.revision))
        .unwrap_err();
    assert_eq!(
        denied.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert!(
        denied.data.as_ref().unwrap()["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "unknown_or_incomplete")
    );
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none(),
        "a stopped dispatch history is never auto-dispatched"
    );
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(after.status, "blocked");
    assert_eq!(after.revision, blocked.revision);
    let _ = beta;
}

#[test]
fn m5a_stop_task_predicate_mismatch_preserves_externally_changed_task() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a stop mismatch")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("mismatch stop", Vec::new()), None)
        .unwrap();
    let (_task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let started = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(started.status, "in_progress");
    assert_eq!(started.owner_member_id, Some(member.id));
    // Simulate a manual/out-of-band writer moving the task before stop. The
    // shared best-effort CAS must preserve that row and its revision while the
    // interrupted dispatch/run/completion finalize still lands.
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='cancelled',revision=revision+1,updated_at=?1
             WHERE id=?2",
            params![now_timestamp(), task.id.to_string()],
        )
        .unwrap();
    storage.stop_member(session, member.id).unwrap();

    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(task.status, "cancelled");
    assert_eq!(task.owner_member_id, Some(member.id));
    assert_eq!(task.revision, started.revision + 1);
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "cancelled");
    let run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_kind.as_deref(), Some("cancelled"));
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "stopped");
    assert_eq!(completions[0].task_id, Some(task.id));
}

#[test]
fn m5a_recovery_fails_closed_when_active_dispatch_run_already_has_completion() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a completion conflict")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(
            session,
            &m5a_auto_task("completion conflict", Vec::new()),
            None,
        )
        .unwrap();
    let (task_id, _dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let team_id = storage.team(session).unwrap().unwrap().id;
    storage
        .db
        .execute(
            "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
             VALUES (?1,?2,?3,?4,?5,'completed','already completed',NULL,NULL,?6)",
            params![
                Uuid::new_v4().to_string(),
                team_id.to_string(),
                member.id.to_string(),
                run.id.to_string(),
                task_id.to_string(),
                now_timestamp()
            ],
        )
        .unwrap();
    let error = storage.recover_team_dispatches("epoch").unwrap_err();
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "team_recovery_inconsistent"
    );
    let run_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_member_runs WHERE id=?1",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(run_status, "running");
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == task.id)
            .unwrap()
            .status,
        "in_progress"
    );
}

#[test]
fn m5a_auto_candidate_skips_idle_member_without_model_selection() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a fair candidate")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let alpha = storage
        .create_member(session, "alpha", None, "alpha")
        .unwrap();
    let beta = storage
        .create_member(session, "beta", Some(&m5a_selection()), "beta")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("fair", Vec::new()), None)
        .unwrap();
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    assert_eq!(candidate.member.id, beta.id);
    assert_eq!(candidate.selection.provider_id, "mock");
    assert_ne!(candidate.member.id, alpha.id);
}

#[test]
fn m5a_mark_dispatch_running_requires_the_dispatched_epoch_and_run() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a mark running")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("running cas", Vec::new()), None)
        .unwrap();
    let (_task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    assert!(
        storage
            .mark_dispatch_running(dispatch_id, run.id, "wrong-epoch")
            .unwrap()
            .eq(&false)
    );
    assert!(
        storage
            .mark_dispatch_running(dispatch_id, run.id, "test-epoch")
            .unwrap()
    );
    let status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "running");
    assert!(
        !storage
            .mark_dispatch_running(dispatch_id, Uuid::new_v4(), "test-epoch")
            .unwrap()
    );
}

fn m5a_failed_auto_once(
    storage: &mut Storage,
    session: Uuid,
    member_id: Uuid,
    subject: &str,
) -> (crate::team::TeamTask, MemberRun) {
    storage
        .save_task(session, &m5a_auto_task(subject, Vec::new()), None)
        .unwrap();
    let (task_id, _dispatch_id, run) = m5a_dispatch_one(storage, session, member_id);
    storage
        .fail_member_run_v2(session, run.id, member_id, "http", "http_status", Some(401))
        .unwrap();
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(task.status, "blocked");
    (task, run)
}

fn m5a_requeue_save(task: &crate::team::TeamTask) -> crate::team::TaskSave {
    let mut update = m5a_auto_task(&task.subject, Vec::new());
    update.id = Some(task.id);
    update.status = Some("pending".into());
    update
}

fn m5a_manual_requeue_save(task: &crate::team::TeamTask) -> crate::team::TaskSave {
    let mut update = m5a_manual_queue_task(&task.subject, Vec::new());
    update.id = Some(task.id);
    update.status = Some("pending".into());
    update
}

fn m5a_redispatch_reasons(error: &RpcError) -> Vec<String> {
    error.data.as_ref().unwrap()["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn m5a_safe_single_turn_redispatch_uses_attempt_two_then_attempt_limit() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a attempt two")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (blocked, first_run) = m5a_failed_auto_once(&mut storage, session, member.id, "safe retry");
    let pending = storage
        .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
        .unwrap();
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.owner_member_id, None);
    assert_eq!(pending.revision, blocked.revision + 1);
    let mut same_state = m5a_auto_task("safe retry", Vec::new());
    same_state.id = Some(blocked.id);
    same_state.priority = Some(7);
    let pending_edit = storage
        .save_task(session, &same_state, Some(pending.revision))
        .unwrap();
    assert_eq!(pending_edit.status, "pending");
    assert_eq!(pending_edit.revision, pending.revision + 1);
    assert_eq!(pending_edit.subject, "safe retry");
    assert_eq!(pending_edit.priority, 7);

    let (task_id, dispatch_id, second_run) = m5a_dispatch_one(&mut storage, session, member.id);
    assert_eq!(task_id, blocked.id);
    assert_eq!(second_run.attempt, 2);
    assert_ne!(second_run.id, first_run.id);
    let dispatch_attempt: i64 = storage
        .db
        .query_row(
            "SELECT attempt FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_attempt, 2);
    assert_eq!(
        storage.member_runs(session, member.id).unwrap().len(),
        2,
        "attempt two creates exactly one new run"
    );

    storage
        .fail_member_run_v2(
            session,
            second_run.id,
            member.id,
            "http",
            "http_status",
            Some(401),
        )
        .unwrap();
    let blocked_again = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == blocked.id)
        .unwrap();
    assert_eq!(blocked_again.status, "blocked");
    let denied = storage
        .save_task(
            session,
            &m5a_requeue_save(&blocked_again),
            Some(blocked_again.revision),
        )
        .unwrap_err();
    assert_eq!(
        denied.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert!(m5a_redispatch_reasons(&denied).contains(&"attempt_limit".to_owned()));
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == blocked.id)
            .unwrap()
            .revision,
        blocked_again.revision
    );
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn m5a_redispatch_rejects_tools_input_policy_owner_and_tool_evidence() {
    // Any run tools flag.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission tools")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, run) = m5a_failed_auto_once(&mut storage, session, member.id, "tools flag");
        storage
            .db
            .execute(
                "UPDATE team_member_runs SET tools=1 WHERE id=?1",
                [run.id.to_string()],
            )
            .unwrap();
        let error = storage
            .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"tools_history".to_owned()));
    }
    // Any tool evidence row.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission tool row")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, run) = m5a_failed_auto_once(&mut storage, session, member.id, "tool row");
        storage
            .db
            .execute(
                "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
                 provider_tool_id,tool_name,arguments_raw,status,effect,counted,format_error,created_at)
                 VALUES (?1,?2,?3,?4,1,'call-1','file.read','{}','result','read',1,0,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    run.team_id.to_string(),
                    member.id.to_string(),
                    run.id.to_string(),
                    now_timestamp()
                ],
            )
            .unwrap();
        let error = storage
            .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"tools_history".to_owned()));
    }
    // Input changed.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission input")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "input task");
        let mut update = m5a_requeue_save(&blocked);
        update.description = "changed body".into();
        let error = storage
            .save_task(session, &update, Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"input_changed".to_owned()));
    }
    // Stored policy changed.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission policy")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "policy task");
        storage
            .db
            .execute(
                "UPDATE team_tasks SET assignment_mode='manual' WHERE id=?1",
                [blocked.id.to_string()],
            )
            .unwrap();
        let error = storage
            .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"policy_changed".to_owned()));
    }
    // Effective owner present.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission owner")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "owner task");
        let mut update = m5a_requeue_save(&blocked);
        update.owner_member_id = Some(member.id);
        let error = storage
            .save_task(session, &update, Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"owner_present".to_owned()));
    }
    // write_scopes has no historical snapshot. v1 only enforces effective ==
    // stored; changing it while replaying a single-turn run is policy_changed.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission scopes")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "scope task");
        let mut update = m5a_requeue_save(&blocked);
        update.write_scopes = vec!["src/team.rs".into()];
        let error = storage
            .save_task(session, &update, Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"policy_changed".to_owned()));
    }
}

#[test]
fn m5a_redispatch_requires_confirmed_rejection_evidence() {
    for (kind, code, http_status, completion_code, allowed) in [
        (
            "policy",
            "model_admission_refused",
            None,
            Some("model_admission_refused"),
            true,
        ),
        ("http", "http_status", Some(401), Some("http_status"), true),
        ("http", "http_status", Some(422), Some("http_status"), false),
        ("http", "http_status", Some(429), Some("http_status"), false),
        ("http", "http_status", Some(408), Some("http_status"), false),
        ("http", "http_status", Some(503), Some("http_status"), false),
        ("http", "http_status", None, Some("http_status"), false),
        ("http", "http_status", Some(401), None, false),
        (
            "http",
            "http_status",
            Some(401),
            Some("http_transport"),
            false,
        ),
        (
            "transport",
            "http_transport",
            None,
            Some("http_transport"),
            false,
        ),
        (
            "incomplete",
            "missing_done",
            None,
            Some("missing_done"),
            false,
        ),
    ] {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "retry evidence")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "")
            .unwrap();
        storage
            .save_task(session, &m5a_auto_task("same input", Vec::new()), None)
            .unwrap();
        let (task_id, _, run) = m5a_dispatch_one(&mut storage, session, member.id);
        storage
            .fail_member_run_v2(session, run.id, member.id, kind, code, http_status)
            .unwrap();
        if completion_code != Some(code) {
            assert_eq!(
                storage
                    .db
                    .execute(
                        "UPDATE team_completions SET error_code=?1 WHERE run_id=?2",
                        params![completion_code, run.id.to_string()],
                    )
                    .unwrap(),
                1
            );
        }
        let blocked = storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|task| task.id == task_id)
            .unwrap();
        let result =
            storage.save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision));
        if allowed {
            assert_eq!(result.unwrap().status, "pending");
        } else {
            let error = result.expect_err("failure evidence must be conclusive and consistent");
            assert_eq!(m5a_redispatch_reasons(&error), ["unknown_or_incomplete"]);
        }
    }
}

#[test]
fn m5a_redispatch_rejects_incomplete_or_mismatched_history() {
    for mutation in [
        "run_completed",
        "dispatch_cancelled",
        "completion_deleted",
        "dispatch_deleted",
        "run_dispatch_null",
        "attempt_mismatch",
        "dispatch_attempt_jump",
        "completion_task_null",
        "late_marker",
    ] {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "admission incomplete")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, run) = m5a_failed_auto_once(&mut storage, session, member.id, mutation);
        let dispatch_id: String = storage
            .db
            .query_row(
                "SELECT id FROM team_task_dispatches WHERE run_id=?1",
                [run.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        match mutation {
            "run_completed" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_member_runs SET status='completed' WHERE id=?1",
                        [run.id.to_string()],
                    )
                    .unwrap();
            }
            "dispatch_cancelled" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_task_dispatches SET status='cancelled' WHERE id=?1",
                        [dispatch_id.clone()],
                    )
                    .unwrap();
            }
            "completion_deleted" => {
                storage
                    .db
                    .execute(
                        "DELETE FROM team_completions WHERE run_id=?1",
                        [run.id.to_string()],
                    )
                    .unwrap();
            }
            "dispatch_deleted" => {
                storage
                    .db
                    .execute(
                        "DELETE FROM team_task_dispatches WHERE id=?1",
                        [dispatch_id.clone()],
                    )
                    .unwrap();
            }
            "run_dispatch_null" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_member_runs SET dispatch_id=NULL WHERE id=?1",
                        [run.id.to_string()],
                    )
                    .unwrap();
            }
            "attempt_mismatch" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_member_runs SET attempt=3 WHERE id=?1",
                        [run.id.to_string()],
                    )
                    .unwrap();
            }
            "dispatch_attempt_jump" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_task_dispatches SET attempt=2 WHERE id=?1",
                        [dispatch_id.clone()],
                    )
                    .unwrap();
            }
            "completion_task_null" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_completions SET task_id=NULL WHERE run_id=?1",
                        [run.id.to_string()],
                    )
                    .unwrap();
            }
            "late_marker" => {
                storage
                    .db
                    .execute(
                        "UPDATE team_member_runs SET late_at=?1 WHERE id=?2",
                        params![now_timestamp(), run.id.to_string()],
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let error = storage
            .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
            .unwrap_err();
        assert!(
            m5a_redispatch_reasons(&error).contains(&"unknown_or_incomplete".to_owned()),
            "{mutation} was accepted: {:?}",
            error.data
        );
    }
}

#[test]
fn m5a_manual_claim_requires_no_history_and_claim_next_skips_history() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "manual history")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (blocked, _) =
        m5a_failed_auto_once(&mut storage, session, member.id, "manual history task");
    let history_pending = storage
        .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
        .unwrap();
    // Requeue admission refuses to save a manual task with history, so simulate
    // the pre-fix pending/manual row directly; claim must still refuse it.
    storage
        .db
        .execute(
            "UPDATE team_tasks SET assignment_mode='manual' WHERE id=?1",
            [history_pending.id.to_string()],
        )
        .unwrap();
    let manual_claim = storage
        .claim_task(
            session,
            member.id,
            history_pending.id,
            history_pending.revision,
        )
        .unwrap_err();
    assert_eq!(
        manual_claim.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert!(
        m5a_redispatch_reasons(&manual_claim).contains(&"manual_history_unsupported".to_owned())
    );
    assert!(
        storage
            .claim_next_task(session, member.id)
            .unwrap()
            .is_none(),
        "claim_next must not claim a pending task with any execution history"
    );

    let no_history = storage
        .save_task(
            session,
            &crate::team::TaskSave {
                id: None,
                subject: "manual no history".into(),
                description: "body".into(),
                status: None,
                assignment_mode: Some(crate::team::ASSIGNMENT_MODE_MANUAL.into()),
                tools: None,
                owner_member_id: None,
                clear_owner: false,
                preferred_member_id: None,
                clear_preferred_member: false,
                preferred_model: None,
                clear_preferred_model: false,
                blocked_by: Vec::new(),
                clear_blocked_by: false,
                write_scopes: Vec::new(),
                priority: None,
                revision: None,
            },
            None,
        )
        .unwrap();
    let claimed = storage
        .claim_next_task(session, member.id)
        .unwrap()
        .expect("no-history manual pending remains claimable");
    assert_eq!(claimed.id, no_history.id);
    assert_eq!(claimed.status, "in_progress");
}

fn claim_marker_count(storage: &Storage) -> i64 {
    storage
        .db
        .query_row("SELECT COUNT(*) FROM team_task_claims", [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn m5a_stop_releases_only_own_claim_only_tasks_and_allows_reclaim() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "stop claims")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let alpha = m5a_member(&mut storage, session, "alpha");
    let beta = m5a_member(&mut storage, session, "beta");
    let gamma = m5a_member(&mut storage, session, "gamma");
    let task = storage
        .save_task(
            session,
            &m5a_manual_queue_task("release me", Vec::new()),
            None,
        )
        .unwrap();
    let own = storage
        .claim_task(session, alpha.id, task.id, task.revision)
        .unwrap();
    let other = storage
        .save_task(
            session,
            &m5a_manual_queue_task("keep other claim", Vec::new()),
            None,
        )
        .unwrap();
    let other = storage
        .claim_task(session, beta.id, other.id, other.revision)
        .unwrap();
    let delta = m5a_member(&mut storage, session, "delta");
    let reserved = storage
        .save_task(
            session,
            &m5a_manual_task("keep reservation", "", delta.id, false),
            None,
        )
        .unwrap();
    assert_eq!(claim_marker_count(&storage), 2);

    let (_, changed) = storage.stop_member_with_change(session, alpha.id).unwrap();
    assert!(changed);
    let released = m5a_manual_task_row(&storage, session, own.id);
    assert_eq!(released.status, "pending");
    assert_eq!(released.owner_member_id, None);
    assert_eq!(released.revision, own.revision + 1);
    for expected in [&other, &reserved] {
        let actual = m5a_manual_task_row(&storage, session, expected.id);
        assert_eq!(actual.status, expected.status);
        assert_eq!(actual.owner_member_id, expected.owner_member_id);
        assert_eq!(actual.revision, expected.revision);
    }
    assert_eq!(claim_marker_count(&storage), 1);
    assert!(storage.member_runs(session, alpha.id).unwrap().is_empty());
    assert!(storage.completion_list(session, 10).unwrap().is_empty());
    let messages = storage.messages(session, None, 20).unwrap();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].content.contains("member stop"));
    let revision = storage.team(session).unwrap().unwrap().revision;
    let (_, changed) = storage.stop_member_with_change(session, alpha.id).unwrap();
    assert!(!changed);
    assert_eq!(storage.team(session).unwrap().unwrap().revision, revision);
    assert_eq!(storage.messages(session, None, 20).unwrap().len(), 1);
    let reclaimed = storage.claim_next_task(session, gamma.id).unwrap().unwrap();
    assert_eq!(reclaimed.id, own.id);
    assert_eq!(reclaimed.owner_member_id, Some(gamma.id));
}

#[test]
fn m5a_claim_only_orphan_is_released_idempotently_and_reclaimable() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "claim only orphan")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = m5a_member(&mut storage, session, "alpha");
    let task = storage
        .save_task(
            session,
            &m5a_manual_queue_task("claim only", Vec::new()),
            None,
        )
        .unwrap();
    let claimed = storage
        .claim_next_task(session, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, task.id);
    assert_eq!(claim_marker_count(&storage), 1);
    let team_revision = storage.team(session).unwrap().unwrap().revision;
    drop(storage);

    // Restart: the marker is durable, so the claim-only row is released
    // without any in-memory state from the first process.
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let report = storage.recover_team_dispatches("claim-only-epoch").unwrap();
    assert_eq!(report.released_claims, 1);
    assert_eq!(report.orphaned_dispatches, 0);
    assert_eq!(report.orphaned_runs, 0);
    let released = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(released.status, "pending");
    assert_eq!(released.owner_member_id, None);
    assert_eq!(released.revision, claimed.revision + 1);
    assert_eq!(claim_marker_count(&storage), 0);
    assert_eq!(
        storage.team(session).unwrap().unwrap().revision,
        team_revision + 1
    );
    let messages = storage.messages(session, None, 20).unwrap();
    let system: Vec<_> = messages
        .iter()
        .filter(|message| message.role == "system")
        .collect();
    assert_eq!(system.len(), 1);
    assert_eq!(system[0].member_id, Some(member.id));
    assert!(system[0].content.contains(&task.id.to_string()));

    // The second startup pass is a no-op: no extra revision, message or marker.
    let again = storage.recover_team_dispatches("claim-only-epoch").unwrap();
    assert_eq!(again, TeamRecoveryReport::default());
    assert_eq!(
        m5a_manual_task_row(&storage, session, task.id).revision,
        released.revision
    );
    assert_eq!(claim_marker_count(&storage), 0);
    assert_eq!(storage.messages(session, None, 20).unwrap().len(), 1);

    // The released row is an ordinary manual queue task again.
    let reclaimed = storage
        .claim_next_task(session, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(reclaimed.id, task.id);
    assert_eq!(reclaimed.status, "in_progress");
    assert_eq!(reclaimed.owner_member_id, Some(member.id));
    assert_eq!(reclaimed.revision, released.revision + 1);
    assert_eq!(claim_marker_count(&storage), 1);
}

#[test]
fn m5a_startup_never_releases_manual_reservations_or_claims_with_history() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "claim marker guards")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let alpha = m5a_member(&mut storage, session, "alpha");
    let beta = m5a_member(&mut storage, session, "beta");
    let gamma = m5a_member(&mut storage, session, "gamma");

    // A legitimate operator reservation: save_task writes in_progress+owner
    // directly and never writes a marker. Startup must never release it.
    let manual = storage
        .save_task(
            session,
            &m5a_manual_task("manual reservation", "", alpha.id, false),
            None,
        )
        .unwrap();
    let manual_revision = manual.revision;

    // Claim-only rows that still carry a non-active run or dispatch row are not
    // claim-only from the recovery predicate's point of view.
    let with_run = storage
        .save_task(
            session,
            &m5a_manual_queue_task("claimed with run", Vec::new()),
            None,
        )
        .unwrap();
    let with_run = storage
        .claim_task(session, beta.id, with_run.id, with_run.revision)
        .unwrap();
    let with_dispatch = storage
        .save_task(
            session,
            &m5a_manual_queue_task("claimed with dispatch", Vec::new()),
            None,
        )
        .unwrap();
    let with_dispatch = storage
        .claim_task(session, gamma.id, with_dispatch.id, with_dispatch.revision)
        .unwrap();
    assert_eq!(claim_marker_count(&storage), 2);

    let run_input = "historical run evidence";
    let taskless_run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            beta.id,
            None,
            run_input,
            None,
            None,
        )
        .unwrap();
    storage
        .complete_member_run(session, taskless_run.id, beta.id, "done", "stop", None)
        .unwrap();
    storage
        .db
        .execute(
            "UPDATE team_member_runs SET task_id=?1 WHERE id=?2",
            params![with_run.id.to_string(), taskless_run.id.to_string()],
        )
        .unwrap();
    let dispatch_run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            gamma.id,
            None,
            "historical dispatch evidence",
            None,
            None,
        )
        .unwrap();
    storage
        .complete_member_run(session, dispatch_run.id, gamma.id, "done", "stop", None)
        .unwrap();
    let team_id = storage.team(session).unwrap().unwrap().id;
    let created = now_timestamp();
    storage
        .db
        .execute(
            "INSERT INTO team_task_dispatches(id,team_id,task_id,member_id,run_id,status,
             process_epoch,owner_generation,attempt,lease_deadline,heartbeat_at,checkpoint_ref,
             created_at,updated_at,finished_at)
             VALUES (?1,?2,?3,?4,?5,'cancelled','epoch',0,1,NULL,NULL,NULL,?6,?6,?6)",
            params![
                Uuid::new_v4().to_string(),
                team_id.to_string(),
                with_dispatch.id.to_string(),
                gamma.id.to_string(),
                dispatch_run.id.to_string(),
                created
            ],
        )
        .unwrap();

    // Stop must apply the same no-execution-evidence guard, including terminal
    // runs and dispatches, and leave direct operator reservations untouched.
    for member in [&alpha, &beta, &gamma] {
        storage.stop_member(session, member.id).unwrap();
    }
    let report = storage.recover_team_dispatches("guarded-epoch").unwrap();
    assert_eq!(report.released_claims, 0);
    assert_eq!(report, TeamRecoveryReport::default());
    let manual_after = m5a_manual_task_row(&storage, session, manual.id);
    assert_eq!(manual_after.status, "in_progress");
    assert_eq!(manual_after.owner_member_id, Some(alpha.id));
    assert_eq!(manual_after.revision, manual_revision);
    let run_after = m5a_manual_task_row(&storage, session, with_run.id);
    assert_eq!(run_after.status, "in_progress");
    assert_eq!(run_after.owner_member_id, Some(beta.id));
    assert_eq!(run_after.revision, with_run.revision);
    let dispatch_after = m5a_manual_task_row(&storage, session, with_dispatch.id);
    assert_eq!(dispatch_after.status, "in_progress");
    assert_eq!(dispatch_after.owner_member_id, Some(gamma.id));
    assert_eq!(dispatch_after.revision, with_dispatch.revision);
    assert_eq!(claim_marker_count(&storage), 2);
    let system_messages: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_messages WHERE role='system'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(system_messages, 0);
}

#[test]
fn m5a_claim_marker_is_removed_on_complete_fail_and_cancel() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "claim marker lifecycle")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let alpha = m5a_member(&mut storage, session, "alpha");
    let beta = m5a_member(&mut storage, session, "beta");
    let gamma = m5a_member(&mut storage, session, "gamma");

    let done_subject = "claim completes";
    let done_pending = storage
        .save_task(
            session,
            &m5a_manual_queue_task(done_subject, Vec::new()),
            None,
        )
        .unwrap();
    let done_claim = storage
        .claim_task(session, alpha.id, done_pending.id, done_pending.revision)
        .unwrap();
    let done_run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            alpha.id,
            None,
            &m5a_manual_input(done_subject, ""),
            Some(done_pending.id),
            None,
        )
        .unwrap();
    storage
        .complete_member_run(session, done_run.id, alpha.id, "done", "stop", None)
        .unwrap();
    let done = m5a_manual_task_row(&storage, session, done_pending.id);
    assert_eq!(done.status, "completed");
    assert_eq!(done.owner_member_id, None);
    assert_eq!(done.revision, done_claim.revision + 1);

    let failed_subject = "claim fails";
    let failed_pending = storage
        .save_task(
            session,
            &m5a_manual_queue_task(failed_subject, Vec::new()),
            None,
        )
        .unwrap();
    let failed_claim = storage
        .claim_task(session, beta.id, failed_pending.id, failed_pending.revision)
        .unwrap();
    let failed_run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            beta.id,
            None,
            &m5a_manual_input(failed_subject, ""),
            Some(failed_pending.id),
            None,
        )
        .unwrap();
    storage
        .fail_member_run(session, failed_run.id, beta.id, "provider", "failed", None)
        .unwrap();
    let failed = m5a_manual_task_row(&storage, session, failed_pending.id);
    assert_eq!(failed.status, "blocked");
    assert_eq!(failed.owner_member_id, None);
    assert_eq!(failed.revision, failed_claim.revision + 1);

    let cancelled_pending = storage
        .save_task(
            session,
            &m5a_manual_queue_task("claim cancelled", Vec::new()),
            None,
        )
        .unwrap();
    let cancelled_claim = storage
        .claim_task(
            session,
            gamma.id,
            cancelled_pending.id,
            cancelled_pending.revision,
        )
        .unwrap();
    let mut cancel = m5a_manual_queue_task("claim cancelled", Vec::new());
    cancel.id = Some(cancelled_pending.id);
    cancel.status = Some("cancelled".into());
    cancel.clear_owner = true;
    let cancelled = storage
        .save_task(session, &cancel, Some(cancelled_claim.revision))
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(cancelled.owner_member_id, None);
    assert_eq!(cancelled.revision, cancelled_claim.revision + 1);

    assert_eq!(claim_marker_count(&storage), 0);
}

#[test]
fn m5a_claim_marker_schema_33_to_34_never_releases_legacy_in_progress_rows() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "claim schema 34")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let alpha = m5a_member(&mut storage, session, "alpha");
    let beta = m5a_member(&mut storage, session, "beta");
    // A schema-33 in_progress+owner row has no marker and is indistinguishable
    // from a pre-fix claim-only residual, so upgrade must leave it alone.
    let legacy = storage
        .save_task(
            session,
            &m5a_manual_task("legacy in_progress", "", alpha.id, false),
            None,
        )
        .unwrap();
    let pending = storage
        .save_task(
            session,
            &m5a_manual_queue_task("legacy claim", Vec::new()),
            None,
        )
        .unwrap();
    let claimed = storage
        .claim_task(session, beta.id, pending.id, pending.revision)
        .unwrap();
    assert_eq!(claim_marker_count(&storage), 1);
    // Fixture: rewrite the file as schema 33 with the v34 table absent.
    legacy_schema::demote_schema_to(&storage.db, 33, "PRAGMA user_version=33;").unwrap();
    drop(storage);

    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let table: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name='team_task_claims'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table, 1);
    assert_eq!(claim_marker_count(&storage), 0);
    let report = storage.recover_team_dispatches("schema-34").unwrap();
    assert_eq!(report.released_claims, 0);
    assert_eq!(
        m5a_manual_task_row(&storage, session, legacy.id).status,
        "in_progress"
    );
    assert_eq!(
        m5a_manual_task_row(&storage, session, legacy.id).owner_member_id,
        Some(alpha.id)
    );
    let claimed_after = m5a_manual_task_row(&storage, session, claimed.id);
    assert_eq!(claimed_after.status, "in_progress");
    assert_eq!(claimed_after.owner_member_id, Some(beta.id));
    assert_eq!(claimed_after.revision, claimed.revision);

    // New claims on the upgraded schema get a marker again.
    let gamma = m5a_member(&mut storage, session, "gamma");
    let fresh_task = storage
        .save_task(
            session,
            &m5a_manual_queue_task("fresh claim", Vec::new()),
            None,
        )
        .unwrap();
    let fresh = storage.claim_next_task(session, gamma.id).unwrap().unwrap();
    assert_eq!(fresh.id, fresh_task.id);
    assert_eq!(claim_marker_count(&storage), 1);
}

#[test]
fn m5a_startup_parks_unsafe_pending_after_orphan_cleanup_and_is_idempotent() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "startup unsafe pending")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (blocked, run) = m5a_failed_auto_once(&mut storage, session, member.id, "unsafe pending");
    storage
        .db
        .execute(
            "UPDATE team_member_runs SET tools=1 WHERE id=?1",
            [run.id.to_string()],
        )
        .unwrap();
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='pending',revision=revision+1 WHERE id=?1",
            [blocked.id.to_string()],
        )
        .unwrap();
    let before = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == blocked.id)
        .unwrap();
    let clean = storage
        .save_task(
            session,
            &crate::team::TaskSave {
                id: None,
                subject: "clean no history".into(),
                description: String::new(),
                status: None,
                assignment_mode: Some(crate::team::ASSIGNMENT_MODE_AUTO.into()),
                tools: None,
                owner_member_id: None,
                clear_owner: false,
                preferred_member_id: None,
                clear_preferred_member: false,
                preferred_model: None,
                clear_preferred_model: false,
                blocked_by: Vec::new(),
                clear_blocked_by: false,
                write_scopes: Vec::new(),
                priority: None,
                revision: None,
            },
            None,
        )
        .unwrap();
    let active_task = storage
        .save_task(
            session,
            &crate::team::TaskSave {
                id: None,
                subject: "active untouched".into(),
                description: String::new(),
                status: Some("in_progress".into()),
                assignment_mode: Some(crate::team::ASSIGNMENT_MODE_AUTO.into()),
                tools: None,
                owner_member_id: Some(member.id),
                clear_owner: false,
                preferred_member_id: None,
                clear_preferred_member: false,
                preferred_model: None,
                clear_preferred_model: false,
                blocked_by: Vec::new(),
                clear_blocked_by: false,
                write_scopes: Vec::new(),
                priority: None,
                revision: None,
            },
            None,
        )
        .unwrap();
    let team_revision = storage.team(session).unwrap().unwrap().revision;
    let active_revision = active_task.revision;
    storage.recover_team_dispatches("epoch").unwrap();
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == blocked.id)
        .unwrap();
    assert_eq!(after.status, "blocked");
    assert_eq!(after.owner_member_id, None);
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(
        storage.team(session).unwrap().unwrap().revision,
        team_revision + 1,
        "parking one unsafe pending task bumps the team revision once"
    );
    let active_after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == active_task.id)
        .unwrap();
    assert_eq!(active_after.status, "in_progress");
    assert_eq!(active_after.owner_member_id, Some(member.id));
    assert_eq!(active_after.revision, active_revision);
    let team_revision_after = storage.team(session).unwrap().unwrap().revision;
    let clean_after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == clean.id)
        .unwrap();
    assert_eq!(clean_after.status, "pending");
    assert_eq!(clean_after.revision, clean.revision);
    let revision = after.revision;
    storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == blocked.id)
            .unwrap()
            .revision,
        revision,
        "second startup recovery must not bump the parked task again"
    );
    assert_eq!(
        storage.team(session).unwrap().unwrap().revision,
        team_revision_after,
        "second startup recovery must not bump the team revision again"
    );
    assert!(storage.completion_list(session, 10).unwrap().len() == 1);
}

#[test]
fn m5a_status_transitions_and_no_history_blocked_requeue() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "status transitions")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let beta = storage
        .create_member(session, "beta", Some(&m5a_selection()), "beta")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("status task", Vec::new()), None)
        .unwrap();
    for terminal in ["completed", "cancelled"] {
        let terminal_task = storage
            .save_task(
                session,
                &crate::team::TaskSave {
                    id: Some(task.id),
                    subject: "status task".into(),
                    description: String::new(),
                    status: Some(terminal.into()),
                    assignment_mode: Some(crate::team::ASSIGNMENT_MODE_AUTO.into()),
                    tools: None,
                    owner_member_id: None,
                    clear_owner: false,
                    preferred_member_id: None,
                    clear_preferred_member: false,
                    preferred_model: None,
                    clear_preferred_model: false,
                    blocked_by: Vec::new(),
                    clear_blocked_by: false,
                    write_scopes: Vec::new(),
                    priority: None,
                    revision: None,
                },
                Some(if terminal == "completed" {
                    task.revision
                } else {
                    task.revision + 1
                }),
            )
            .unwrap();
        let denied = storage
            .save_task(
                session,
                &m5a_requeue_save(&terminal_task),
                Some(terminal_task.revision),
            )
            .unwrap_err();
        assert!(
            m5a_redispatch_reasons(&denied).contains(&"status_not_blocked".to_owned()),
            "{terminal}: {:?}",
            denied.data
        );
        let mut blocked_from_terminal = m5a_auto_task("status task", Vec::new());
        blocked_from_terminal.id = Some(task.id);
        blocked_from_terminal.status = Some("blocked".into());
        let blocked_denied = storage
            .save_task(
                session,
                &blocked_from_terminal,
                Some(terminal_task.revision),
            )
            .unwrap_err();
        assert!(
            m5a_redispatch_reasons(&blocked_denied).contains(&"status_not_blocked".to_owned()),
            "{terminal}->blocked: {:?}",
            blocked_denied.data
        );
    }
    let active = storage
        .save_task(session, &m5a_auto_task("active task", Vec::new()), None)
        .unwrap();
    let in_progress = storage
        .save_task(
            session,
            &crate::team::TaskSave {
                id: Some(active.id),
                subject: "active task".into(),
                description: String::new(),
                status: Some("in_progress".into()),
                assignment_mode: Some(crate::team::ASSIGNMENT_MODE_AUTO.into()),
                tools: None,
                owner_member_id: Some(beta.id),
                clear_owner: false,
                preferred_member_id: None,
                clear_preferred_member: false,
                preferred_model: None,
                clear_preferred_model: false,
                blocked_by: Vec::new(),
                clear_blocked_by: false,
                write_scopes: Vec::new(),
                priority: None,
                revision: None,
            },
            Some(active.revision),
        )
        .unwrap();
    let mut active_to_pending = m5a_auto_task("active task", Vec::new());
    active_to_pending.id = Some(active.id);
    active_to_pending.status = Some("pending".into());
    active_to_pending.clear_owner = true;
    let denied = storage
        .save_task(session, &active_to_pending, Some(in_progress.revision))
        .unwrap_err();
    assert!(
        m5a_redispatch_reasons(&denied).contains(&"status_not_blocked".to_owned()),
        "{:?}",
        denied.data
    );
    let mut active_to_blocked = m5a_auto_task("active task", Vec::new());
    active_to_blocked.id = Some(active.id);
    active_to_blocked.status = Some("blocked".into());
    let blocked_denied = storage
        .save_task(session, &active_to_blocked, Some(in_progress.revision))
        .unwrap_err();
    assert!(
        m5a_redispatch_reasons(&blocked_denied).contains(&"status_not_blocked".to_owned()),
        "in_progress->blocked: {:?}",
        blocked_denied.data
    );
    let mut pending_to_blocked = m5a_auto_task("pending to blocked", Vec::new());
    let pending_task = storage
        .save_task(session, &pending_to_blocked, None)
        .unwrap();
    pending_to_blocked.id = Some(pending_task.id);
    pending_to_blocked.status = Some("blocked".into());
    let blocked_from_pending = storage
        .save_task(session, &pending_to_blocked, Some(pending_task.revision))
        .unwrap();
    assert_eq!(blocked_from_pending.status, "blocked");
    let mut back_to_pending = m5a_auto_task("pending to blocked", Vec::new());
    back_to_pending.id = Some(pending_task.id);
    back_to_pending.status = Some("pending".into());
    let back = storage
        .save_task(
            session,
            &back_to_pending,
            Some(blocked_from_pending.revision),
        )
        .unwrap();
    assert_eq!(back.status, "pending");
    let mut blocked_save = m5a_manual_queue_task("newly blocked task", Vec::new());
    blocked_save.status = Some("blocked".into());
    let blocked = storage.save_task(session, &blocked_save, None).unwrap();
    // A blocked task with no execution history is allowed to return to
    // pending. This is the dependency-blocked case, not a failed replay.
    let pending = storage
        .save_task(
            session,
            &m5a_manual_requeue_save(&blocked),
            Some(blocked.revision),
        )
        .unwrap();
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.owner_member_id, None);
    let claimed = storage
        .claim_task(session, member.id, blocked.id, pending.revision)
        .unwrap();
    assert_eq!(claimed.id, blocked.id);
}

#[test]
fn m5a_auto_candidate_skips_unsafe_pending_and_dispatch_rechecks_input_and_history() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "auto skip")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (unsafe_task, run) = m5a_failed_auto_once(&mut storage, session, member.id, "unsafe high");
    storage
        .db
        .execute(
            "UPDATE team_member_runs SET tools=1 WHERE id=?1",
            [run.id.to_string()],
        )
        .unwrap();
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='pending',priority=100,revision=revision+1 WHERE id=?1",
            [unsafe_task.id.to_string()],
        )
        .unwrap();
    let unsafe_task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == unsafe_task.id)
        .unwrap();
    let mut unsafe_edit = m5a_auto_task("unsafe high", Vec::new());
    unsafe_edit.id = Some(unsafe_task.id);
    let denied_edit = storage
        .save_task(session, &unsafe_edit, Some(unsafe_task.revision))
        .unwrap_err();
    assert!(m5a_redispatch_reasons(&denied_edit).contains(&"tools_history".to_owned()));
    let safe_task = storage
        .save_task(session, &m5a_auto_task("safe low", Vec::new()), None)
        .unwrap();
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .expect("lower-priority safe task must not be blocked by unsafe head");
    assert_eq!(candidate.task.id, safe_task.id);
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_some()
    );

    let before_runs = storage.member_runs(session, member.id).unwrap().len();
    let before_dispatches: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [unsafe_task.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let input = crate::team::task_input(&unsafe_task.subject, &unsafe_task.description);
    let dispatch = storage
        .dispatch_auto_task(
            session,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "epoch",
            unsafe_task.id,
            member.id,
            unsafe_task.revision,
            &m5a_selection(),
            &input,
        )
        .unwrap();
    assert!(
        dispatch.is_none(),
        "dispatch must re-check admission inside its transaction"
    );
    assert_eq!(
        storage.member_runs(session, member.id).unwrap().len(),
        before_runs
    );
    let after_dispatches: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [unsafe_task.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after_dispatches, before_dispatches);

    let wrong_input = crate::team::task_input(&safe_task.subject, "wrong body");
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    assert_eq!(candidate.task.id, safe_task.id);
    let wrong = storage
        .dispatch_auto_task(
            session,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "epoch",
            safe_task.id,
            member.id,
            candidate.task.revision,
            &candidate.selection,
            &wrong_input,
        )
        .unwrap();
    assert!(
        wrong.is_none(),
        "dispatch must reject a non-canonical input"
    );
}

#[test]
fn m5a_claim_race_has_exactly_one_winner() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "claim race")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let alpha = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let beta = storage
        .create_member(session, "beta", Some(&m5a_selection()), "beta")
        .unwrap();
    let task = storage
        .save_task(
            session,
            &m5a_manual_queue_task("race task", Vec::new()),
            None,
        )
        .unwrap();
    let first = storage
        .claim_task(session, alpha.id, task.id, task.revision)
        .unwrap();
    assert_eq!(first.owner_member_id, Some(alpha.id));
    let second = storage
        .claim_task(session, beta.id, task.id, task.revision)
        .unwrap_err();
    assert_eq!(second.code, crate::wire::CONFLICT);
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == task.id)
            .unwrap()
            .owner_member_id,
        Some(alpha.id)
    );
}

#[test]
fn m5a_startup_leaves_admitted_and_no_history_pending_untouched() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "startup safe pending")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "safe pending");
    let admitted = storage
        .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
        .unwrap();
    let clean = storage
        .save_task(session, &m5a_auto_task("clean startup", Vec::new()), None)
        .unwrap();
    storage.recover_team_dispatches("epoch").unwrap();
    let tasks = storage.tasks(session).unwrap();
    let admitted_after = tasks.iter().find(|task| task.id == admitted.id).unwrap();
    assert_eq!(admitted_after.status, "pending");
    assert_eq!(admitted_after.revision, admitted.revision);
    let clean_after = tasks.iter().find(|task| task.id == clean.id).unwrap();
    assert_eq!(clean_after.status, "pending");
    assert_eq!(clean_after.revision, clean.revision);
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .expect("safe single-turn pending remains dispatchable as attempt two");
    assert!(candidate.task.id == admitted.id || candidate.task.id == clean.id);
}

#[test]
fn m5a_blocked_policy_mutations_cannot_bypass_pending_admission() {
    // Change tools while blocked through the public save path, then retry.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "blocked tools")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "blocked tools");
        let dispatches_before: i64 = storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
                [blocked.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let pending = storage
            .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
            .unwrap();
        assert_eq!(pending.status, "pending");
        let mut block_again = m5a_auto_task("blocked tools", Vec::new());
        block_again.id = Some(blocked.id);
        block_again.status = Some("blocked".into());
        let blocked = storage
            .save_task(session, &block_again, Some(pending.revision))
            .unwrap();
        assert_eq!(blocked.status, "blocked");
        assert!(!blocked.tools);
        let dispatches_after: i64 = storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
                [blocked.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            dispatches_after, dispatches_before,
            "ordinary pending->blocked must not consume an attempt"
        );
        let mut tools_update = m5a_auto_task("blocked tools", Vec::new());
        tools_update.id = Some(blocked.id);
        tools_update.tools = Some(true);
        let with_tools = storage
            .save_task(session, &tools_update, Some(blocked.revision))
            .unwrap();
        assert_eq!(with_tools.status, "blocked");
        assert!(with_tools.tools);
        let denied = storage
            .save_task(
                session,
                &m5a_requeue_save(&with_tools),
                Some(with_tools.revision),
            )
            .unwrap_err();
        assert!(
            m5a_redispatch_reasons(&denied).contains(&"tools_history".to_owned()),
            "{:?}",
            denied.data
        );
    }
    // Change assignment mode while blocked; the stored manual policy is also
    // rejected instead of being overwritten by the pending save.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "blocked manual")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, _) = m5a_failed_auto_once(&mut storage, session, member.id, "blocked manual");
        let mut manual_update = m5a_auto_task("blocked manual", Vec::new());
        manual_update.id = Some(blocked.id);
        manual_update.assignment_mode = Some(crate::team::ASSIGNMENT_MODE_MANUAL.into());
        let manual = storage
            .save_task(session, &manual_update, Some(blocked.revision))
            .unwrap();
        assert_eq!(manual.status, "blocked");
        assert_eq!(manual.assignment_mode, crate::team::ASSIGNMENT_MODE_MANUAL);
        let denied = storage
            .save_task(session, &m5a_requeue_save(&manual), Some(manual.revision))
            .unwrap_err();
        assert!(
            m5a_redispatch_reasons(&denied).contains(&"policy_changed".to_owned()),
            "{:?}",
            denied.data
        );
    }
}

#[test]
fn m5a_redispatch_rejects_extra_completion_and_duplicate_attempts() {
    // An extra task-linked completion on another run is inconsistent.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "extra completion")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let alpha = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let beta = storage
            .create_member(session, "beta", Some(&m5a_selection()), "beta")
            .unwrap();
        let (first, _) = m5a_failed_auto_once(&mut storage, session, alpha.id, "extra first");
        let (_, second_run) = m5a_failed_auto_once(&mut storage, session, alpha.id, "extra second");
        storage
            .db
            .execute(
                "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,created_at)
                 VALUES (?1,?2,?3,?4,?5,'failed','extra completion',?6)",
                params![
                    Uuid::new_v4().to_string(),
                    second_run.team_id.to_string(),
                    beta.id.to_string(),
                    second_run.id.to_string(),
                    first.id.to_string(),
                    now_timestamp()
                ],
            )
            .unwrap();
        let error = storage
            .save_task(session, &m5a_requeue_save(&first), Some(first.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"unknown_or_incomplete".to_owned()));
    }
    // A duplicate/jumped attempt is never accepted as a count.
    {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "duplicate attempt")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
            .unwrap();
        let (blocked, run) = m5a_failed_auto_once(&mut storage, session, member.id, "dup attempt");
        storage
            .db
            .execute(
                "UPDATE team_member_runs SET attempt=2 WHERE id=?1",
                [run.id.to_string()],
            )
            .unwrap();
        storage
            .db
            .execute(
                "UPDATE team_task_dispatches SET attempt=2 WHERE run_id=?1",
                [run.id.to_string()],
            )
            .unwrap();
        let error = storage
            .save_task(session, &m5a_requeue_save(&blocked), Some(blocked.revision))
            .unwrap_err();
        assert!(m5a_redispatch_reasons(&error).contains(&"unknown_or_incomplete".to_owned()));
    }
}

#[test]
fn m5a_pending_edit_reports_active_execution_before_history_categories() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "active pending edit")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("active edit", Vec::new()), None)
        .unwrap();
    let (_task_id, _dispatch_id, _run) = m5a_dispatch_one(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='pending',owner_member_id=NULL,
             revision=revision+1 WHERE id=?1",
            [task.id.to_string()],
        )
        .unwrap();
    let pending = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    let mut edit = m5a_auto_task("active edit", Vec::new());
    edit.id = Some(task.id);
    let error = storage
        .save_task(session, &edit, Some(pending.revision))
        .unwrap_err();
    assert!(
        m5a_redispatch_reasons(&error).contains(&"active_execution".to_owned()),
        "{:?}",
        error.data
    );
}

#[test]
fn m5a_claim_next_skips_a_candidate_that_gains_history_before_claim() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "claim history race")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let team = storage.team(session).unwrap().unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let mut first_save = m5a_manual_queue_task("race first", Vec::new());
    first_save.priority = Some(10);
    let first = storage.save_task(session, &first_save, None).unwrap();
    let second = storage
        .save_task(
            session,
            &m5a_manual_queue_task("race second", Vec::new()),
            None,
        )
        .unwrap();
    let mut hook = |storage: &mut Storage, candidate: Uuid| {
        if candidate != first.id {
            return;
        }
        let message = Uuid::new_v4();
        let now = now_timestamp();
        storage
            .db
            .execute(
                "INSERT INTO team_messages(id,team_id,role,content,status,created_at)
                 VALUES (?1,?2,'user','race history','pending',?3)",
                params![message.to_string(), team.id.to_string(), now],
            )
            .unwrap();
        storage
            .db
            .execute(
                "INSERT INTO team_member_runs(id,team_id,member_id,status,input,
                 user_message_id,created_at,finished_at,task_id,attempt,tools)
                 VALUES (?1,?2,?3,'failed','race history',?4,?5,?5,?6,1,0)",
                params![
                    Uuid::new_v4().to_string(),
                    team.id.to_string(),
                    member.id.to_string(),
                    message.to_string(),
                    now,
                    first.id.to_string()
                ],
            )
            .unwrap();
    };
    let claimed = storage
        .claim_next_task_with_candidate_hook(session, member.id, &mut hook)
        .unwrap()
        .expect("the later no-history candidate must be claimable");
    assert_eq!(claimed.id, second.id);
    let tasks = storage.tasks(session).unwrap();
    let first_after = tasks.iter().find(|task| task.id == first.id).unwrap();
    assert_eq!(first_after.status, "pending");
    assert_eq!(first_after.revision, first.revision);
    let second_after = tasks.iter().find(|task| task.id == second.id).unwrap();
    assert_eq!(second_after.status, "in_progress");
    assert_eq!(second_after.owner_member_id, Some(member.id));
}

#[test]
fn m5a_completion_history_is_team_scoped_for_claim_and_admission() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "completion team scope")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let team = storage.team(session).unwrap().unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let other_session = storage
        .create_session(Uuid::new_v4(), "other completion team")
        .unwrap()
        .id;
    let other_team = storage.ensure_team(other_session).unwrap();
    let other_member = storage
        .create_member(other_session, "beta", Some(&m5a_selection()), "beta")
        .unwrap();
    let (safe, safe_run) =
        m5a_failed_auto_once(&mut storage, session, member.id, "cross-team admission");
    let no_history = storage
        .save_task(
            session,
            &m5a_manual_queue_task("cross-team claim", Vec::new()),
            None,
        )
        .unwrap();
    let message = Uuid::new_v4();
    let other_run = Uuid::new_v4();
    let now = now_timestamp();
    storage
        .db
        .execute(
            "INSERT INTO team_messages(id,team_id,role,content,status,created_at)
             VALUES (?1,?2,'user','other team history','failed',?3)",
            params![message.to_string(), other_team.id.to_string(), now],
        )
        .unwrap();
    storage
        .db
        .execute(
            "INSERT INTO team_member_runs(id,team_id,member_id,status,input,
             user_message_id,created_at,finished_at,attempt,tools)
             VALUES (?1,?2,?3,'failed','other team history',?4,?5,?5,1,0)",
            params![
                other_run.to_string(),
                other_team.id.to_string(),
                other_member.id.to_string(),
                message.to_string(),
                now
            ],
        )
        .unwrap();
    storage
        .db
        .execute(
            "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,created_at)
             VALUES (?1,?2,?3,?4,?5,'failed','other team completion',?6)",
            params![
                Uuid::new_v4().to_string(),
                other_team.id.to_string(),
                other_member.id.to_string(),
                other_run.to_string(),
                no_history.id.to_string(),
                now
            ],
        )
        .unwrap();
    let claimed = storage
        .claim_task(session, member.id, no_history.id, no_history.revision)
        .unwrap();
    assert_eq!(claimed.id, no_history.id);
    storage
        .db
        .execute(
            "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,created_at)
             VALUES (?1,?2,?3,?4,?5,'failed','cross-team extra completion',?6)",
            params![
                Uuid::new_v4().to_string(),
                other_team.id.to_string(),
                other_member.id.to_string(),
                safe_run.id.to_string(),
                safe.id.to_string(),
                now
            ],
        )
        .unwrap();
    let pending = storage
        .save_task(session, &m5a_requeue_save(&safe), Some(safe.revision))
        .unwrap();
    assert_eq!(pending.status, "pending");
    assert_eq!(
        team.id,
        storage.team(session).unwrap().unwrap().id,
        "admission stays on the owning team"
    );
}

#[test]
fn m5a_save_execution_intent_authorizes_with_transaction_current() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a current intent")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("guarded", Vec::new()), None)
        .unwrap();
    let (task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    assert_eq!(task_id, task.id);
    let team = storage.team(session).unwrap().unwrap();
    let current = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(current.status, "in_progress");
    assert!(!current.tools);
    let revision = current.revision;
    let updated_at = current.updated_at.clone();
    let team_revision = team.revision;
    let task_id_text = task.id.to_string();
    let dispatch_count = |storage: &Storage| -> i64 {
        storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
                [task_id_text.clone()],
                |row| row.get(0),
            )
            .unwrap()
    };
    let run_count = |storage: &Storage| -> i64 {
        storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_member_runs WHERE task_id=?1",
                [task_id_text.clone()],
                |row| row.get(0),
            )
            .unwrap()
    };
    let completion_count = |storage: &Storage| -> i64 {
        storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_completions WHERE task_id=?1",
                [task_id_text.clone()],
                |row| row.get(0),
            )
            .unwrap()
    };
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let run_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_member_runs WHERE id=?1",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let dispatches_before = dispatch_count(&storage);
    let runs_before = run_count(&storage);
    let completions_before = completion_count(&storage);
    let mut update = m5a_auto_task("guarded", Vec::new());
    update.id = Some(task.id);
    update.status = Some("in_progress".into());
    update.tools = Some(false);
    let mut hook = |conn: &rusqlite::Connection, hook_team: Uuid, hook_task: Uuid| {
        assert_eq!(hook_team, team.id);
        assert_eq!(hook_task, task.id);
        let changed = conn
            .execute(
                "UPDATE team_tasks SET tools=1 WHERE id=?1 AND team_id=?2",
                params![hook_task.to_string(), hook_team.to_string()],
            )
            .unwrap();
        assert_eq!(
            changed, 1,
            "the test hook must change the transactional row"
        );
    };
    let error = storage
        .save_task_with_after_begin_hook(session, &update, Some(revision), &mut hook)
        .unwrap_err();
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "team_task_busy",
        "authorization must use the transactional current row, not existing"
    );
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(after.status, "in_progress");
    assert_eq!(after.owner_member_id, Some(member.id));
    assert!(!after.tools, "the denied save must roll back the hook");
    assert_eq!(after.revision, revision);
    assert_eq!(after.updated_at, updated_at);
    assert_eq!(
        storage.team(session).unwrap().unwrap().revision,
        team_revision
    );
    assert_eq!(dispatch_count(&storage), dispatches_before);
    assert_eq!(run_count(&storage), runs_before);
    assert_eq!(completion_count(&storage), completions_before);
    assert_eq!(
        storage
            .db
            .query_row(
                "SELECT status FROM team_task_dispatches WHERE id=?1",
                [dispatch_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        dispatch_status
    );
    assert_eq!(
        storage
            .db
            .query_row(
                "SELECT status FROM team_member_runs WHERE id=?1",
                [run.id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        run_status
    );
}

#[test]
fn m5a_startup_hook_active_evidence_parking_skips_and_leaves_evidence_untouched() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "startup active hook")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let team = storage.team(session).unwrap().unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let task = storage
        .save_task(session, &m5a_auto_task("active hook", Vec::new()), None)
        .unwrap();
    let team_revision = storage.team(session).unwrap().unwrap().revision;
    let task_revision = task.revision;
    let task_updated_at = task.updated_at.clone();
    assert_eq!(task.status, "pending");
    assert_eq!(task.owner_member_id, None);
    let message_id = Uuid::new_v4();
    let run_id = Uuid::new_v4();
    let dispatch_id = Uuid::new_v4();
    let now = now_timestamp();
    let mut hook = |tx: &rusqlite::Transaction<'_>| {
        tx.execute(
            "INSERT INTO team_messages(id,team_id,role,content,status,created_at)
             VALUES (?1,?2,'user','active hook', 'pending',?3)",
            params![message_id.to_string(), team.id.to_string(), now],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO team_member_runs(id,team_id,member_id,task_id,dispatch_id,attempt,
             status,selection_json,input,user_message_id,created_at,tools,limits_json)
             VALUES (?1,?2,?3,?4,?5,1,'running',NULL,'active hook',?6,?7,0,NULL)",
            params![
                run_id.to_string(),
                team.id.to_string(),
                member.id.to_string(),
                task.id.to_string(),
                dispatch_id.to_string(),
                message_id.to_string(),
                now
            ],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO team_task_dispatches(id,team_id,task_id,member_id,run_id,status,
             process_epoch,owner_generation,attempt,lease_deadline,heartbeat_at,checkpoint_ref,
             created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,'dispatched','test-epoch',?6,1,NULL,?7,NULL,?7,?7)",
            params![
                dispatch_id.to_string(),
                team.id.to_string(),
                task.id.to_string(),
                member.id.to_string(),
                run_id.to_string(),
                i64::try_from(member.revision).unwrap_or(i64::MAX),
                now
            ],
        )
        .unwrap();
    };
    let report = storage
        .recover_team_dispatches_with_hook("test-epoch", &mut hook)
        .unwrap();
    assert_eq!(
        report,
        TeamRecoveryReport::default(),
        "active evidence injected after cleanup and before parking must skip, not orphan"
    );
    let after = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert_eq!(after.status, "pending");
    assert_eq!(after.owner_member_id, None);
    assert_eq!(after.revision, task_revision);
    assert_eq!(after.updated_at, task_updated_at);
    assert_eq!(
        storage.team(session).unwrap().unwrap().revision,
        team_revision
    );
    let dispatch = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(dispatch, "dispatched");
    let run = storage
        .db
        .query_row(
            "SELECT status FROM team_member_runs WHERE id=?1",
            [run_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(run, "running");
    let completions: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_completions WHERE task_id=?1",
            [task.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(completions, 0);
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

fn v14_auto_team(
    title: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    Storage,
    Uuid,
    crate::team::TeamMember,
) {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), title).unwrap().id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("notify leader", Vec::new()), None)
        .unwrap();
    (_root, data, workspace, storage, session, member)
}

#[test]
fn v14_auto_success_enqueues_one_canonical_notice_and_duplicate_is_side_effect_free() {
    let (_root, _data, _workspace, mut storage, session, member) = v14_auto_team("auto success");
    let (_task, _dispatch, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let finalized = storage
        .complete_member_run(session, run.id, member.id, "done\n世界", "stop", None)
        .unwrap();
    assert!(!finalized.late);
    let completion_id = finalized.completion_id.unwrap();
    assert_eq!(finalized.notice_input_id, Some(completion_id));
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].notice_input_id, Some(completion_id));
    let inputs = storage.list_inputs(session).unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, completion_id);
    assert_eq!(inputs[0].operation_id, completion_id);
    assert_eq!(inputs[0].origin, InputOrigin::TeamCompletion);
    assert_eq!(inputs[0].created_at, completions[0].created_at);
    assert!(inputs[0].consumed_by.is_none());
    let source = storage
        .team_completion_source(session, completion_id)
        .unwrap();
    assert_eq!(source.completion_id, completion_id);
    assert_eq!(source.task_id, completions[0].task_id.unwrap());
    assert_eq!(source.notice_content(), inputs[0].content);
    assert!(
        storage
            .messages(session, None, 100)
            .unwrap()
            .iter()
            .all(|message| message.id != completion_id),
        "a completion notice is not a team_message row"
    );

    let duplicate = storage
        .complete_member_run(session, run.id, member.id, "changed late", "stop", None)
        .unwrap();
    assert!(duplicate.late);
    assert_eq!(duplicate.completion_id, Some(completion_id));
    assert_eq!(duplicate.notice_input_id, Some(completion_id));
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    let reused = storage.enqueue_input(session, completion_id, "cross business reuse");
    assert!(reused.is_err());
    let team = storage.team(session).unwrap().unwrap();
    let message_reuse = storage
        .send_message_with_operation(
            session,
            Some(member.id),
            Some(team.leader_member_id),
            "cross business reuse",
            Some(completion_id),
        )
        .unwrap_err();
    assert_eq!(
        message_reuse.data.as_ref().unwrap()["code"],
        "team_message_operation_reused"
    );
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);
}

#[test]
fn v14_auto_failure_uses_bounded_fallback_notice() {
    let (_root, _data, _workspace, mut storage, session, member) = v14_auto_team("auto failure");
    let (_task, _dispatch, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let finalized = storage
        .fail_member_run_v2(session, run.id, member.id, "", "", None)
        .unwrap();
    let completion_id = finalized.completion_id.unwrap();
    assert_eq!(finalized.notice_input_id, Some(completion_id));
    let source = storage
        .team_completion_source(session, completion_id)
        .unwrap();
    assert_eq!(source.status, "failed");
    assert_eq!(source.error_kind.as_deref(), Some("provider"));
    assert_eq!(source.error_code.as_deref(), Some("member_run_failed"));
    let completion = storage.completion_list(session, 10).unwrap().remove(0);
    assert_eq!(completion.error_kind.as_deref(), Some(""));
    assert_eq!(completion.error_code.as_deref(), Some(""));
}

#[test]
fn v14_manual_stopped_and_orphaned_completions_have_no_notice() {
    let (_root, _data, _workspace, mut storage, session, member) =
        v14_auto_team("negative notices");
    let manual = storage
        .start_member_run(session, member.id, None, "manual")
        .unwrap();
    let manual_final = storage
        .complete_member_run(session, manual.id, member.id, "manual answer", "stop", None)
        .unwrap();
    assert_eq!(manual_final.notice_input_id, None);
    assert!(storage.list_inputs(session).unwrap().is_empty());

    let stopped_member = storage
        .create_member(session, "beta", Some(&m5a_selection()), "beta")
        .unwrap();
    storage
        .start_member_run(session, stopped_member.id, None, "stop me")
        .unwrap();
    storage.stop_member(session, stopped_member.id).unwrap();

    let orphan_member = storage
        .create_member(session, "gamma", Some(&m5a_selection()), "gamma")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("orphan", Vec::new()), None)
        .unwrap();
    let (_task, _dispatch, orphan_run) = m5a_dispatch_one(&mut storage, session, orphan_member.id);
    let report = storage.recover_team_dispatches("next-epoch").unwrap();
    assert_eq!(report.completions, 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 3);
    assert!(completions.iter().all(|row| row.notice_input_id.is_none()));
    assert!(completions.iter().any(|row| row.status == "completed"));
    assert!(completions.iter().any(|row| row.status == "stopped"));
    assert!(
        completions
            .iter()
            .any(|row| row.status == "orphaned" && row.run_id == orphan_run.id)
    );
    assert!(storage.list_inputs(session).unwrap().is_empty());
}

#[test]
fn v14_notice_failure_rolls_back_finalize_and_retry_succeeds_once() {
    let (_root, _data, _workspace, mut storage, session, member) = v14_auto_team("atomic rollback");
    let (task_id, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    storage
        .db
        .execute_batch(
            "CREATE TRIGGER fail_completion_notice BEFORE INSERT ON inputs
             WHEN NEW.origin='team_completion'
             BEGIN SELECT RAISE(FAIL,'completion notice fault'); END;",
        )
        .unwrap();
    assert!(
        storage
            .complete_member_run(session, run.id, member.id, "answer", "stop", None)
            .is_err()
    );
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 0);
    assert!(storage.list_inputs(session).unwrap().is_empty());
    let state: (String, String, String) = storage
        .db
        .query_row(
            "SELECT run.status,dispatch.status,task.status FROM team_member_runs run
             JOIN team_task_dispatches dispatch ON dispatch.run_id=run.id
             JOIN team_tasks task ON task.id=run.task_id WHERE run.id=?1",
            [run.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        ("running".into(), "dispatched".into(), "in_progress".into())
    );
    assert_eq!(
        storage
            .messages(session, Some(member.id), 10)
            .unwrap()
            .len(),
        1
    );
    storage
        .db
        .execute_batch("DROP TRIGGER fail_completion_notice")
        .unwrap();
    let retry = storage
        .complete_member_run(session, run.id, member.id, "answer", "stop", None)
        .unwrap();
    assert!(!retry.late);
    assert_eq!(retry.notice_input_id, retry.completion_id);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);
    let dispatch_status: String = storage
        .db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1",
            [dispatch_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_status, "completed");
    assert_eq!(
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|task| task.id == task_id)
            .unwrap()
            .status,
        "completed"
    );
}

#[test]
fn v14_completion_source_rebinds_every_identity_and_allows_later_member_stop() {
    let (_root, _data, _workspace, mut storage, session, member) = v14_auto_team("source binding");
    let (_task, dispatch_id, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let finalized = storage
        .complete_member_run(session, run.id, member.id, "answer", "stop", None)
        .unwrap();
    let id = finalized.completion_id.unwrap();
    let original = storage.list_inputs(session).unwrap().remove(0);
    storage
        .db
        .execute(
            "UPDATE team_members SET status='stopped' WHERE id=?1",
            [member.id.to_string()],
        )
        .unwrap();
    assert!(storage.team_completion_source(session, id).is_ok());
    for (column, value) in [
        ("content", "{}"),
        ("origin", "user"),
        ("created_at", "2020-01-01T00:00:00Z"),
    ] {
        storage
            .db
            .execute(
                &format!("UPDATE inputs SET {column}=?1 WHERE id=?2"),
                params![value, id.to_string()],
            )
            .unwrap();
        assert!(
            storage.team_completion_source(session, id).is_err(),
            "{column} tamper"
        );
        storage
            .db
            .execute(
                &format!("UPDATE inputs SET {column}=?1 WHERE id=?2"),
                params![
                    match column {
                        "content" => &original.content,
                        "origin" => "team_completion",
                        _ => &original.created_at,
                    },
                    id.to_string()
                ],
            )
            .unwrap();
        assert!(storage.team_completion_source(session, id).is_ok());
    }
    storage
        .db
        .execute(
            "UPDATE team_task_dispatches SET status='failed' WHERE id=?1",
            [dispatch_id.to_string()],
        )
        .unwrap();
    assert!(storage.team_completion_source(session, id).is_err());
    storage
        .db
        .execute(
            "UPDATE team_task_dispatches SET status='completed' WHERE id=?1",
            [dispatch_id.to_string()],
        )
        .unwrap();
    storage
        .db
        .execute(
            "UPDATE team_members SET role='leader' WHERE id=?1",
            [member.id.to_string()],
        )
        .unwrap();
    assert!(storage.team_completion_source(session, id).is_err());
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

fn m5a_manual_task(
    subject: &str,
    description: &str,
    owner: Uuid,
    tools: bool,
) -> crate::team::TaskSave {
    let mut save = m5a_auto_task(subject, Vec::new());
    save.description = description.into();
    save.status = Some("in_progress".into());
    save.assignment_mode = Some(crate::team::ASSIGNMENT_MODE_MANUAL.into());
    save.tools = Some(tools);
    save.owner_member_id = Some(owner);
    save
}

fn m5a_member(storage: &mut Storage, session: Uuid, name: &str) -> crate::team::TeamMember {
    storage
        .create_member(session, name, Some(&m5a_selection()), name)
        .unwrap()
}

fn m5a_manual_input(subject: &str, description: &str) -> String {
    crate::team::task_input(subject, description)
}

fn m5a_manual_task_row(storage: &Storage, session: Uuid, task_id: Uuid) -> crate::team::TeamTask {
    storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == task_id)
        .unwrap()
}

fn m5a_manual_error_code(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn m5a_manual_counts(storage: &Storage, task_id: Uuid) -> (i64, i64, i64, i64) {
    storage
        .db
        .query_row(
            "SELECT
               (SELECT COUNT(*) FROM team_member_runs WHERE task_id=?1),
               (SELECT COUNT(*) FROM team_messages message
                JOIN team_member_runs run ON run.user_message_id=message.id
                WHERE run.task_id=?1),
               (SELECT COUNT(*) FROM team_completions WHERE task_id=?1),
               (SELECT COUNT(*) FROM inputs WHERE origin='team_completion')",
            [task_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
}

fn m5a_manual_notice_count(storage: &Storage) -> i64 {
    storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM inputs WHERE origin='team_manual_completion'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn m5a_tool_limits() -> Value {
    json!({
        "max_steps": 8,
        "max_tool_calls": 8,
        "max_requests": 8,
        "max_turn_seconds": 1800,
        "context_budget_tokens": 32768,
        "empty_reply_limit": 3,
        "model_retry_limit": 2,
        "approval_timeout_seconds": 86400,
        "compaction": {"enabled": false}
    })
}

#[test]
fn m5a_manual_task_failure_blocks_and_history_retry_is_denied() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual failure")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let subject = "manual failure";
    let description = "failure body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member.id, false),
            None,
        )
        .unwrap();
    let run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &m5a_manual_input(subject, description),
            Some(task.id),
            None,
        )
        .unwrap();
    let failed = storage
        .fail_member_run_v2(
            session,
            run.id,
            member.id,
            "provider",
            "manual_failure",
            None,
        )
        .unwrap();
    assert!(!failed.late);
    assert_eq!(failed.task_status.as_deref(), Some("blocked"));
    assert_eq!(failed.completion_status.as_deref(), Some("failed"));
    let completion_id = failed.completion_id.unwrap();
    assert_eq!(failed.notice_input_id, Some(completion_id));
    assert_eq!(m5a_manual_notice_count(&storage), 1);
    let source = storage
        .team_manual_completion_source(session, completion_id)
        .unwrap();
    assert_eq!(source.status, "failed");
    assert_eq!(source.error_code.as_deref(), Some("manual_failure"));
    let blocked = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, task.revision + 1);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));

    let mut retry = m5a_auto_task(subject, Vec::new());
    retry.id = Some(task.id);
    retry.description = description.into();
    retry.status = Some("pending".into());
    retry.assignment_mode = Some(crate::team::ASSIGNMENT_MODE_MANUAL.into());
    retry.clear_owner = true;
    let error = storage
        .save_task(session, &retry, Some(blocked.revision))
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(m5a_manual_error_code(&error), "team_task_redispatch_denied");
    assert!(
        m5a_redispatch_reasons(&error)
            .iter()
            .any(|reason| reason == "manual_history_unsupported")
    );
    let unchanged = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(unchanged.status, "blocked");
    assert_eq!(unchanged.revision, blocked.revision);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));

    // Even if a pre-fix row were already pending, claim must keep refusing the
    // dispatch-less history instead of starting a second run.
    storage
        .db
        .execute(
            "UPDATE team_tasks SET status='pending',owner_member_id=NULL WHERE id=?1",
            [task.id.to_string()],
        )
        .unwrap();
    let pending = m5a_manual_task_row(&storage, session, task.id);
    let claim_error = storage
        .claim_task(session, member.id, task.id, pending.revision)
        .unwrap_err();
    assert_eq!(
        m5a_manual_error_code(&claim_error),
        "team_task_redispatch_denied"
    );
    assert!(
        m5a_redispatch_reasons(&claim_error)
            .iter()
            .any(|reason| reason == "manual_history_unsupported")
    );
    assert_eq!(
        m5a_manual_task_row(&storage, session, task.id).status,
        "pending"
    );
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
}

#[test]
fn m5a_manual_task_admission_rejects_auto_owner_status_input_tools_history_and_active() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual admission")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let other = m5a_member(&mut storage, session, "beta");
    let gamma = m5a_member(&mut storage, session, "gamma");
    let member_two = m5a_member(&mut storage, session, "delta");
    let member_three = m5a_member(&mut storage, session, "epsilon");
    let member_four = m5a_member(&mut storage, session, "zeta");
    let member_five = m5a_member(&mut storage, session, "eta");

    let mut auto_save = m5a_auto_task("auto binding", Vec::new());
    auto_save.status = Some("in_progress".into());
    auto_save.owner_member_id = Some(other.id);
    let auto = storage.save_task(session, &auto_save, None).unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &m5a_manual_input("auto binding", ""),
            Some(auto.id),
            None,
        )
        .unwrap_err();
    assert_eq!(
        m5a_manual_error_code(&error),
        "team_task_manual_binding_denied"
    );
    assert_eq!(m5a_manual_counts(&storage, auto.id), (0, 0, 0, 0));

    let wrong_input_subject = "wrong input";
    let wrong_input = storage
        .save_task(
            session,
            &m5a_manual_task(wrong_input_subject, "body", member_two.id, false),
            None,
        )
        .unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_two.id,
            None,
            "tampered",
            Some(wrong_input.id),
            None,
        )
        .unwrap_err();
    assert_eq!(m5a_manual_error_code(&error), "team_task_input_mismatch");
    assert_eq!(m5a_manual_counts(&storage, wrong_input.id), (0, 0, 0, 0));

    let owner_subject = "wrong owner";
    let owner_task = storage
        .save_task(
            session,
            &m5a_manual_task(owner_subject, "", gamma.id, false),
            None,
        )
        .unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &m5a_manual_input(owner_subject, ""),
            Some(owner_task.id),
            None,
        )
        .unwrap_err();
    assert_eq!(
        m5a_manual_error_code(&error),
        "team_task_manual_invoke_denied"
    );
    assert!(
        m5a_redispatch_reasons(&error)
            .iter()
            .any(|reason| reason == "owner_mismatch")
    );
    assert_eq!(m5a_manual_counts(&storage, owner_task.id), (0, 0, 0, 0));

    let pending_subject = "not in progress";
    let mut pending_save = m5a_manual_task(pending_subject, "", member.id, false);
    pending_save.status = Some("pending".into());
    pending_save.owner_member_id = None;
    let pending_task = storage.save_task(session, &pending_save, None).unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &m5a_manual_input(pending_subject, ""),
            Some(pending_task.id),
            None,
        )
        .unwrap_err();
    assert!(
        m5a_redispatch_reasons(&error)
            .iter()
            .any(|reason| reason == "not_in_progress")
    );
    assert_eq!(m5a_manual_counts(&storage, pending_task.id), (0, 0, 0, 0));

    let tools_subject = "tools exact";
    let tools_task = storage
        .save_task(
            session,
            &m5a_manual_task(tools_subject, "", member_three.id, true),
            None,
        )
        .unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_three.id,
            None,
            &m5a_manual_input(tools_subject, ""),
            Some(tools_task.id),
            None,
        )
        .unwrap_err();
    assert_eq!(m5a_manual_error_code(&error), "team_task_tools_mismatch");
    assert_eq!(m5a_manual_counts(&storage, tools_task.id), (0, 0, 0, 0));

    let active_subject = "active guard";
    let active_task = storage
        .save_task(
            session,
            &m5a_manual_task(active_subject, "", member_four.id, false),
            None,
        )
        .unwrap();
    storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_four.id,
            None,
            &m5a_manual_input(active_subject, ""),
            Some(active_task.id),
            None,
        )
        .unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_four.id,
            None,
            &m5a_manual_input(active_subject, ""),
            Some(active_task.id),
            None,
        )
        .unwrap_err();
    assert_eq!(
        m5a_manual_error_code(&error),
        "team_task_manual_invoke_denied"
    );
    assert!(
        m5a_redispatch_reasons(&error)
            .iter()
            .any(|reason| reason == "active_execution")
    );
    assert_eq!(m5a_manual_counts(&storage, active_task.id), (1, 1, 0, 0));
    let active_run = storage
        .member_runs(session, member_four.id)
        .unwrap()
        .into_iter()
        .find(|run| run.task_id == Some(active_task.id) && run.status == "running")
        .unwrap();
    storage
        .complete_member_run(
            session,
            active_run.id,
            member_four.id,
            "active finished",
            "stop",
            None,
        )
        .unwrap();

    let history_subject = "history guard";
    let history_task = storage
        .save_task(
            session,
            &m5a_manual_task(history_subject, "", member_five.id, false),
            None,
        )
        .unwrap();
    let history_run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_five.id,
            None,
            &m5a_manual_input(history_subject, ""),
            Some(history_task.id),
            None,
        )
        .unwrap();
    storage
        .complete_member_run(
            session,
            history_run.id,
            member_five.id,
            "history answer",
            "stop",
            None,
        )
        .unwrap();
    let error = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_five.id,
            None,
            &m5a_manual_input(history_subject, ""),
            Some(history_task.id),
            None,
        )
        .unwrap_err();
    assert!(
        m5a_redispatch_reasons(&error)
            .iter()
            .any(|reason| reason == "manual_history_unsupported")
    );
    assert_eq!(m5a_manual_counts(&storage, history_task.id), (1, 1, 1, 0));
}

#[test]
fn m5a_manual_task_active_save_guard_stop_and_late_finalizer() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual stop")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let subject = "manual stop";
    let description = "stop body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member.id, false),
            None,
        )
        .unwrap();
    let run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &m5a_manual_input(subject, description),
            Some(task.id),
            None,
        )
        .unwrap();

    let mut update = m5a_manual_task(subject, description, member.id, false);
    update.id = Some(task.id);
    update.status = Some("pending".into());
    update.clear_owner = true;
    update.owner_member_id = None;
    let error = storage
        .save_task(session, &update, Some(task.revision))
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(m5a_manual_error_code(&error), "team_task_busy");
    let untouched = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(untouched.status, "in_progress");
    assert_eq!(untouched.owner_member_id, Some(member.id));
    assert_eq!(untouched.revision, task.revision);

    let stopped = storage.stop_member(session, member.id).unwrap();
    assert_eq!(stopped.status, "stopped");
    let stopped_run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stopped_run.status, "failed");
    assert_eq!(stopped_run.error_kind.as_deref(), Some("cancelled"));
    assert_eq!(stopped_run.error_code.as_deref(), Some("member_stopped"));
    let blocked = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, task.revision + 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "stopped");
    assert_eq!(completions[0].task_id, Some(task.id));
    assert_eq!(completions[0].notice_input_id, None);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
    let dispatch_count: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [task.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_count, 0);

    let late = storage
        .complete_member_run(session, run.id, member.id, "late answer", "stop", None)
        .unwrap();
    assert!(late.late);
    assert_eq!(late.task_status.as_deref(), Some("blocked"));
    let after_late = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(after_late.status, "blocked");
    assert_eq!(after_late.owner_member_id, None);
    assert_eq!(after_late.revision, blocked.revision);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
}

#[test]
fn m5a_manual_task_startup_recovery_orphans_run_and_blocks_task() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual recovery")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let subject = "manual recovery";
    let description = "recovery body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member.id, false),
            None,
        )
        .unwrap();
    let run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            None,
            &m5a_manual_input(subject, description),
            Some(task.id),
            None,
        )
        .unwrap();
    let report = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(report.orphaned_dispatches, 0);
    assert_eq!(report.orphaned_runs, 1);
    assert_eq!(report.completions, 1);
    let recovered_run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_run.status, "failed");
    assert_eq!(recovered_run.error_kind.as_deref(), Some("orphaned"));
    assert_eq!(
        recovered_run.error_code.as_deref(),
        Some("startup_recovery")
    );
    let blocked = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, task.revision + 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "orphaned");
    assert_eq!(completions[0].task_id, Some(task.id));
    assert_eq!(completions[0].notice_input_id, None);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
    let again = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(again.orphaned_dispatches, 0);
    assert_eq!(again.orphaned_runs, 0);
    assert_eq!(again.completions, 0);
    assert_eq!(
        m5a_manual_task_row(&storage, session, task.id).revision,
        blocked.revision
    );
}

#[test]
fn m5a_manual_tool_task_progress_finalizers_settle_task() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual tools")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let subject = "manual tools success";
    let description = "tool body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member.id, true),
            None,
        )
        .unwrap();
    let run = storage
        .start_member_tool_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            Some(&m5a_selection()),
            &m5a_manual_input(subject, description),
            Some(task.id),
            None,
            &m5a_tool_limits(),
        )
        .unwrap();
    assert!(run.tools);
    assert_eq!(run.task_id, Some(task.id));
    assert_eq!(run.dispatch_id, None);
    let progress = crate::team::MemberRunProgress::default();
    let completed = storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "tool answer",
            "stop",
            None,
            &progress,
        )
        .unwrap();
    assert!(!completed.late);
    assert_eq!(completed.task_status.as_deref(), Some("completed"));
    let completed_notice = completed.completion_id.unwrap();
    assert_eq!(completed.notice_input_id, Some(completed_notice));
    assert_eq!(m5a_manual_notice_count(&storage), 1);
    let after_success = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(after_success.status, "completed");
    assert_eq!(after_success.owner_member_id, None);
    assert_eq!(after_success.revision, task.revision + 1);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
    let late = storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "late tool",
            "stop",
            None,
            &progress,
        )
        .unwrap();
    assert!(late.late);
    assert_eq!(
        m5a_manual_task_row(&storage, session, task.id).revision,
        after_success.revision
    );

    let fail_subject = "manual tools failure";
    let fail_task = storage
        .save_task(
            session,
            &m5a_manual_task(fail_subject, "", member.id, true),
            None,
        )
        .unwrap();
    let fail_run = storage
        .start_member_tool_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            Some(&m5a_selection()),
            &m5a_manual_input(fail_subject, ""),
            Some(fail_task.id),
            None,
            &m5a_tool_limits(),
        )
        .unwrap();
    let failed = storage
        .fail_member_run_progress(
            session,
            fail_run.id,
            member.id,
            "provider",
            "tool_failure",
            None,
            &progress,
        )
        .unwrap();
    assert!(!failed.late);
    assert_eq!(failed.task_status.as_deref(), Some("blocked"));
    let failed_notice = failed.completion_id.unwrap();
    assert_eq!(failed.notice_input_id, Some(failed_notice));
    assert_eq!(m5a_manual_notice_count(&storage), 2);
    let after_failure = m5a_manual_task_row(&storage, session, fail_task.id);
    assert_eq!(after_failure.status, "blocked");
    assert_eq!(after_failure.owner_member_id, None);
    assert_eq!(after_failure.revision, fail_task.revision + 1);
    assert_eq!(m5a_manual_counts(&storage, fail_task.id), (1, 1, 1, 0));
}

#[test]
fn m5a_manual_task_concurrent_starts_admit_exactly_one() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual concurrency")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let subject = "manual concurrency";
    let description = "concurrency body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member.id, false),
            None,
        )
        .unwrap();
    let storage = Arc::new(std::sync::Mutex::new(storage));
    let barrier = Arc::new(Barrier::new(2));
    let input = m5a_manual_input(subject, description);
    let create = |storage: Arc<std::sync::Mutex<Storage>>, run_id: Uuid, barrier: Arc<Barrier>| {
        let input = input.clone();
        thread::spawn(move || {
            barrier.wait();
            storage
                .lock()
                .unwrap()
                .start_member_run_with_id(
                    session,
                    run_id,
                    member.id,
                    None,
                    &input,
                    Some(task.id),
                    None,
                )
                .map(|_| ())
        })
    };
    let first = create(storage.clone(), Uuid::new_v4(), barrier.clone());
    let second = create(storage.clone(), Uuid::new_v4(), barrier);
    let outcomes = [first.join().unwrap(), second.join().unwrap()];
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    let guard = storage.lock().unwrap();
    assert_eq!(m5a_manual_counts(&guard, task.id), (1, 1, 0, 0));
    let stored = m5a_manual_task_row(&guard, session, task.id);
    assert_eq!(stored.status, "in_progress");
    assert_eq!(stored.owner_member_id, Some(member.id));
    assert_eq!(stored.revision, task.revision);
    let dispatch_count: i64 = guard
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [task.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dispatch_count, 0);
}

fn m5a_manual_tool_run(
    storage: &mut Storage,
    session: Uuid,
    member_id: Uuid,
    subject: &str,
) -> (crate::team::TeamTask, MemberRun) {
    let description = "manual tool body";
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, description, member_id, true),
            None,
        )
        .unwrap();
    let run = storage
        .start_member_tool_run_with_id(
            session,
            Uuid::new_v4(),
            member_id,
            Some(&m5a_selection()),
            &m5a_manual_input(subject, description),
            Some(task.id),
            None,
            &m5a_tool_limits(),
        )
        .unwrap();
    (task, run)
}

fn m5a_record_started_tool_evidence(
    storage: &mut Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
) {
    storage
        .prepare_member_step(
            session,
            run_id,
            member_id,
            1,
            &json!({"model":"mock"}),
            &m5a_selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let call_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run_id,
            member_id,
            1,
            call_id,
            "started-call",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run_id, member_id, 1, call_id, "plan", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run_id, member_id, 1, call_id, None)
        .unwrap();
}

fn m5a_assert_tool_evidence_terminal(
    storage: &Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
) {
    let calls = storage
        .member_tool_calls(session, run_id, member_id)
        .unwrap();
    assert!(!calls.is_empty(), "expected recorded tool evidence");
    for call in calls {
        assert!(
            matches!(
                call.status.as_str(),
                "completed" | "failed" | "interrupted" | "unknown" | "denied"
            ),
            "tool evidence was not settled: {call:?}"
        );
        assert_ne!(call.status, "intent");
        assert_ne!(call.status, "prepared");
        assert_ne!(call.status, "started");
    }
}

fn m5a_manual_dispatch_count(storage: &Storage, task_id: Uuid) -> i64 {
    storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn m5a_manual_tool_task_stop_settles_and_late_progress_is_neutral() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual tool stop")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (task, run) = m5a_manual_tool_run(&mut storage, session, member.id, "manual tool stop");
    assert!(run.tools);
    assert_eq!(run.task_id, Some(task.id));
    assert_eq!(run.dispatch_id, None);
    m5a_record_started_tool_evidence(&mut storage, session, run.id, member.id);

    storage.stop_member(session, member.id).unwrap();
    let stopped_run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stopped_run.status, "failed");
    assert_eq!(stopped_run.error_kind.as_deref(), Some("cancelled"));
    assert_eq!(stopped_run.error_code.as_deref(), Some("member_stopped"));
    let blocked = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, task.revision + 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "stopped");
    assert_eq!(completions[0].task_id, Some(task.id));
    assert_eq!(completions[0].notice_input_id, None);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
    assert_eq!(m5a_manual_dispatch_count(&storage, task.id), 0);
    m5a_assert_tool_evidence_terminal(&storage, session, run.id, member.id);

    let progress = crate::team::MemberRunProgress::default();
    let late_complete = storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "late tool success",
            "stop",
            None,
            &progress,
        )
        .unwrap();
    assert!(late_complete.late);
    assert_eq!(late_complete.completion_status.as_deref(), Some("stopped"));
    assert_eq!(late_complete.notice_input_id, None);
    assert_eq!(late_complete.task_status.as_deref(), Some("blocked"));
    let late_fail = storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "provider",
            "late_tool_failure",
            None,
            &progress,
        )
        .unwrap();
    assert!(late_fail.late);
    assert_eq!(late_fail.completion_status.as_deref(), Some("stopped"));
    assert_eq!(late_fail.notice_input_id, None);
    assert_eq!(late_fail.task_status.as_deref(), Some("blocked"));
    let after_late = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(after_late.status, "blocked");
    assert_eq!(after_late.owner_member_id, None);
    assert_eq!(after_late.revision, blocked.revision);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
}

#[test]
fn m5a_manual_tool_task_startup_recovery_and_late_progress_are_neutral() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "m5a manual tool recovery")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    let (task, run) = m5a_manual_tool_run(&mut storage, session, member.id, "manual tool recovery");
    assert!(run.tools);
    assert_eq!(run.task_id, Some(task.id));
    assert_eq!(run.dispatch_id, None);
    m5a_record_started_tool_evidence(&mut storage, session, run.id, member.id);

    let report = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(report.orphaned_dispatches, 0);
    assert_eq!(report.orphaned_runs, 1);
    assert_eq!(report.completions, 1);
    assert_eq!(report.unknown_tools, 1);
    let orphaned_run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(orphaned_run.status, "failed");
    assert_eq!(orphaned_run.error_kind.as_deref(), Some("orphaned"));
    assert_eq!(orphaned_run.error_code.as_deref(), Some("startup_recovery"));
    let blocked = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.owner_member_id, None);
    assert_eq!(blocked.revision, task.revision + 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "orphaned");
    assert_eq!(completions[0].task_id, Some(task.id));
    assert_eq!(completions[0].notice_input_id, None);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
    assert_eq!(m5a_manual_dispatch_count(&storage, task.id), 0);
    m5a_assert_tool_evidence_terminal(&storage, session, run.id, member.id);

    let progress = crate::team::MemberRunProgress::default();
    let late_complete = storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "late recovered success",
            "stop",
            None,
            &progress,
        )
        .unwrap();
    assert!(late_complete.late);
    assert_eq!(late_complete.completion_status.as_deref(), Some("orphaned"));
    assert_eq!(late_complete.notice_input_id, None);
    assert_eq!(late_complete.task_status.as_deref(), Some("blocked"));
    let late_fail = storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "provider",
            "late_recovered_failure",
            None,
            &progress,
        )
        .unwrap();
    assert!(late_fail.late);
    assert_eq!(late_fail.completion_status.as_deref(), Some("orphaned"));
    assert_eq!(late_fail.notice_input_id, None);
    assert_eq!(late_fail.task_status.as_deref(), Some("blocked"));
    let after_late = m5a_manual_task_row(&storage, session, task.id);
    assert_eq!(after_late.status, "blocked");
    assert_eq!(after_late.owner_member_id, None);
    assert_eq!(after_late.revision, blocked.revision);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    assert_eq!(m5a_manual_counts(&storage, task.id), (1, 1, 1, 0));
}

fn t35_manual_run(
    storage: &mut Storage,
    session: Uuid,
    member_id: Uuid,
    subject: &str,
) -> (crate::team::TeamTask, crate::team::MemberRun) {
    let task = storage
        .save_task(
            session,
            &m5a_manual_task(subject, "canonical", member_id, false),
            None,
        )
        .unwrap();
    let run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_id,
            None,
            &m5a_manual_input(subject, "canonical"),
            Some(task.id),
            None,
        )
        .unwrap();
    (task, run)
}

#[test]
fn t35_manual_notice_source_ignores_task_edits_and_rebinds_frozen_run() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "t35 source binding")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = m5a_member(&mut storage, session, "alpha");
    let (task, run) = t35_manual_run(&mut storage, session, member.id, "manual source");
    let finalized = storage
        .complete_member_run(session, run.id, member.id, "done", "stop", None)
        .unwrap();
    let completion_id = finalized.completion_id.unwrap();
    assert_eq!(finalized.notice_input_id, Some(completion_id));
    let input = storage.list_inputs(session).unwrap().remove(0);
    assert_eq!(input.origin, InputOrigin::TeamManualCompletion);
    let original_content = input.content.clone();
    let body: Value = serde_json::from_str(&original_content).unwrap();
    assert_eq!(body["manual_notice_version"], 1);
    assert_eq!(body["producer"], "manual_member_invoke");
    assert_eq!(body["attempt"], 1);
    assert!(body.get("dispatch_id").is_none());

    storage
        .db
        .execute(
            "UPDATE team_tasks SET assignment_mode='auto',status='blocked',
             subject='changed',description='changed',owner_member_id=NULL,revision=revision+9
             WHERE id=?1",
            [task.id.to_string()],
        )
        .unwrap();
    let source = storage
        .team_manual_completion_source(session, completion_id)
        .unwrap();
    assert_eq!(source.notice_content(), original_content);
    assert!(
        storage
            .team_completion_source(session, completion_id)
            .is_err()
    );
    let duplicate = storage
        .complete_member_run(session, run.id, member.id, "late", "stop", None)
        .unwrap();
    assert!(duplicate.late);
    assert_eq!(duplicate.notice_input_id, Some(completion_id));
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);

    for (sql, restore) in [
        (
            "UPDATE team_member_runs SET dispatch_id='00000000-0000-4000-8000-000000000001' WHERE id=?1",
            "UPDATE team_member_runs SET dispatch_id=NULL WHERE id=?1",
        ),
        (
            "UPDATE team_member_runs SET attempt=2 WHERE id=?1",
            "UPDATE team_member_runs SET attempt=1 WHERE id=?1",
        ),
        (
            "UPDATE team_member_runs SET status='failed' WHERE id=?1",
            "UPDATE team_member_runs SET status='completed' WHERE id=?1",
        ),
    ] {
        storage.db.execute(sql, [run.id.to_string()]).unwrap();
        assert!(
            storage
                .team_manual_completion_source(session, completion_id)
                .is_err()
        );
        storage.db.execute(restore, [run.id.to_string()]).unwrap();
        assert!(
            storage
                .team_manual_completion_source(session, completion_id)
                .is_ok()
        );
    }
    storage
        .db
        .execute(
            "UPDATE team_members SET role='leader' WHERE id=?1",
            [member.id.to_string()],
        )
        .unwrap();
    assert!(
        storage
            .team_manual_completion_source(session, completion_id)
            .is_err()
    );
    storage
        .db
        .execute(
            "UPDATE team_members SET role='member' WHERE id=?1",
            [member.id.to_string()],
        )
        .unwrap();
    storage
        .db
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [completion_id.to_string()],
        )
        .unwrap();
    assert!(
        storage
            .team_manual_completion_source(session, completion_id)
            .is_err()
    );
    storage
        .db
        .execute(
            "UPDATE inputs SET content=?2 WHERE id=?1",
            params![completion_id.to_string(), original_content],
        )
        .unwrap();
    assert!(
        storage
            .team_manual_completion_source(session, completion_id)
            .is_ok()
    );
}

#[test]
fn t35_manual_notice_failure_rolls_back_finalize_and_retry_succeeds_once() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "t35 atomic rollback")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = m5a_member(&mut storage, session, "alpha");
    let (task, run) = t35_manual_run(&mut storage, session, member.id, "manual rollback");
    storage
        .db
        .execute_batch(
            "CREATE TRIGGER fail_manual_completion_notice BEFORE INSERT ON inputs
             WHEN NEW.origin='team_manual_completion'
             BEGIN SELECT RAISE(FAIL,'manual completion notice fault'); END;",
        )
        .unwrap();
    assert!(
        storage
            .complete_member_run(session, run.id, member.id, "answer", "stop", None)
            .is_err()
    );
    assert!(storage.completion_list(session, 10).unwrap().is_empty());
    assert!(storage.list_inputs(session).unwrap().is_empty());
    let state: (String, String, Option<String>) = storage
        .db
        .query_row(
            "SELECT run.status,task.status,task.owner_member_id FROM team_member_runs run
             JOIN team_tasks task ON task.id=run.task_id WHERE run.id=?1",
            [run.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (
            "running".into(),
            "in_progress".into(),
            Some(member.id.to_string())
        )
    );
    storage
        .db
        .execute_batch("DROP TRIGGER fail_manual_completion_notice")
        .unwrap();
    let retry = storage
        .complete_member_run(session, run.id, member.id, "answer", "stop", None)
        .unwrap();
    assert!(!retry.late);
    assert_eq!(retry.notice_input_id, retry.completion_id);
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);
    assert_eq!(
        m5a_manual_task_row(&storage, session, task.id).status,
        "completed"
    );
    let duplicate = storage
        .complete_member_run(session, run.id, member.id, "late", "stop", None)
        .unwrap();
    assert!(duplicate.late);
    assert_eq!(storage.list_inputs(session).unwrap().len(), 1);
}

#[test]
fn t35_v14_inputs_migrate_to_v15_preserving_origins_and_rowids() {
    let (_root, _data, _workspace, mut storage, session, member) = v14_auto_team("t35 migration");
    let (_task, _dispatch, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let finalized = storage
        .complete_member_run(session, run.id, member.id, "auto done", "stop", None)
        .unwrap();
    let completion_id = finalized.completion_id.unwrap();
    let direct = storage
        .enqueue_input(session, Uuid::new_v4(), "direct")
        .unwrap();
    let rows = storage.list_inputs(session).unwrap();
    assert_eq!(rows.len(), 2);
    let mut expected = std::collections::BTreeMap::new();
    for row in rows {
        let rowid: i64 = storage
            .db
            .query_row(
                "SELECT rowid FROM inputs WHERE id=?1",
                [row.id.to_string()],
                |sql| sql.get(0),
            )
            .unwrap();
        expected.insert(row.id, (rowid, row.origin));
    }
    legacy_schema::demote_schema_to(&storage.db, 14,
            "DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; DROP INDEX inputs_session;
             ALTER TABLE inputs RENAME TO inputs_v15_keep;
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
             INSERT INTO inputs(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin FROM inputs_v15_keep;
             DROP TABLE inputs_v15_keep;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=14;",
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&_data, &_workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    for row in storage.list_inputs(session).unwrap() {
        let rowid: i64 = storage
            .db
            .query_row(
                "SELECT rowid FROM inputs WHERE id=?1",
                [row.id.to_string()],
                |sql| sql.get(0),
            )
            .unwrap();
        assert_eq!(expected.get(&row.id), Some(&(rowid, row.origin)));
    }
    assert_eq!(
        expected.get(&direct.id).map(|value| value.1),
        Some(InputOrigin::User)
    );
    assert_eq!(
        expected.get(&completion_id).map(|value| value.1),
        Some(InputOrigin::TeamCompletion)
    );
    let manual = Uuid::new_v4();
    storage
        .db
        .execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
             VALUES (?1,?2,?1,'manual origin accepted','2026-01-01T00:00:00Z','team_manual_completion')",
            params![manual.to_string(), session.to_string()],
        )
        .unwrap();
    storage
        .db
        .execute("DELETE FROM inputs WHERE id=?1", [manual.to_string()])
        .unwrap();
    let debris: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='inputs_v15'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(debris, 0);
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

fn v15_tool_table_sql(effect_check: &str) -> String {
    format!(
        "CREATE TABLE team_member_tool_calls (
            id TEXT PRIMARY KEY NOT NULL,
            team_id TEXT NOT NULL REFERENCES teams(id),
            member_id TEXT NOT NULL REFERENCES team_members(id),
            run_id TEXT NOT NULL REFERENCES team_member_runs(id),
            step_index INTEGER NOT NULL CHECK(step_index >= 1),
            provider_tool_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            arguments_raw TEXT NOT NULL,
            plan_hash TEXT,
            risk TEXT CHECK(risk IS NULL OR risk IN ('allow','ask','manual')),
            status TEXT NOT NULL CHECK(status IN
                ('intent','prepared','started','result','unknown','interrupted','denied')),
            effect TEXT CHECK(effect IS NULL OR effect IN ({effect_check})),
            result_json TEXT,
            counted INTEGER NOT NULL DEFAULT 1 CHECK(counted IN (0,1)),
            format_error INTEGER NOT NULL DEFAULT 0 CHECK(format_error IN (0,1)),
            created_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT,
            UNIQUE(run_id, step_index, id)
         );"
    )
}

fn downgrade_tool_table_to_v15(storage: &mut Storage, effect_check: &str) {
    legacy_schema::demote_schema_to(&storage.db, 15, &format!(
            "DROP INDEX team_member_tool_calls_run;
             DROP INDEX team_member_tool_calls_member;
             ALTER TABLE team_member_tool_calls RENAME TO team_member_tool_calls_v16_keep;
             {}
             INSERT INTO team_member_tool_calls (
                rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                counted,format_error,created_at,started_at,finished_at
             )
             SELECT rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                counted,format_error,created_at,started_at,finished_at
             FROM team_member_tool_calls_v16_keep;
             DROP TABLE team_member_tool_calls_v16_keep;
             CREATE INDEX team_member_tool_calls_run
                ON team_member_tool_calls(team_id, run_id, step_index, created_at, id);
             CREATE INDEX team_member_tool_calls_member
                ON team_member_tool_calls(team_id, member_id, created_at, id);
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=15;",
            v15_tool_table_sql(effect_check)
        ))
        .unwrap();
}

#[test]
fn t37_v15_tool_evidence_migrates_to_v16_preserving_rowid_and_all_columns() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let session = storage
        .create_session(Uuid::new_v4(), "t37 v16")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("v16 migration", Vec::new()), None)
        .unwrap();
    let (_task, _dispatch, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let team = storage.team(session).unwrap().unwrap();
    let call_id = Uuid::new_v4();
    let created = "2026-02-01T00:00:00Z";
    storage
        .db
        .execute(
            "INSERT INTO team_member_tool_calls(
                rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                counted,format_error,created_at,started_at,finished_at)
             VALUES (77,?1,?2,?3,?4,1,'provider-row','file.read','{}','plan','allow',
                     'unknown','unknown','{\"note\":\"old\"}',0,1,?5,?5,?5)",
            params![
                call_id.to_string(),
                team.id.to_string(),
                member.id.to_string(),
                run.id.to_string(),
                created
            ],
        )
        .unwrap();
    let before: Vec<Value> = storage
        .db
        .prepare(
            "SELECT rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                    tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                    counted,format_error,created_at,started_at,finished_at
             FROM team_member_tool_calls ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| {
            Ok(json!([
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, i64>(14)?,
                row.get::<_, i64>(15)?,
                row.get::<_, String>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?
            ]))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    downgrade_tool_table_to_v15(&mut storage, "'none','read','unknown'");
    drop(storage);

    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let after: Vec<Value> = storage
        .db
        .prepare(
            "SELECT rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                    tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                    counted,format_error,created_at,started_at,finished_at
             FROM team_member_tool_calls ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| {
            Ok(json!([
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, i64>(14)?,
                row.get::<_, i64>(15)?,
                row.get::<_, String>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?
            ]))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(after, before);
    let indexes: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index'
             AND name IN ('team_member_tool_calls_run','team_member_tool_calls_member')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 2);
    let sql: String = storage
        .db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='team_member_tool_calls'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.contains("'confirmed'"));
    let integrity: String = storage
        .db
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let foreign_key_errors: i64 = storage
        .db
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(foreign_key_errors, 0);
    let duplicate = storage.db.execute(
        "INSERT INTO team_member_tool_calls(
            id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
            arguments_raw,status,effect,counted,format_error,created_at)
         VALUES (?1,?2,?3,?4,1,'dup','file.read','{}','unknown','unknown',1,0,?5)",
        params![
            call_id.to_string(),
            team.id.to_string(),
            member.id.to_string(),
            run.id.to_string(),
            created
        ],
    );
    assert!(
        duplicate.is_err(),
        "UNIQUE(run_id,step_index,id) must survive"
    );
    storage
        .db
        .execute(
            "INSERT INTO team_member_tool_calls(
                id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
                arguments_raw,status,effect,counted,format_error,created_at,started_at,finished_at)
             VALUES (?1,?2,?3,?4,1,'confirmed-provider','kb.proposal.create','{}',
                     'result','confirmed',1,0,?5,?5,?5)",
            params![
                Uuid::new_v4().to_string(),
                team.id.to_string(),
                member.id.to_string(),
                run.id.to_string(),
                created
            ],
        )
        .unwrap();
    drop(storage);
    let reopened = Storage::open(&data, &workspace).unwrap();
    assert_eq!(reopened.schema_version(), DATABASE_SCHEMA_VERSION);
    let confirmed: i64 = reopened
        .db
        .query_row(
            "SELECT COUNT(*) FROM team_member_tool_calls WHERE effect='confirmed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(confirmed, 1);
    let debris: i64 = reopened
        .db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='team_member_tool_calls_v16'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(debris, 0);
}

#[test]
fn t37_v16_migration_failure_rolls_back_to_v15_and_retry_succeeds() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "t37 rollback")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("v16 rollback", Vec::new()), None)
        .unwrap();
    let (_task, _dispatch, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let team = storage.team(session).unwrap().unwrap();
    let good = Uuid::new_v4();
    let poison = Uuid::new_v4();
    storage
        .db
        .execute_batch(&format!(
            "INSERT INTO team_member_tool_calls(
                id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
                arguments_raw,status,effect,counted,format_error,created_at)
             VALUES ('{good}','{team_id}','{member_id}','{run_id}',1,'good','file.read',
                     '{{}}','unknown','unknown',1,0,'2026-02-02T00:00:00Z');",
            team_id = team.id,
            member_id = member.id,
            run_id = run.id
        ))
        .unwrap();
    downgrade_tool_table_to_v15(&mut storage, "'none','read','unknown'");
    storage
        .db
        .execute_batch(&format!(
            "PRAGMA ignore_check_constraints=ON;
             INSERT INTO team_member_tool_calls(
                id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
                arguments_raw,status,effect,counted,format_error,created_at)
             VALUES ('{poison}','{team_id}','{member_id}','{run_id}',1,'poison','file.read',
                     '{{}}','unknown','poison',1,0,'2026-02-02T00:00:01Z');
             PRAGMA ignore_check_constraints=OFF;",
            team_id = team.id,
            member_id = member.id,
            run_id = run.id,
            poison = poison
        ))
        .unwrap();
    drop(storage);

    for _ in 0..2 {
        assert!(Storage::open(&data, &workspace).is_err());
        let connection = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 15);
        let effect: String = connection
            .query_row(
                "SELECT effect FROM team_member_tool_calls WHERE id=?1",
                [poison.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(effect, "poison");
        let debris: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='team_member_tool_calls_v16'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(debris, 0);
    }
    let connection = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE team_member_tool_calls SET effect='unknown' WHERE id=?1",
            [poison.to_string()],
        )
        .unwrap();
    drop(connection);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let rows: i64 = storage
        .db
        .query_row("SELECT COUNT(*) FROM team_member_tool_calls", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 2);
}

#[test]
fn t37_early_v12_tool_table_missing_counted_rebuilds_with_default_counted() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "t37 v12")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&m5a_selection()), "alpha")
        .unwrap();
    storage
        .save_task(session, &m5a_auto_task("v12 counted", Vec::new()), None)
        .unwrap();
    let (_task, _dispatch, run) = m5a_dispatch_one(&mut storage, session, member.id);
    let team = storage.team(session).unwrap().unwrap();
    let call_id = Uuid::new_v4();
    legacy_schema::demote_schema_to(&storage.db, 12, &format!(
            "DROP INDEX team_member_tool_calls_run;
             DROP INDEX team_member_tool_calls_member;
             ALTER TABLE team_member_tool_calls RENAME TO team_member_tool_calls_v16_keep;
             CREATE TABLE team_member_tool_calls (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                run_id TEXT NOT NULL REFERENCES team_member_runs(id),
                step_index INTEGER NOT NULL CHECK(step_index >= 1),
                provider_tool_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                arguments_raw TEXT NOT NULL,
                plan_hash TEXT,
                risk TEXT CHECK(risk IS NULL OR risk IN ('allow','ask','manual')),
                status TEXT NOT NULL CHECK(status IN
                    ('intent','prepared','started','result','unknown','interrupted','denied')),
                effect TEXT CHECK(effect IS NULL OR effect IN ('none','read','unknown')),
                result_json TEXT,
                format_error INTEGER NOT NULL DEFAULT 0 CHECK(format_error IN (0,1)),
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT,
                UNIQUE(run_id, step_index, id)
             );
             INSERT INTO team_member_tool_calls(
                id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
                arguments_raw,status,effect,created_at)
             SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
                arguments_raw,status,effect,created_at
             FROM team_member_tool_calls_v16_keep;
             DROP TABLE team_member_tool_calls_v16_keep;
             INSERT INTO team_member_tool_calls(
                id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
                arguments_raw,status,effect,created_at)
             VALUES ('{call_id}','{team_id}','{member_id}','{run_id}',1,'legacy','file.read',
                     '{{}}','unknown','unknown','2026-02-03T00:00:00Z');
             CREATE INDEX team_member_tool_calls_run
                ON team_member_tool_calls(team_id, run_id, step_index, created_at, id);
             CREATE INDEX team_member_tool_calls_member
                ON team_member_tool_calls(team_id, member_id, created_at, id);
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=12;",
            team_id = team.id,
            member_id = member.id,
            run_id = run.id
        ))
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let (count, counted): (i64, i64) = storage
        .db
        .query_row(
            "SELECT COUNT(*),COALESCE(SUM(counted),0) FROM team_member_tool_calls
             WHERE tool_name='file.read'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(counted, 1, "legacy rows default to counted=1");
    let columns: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('team_member_tool_calls')
             WHERE name='counted'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 1);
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
        .background_job_output(session, job, first, 32)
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
    let reopened = Storage::open(&data, &workspace_a).unwrap();
    assert_eq!(
        reopened.events(session, 0, 1000).unwrap().len(),
        events.len()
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
    let finished = committed(&mut storage, draft(session, "job.finished", legacy));
    let bytes = serde_json::to_vec(&finished).unwrap().len();
    assert!(bytes > 1_048_576 / 2 && bytes < 1_048_576);
    assert!(finished.payload["result"].get("scripts").is_some());
    drop(storage);

    let reopened = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        reopened.background_job(session, id).unwrap().status,
        "completed"
    );
    let events = reopened.events(session, 0, 1000).unwrap();
    assert_eq!(events.len(), 3);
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
