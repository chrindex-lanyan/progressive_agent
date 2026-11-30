use super::*;
use crate::workspace_gate::WorkspaceGate;
use std::ffi::{c_int, c_void};
use std::sync::Arc;

fn source() -> (tempfile::TempDir, Storage, Uuid) {
    let (root, mut store, _, category) = setup(KbLimits::default());
    let item = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "Admission source",
                "Preserved source",
                KbItemStatus::Active,
            ),
            "operator",
            &KbLimits::default(),
            None,
        )
        .unwrap();
    (
        root,
        store,
        serde_json::from_value(item["item"]["id"].clone()).unwrap(),
    )
}

fn plan(store: &mut Storage) -> KbResult<Value> {
    store.kb_merge_plan(
        KbScope::Workspace,
        KbScope::Global,
        None,
        None,
        None,
        "operator",
        &KbLimits::default(),
        None,
    )
}
fn job_id(plan: &Value) -> Uuid {
    serde_json::from_value(plan["job"]["id"].clone()).unwrap()
}
fn start(store: &mut Storage, plan: &Value) -> KbResult<Value> {
    store.kb_merge_apply_start(
        KbScope::Workspace,
        job_id(plan),
        plan["plan_digest"].as_str().unwrap(),
        "operator",
        &KbLimits::default(),
    )
}
fn step(store: &mut Storage, plan: &Value) -> Value {
    store
        .kb_merge_apply_step(
            KbScope::Workspace,
            job_id(plan),
            "operator",
            &KbLimits::default(),
        )
        .unwrap()
}
fn finish(store: &mut Storage, plan: &Value) -> Value {
    let mut result = start(store, plan).unwrap();
    for _ in 0..8 {
        if result["job"]["status"] != "applying" {
            return result;
        }
        result = step(store, plan);
    }
    panic!("fixture merge did not finish");
}
fn target_count(store: &Storage) -> u64 {
    let scope = store.kb_scope_id(KbScope::Global).unwrap();
    store
        .db
        .query_row(
            "SELECT count(*) FROM kb_items WHERE scope_id=?1",
            [scope.to_string()],
            |r| r.get(0),
        )
        .unwrap()
}
fn code(error: &RpcError) -> &str {
    error.data.as_ref().unwrap()["code"].as_str().unwrap()
}

#[test]
fn merge_admission_plan_rejects_unpersisted_execution_and_releases_failed_maintenance() {
    let (_root, mut store, _) = source();
    let gate = store.workspace_gate();
    let lease = gate.execute().unwrap();
    let denied = plan(&mut store).unwrap_err();
    assert_eq!(code(&denied), "kb_merge_source_busy");
    assert_eq!(
        denied.data.as_ref().unwrap()["busy"]["admission_busy"],
        true
    );
    assert_eq!(store.kb_merge_list(KbScope::Workspace).unwrap()["total"], 0);
    drop(lease);
    let denied = store
        .kb_merge_plan(
            KbScope::Workspace,
            KbScope::Global,
            Some(vec![Uuid::new_v4()]),
            None,
            None,
            "operator",
            &KbLimits::default(),
            None,
        )
        .unwrap_err();
    assert_eq!(code(&denied), "kb_merge_item_not_active");
    assert!(gate.execute().is_ok(), "failed plan left admission closed");
    assert_eq!(plan(&mut store).unwrap()["job"]["status"], "planned");
    assert!(
        gate.execute().is_ok(),
        "review wait must not hold maintenance"
    );
}

#[test]
fn merge_admission_apply_start_preserves_plan_and_terminal_replay_while_busy() {
    let (_root, mut store, _) = source();
    let planned = plan(&mut store).unwrap();
    let gate = store.workspace_gate();
    let lease = gate.execute().unwrap();
    assert_eq!(
        code(&start(&mut store, &planned).unwrap_err()),
        "kb_merge_source_busy"
    );
    assert_eq!(target_count(&store), 0);
    assert_eq!(
        store
            .kb_merge_get(KbScope::Workspace, job_id(&planned))
            .unwrap()["job"]["status"],
        "planned"
    );
    drop(lease);
    let completed = finish(&mut store, &planned);
    assert_eq!(completed["job"]["status"], "completed");
    assert_eq!(target_count(&store), 1);
    let _lease = gate.execute().unwrap();
    assert_eq!(start(&mut store, &planned).unwrap(), completed);
    assert_eq!(target_count(&store), 1);
}

#[test]
fn merge_admission_step_marks_partial_before_target_write_and_can_resume() {
    let (_root, mut store, _) = source();
    let planned = plan(&mut store).unwrap();
    start(&mut store, &planned).unwrap();
    let gate = store.workspace_gate();
    let lease = gate.execute().unwrap();
    let paused = step(&mut store, &planned);
    assert_eq!(paused["job"]["status"], "partial");
    assert_eq!(paused["job"]["error"]["code"], "kb_merge_source_busy");
    assert_eq!(paused["job"]["counts"]["applied"], 0);
    assert_eq!(paused["job"]["counts"]["pending"], 1);
    assert_eq!(target_count(&store), 0);
    drop(lease);
    assert_eq!(finish(&mut store, &planned)["job"]["status"], "completed");
    assert_eq!(target_count(&store), 1);
}

#[test]
fn merge_admission_between_units_preserves_applied_target_and_resumes_once() {
    let (_root, mut store, first) = source();
    let category = store
        .kb_get_item(KbScope::Workspace, first, false)
        .unwrap()
        .summary
        .category_id;
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "Second source",
                "second preserved body",
                KbItemStatus::Active,
            ),
            "operator",
            &KbLimits::default(),
            None,
        )
        .unwrap();
    let planned = plan(&mut store).unwrap();
    start(&mut store, &planned).unwrap();
    assert_eq!(step(&mut store, &planned)["job"]["counts"]["applied"], 1);
    let gate = store.workspace_gate();
    let lease = gate.execute().unwrap();
    let paused = step(&mut store, &planned);
    assert_eq!(paused["job"]["status"], "partial");
    assert_eq!(paused["job"]["counts"]["applied"], 1);
    assert_eq!(paused["job"]["counts"]["pending"], 1);
    assert_eq!(target_count(&store), 1);
    drop(lease);
    let completed = finish(&mut store, &planned);
    assert_eq!(completed["job"]["status"], "completed");
    assert_eq!(completed["job"]["counts"]["applied"], 2);
    assert_eq!(target_count(&store), 2);
    assert_eq!(finish(&mut store, &planned), completed);
    assert_eq!(target_count(&store), 2);
}

fn durable_activity(store: &mut Storage, kind: &str) {
    let session = store
        .create_session(Uuid::new_v4(), "Independent source work")
        .unwrap()
        .id;
    if kind == "active_jobs" {
        let id = Uuid::new_v4();
        store
            .create_background_job(id, session, json!({"call_id":id,"name":"job.start"}))
            .unwrap();
    } else {
        let model = crate::journal::ModelSelection {
            provider_id: "fixture".into(),
            model_id: "fixture".into(),
        };
        let member = store
            .create_member(session, "source reader", Some(&model), "inspect")
            .unwrap();
        if kind == "active_dispatches" {
            let task: crate::team::TaskSave = serde_json::from_value(json!({
                "subject":"Pending source dispatch","assignment_mode":"auto"
            }))
            .unwrap();
            store.save_task(session, &task, None).unwrap();
            let candidate = store
                .auto_dispatch_candidate(session, None)
                .unwrap()
                .unwrap();
            assert!(
                store
                    .dispatch_auto_task(
                        session,
                        Uuid::new_v4(),
                        Uuid::new_v4(),
                        "fixture",
                        candidate.task.id,
                        member.id,
                        candidate.task.revision,
                        &candidate.selection,
                        &candidate.input
                    )
                    .unwrap()
                    .is_some()
            );
            return;
        }
        store
            .start_member_run_with_id(
                session,
                Uuid::new_v4(),
                member.id,
                Some(&model),
                "read",
                None,
                None,
            )
            .unwrap();
    }
}

#[test]
fn merge_admission_counts_durable_members_and_jobs_at_each_write_boundary() {
    for kind in ["active_members", "active_jobs", "active_dispatches"] {
        for phase in ["plan", "start", "step"] {
            let (_root, mut store, _) = source();
            let planned = (phase != "plan").then(|| plan(&mut store).unwrap());
            if phase == "step" {
                start(&mut store, planned.as_ref().unwrap()).unwrap();
            }
            durable_activity(&mut store, kind);
            let preview = store
                .kb_merge_preview(KbScope::Workspace, None, None, &KbLimits::default())
                .unwrap();
            assert_eq!(preview["busy"][kind], 1, "{kind}/{phase}");
            assert_eq!(preview["busy"]["busy"], true);
            match phase {
                "plan" => assert_eq!(code(&plan(&mut store).unwrap_err()), "kb_merge_source_busy"),
                "start" => assert_eq!(
                    code(&start(&mut store, planned.as_ref().unwrap()).unwrap_err()),
                    "kb_merge_source_busy"
                ),
                _ => {
                    let paused = step(&mut store, planned.as_ref().unwrap());
                    assert_eq!(paused["job"]["status"], "partial");
                    assert_eq!(paused["job"]["error"]["code"], "kb_merge_source_busy");
                }
            }
            assert_eq!(target_count(&store), 0, "{kind}/{phase}");
        }
    }
}

#[test]
fn merge_admission_saved_plan_replays_without_reacquiring_maintenance() {
    let (_root, mut store, _) = source();
    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.merge.plan",
        digest: "a".repeat(64),
    };
    let planned = store
        .kb_merge_plan(
            KbScope::Workspace,
            KbScope::Global,
            None,
            None,
            None,
            "operator",
            &KbLimits::default(),
            Some(&operation),
        )
        .unwrap();
    let gate = store.workspace_gate();
    let _lease = gate.execute().unwrap();
    let replay = store
        .kb_merge_plan(
            KbScope::Workspace,
            KbScope::Global,
            None,
            None,
            None,
            "operator",
            &KbLimits::default(),
            Some(&operation),
        )
        .unwrap();
    assert_eq!(replay, planned);
    assert_eq!(store.kb_merge_list(KbScope::Workspace).unwrap()["total"], 1);
    assert_eq!(target_count(&store), 0);
}

#[test]
fn merge_admission_other_workspace_activity_does_not_block_or_get_settled() {
    let (root, store, _) = source();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    let other = root.path().join("other-workspace");
    fs::create_dir(&other).unwrap();
    drop(store);
    let mut foreign = Storage::open(&data, &other).unwrap();
    let foreign_id = foreign.workspace_id;
    for kind in ["active_members", "active_jobs", "active_dispatches"] {
        durable_activity(&mut foreign, kind);
    }
    let before = merge_source_busy(&foreign.db, foreign_id).unwrap();
    for field in ["active_members", "active_jobs", "active_dispatches"] {
        assert!(before[field].as_u64().unwrap() > 0);
    }
    drop(foreign);
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert_ne!(store.workspace_id, foreign_id);
    let preview = store
        .kb_merge_preview(KbScope::Workspace, None, None, &KbLimits::default())
        .unwrap();
    assert_eq!(preview["busy"]["busy"], false);
    let planned = plan(&mut store).unwrap();
    assert_eq!(finish(&mut store, &planned)["job"]["status"], "completed");
    assert_eq!(merge_source_busy(&store.db, foreign_id).unwrap(), before);
}

struct CommitAdmission {
    gate: Arc<WorkspaceGate>,
    commits: usize,
    admitted: usize,
}
unsafe extern "C" fn attempt_during_commit(context: *mut c_void) -> c_int {
    // The test owns the boxed context until it explicitly unregisters the hook.
    let state = unsafe { &mut *context.cast::<CommitAdmission>() };
    state.commits += 1;
    state.admitted += usize::from(state.gate.execute().is_ok());
    state.admitted += usize::from(state.gate.observe().is_ok());
    0
}

#[test]
fn merge_admission_is_held_through_actual_sqlite_commit_and_released_afterward() {
    let (_root, mut store, source_id) = source();
    let source_before = serde_json::to_value(
        store
            .kb_get_item(KbScope::Workspace, source_id, false)
            .unwrap(),
    )
    .unwrap();
    let mut state = Box::new(CommitAdmission {
        gate: store.workspace_gate(),
        commits: 0,
        admitted: 0,
    });
    unsafe {
        rusqlite::ffi::sqlite3_commit_hook(
            store.db.handle(),
            Some(attempt_during_commit),
            (&mut *state as *mut CommitAdmission).cast(),
        );
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let planned = plan(&mut store);
        let completed = planned.as_ref().ok().map(|p| finish(&mut store, p));
        (planned, completed)
    }));
    unsafe {
        rusqlite::ffi::sqlite3_commit_hook(store.db.handle(), None, std::ptr::null_mut());
    }
    let (planned, completed) = outcome.expect("merge fixture panicked; commit hook removed");
    assert_eq!(planned.unwrap()["job"]["status"], "planned");
    assert_eq!(completed.unwrap()["job"]["status"], "completed");
    assert!(
        state.commits >= 4,
        "plan, start, item and finalization must commit"
    );
    assert_eq!(
        state.admitted, 0,
        "source execution/observation admitted before merge commit"
    );
    assert!(state.gate.execute().is_ok());
    assert_eq!(
        serde_json::to_value(
            store
                .kb_get_item(KbScope::Workspace, source_id, false)
                .unwrap()
        )
        .unwrap(),
        source_before
    );
}
