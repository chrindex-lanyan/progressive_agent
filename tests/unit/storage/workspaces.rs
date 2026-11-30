use super::*;
use crate::kb::{KbLimits, KbScope};
use crate::storage::legacy_schema;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "preserved")
        .unwrap()
        .id;
    storage.kb_ensure_scope(KbScope::Workspace).unwrap();
    storage.kb_ensure_scope(KbScope::Global).unwrap();
    (root, data, workspace, storage, session)
}
fn args(storage: &Storage) -> WorkspaceActionArgs {
    WorkspaceActionArgs {
        workspace_id: storage.workspace_id,
        operation_id: Uuid::new_v4(),
        expected_revision: storage.workspace_info().unwrap()["revision"]
            .as_u64()
            .unwrap(),
        confirm: true,
    }
}
fn apply(storage: &mut Storage, args: WorkspaceActionArgs, archived: bool) -> Value {
    let result = storage
        .change_workspace(args, archived, "operator")
        .unwrap();
    if let Some(guard) = result.guard {
        guard.finish().unwrap();
    }
    result.response
}
fn set(storage: &mut Storage, archived: bool) -> Value {
    let action = args(storage);
    apply(storage, action, archived)
}

#[test]
fn workspace_lifecycle_retains_history_assets_kb_and_requires_explicit_resume() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let id = storage.workspace_id;
    let asset = storage.put_asset(b"preserved bytes").unwrap();
    assert!(matches!(
        storage.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"action":"workspace_fixture","asset":asset})
        }),
        AppendOutcome::Committed(_)
    ));
    storage
        .set_control(session, ControlFlag::BudgetExhausted, true)
        .unwrap();
    storage
        .set_control(session, ControlFlag::NeedsReview, true)
        .unwrap();
    storage
        .enqueue_input(session, Uuid::new_v4(), "retained queued input")
        .unwrap();
    let category = storage
        .kb_create_category(
            KbScope::Workspace,
            None,
            "Original",
            "operator",
            &KbLimits::default(),
            None,
        )
        .unwrap();
    fs::write(workspace.join("keep.txt"), b"project file").unwrap();
    let journal = fs::read(storage.journal_path(session)).unwrap();
    let archived = set(&mut storage, true);
    assert_eq!(archived["workspace"]["lifecycle"], "archived");
    assert_eq!(
        storage.workspace_list(Some("active")).unwrap()["workspaces"],
        json!([])
    );
    assert_eq!(
        storage.workspace_list(Some("archived")).unwrap()["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(storage.create_session(Uuid::new_v4(), "denied").is_err());
    assert!(
        storage
            .enqueue_input(session, Uuid::new_v4(), "denied")
            .is_err()
    );
    assert!(storage.create_run(session, Uuid::new_v4()).is_err());
    assert!(
        storage
            .kb_create_category(
                KbScope::Workspace,
                None,
                "Denied",
                "operator",
                &KbLimits::default(),
                None
            )
            .is_err()
    );
    assert!(
        storage
            .kb_restore_scope(KbScope::Workspace, "operator", None)
            .is_err()
    );
    assert!(
        storage
            .kb_summary(KbScope::Workspace, &KbLimits::default())
            .unwrap()
            .archived
    );
    assert_eq!(
        storage.kb_list_categories(KbScope::Workspace).unwrap()[0]
            .id
            .to_string(),
        category["category"]["id"].as_str().unwrap()
    );
    assert_eq!(
        storage.session_metadata(session).unwrap().lifecycle,
        SessionLifecycle::Active
    );
    let controls = storage.controls(session).unwrap();
    assert!(controls.user_stopped && controls.budget_exhausted && controls.needs_review);
    let bundle = crate::bundle::build_export(
        &storage,
        session,
        Default::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.workspace_id, id);
    assert!(!storage.workspace_gate.is_active());
    set(&mut storage, false);
    assert!(storage.workspace_gate.is_active());
    assert!(storage.controls(session).unwrap().user_stopped);
    assert_eq!(storage.pending_inputs(session).unwrap().len(), 1);
    assert_eq!(fs::read(storage.journal_path(session)).unwrap(), journal);
    assert_eq!(storage.read_asset(&asset).unwrap(), b"preserved bytes");
    assert_eq!(
        fs::read(workspace.join("keep.txt")).unwrap(),
        b"project file"
    );
    assert!(
        !storage
            .kb_summary(KbScope::Workspace, &KbLimits::default())
            .unwrap()
            .archived
    );
}

#[test]
fn workspace_lifecycle_leases_exclude_transition_and_pending_transition_excludes_new_owners() {
    let (_root, _data, _workspace, mut storage, _) = fixture();
    for observation in [false, true] {
        let lease = if observation {
            storage.workspace_gate.observe()
        } else {
            storage.workspace_gate.execute()
        }
        .unwrap();
        let action = args(&storage);
        assert_eq!(
            storage
                .change_workspace(action, true, "operator")
                .err()
                .unwrap()
                .code,
            crate::wire::BUSY
        );
        assert!(storage.workspace_gate.is_active());
        drop(lease);
    }
    let changing = storage.workspace_gate.begin_change().unwrap();
    assert!(storage.workspace_gate.execute().is_err());
    assert!(storage.workspace_gate.observe().is_err());
    drop(changing);
    assert!(storage.workspace_gate.execute().is_ok());
    set(&mut storage, true);
    assert!(storage.workspace_gate.execute().is_err());
    assert!(storage.workspace_gate.observe().is_ok());
}

#[test]
fn workspace_lifecycle_refuses_durable_main_member_and_job_activity() {
    for kind in ["main", "member", "job"] {
        let (_root, _data, _workspace, mut storage, session) = fixture();
        match kind {
            "main" => {
                storage.create_run(session, Uuid::new_v4()).unwrap();
            }
            "job" => {
                let id = Uuid::new_v4();
                storage
                    .create_background_job(id, session, json!({"call_id":id,"name":"job.start"}))
                    .unwrap();
            }
            _ => {
                let model = ModelSelection {
                    provider_id: "fixture".into(),
                    model_id: "fixture".into(),
                };
                let member = storage
                    .create_member(session, "reader", Some(&model), "inspect")
                    .unwrap();
                storage
                    .start_member_tool_run_with_id(
                        session,
                        Uuid::new_v4(),
                        member.id,
                        Some(&model),
                        "read",
                        None,
                        None,
                        &serde_json::to_value(
                            crate::runtime::RuntimeSettings::default().unattended_limits(),
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
        }
        let action = args(&storage);
        let error = storage
            .change_workspace(action, true, "operator")
            .err()
            .unwrap();
        assert_eq!(error.code, crate::wire::BUSY, "{kind}: {error:?}");
        assert_eq!(storage.workspace_info().unwrap()["lifecycle"], "active");
        assert!(!storage.controls(session).unwrap().user_stopped);
    }
}

#[test]
fn workspace_lifecycle_requires_explicit_pending_merge_resolution() {
    let (_root, _data, _workspace, mut storage, session) = fixture();
    let source = storage.kb_scope_id(KbScope::Workspace).unwrap();
    let target = storage.kb_scope_id(KbScope::Global).unwrap();
    let id = Uuid::new_v4();
    // A planned durable record is sufficient to block archival; no worker or
    // fabricated execution is needed to exercise this pending-plan boundary.
    storage.db.execute("INSERT INTO kb_merge_jobs(id,source_scope_id,target_scope_id,status,plan_digest,source_digest,target_digest,selection_json,summary_json,created_by,created_at,updated_at) VALUES(?1,?2,?3,'planned',?4,?4,?4,'{}','{}','operator','now','now')",params![id.to_string(),source.to_string(),target.to_string(),"0".repeat(64)]).unwrap();
    let action = args(&storage);
    assert_eq!(
        storage
            .change_workspace(action, true, "operator")
            .err()
            .unwrap()
            .code,
        crate::wire::BUSY
    );
    assert!(!storage.controls(session).unwrap().user_stopped);
    storage
        .db
        .execute(
            "UPDATE kb_merge_jobs SET status='cancelled' WHERE id=?1",
            [id.to_string()],
        )
        .unwrap();
    set(&mut storage, true);
}

#[test]
fn workspace_lifecycle_revision_identity_and_operation_receipts_do_not_repeat_effects() {
    let (_root, _data, _workspace, mut storage, _) = fixture();
    let original = args(&storage);
    let first = apply(&mut storage, original.clone(), true);
    set(&mut storage, false);
    assert_eq!(apply(&mut storage, original.clone(), true), first);
    assert_eq!(storage.workspace_info().unwrap()["lifecycle"], "active");
    assert!(
        storage
            .change_workspace(original.clone(), false, "operator")
            .is_err()
    );
    assert!(
        storage
            .change_workspace(original.clone(), true, "different actor")
            .is_err()
    );
    assert!(
        storage
            .create_session(original.operation_id, "collision")
            .is_err()
    );
    let mut stale = args(&storage);
    stale.expected_revision = 1;
    assert!(storage.change_workspace(stale, true, "operator").is_err());
    for id in [Uuid::nil(), Uuid::new_v4()] {
        let mut foreign = args(&storage);
        foreign.workspace_id = id;
        assert_eq!(
            storage
                .change_workspace(foreign, true, "operator")
                .err()
                .unwrap()
                .code,
            NOT_FOUND
        );
    }
    let mut unconfirmed = args(&storage);
    unconfirmed.confirm = false;
    assert!(
        storage
            .change_workspace(unconfirmed, true, "operator")
            .is_err()
    );
    assert_eq!(storage.workspace_info().unwrap()["revision"], 3);
}

#[test]
fn workspace_lifecycle_failed_transaction_rolls_back_controls_and_state() {
    let (_root, data, workspace, mut storage, session) = fixture();
    storage.db.execute_batch("CREATE TRIGGER refuse_archive BEFORE UPDATE OF lifecycle ON workspaces BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    let action = args(&storage);
    assert!(storage.change_workspace(action, true, "operator").is_err());
    assert!(storage.is_poisoned());
    assert_eq!(
        storage
            .db
            .query_row("SELECT lifecycle FROM workspaces", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "active"
    );
    assert_eq!(
        storage
            .db
            .query_row("SELECT count(*) FROM workspace_actions", [], |r| r
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(!storage.controls(session).unwrap().user_stopped);
    assert!(storage.workspace_gate.is_active());
}

#[test]
fn workspace_lifecycle_missing_or_replaced_root_requires_rebind_or_restart() {
    let (root, data, workspace, mut storage, _) = fixture();
    set(&mut storage, true);
    let original = root.path().join("original");
    fs::rename(&workspace, &original).unwrap();
    let action = args(&storage);
    assert!(storage.change_workspace(action, false, "operator").is_err());
    fs::create_dir(&workspace).unwrap();
    let action = args(&storage);
    assert!(storage.change_workspace(action, false, "operator").is_err());
    assert_eq!(storage.workspace_info().unwrap()["lifecycle"], "archived");
    assert!(storage.workspace_gate.observe().is_ok());
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    set(&mut storage, false);
    assert!(storage.workspace_gate.is_active());
}

#[test]
fn workspace_lifecycle_postcommit_publication_failure_stays_closed_until_restart() {
    let (_root, data, workspace, mut storage, session) = fixture();
    set(&mut storage, true);
    let action = args(&storage);
    let interrupted = storage
        .change_workspace(action.clone(), false, "operator")
        .unwrap();
    drop(interrupted);
    assert!(!storage.workspace_gate.is_active());
    assert!(storage.workspace_gate.observe().is_err());
    assert!(
        storage
            .change_workspace(action.clone(), false, "operator")
            .is_err()
    );
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.workspace_gate.is_active());
    assert!(storage.controls(session).unwrap().user_stopped);
    assert_eq!(
        apply(&mut storage, action, false)["workspace"]["lifecycle"],
        "active"
    );
}

#[test]
fn workspace_lifecycle_restore_preserves_an_independently_archived_kb_scope() {
    let (_root, _data, _workspace, mut storage, _) = fixture();
    storage
        .kb_archive_scope(KbScope::Workspace, "operator", None)
        .unwrap();
    set(&mut storage, true);
    set(&mut storage, false);
    assert!(
        storage
            .kb_summary(KbScope::Workspace, &KbLimits::default())
            .unwrap()
            .archived
    );
    storage
        .kb_restore_scope(KbScope::Workspace, "operator", None)
        .unwrap();
    assert!(
        !storage
            .kb_summary(KbScope::Workspace, &KbLimits::default())
            .unwrap()
            .archived
    );
}

#[test]
fn workspace_lifecycle_schema20_maintenance_and_migration_preserve_identity() {
    let (_root, data, workspace, storage, session) = fixture();
    let identity = storage.workspace_id;
    legacy_schema::demote_schema_to(&storage.db, 20, "DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=20;").unwrap();
    drop(storage);
    let inventory = super::super::workspace_relocation::run(&data, None, None).unwrap();
    assert_eq!(inventory["database_schema_version"], 20);
    let plan = super::super::retention::run(&data, None).unwrap();
    assert_eq!(plan["database_schema_version"], 20);
    // Exercise an actual old-schema relocation, not only its inventory path.
    let relocated = workspace.with_file_name("relocated-schema20");
    std::fs::rename(&workspace, &relocated).unwrap();
    let plan =
        super::super::workspace_relocation::run(&data, Some((identity, &relocated)), None).unwrap();
    let digest = plan["plan_id"].as_str().unwrap();
    super::super::workspace_relocation::run(&data, Some((identity, &relocated)), Some(digest))
        .unwrap();
    let storage = Storage::open(&data, &relocated).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert_eq!(storage.workspace_id, identity);
    assert_eq!(storage.get_session(session).unwrap().id, session);
    assert_eq!(storage.workspace_info().unwrap()["revision"], 1);
    assert!(storage.workspace_gate.is_active());
}

#[test]
fn workspace_lifecycle_restored_team_queue_requires_explicit_resume_at_selection_and_commit() {
    let (_root, data, workspace, mut storage, session) = fixture();
    let selection = ModelSelection {
        provider_id: "fixture".into(),
        model_id: "fixture".into(),
    };
    let member = storage
        .create_member(session, "worker", Some(&selection), "")
        .unwrap();
    let task: crate::team::TaskSave =
        serde_json::from_value(json!({"subject":"retained queued work","assignment_mode":"auto"}))
            .unwrap();
    storage.save_task(session, &task, None).unwrap();
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    set(&mut storage, true);
    assert!(storage.auto_dispatch_candidate(session, None).is_err());
    set(&mut storage, false);
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none()
    );
    let run_id = Uuid::new_v4();
    let dispatch_id = Uuid::new_v4();
    let dispatch = |storage: &mut Storage| {
        storage.dispatch_auto_task(
            session,
            run_id,
            dispatch_id,
            "fixture",
            candidate.task.id,
            member.id,
            candidate.task.revision,
            &candidate.selection,
            &candidate.input,
        )
    };
    // A candidate prepared before archive cannot pass the commit-time check.
    assert!(dispatch(&mut storage).unwrap().is_none());
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_none()
    );
    storage
        .set_control(session, ControlFlag::UserStopped, false)
        .unwrap();
    assert!(
        storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .is_some()
    );
    assert!(dispatch(&mut storage).unwrap().is_some());
}

#[test]
fn workspace_lifecycle_large_inventory_is_bounded_and_never_partially_archived() {
    let (_root, _data, _workspace, mut storage, _) = fixture();
    storage
        .db
        .execute(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<10001)
        INSERT INTO sessions(id,workspace_id,title,status,created_at,updated_at)
        SELECT printf('00000000-0000-4000-8000-%012x',x),?1,'inventory','idle',?2,?2 FROM n",
            params![storage.workspace_id.to_string(), now_timestamp()],
        )
        .unwrap();
    let request = args(&storage);
    assert!(
        storage
            .change_workspace(request, true, "operator")
            .err()
            .unwrap()
            .message
            .contains("inventory")
    );
    assert_eq!(storage.workspace_info().unwrap()["lifecycle"], "active");
    assert!(storage.workspace_gate.is_active());
    assert_eq!(
        storage
            .db
            .query_row("SELECT count(*) FROM workspace_actions", [], |row| row
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
}
