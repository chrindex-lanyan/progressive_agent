#![cfg(target_os = "linux")]
//! Team vertical-slice persistence and invariants without a provider:
//! task DAG/revision CAS, blackboard locks/CAS/TTL/history, messages, plan
//! separation, restart durability, and v4 -> v10 migration.
use progressive_agent::kb::{KbLimits, KbService};
use progressive_agent::plan::PlanItemInput;
use progressive_agent::storage::Storage;
use progressive_agent::team::*;
use progressive_agent::wire;
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;
use uuid::Uuid;
#[path = "support/team_board_measurement.rs"]
mod board_measurement;
#[path = "support/legacy_schema.rs"]
mod legacy_schema;

struct Fixture {
    _temp: tempfile::TempDir,
    data: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        Self {
            _temp: temp,
            data,
            workspace,
        }
    }

    fn open(&self) -> Storage {
        Storage::open(&self.data, &self.workspace).unwrap()
    }
}

fn session(storage: &mut Storage) -> Uuid {
    storage
        .create_session(Uuid::new_v4(), "team slice")
        .unwrap()
        .id
}

fn another_session(storage: &mut Storage) -> Uuid {
    session(storage)
}

fn task(id: Option<Uuid>, subject: &str) -> TaskSave {
    TaskSave {
        id,
        subject: subject.into(),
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
    }
}

#[test]
fn team_task_blackboard_plan_and_messages_are_durable_and_guarded() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let session = session(&mut storage);
    assert!(storage.team(session).unwrap().is_none());

    let alpha = storage
        .create_member(session, "alpha", None, "You are alpha.")
        .unwrap();
    let beta = storage.create_member(session, "beta", None, "").unwrap();
    let view = storage.team_view(session).unwrap();
    let team = view.team.clone().unwrap();
    assert_eq!(view.members.len(), 3);
    assert_eq!(view.leader.unwrap().id, team.leader_member_id);
    assert!(view.capabilities.single_turn);
    assert!(!view.capabilities.tools);
    assert_eq!(
        storage
            .create_member(session, "alpha", None, "")
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    let stopped = storage.stop_member(session, beta.id).unwrap();
    assert_eq!(stopped.status, "stopped");

    // Task board: dependencies are a DAG, revisions are CAS, scopes are hints.
    let mut one = task(None, "one");
    one.owner_member_id = Some(alpha.id);
    one.write_scopes = vec!["src/team.rs".into()];
    one.priority = Some(5);
    let one = storage.save_task(session, &one, None).unwrap();
    assert_eq!(one.revision, 0);
    let mut two = task(None, "two");
    two.blocked_by = vec![one.id];
    let two = storage.save_task(session, &two, None).unwrap();
    let mut three = task(None, "three");
    three.blocked_by = vec![two.id];
    let three = storage.save_task(session, &three, None).unwrap();
    assert_eq!(three.blocked_by, vec![two.id]);

    let mut cycle = task(Some(one.id), "one");
    cycle.blocked_by = vec![three.id];
    assert_eq!(
        storage
            .save_task(session, &cycle, Some(one.revision))
            .unwrap_err()
            .code,
        -32602
    );
    let mut update = task(Some(two.id), "two");
    update.blocked_by = vec![one.id];
    assert_eq!(
        storage.save_task(session, &update, None).unwrap_err().code,
        -32602
    );
    let stale = storage.save_task(session, &update, Some(999)).unwrap_err();
    assert_eq!(stale.code, wire::CONFLICT);
    assert_eq!(stale.data.unwrap()["current_revision"], 0);
    update.status = Some("in_progress".into());
    update.owner_member_id = Some(alpha.id);
    assert!(
        storage
            .tasks(session)
            .unwrap()
            .iter()
            .find(|task| task.id == one.id)
            .unwrap()
            .blocked_by
            .is_empty(),
        "a rejected cyclic update must not persist edges"
    );
    let updated = storage
        .save_task(session, &update, Some(two.revision))
        .unwrap();
    assert_eq!(updated.revision, 1);
    assert_eq!(updated.status, "in_progress");
    assert_eq!(storage.tasks(session).unwrap().len(), 3);
    let mut partial = task(Some(two.id), "two");
    partial.status = Some("completed".into());
    let partial = storage
        .save_task(session, &partial, Some(updated.revision))
        .unwrap();
    assert_eq!(partial.status, "completed");
    assert_eq!(partial.owner_member_id, Some(alpha.id));
    assert_eq!(partial.blocked_by, vec![one.id]);
    assert_eq!(partial.revision, 2);

    // Blackboard: exclusive write lock, token check, CAS, history, expiry.
    let lock = storage
        .acquire_board_lock(session, "decision", Some(alpha.id), Some(60_000))
        .unwrap();
    assert_eq!(lock.mode, "write");
    assert_eq!(
        storage
            .acquire_board_lock(session, "decision", Some(alpha.id), None)
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    assert_eq!(
        storage
            .put_board_entry(
                session,
                "decision",
                0,
                Some("first"),
                None,
                Uuid::new_v4(),
                Some(alpha.id)
            )
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    assert_eq!(
        storage
            .put_board_entry(
                session,
                "decision",
                0,
                Some("other owner"),
                None,
                lock.lock_token,
                Some(beta.id)
            )
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    let first = storage
        .put_board_entry(
            session,
            "decision",
            0,
            Some("first"),
            None,
            lock.lock_token,
            Some(alpha.id),
        )
        .unwrap();
    assert_eq!(first.revision, 1);
    let stale_entry = storage
        .put_board_entry(
            session,
            "decision",
            0,
            Some("stale"),
            None,
            lock.lock_token,
            Some(alpha.id),
        )
        .unwrap_err();
    assert_eq!(stale_entry.code, wire::CONFLICT);
    assert_eq!(stale_entry.data.unwrap()["current_revision"], 1);
    let second = storage
        .put_board_entry(
            session,
            "decision",
            1,
            Some("second"),
            None,
            lock.lock_token,
            Some(alpha.id),
        )
        .unwrap();
    assert_eq!(second.revision, 2);
    assert_eq!(storage.board_history(session, "decision").unwrap().len(), 2);
    assert_eq!(
        storage
            .release_board_lock(session, "decision", Uuid::new_v4())
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
    storage
        .release_board_lock(session, "decision", lock.lock_token)
        .unwrap();

    let short = storage
        .acquire_board_lock(session, "short", None, Some(1))
        .unwrap();
    sleep(Duration::from_millis(20));
    let relocked = storage
        .acquire_board_lock(session, "short", None, Some(60_000))
        .unwrap();
    assert_eq!(
        storage
            .put_board_entry(
                session,
                "short",
                0,
                Some("late"),
                None,
                short.lock_token,
                None
            )
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    storage
        .release_board_lock(session, "short", relocked.lock_token)
        .unwrap();

    let rel = storage
        .acquire_board_lock(session, "rel", None, None)
        .unwrap();
    storage
        .put_board_entry(
            session,
            "rel",
            0,
            None,
            Some("docs/design.md"),
            rel.lock_token,
            None,
        )
        .unwrap();
    assert_eq!(
        storage
            .put_board_entry(
                session,
                "rel",
                1,
                None,
                Some("/etc/passwd"),
                rel.lock_token,
                None
            )
            .unwrap_err()
            .code,
        -32602
    );
    storage
        .release_board_lock(session, "rel", rel.lock_token)
        .unwrap();
    assert_eq!(storage.board(session).unwrap().entries.len(), 2);

    // Messages persist sender/recipient/content/time/status.
    storage
        .send_message(session, None, Some(alpha.id), "leader to alpha")
        .unwrap();
    storage
        .send_message_with_operation(
            session,
            Some(alpha.id),
            Some(team.leader_member_id),
            "alpha to leader",
            Some(Uuid::new_v4()),
        )
        .unwrap();
    let messages = storage.messages(session, None, 100).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[1].role, "assistant");
    assert!(messages.iter().all(|message| message.status == "delivered"));

    // Personal plan is a separate table/store from team tasks.
    let task_revisions: Vec<(Uuid, u64)> = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .map(|task| (task.id, task.revision))
        .collect();
    let plan_a = Uuid::new_v4();
    let plan_b = Uuid::new_v4();
    let plan = storage
        .set_plan(
            session,
            None,
            &[
                PlanItemInput {
                    id: Some(plan_a),
                    title: "read".into(),
                    detail: String::new(),
                    status: None,
                    depends_on: Vec::new(),
                    revision: None,
                    blocked_reason: None,
                    waiting_for: None,
                    unblock_condition: None,
                },
                PlanItemInput {
                    id: Some(plan_b),
                    title: "write".into(),
                    detail: String::new(),
                    status: Some("in_progress".into()),
                    depends_on: vec![plan_a],
                    revision: None,
                    blocked_reason: None,
                    waiting_for: None,
                    unblock_condition: None,
                },
            ],
        )
        .unwrap();
    assert_eq!(plan.revision, 1);
    assert_eq!(plan.items.len(), 2);
    assert_eq!(plan.items[1].depends_on, vec![plan_a]);
    assert!(
        storage
            .tasks(session)
            .unwrap()
            .iter()
            .map(|task| (task.id, task.revision))
            .eq(task_revisions.iter().copied())
    );
    let plan = storage
        .set_plan(
            session,
            Some(1),
            &[
                PlanItemInput {
                    id: Some(plan_a),
                    title: "read done".into(),
                    detail: String::new(),
                    status: Some("done".into()),
                    depends_on: Vec::new(),
                    revision: None,
                    blocked_reason: None,
                    waiting_for: None,
                    unblock_condition: None,
                },
                PlanItemInput {
                    id: Some(plan_b),
                    title: "write".into(),
                    detail: String::new(),
                    status: Some("in_progress".into()),
                    depends_on: vec![plan_a],
                    revision: None,
                    blocked_reason: None,
                    waiting_for: None,
                    unblock_condition: None,
                },
            ],
        )
        .unwrap();
    assert_eq!(plan.revision, 2);
    assert_eq!(plan.items[0].revision, 2);
    assert_eq!(
        storage.set_plan(session, Some(1), &[]).unwrap_err().code,
        wire::CONFLICT
    );
    let x = Uuid::new_v4();
    let y = Uuid::new_v4();
    assert_eq!(
        storage
            .set_plan(
                session,
                Some(2),
                &[
                    PlanItemInput {
                        id: Some(x),
                        title: "x".into(),
                        detail: String::new(),
                        status: None,
                        depends_on: vec![y],
                        revision: None,
                        blocked_reason: None,
                        waiting_for: None,
                        unblock_condition: None,
                    },
                    PlanItemInput {
                        id: Some(y),
                        title: "y".into(),
                        detail: String::new(),
                        status: None,
                        depends_on: vec![x],
                        revision: None,
                        blocked_reason: None,
                        waiting_for: None,
                        unblock_condition: None,
                    },
                ],
            )
            .unwrap_err()
            .code,
        -32602
    );
    assert_eq!(
        storage.plan(session).unwrap().revision,
        2,
        "a rejected cyclic plan must not advance its revision"
    );

    // Restart: all business state survives; expired locks do not resurrect.
    let team_id = team.id;
    let leader_id = team.leader_member_id;
    let task_count = storage.tasks(session).unwrap().len();
    let entry_count = storage.board(session).unwrap().entries.len();
    let history = storage.board_history(session, "decision").unwrap().len();
    drop(storage);
    let storage = fixture.open();
    let restored_team = storage.team(session).unwrap().unwrap();
    assert_eq!(restored_team.id, team_id);
    assert_eq!(restored_team.leader_member_id, leader_id);
    assert_eq!(storage.members(session).unwrap().len(), 3);
    assert_eq!(storage.tasks(session).unwrap().len(), task_count);
    assert_eq!(storage.board(session).unwrap().entries.len(), entry_count);
    assert_eq!(
        storage.board_history(session, "decision").unwrap().len(),
        history
    );
    assert_eq!(storage.plan(session).unwrap().revision, 2);
    assert_eq!(storage.messages(session, None, 100).unwrap().len(), 2);
}

#[test]
fn member_run_records_context_and_completion() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let session = session(&mut storage);
    let alpha = storage
        .create_member(session, "alpha", None, "persona")
        .unwrap();
    let run = storage
        .start_member_run(session, alpha.id, None, "hello")
        .unwrap();
    assert_eq!(run.status, "running");
    assert_eq!(
        storage
            .start_member_run(session, alpha.id, None, "duplicate")
            .unwrap_err()
            .code,
        wire::CONFLICT,
        "one member cannot have two running turns"
    );
    assert_eq!(
        storage
            .messages(session, Some(alpha.id), 100)
            .unwrap()
            .len(),
        1
    );
    let finished = storage
        .finish_member_run(session, run.id, alpha.id, "reply", "stop", None)
        .unwrap();
    assert_eq!(finished.status, "completed");
    assert_eq!(finished.output.as_deref(), Some("reply"));
    let messages = storage.messages(session, Some(alpha.id), 100).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[0].status, "delivered");
    assert_eq!(messages[1].role, "assistant");
    assert_eq!(messages[1].content, "reply");
    assert_eq!(storage.member_runs(session, alpha.id).unwrap().len(), 1);
}

#[test]
fn v4_database_migrates_to_v10_and_keeps_sessions() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let session = session(&mut storage);
    let operation = Uuid::new_v4();
    let input = storage
        .enqueue_input(session, operation, "from v4")
        .unwrap();
    drop(storage);
    let db = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    legacy_schema::demote_schema_to(&db, 4,
        "DROP TABLE session_team_modes;
         DROP TRIGGER IF EXISTS session_history_grants_session_retired;
         DROP TRIGGER IF EXISTS session_history_grants_workspace_retired;
         DROP TABLE IF EXISTS session_history_grants;
         DROP TABLE team_member_runs; DROP TABLE tasknode_reminder_occurrences; DROP TABLE tasknode_wakes;
         DROP TABLE plan_items; DROP TABLE session_plans;
         DROP TABLE board_locks; DROP TABLE board_history; DROP TABLE board_entries;
         DROP TABLE IF EXISTS team_task_claims;
         DROP TABLE team_task_dependencies; DROP TABLE team_tasks; DROP TABLE team_messages;
         DROP TABLE team_members; DROP TABLE teams; DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision;
         DROP TABLE input_documents; DROP TABLE automation_runs; DROP TABLE automations;
         -- Rebuild the input table with the v4 constraints and without later columns or indexes.
         ALTER TABLE inputs RENAME TO inputs_latest;
         CREATE TABLE inputs (
             id TEXT PRIMARY KEY NOT NULL,
             session_id TEXT NOT NULL REFERENCES sessions(id),
             operation_id TEXT UNIQUE NOT NULL, content TEXT NOT NULL,
             created_at TEXT NOT NULL, consumed_by TEXT,
             origin TEXT NOT NULL DEFAULT 'user'
                 CHECK(origin IN ('user','operator_verification'))
         );
         INSERT INTO inputs(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
            SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin
            FROM inputs_latest;
         DROP TABLE inputs_latest;
         CREATE INDEX inputs_session ON inputs(session_id, created_at, id);
         PRAGMA user_version=4;",
    )
    .unwrap();
    drop(db);
    let mut storage = fixture.open();
    assert_eq!(
        storage.schema_version(),
        progressive_agent::storage::DATABASE_SCHEMA_VERSION
    );
    assert_eq!(
        storage.session_metadata(session).unwrap().lifecycle,
        progressive_agent::journal::SessionLifecycle::Active
    );
    let inputs = storage.list_inputs(session).unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].id, input.id);
    assert_eq!(inputs[0].operation_id, operation);
    assert_eq!(inputs[0].content, "from v4");
    assert!(inputs[0].images.is_empty());
    assert!(inputs[0].documents.is_empty());
    let db = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let violations: u32 = db
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    assert!(storage.team(session).unwrap().is_none());
    let member = storage
        .create_member(session, "after-migration", None, "")
        .unwrap();
    let task = storage
        .save_task(session, &task(None, "after-migration"), None)
        .unwrap();
    assert_eq!(member.status, "active");
    assert_eq!(task.status, "pending");
}

#[test]
fn queue_claim_honours_priority_dependencies_owner_and_member_state() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let session = session(&mut storage);
    let alpha = storage.create_member(session, "alpha", None, "").unwrap();
    let beta = storage.create_member(session, "beta", None, "").unwrap();

    let mut low = task(None, "low");
    low.priority = Some(-1);
    let low = storage.save_task(session, &low, None).unwrap();
    let mut high = task(None, "high");
    high.priority = Some(10);
    let high = storage.save_task(session, &high, None).unwrap();
    let mut assigned = task(None, "lead assigned");
    assigned.priority = Some(100);
    assigned.owner_member_id = Some(beta.id);
    let assigned = storage.save_task(session, &assigned, None).unwrap();

    let claimed = storage.claim_next_task(session, alpha.id).unwrap().unwrap();
    assert_eq!(claimed.id, high.id);
    assert_eq!(claimed.owner_member_id, Some(alpha.id));
    assert_eq!(claimed.status, "in_progress");
    assert_eq!(claimed.revision, high.revision + 1);
    let mut manual_second = task(None, "manual second active");
    manual_second.status = Some("in_progress".into());
    manual_second.owner_member_id = Some(alpha.id);
    assert_eq!(
        storage
            .save_task(session, &manual_second, None)
            .unwrap_err()
            .code,
        wire::CONFLICT,
        "direct task writes cannot bypass the one-active-task invariant"
    );
    let stale = storage
        .claim_task(session, beta.id, high.id, high.revision)
        .unwrap_err();
    assert_eq!(stale.code, wire::CONFLICT);
    assert_eq!(stale.data.unwrap()["current_revision"], high.revision + 1);
    let claimed_low = storage.claim_next_task(session, beta.id).unwrap().unwrap();
    assert_eq!(claimed_low.id, low.id);
    let stored_assigned = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == assigned.id)
        .unwrap();
    assert_eq!(stored_assigned.status, "pending");
    assert_eq!(stored_assigned.owner_member_id, Some(beta.id));
    assert_eq!(
        storage.claim_next_task(session, alpha.id).unwrap_err().code,
        wire::CONFLICT,
        "one worker cannot hold two in-progress tasks"
    );
    let observer = storage
        .create_member(session, "observer", None, "")
        .unwrap();
    assert!(
        storage
            .claim_next_task(session, observer.id)
            .unwrap()
            .is_none()
    );

    let dependent_session = another_session(&mut storage);
    let worker = storage
        .create_member(dependent_session, "worker", None, "")
        .unwrap();
    let first = storage
        .save_task(dependent_session, &task(None, "first"), None)
        .unwrap();
    let mut second = task(None, "second");
    second.blocked_by = vec![first.id];
    let second = storage.save_task(dependent_session, &second, None).unwrap();
    let claimed_first = storage
        .claim_next_task(dependent_session, worker.id)
        .unwrap()
        .unwrap();
    assert_eq!(claimed_first.id, first.id);
    let mut complete = task(Some(first.id), "first");
    complete.status = Some("completed".into());
    storage
        .save_task(dependent_session, &complete, Some(claimed_first.revision))
        .unwrap();
    let claimed_second = storage
        .claim_next_task(dependent_session, worker.id)
        .unwrap()
        .unwrap();
    assert_eq!(claimed_second.id, second.id);
    let mut invalid_release = task(Some(second.id), "second");
    invalid_release.clear_owner = true;
    assert_eq!(
        storage
            .save_task(
                dependent_session,
                &invalid_release,
                Some(claimed_second.revision),
            )
            .unwrap_err()
            .code,
        -32602,
        "clear_owner without explicit pending would strand the task"
    );
    let mut release = task(Some(second.id), "second");
    release.status = Some("pending".into());
    release.clear_owner = true;
    release.clear_blocked_by = true;
    let rejected_release = storage
        .save_task(dependent_session, &release, Some(claimed_second.revision))
        .unwrap_err();
    assert_eq!(
        rejected_release.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert!(
        rejected_release.data.as_ref().unwrap()["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "status_not_blocked")
    );
    let mut park = task(Some(second.id), "second");
    park.status = Some("blocked".into());
    park.clear_owner = true;
    park.clear_blocked_by = true;
    let parked_denied = storage
        .save_task(dependent_session, &park, Some(claimed_second.revision))
        .unwrap_err();
    assert_eq!(
        parked_denied.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert!(
        parked_denied.data.as_ref().unwrap()["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "status_not_blocked"),
        "in_progress may not be parked as blocked"
    );
    let relief = storage
        .create_member(dependent_session, "relief", None, "")
        .unwrap();
    let relief_task = storage
        .save_task(dependent_session, &task(None, "relief task"), None)
        .unwrap();
    let reclaimed = storage
        .claim_next_task(dependent_session, relief.id)
        .unwrap()
        .unwrap();
    assert_eq!(reclaimed.id, relief_task.id);
    assert_eq!(reclaimed.owner_member_id, Some(relief.id));

    let guarded_session = another_session(&mut storage);
    let active = storage
        .create_member(guarded_session, "active", None, "")
        .unwrap();
    let stopped = storage
        .create_member(guarded_session, "stopped", None, "")
        .unwrap();
    let stopped = storage.stop_member(guarded_session, stopped.id).unwrap();
    let guarded_task = storage
        .save_task(guarded_session, &task(None, "guarded"), None)
        .unwrap();
    let leader = storage
        .team(guarded_session)
        .unwrap()
        .unwrap()
        .leader_member_id;
    for member in [leader, stopped.id] {
        assert_eq!(
            storage
                .claim_task(guarded_session, member, guarded_task.id, 0)
                .unwrap_err()
                .code,
            wire::CONFLICT
        );
    }
    storage
        .start_member_run(guarded_session, active.id, None, "busy")
        .unwrap();
    assert_eq!(
        storage
            .claim_task(guarded_session, active.id, guarded_task.id, 0)
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    let stored = storage
        .tasks(guarded_session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == guarded_task.id)
        .unwrap();
    assert_eq!(stored.status, "pending");
    assert_eq!(stored.owner_member_id, None);
    assert_eq!(stored.revision, 0);
}

#[test]
fn concurrent_queue_stealing_has_exactly_one_winner() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let session = session(&mut storage);
    let members: Vec<Uuid> = (0..8)
        .map(|index| {
            storage
                .create_member(session, &format!("worker-{index}"), None, "")
                .unwrap()
                .id
        })
        .collect();
    let queued = storage
        .save_task(session, &task(None, "only one"), None)
        .unwrap();
    let storage = std::sync::Arc::new(std::sync::Mutex::new(storage));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(members.len()));
    let mut threads = Vec::new();
    for member in members {
        let storage = storage.clone();
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            storage
                .lock()
                .unwrap()
                .claim_next_task(session, member)
                .unwrap()
                .is_some()
        }));
    }
    let winners = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .filter(|won| *won)
        .count();
    assert_eq!(winners, 1);
    let storage = storage.lock().unwrap();
    let stored = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == queued.id)
        .unwrap();
    assert_eq!(stored.status, "in_progress");
    assert!(stored.owner_member_id.is_some());
    assert_eq!(stored.revision, 1);
}

#[test]
fn message_list_returns_latest_page_in_chronological_order() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let session = session(&mut storage);
    let alpha = storage.create_member(session, "alpha", None, "").unwrap();
    for index in 0..101 {
        storage
            .send_message(session, None, Some(alpha.id), &format!("message-{index}"))
            .unwrap();
    }
    let page = storage.messages(session, Some(alpha.id), 100).unwrap();
    assert_eq!(page.len(), 100);
    assert_eq!(page.first().unwrap().content, "message-1");
    assert_eq!(page.last().unwrap().content, "message-100");
    assert!(
        storage
            .messages(session, Some(alpha.id), 1000)
            .unwrap()
            .iter()
            .any(|message| message.content == "message-0")
    );
}

#[test]
fn kb_proposal_pending_survives_v8_reopen_and_only_then_applies() {
    let fixture = Fixture::new();
    let workspace = fixture.workspace.clone();
    let data = fixture.data.clone();
    let storage = Arc::new(Mutex::new(fixture.open()));
    let service = KbService::new(
        storage.clone(),
        &workspace,
        KbLimits::default(),
        vec![data.clone()],
    )
    .unwrap();
    let category = service
        .handle(
            "kb.category.create",
            json!({"scope":"workspace","name":"persisted proposal root"}),
            "operator",
        )
        .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let item = service
        .handle(
            "kb.item.create",
            json!({
                "scope":"workspace","category_id":category,"title":"before reopen",
                "body":"body","process":"p","structure":"s","relation_summary":"r",
                "status":"active"
            }),
            "operator",
        )
        .unwrap();
    let item_id = item["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let revision = item["item"]["revision"].as_u64().unwrap();
    let proposal = service
        .handle(
            "kb.proposal.create",
            json!({
                "scope":"workspace","target_item_id":item_id,"base_revision":revision,
                "candidate":{"title":"after reopen"},"reason":"durable review"
            }),
            "operator",
        )
        .unwrap();
    assert_eq!(proposal["proposal"]["scope"], "workspace");
    assert_eq!(proposal["proposal"]["status"], "pending_review");
    let proposal_id = proposal["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    drop(service);
    drop(storage);

    let storage = Arc::new(Mutex::new(fixture.open()));
    let service = KbService::new(storage, &workspace, KbLimits::default(), vec![data]).unwrap();
    let pending = service
        .handle(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal_id}),
            "operator",
        )
        .unwrap();
    assert_eq!(pending["proposal"]["scope"], "workspace");
    assert_eq!(pending["proposal"]["status"], "pending_review");
    let active_before = service
        .handle(
            "kb.item.get",
            json!({"scope":"workspace","id":item_id}),
            "operator",
        )
        .unwrap();
    assert_eq!(active_before["item"]["title"], "before reopen");
    let approved = service
        .handle(
            "kb.proposal.approve",
            json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
            "operator",
        )
        .unwrap();
    assert_eq!(approved["proposal"]["scope"], "workspace");
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["item"]["title"], "after reopen");
    assert_eq!(approved["item"]["status"], "active");
}

#[test]
fn team_mode_is_session_local_durable_and_does_not_change_legacy_members() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let root = session(&mut storage);
    let other = session(&mut storage);
    assert!(!storage.team_view(root).unwrap().enabled);
    assert!(storage.team(root).unwrap().is_none());
    assert_eq!(
        storage
            .create_member_from_main(root, "blocked", "")
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
    let old = storage.create_member(root, "legacy", None, "").unwrap();
    assert!(storage.set_team_mode(root, true).unwrap());
    assert!(!storage.team_view(other).unwrap().enabled);
    drop(storage);

    let mut storage = fixture.open();
    assert!(storage.team_view(root).unwrap().enabled);
    let created = storage
        .create_member_from_main(root, "reviewer", "")
        .unwrap();
    assert!(!storage.set_team_mode(root, false).unwrap());
    let view = storage.team_view(root).unwrap();
    assert!(!view.enabled);
    assert!(view.members.iter().any(|member| member.id == old.id));
    assert!(view.members.iter().any(|member| member.id == created.id));
    assert!(storage.team(other).unwrap().is_none());
    assert_eq!(
        storage
            .create_member_from_main(root, "revoked", "")
            .unwrap_err()
            .code,
        wire::CONFLICT
    );
}

#[test]
fn member_message_arriving_after_history_snapshot_survives_run_start_and_reopen() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let root = session(&mut storage);
    let alpha = storage.create_member(root, "alpha", None, "").unwrap();
    let beta = storage.create_member(root, "beta", None, "").unwrap();
    let leader = storage.team(root).unwrap().unwrap().leader_member_id;
    assert!(storage.member_history(root, alpha.id).unwrap().is_empty());

    // Reproduce the gap: the coordinator has read history but has not yet
    // inserted the run input. A run-rowid cursor would miss this message.
    let first = storage
        .send_message(root, Some(leader), Some(alpha.id), "in the gap")
        .unwrap();
    assert!(storage.member_history(root, alpha.id).unwrap().is_empty());
    let run_id = Uuid::new_v4();
    storage
        .start_member_run_with_id(root, run_id, alpha.id, None, "manual", None, None)
        .unwrap();
    let second = storage
        .send_message(root, None, Some(alpha.id), "while running")
        .unwrap();
    assert_eq!(
        storage
            .send_message(root, Some(alpha.id), Some(beta.id), "peer")
            .unwrap_err()
            .code,
        -32602
    );
    assert_eq!(
        storage
            .member_step_deliveries(root, beta.id, run_id)
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
    for n in 2..6 {
        storage
            .send_message(root, Some(leader), Some(alpha.id), &format!("pending {n}"))
            .unwrap();
    }
    drop(storage);

    let mut storage = fixture.open();
    let offered = storage
        .member_step_deliveries(root, alpha.id, run_id)
        .unwrap();
    assert_eq!(offered.len(), MAX_INBOX_MESSAGES_PER_STEP);
    assert_eq!(offered[0], first);
    assert_eq!(offered[1], second);
    assert!(
        offered
            .iter()
            .all(|message| message.role == "user" && message.status == "delivered")
    );
    assert!(
        storage
            .messages(root, Some(beta.id), 20)
            .unwrap()
            .is_empty()
    );
    assert_eq!(storage.message_receipt(first.id).unwrap(), (None, None));
    storage.stop_member(root, alpha.id).unwrap();
    assert!(
        storage
            .member_step_deliveries(root, alpha.id, run_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        storage
            .member_wait_result(root, MemberWaitTarget::Message(first.id))
            .unwrap()["status"],
        "stopped"
    );
    let fresh = storage
        .send_message(root, Some(leader), Some(alpha.id), "wake after stop")
        .unwrap();
    assert_eq!(
        storage
            .pending_member_delivery(root, &Default::default())
            .unwrap()
            .unwrap()
            .1,
        fresh.id
    );
    let foreign = session(&mut storage);
    storage.ensure_team(foreign).unwrap();
    assert_eq!(
        storage
            .member_wait_result(foreign, MemberWaitTarget::Message(fresh.id))
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
}

#[test]
fn legacy_peer_messages_are_preserved_but_never_replayed_as_the_recipient() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let root = session(&mut storage);
    let alpha = storage.create_member(root, "alpha", None, "").unwrap();
    let beta = storage.create_member(root, "beta", None, "").unwrap();
    let team = storage.team(root).unwrap().unwrap();
    let db = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    for (sender, content) in [
        (alpha.id, "not beta's answer"),
        (team.leader_member_id, "leader input"),
    ] {
        db.execute(
            "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
             VALUES (?1,?2,?3,?4,?3,'assistant',?5,'delivered','2026-08-10T18:00:00Z')",
            rusqlite::params![Uuid::new_v4().to_string(),team.id.to_string(),beta.id.to_string(),sender.to_string(),content],
        ).unwrap();
    }
    assert_eq!(storage.messages(root, Some(beta.id), 20).unwrap().len(), 2);
    let history = storage.member_history(root, beta.id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].content, "leader input");
    assert_eq!(history[0].role, "user");
}
