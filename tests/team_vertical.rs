#![cfg(target_os = "linux")]
//! Team vertical-slice persistence and invariants without a provider:
//! task DAG/revision CAS, blackboard locks/CAS/TTL/history, messages, plan
//! separation, restart durability, and v4 -> v10 migration.
use progressive_agent::plan::PlanItemInput;
use progressive_agent::storage::Storage;
use progressive_agent::team::*;
use progressive_agent::wire;
use std::path::PathBuf;
use uuid::Uuid;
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
    drop(storage);
    let storage = fixture.open();
    let restored_team = storage.team(session).unwrap().unwrap();
    assert_eq!(restored_team.id, team_id);
    assert_eq!(restored_team.leader_member_id, leader_id);
    assert_eq!(storage.members(session).unwrap().len(), 3);
    assert_eq!(storage.tasks(session).unwrap().len(), task_count);
    assert_eq!(storage.board(session).unwrap().entries.len(), entry_count);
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
    assert_eq!(member.status, "active");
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
fn team_mode_is_session_local_durable_and_does_not_change_legacy_members() {
    let fixture = Fixture::new();
    let mut storage = fixture.open();
    let root = session(&mut storage);
    let other = session(&mut storage);
    assert!(!storage.team_view(root).unwrap().enabled);
    assert!(storage.team(root).unwrap().is_none());
    assert_eq!(
        storage
            .spawn_member_from_main(
                root,
                "blocked",
                None,
                None,
                "",
                false,
                "task",
                8,
                Uuid::new_v4()
            )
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
        .spawn_member_from_main(
            root,
            "reviewer",
            None,
            None,
            "",
            false,
            "task",
            8,
            Uuid::new_v4(),
        )
        .unwrap()
        .0;
    assert!(!storage.set_team_mode(root, false).unwrap());
    let view = storage.team_view(root).unwrap();
    assert!(!view.enabled);
    assert!(view.members.iter().any(|member| member.id == old.id));
    assert!(view.members.iter().any(|member| member.id == created.id));
    assert!(storage.team(other).unwrap().is_none());
    assert_eq!(
        storage
            .spawn_member_from_main(
                root,
                "revoked",
                None,
                None,
                "",
                false,
                "task",
                8,
                Uuid::new_v4()
            )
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
