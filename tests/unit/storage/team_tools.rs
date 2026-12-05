use super::legacy_schema;
use super::*;
use crate::team::*;
use serde_json::json;
use std::collections::BTreeSet;
use std::time::Duration;
use tempfile::TempDir;

fn tool_limits() -> Value {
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

fn selection() -> ModelSelection {
    ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    }
}

fn fixture() -> (TempDir, Storage, Uuid, TeamMember) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "team tool storage")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    let member = storage
        .create_member(session, "alpha", Some(&selection()), "alpha")
        .unwrap();
    (root, storage, session, member)
}

fn start_tool(storage: &mut Storage, session: Uuid, member_id: Uuid) -> MemberRun {
    start_tool_with_limits(storage, session, member_id, &tool_limits())
}

fn start_tool_with_limits(
    storage: &mut Storage,
    session: Uuid,
    member_id: Uuid,
    limits: &Value,
) -> MemberRun {
    storage
        .start_member_tool_run_with_id(
            session,
            Uuid::new_v4(),
            member_id,
            Some(&selection()),
            "do work",
            None,
            None,
            limits,
        )
        .unwrap()
}

#[test]
fn captured_team_limits_reject_approval_configuration() {
    let (_temp, mut storage, session, member) = fixture();
    for (field, value) in [
        ("ai_approval", json!(true)),
        ("auto_approve", json!(false)),
        ("approval_model", Value::Null),
    ] {
        let mut limits = tool_limits();
        limits[field] = value;
        let error = storage
            .start_member_tool_run_with_id(
                session,
                Uuid::new_v4(),
                member.id,
                Some(&selection()),
                "do work",
                None,
                None,
                &limits,
            )
            .unwrap_err();
        assert_eq!(error.code, -32602);
    }
    assert!(start_tool(&mut storage, session, member.id).tools);
}

fn start_auto_tool(storage: &mut Storage, session: Uuid, member_id: Uuid) -> MemberRun {
    let mut create = task(None, "automatic tool notice", Some(true));
    create.assignment_mode = Some(ASSIGNMENT_MODE_AUTO.into());
    storage.save_task(session, &create, None).unwrap();
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    storage
        .dispatch_auto_task_with_limits(
            session,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "auto-notice-tool",
            candidate.task.id,
            member_id,
            candidate.task.revision,
            &candidate.selection,
            &candidate.input,
            &tool_limits(),
        )
        .unwrap()
        .unwrap()
}

fn record_tool_response(
    storage: &mut Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
    response: &Value,
) {
    record_tool_response_with_epoch(storage, session, run_id, member_id, response, None);
}

fn record_tool_response_with_epoch(
    storage: &mut Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
    response: &Value,
    process_epoch: Option<&str>,
) {
    storage
        .prepare_member_step(
            session,
            run_id,
            member_id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            process_epoch,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run_id,
            member_id,
            1,
            Some(response),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
}

fn run_progress(tools_used: u64) -> MemberRunProgress {
    MemberRunProgress {
        steps_used: 1,
        requests_used: 1,
        tools_used,
        active_ms: 1,
    }
}

fn tool_limits_with_max_tool_calls(max_tool_calls: u32) -> Value {
    let mut limits = tool_limits();
    limits["max_tool_calls"] = json!(max_tool_calls);
    limits
}

fn task(id: Option<Uuid>, subject: &str, tools: Option<bool>) -> TaskSave {
    TaskSave {
        id,
        subject: subject.into(),
        description: String::new(),
        status: None,
        assignment_mode: None,
        tools,
        owner_member_id: None,
        clear_owner: false,
        blocked_by: Vec::new(),
        clear_blocked_by: false,
        write_scopes: Vec::new(),
        priority: None,
        revision: None,
    }
}

#[test]
fn tool_loop_is_durable_content_free_and_replayable() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    assert!(run.tools);
    let request =
        json!({"model":"mock","messages":[{"role":"user","content":"do work"}],"tools":[]});
    let step = storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &request,
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    assert_eq!(step.step_index, 1);
    assert_eq!(step.request_sha256.len(), 64);
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            Some(&json!({"role":"assistant","content":null,"tool_calls":[{"id":"call-1"}]})),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    let call_id = Uuid::new_v4();
    let intent = storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "call-1",
            "file.read",
            r#"{"path":"note.txt"}"#,
            None,
        )
        .unwrap();
    assert_eq!(intent.status, "intent");
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, call_id, "plan-1", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, call_id, None)
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run.id,
            member.id,
            1,
            call_id,
            &json!({"content":"secret-tool-output"}),
            "read",
            false,
            None,
        )
        .unwrap();
    let request2 =
        json!({"model":"mock","messages":[{"role":"user","content":"do work"}],"tools":[]});
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            2,
            &request2,
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            2,
            Some(&json!({"role":"assistant","content":"done"})),
            Some("stop"),
            Some(&json!({"total_tokens": 3})),
            None,
        )
        .unwrap();
    let progress = MemberRunProgress {
        steps_used: 2,
        requests_used: 2,
        tools_used: 1,
        active_ms: 42,
    };
    let finalized = storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "done",
            "stop",
            Some(&json!({"total_tokens": 3})),
            &progress,
        )
        .unwrap();
    assert_eq!(finalized.run.steps_used, 2);
    assert_eq!(finalized.run.requests_used, 2);
    assert_eq!(finalized.run.tools_used, 1);
    assert_eq!(finalized.run.active_ms, 42);

    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(replay.ok, "{:?}", replay.issues);
    assert_eq!(replay.steps, 2);
    assert_eq!(replay.tool_calls, 1);
    let steps = storage.member_steps(session, run.id, member.id).unwrap();
    let step_json = serde_json::to_string(&steps).unwrap();
    assert!(!step_json.contains("request_json"));
    assert!(!step_json.contains("secret-tool-output"));
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    let call_json = serde_json::to_string(&calls).unwrap();
    assert!(!call_json.contains("arguments_raw"));
    assert!(!call_json.contains("secret-tool-output"));
    let activity = storage.team_activity(session).unwrap();
    assert_eq!(activity.recent_tools.len(), 1);
    let activity_json = serde_json::to_string(&activity).unwrap();
    assert!(!activity_json.contains("secret-tool-output"));
    assert!(!activity_json.contains("arguments_raw"));
}

#[test]
fn provider_error_is_step_evidence_not_a_finalizer() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let step = storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            None,
            None,
            None,
            Some(&MemberStepError {
                kind: "provider_error".into(),
                code: "http_500".into(),
                http_status: Some(500),
            }),
        )
        .unwrap();
    assert_eq!(step.error_kind.as_deref(), Some("provider_error"));
    assert_eq!(step.error_code.as_deref(), Some("http_500"));
    assert_eq!(step.http_status, Some(500));
    assert_eq!(
        storage
            .run_by_id(session, run.id, member.id)
            .unwrap()
            .unwrap()
            .status,
        "running"
    );
    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(!replay.ok);
}

#[test]
fn denied_and_late_result_rules_are_closed() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let denied_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            denied_id,
            "call-deny",
            "file.write",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, denied_id, "plan-a", "allow", "none", None,
        )
        .unwrap();
    assert!(
        storage
            .record_member_tool_prepared(
                session, run.id, member.id, 1, denied_id, "plan-b", "allow", "none", None,
            )
            .is_err()
    );
    let denied = storage
        .record_member_tool_denied(
            session,
            run.id,
            member.id,
            1,
            denied_id,
            &json!({"code":"member_tool_unsupported"}),
            "none",
            false,
            None,
        )
        .unwrap();
    assert_eq!(denied.status, "denied");
    assert_eq!(
        storage
            .record_member_tool_result(
                session,
                run.id,
                member.id,
                1,
                denied_id,
                &json!({"late": true}),
                "none",
                false,
                None,
            )
            .unwrap()
            .status,
        "denied"
    );

    storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "denied done",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 1,
                active_ms: 1,
            },
        )
        .unwrap();
    let terminal_denied = storage
        .record_member_tool_denied(
            session,
            run.id,
            member.id,
            1,
            denied_id,
            &json!({"code":"already-denied"}),
            "none",
            false,
            None,
        )
        .unwrap();
    assert_eq!(terminal_denied.status, "denied");
    let late_run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            late_run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let late_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            late_run.id,
            member.id,
            1,
            late_id,
            "call-late",
            "file.list",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            late_run.id,
            member.id,
            1,
            late_id,
            "plan-late",
            "allow",
            "read",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, late_run.id, member.id, 1, late_id, None)
        .unwrap();
    assert!(
        storage
            .record_member_tool_denied(
                session,
                late_run.id,
                member.id,
                1,
                late_id,
                &json!({"code":"too-late"}),
                "none",
                false,
                None,
            )
            .is_err()
    );
    assert!(
        storage
            .complete_member_run(session, late_run.id, member.id, "should fail", "stop", None,)
            .is_err()
    );
    let before = storage.completion_list(session, 10).unwrap().len();
    storage
        .fail_member_run_progress(
            session,
            late_run.id,
            member.id,
            "cancelled",
            "stopped",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 1,
                active_ms: 1,
            },
        )
        .unwrap();
    let after = storage.completion_list(session, 10).unwrap().len();
    assert_eq!(before + 1, after);
    let late = storage
        .record_member_tool_result(
            session,
            late_run.id,
            member.id,
            1,
            late_id,
            &json!({"late": true}),
            "unknown",
            false,
            None,
        )
        .unwrap();
    assert_eq!(late.status, "result");
    assert_eq!(
        storage
            .run_by_id(session, late_run.id, member.id)
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), after);
    assert!(
        storage
            .record_member_tool_denied(
                session,
                late_run.id,
                member.id,
                1,
                Uuid::new_v4(),
                &json!({"code":"late"}),
                "none",
                false,
                None,
            )
            .is_err()
    );
}

#[test]
fn replay_rejects_unsettled_tools_and_request_tampering() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock","messages":[]}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            Some(&json!({"role":"assistant","content":"done"})),
            Some("stop"),
            None,
            None,
        )
        .unwrap();
    let call_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "call-pending",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, call_id, "p", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, call_id, None)
        .unwrap();
    storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "done",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 1,
                active_ms: 1,
            },
        )
        .unwrap();
    assert_eq!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()[0]
            .status,
        "unknown"
    );
    storage
        .db
        .execute(
            "UPDATE team_member_tool_calls SET status='started' WHERE id=?1",
            [call_id.to_string()],
        )
        .unwrap();
    let report = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(!report.ok);
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("not settled"))
    );

    storage
        .db
        .execute(
            "UPDATE team_member_steps SET request_json='{}' WHERE run_id=?1",
            [run.id.to_string()],
        )
        .unwrap();
    let report = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(!report.ok);
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("hash mismatch"))
    );
}

#[test]
fn recovery_settles_open_tools_idempotently() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    for (index, id) in ids.iter().enumerate() {
        storage
            .record_member_tool_intent(
                session,
                run.id,
                member.id,
                1,
                *id,
                &format!("call-{index}"),
                "file.read",
                "{}",
                None,
            )
            .unwrap();
    }
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, ids[1], "p1", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, ids[2], "p2", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, ids[2], None)
        .unwrap();
    let first = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(first.orphaned_runs, 1);
    assert_eq!(first.interrupted_tools, 2);
    assert_eq!(first.unknown_tools, 1);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.status == "interrupted")
            .count(),
        2
    );
    assert_eq!(
        calls.iter().filter(|call| call.status == "unknown").count(),
        1
    );
    for call in &calls {
        match call.status.as_str() {
            "interrupted" => assert_eq!(call.effect.as_deref(), Some("none")),
            "unknown" => assert_eq!(call.effect.as_deref(), Some("unknown")),
            _ => {}
        }
    }
    let second = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(second.interrupted_tools, 0);
    assert_eq!(second.unknown_tools, 0);
}

#[test]
fn task_tools_opt_in_and_auto_dispatch_requires_limits() {
    let (_root, mut storage, session, member) = fixture();
    let mut create = task(None, "with tools", Some(true));
    create.assignment_mode = Some(ASSIGNMENT_MODE_AUTO.into());
    let created = storage.save_task(session, &create, None).unwrap();
    assert!(created.tools);
    let preserved = storage
        .save_task(
            session,
            &task(Some(created.id), "with tools", None),
            Some(created.revision),
        )
        .unwrap();
    assert!(preserved.tools);
    let candidate = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    assert!(candidate.tools);
    let task_id = candidate.task.id;
    let revision = candidate.task.revision;
    assert!(
        storage
            .dispatch_auto_task(
                session,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "test-epoch",
                task_id,
                member.id,
                revision,
                &candidate.selection,
                &candidate.input,
            )
            .is_err()
    );
    let run = storage
        .dispatch_auto_task_with_limits(
            session,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "test-epoch",
            task_id,
            member.id,
            revision,
            &candidate.selection,
            &candidate.input,
            &tool_limits(),
        )
        .unwrap()
        .unwrap();
    assert!(run.tools);
    assert!(
        storage
            .prepare_member_step(
                session,
                run.id,
                member.id,
                1,
                &json!({"model":"mock"}),
                &selection(),
                &json!([]),
                Some("wrong-epoch"),
            )
            .is_err()
    );
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            Some("test-epoch"),
        )
        .unwrap();
    let call_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "call-auto",
            "file.read",
            "{}",
            Some("test-epoch"),
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "p",
            "allow",
            "read",
            Some("test-epoch"),
        )
        .unwrap();
    assert!(
        storage
            .record_member_tool_started(
                session,
                run.id,
                member.id,
                1,
                call_id,
                Some("wrong-epoch"),
            )
            .is_err()
    );
    storage
        .record_member_tool_started(session, run.id, member.id, 1, call_id, Some("test-epoch"))
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run.id,
            member.id,
            1,
            call_id,
            &json!({"content":"ok"}),
            "read",
            false,
            Some("test-epoch"),
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            Some(&json!({"role":"assistant","content":"done"})),
            Some("stop"),
            None,
            None,
        )
        .unwrap();
    storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "done",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 1,
                active_ms: 1,
            },
        )
        .unwrap();
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|stored| stored.id == task_id)
        .unwrap();
    assert_eq!(task.status, "completed");
    assert_eq!(task.owner_member_id, None);
}

#[test]
fn tool_step_and_progress_fail_closed_without_limits() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_member_runs SET limits_json=NULL WHERE id=?1",
            [run.id.to_string()],
        )
        .unwrap();
    let error = storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap_err();
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "member_tools_limits_unavailable"
    );
    assert!(
        storage
            .complete_member_run_progress(
                session,
                run.id,
                member.id,
                "no",
                "stop",
                None,
                &MemberRunProgress::default(),
            )
            .is_err()
    );
}

#[test]
fn candidate_excluding_skips_only_the_tool_unsupported_head() {
    let (_root, mut storage, session, _member) = fixture();
    let mut first = task(None, "first", Some(true));
    first.assignment_mode = Some(ASSIGNMENT_MODE_AUTO.into());
    first.priority = Some(10);
    let mut second = task(None, "second", Some(false));
    second.assignment_mode = Some(ASSIGNMENT_MODE_AUTO.into());
    second.priority = Some(0);
    let first = storage.save_task(session, &first, None).unwrap();
    let second = storage.save_task(session, &second, None).unwrap();
    let head = storage
        .auto_dispatch_candidate(session, None)
        .unwrap()
        .unwrap();
    assert_eq!(head.task.id, first.id);
    let excluded: BTreeSet<Uuid> = [first.id].into_iter().collect();
    let next = storage
        .auto_dispatch_candidate_excluding(session, None, &excluded)
        .unwrap()
        .unwrap();
    assert_eq!(next.task.id, second.id);
    assert!(!next.tools);
    let stored_first = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|task| task.id == first.id)
        .unwrap();
    assert_eq!(stored_first.status, "pending");
    assert_eq!(stored_first.owner_member_id, None);
    assert_eq!(stored_first.revision, first.revision);
}

#[test]
fn v11_reopen_adds_v12_defaults_without_fabricating_rows() {
    let (_root, mut storage, session, member) = fixture();
    let task = storage
        .save_task(session, &task(None, "legacy", None), None)
        .unwrap();
    assert!(!task.tools);
    let run = storage
        .start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member.id,
            Some(&selection()),
            "legacy run",
            None,
            None,
        )
        .unwrap();
    assert!(!run.tools);
    legacy_schema::demote_schema_to(&storage.db, 11,
            "DROP TABLE team_member_tool_calls;
             DROP TABLE team_member_steps;
             ALTER TABLE team_member_runs DROP COLUMN tools;
             ALTER TABLE team_member_runs DROP COLUMN steps_used;
             ALTER TABLE team_member_runs DROP COLUMN requests_used;
             ALTER TABLE team_member_runs DROP COLUMN tools_used;
             ALTER TABLE team_member_runs DROP COLUMN active_ms;
             ALTER TABLE team_member_runs DROP COLUMN limits_json;
             ALTER TABLE team_tasks DROP COLUMN tools;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=11;",
        )
        .unwrap();
    drop(storage);
    let storage =
        Storage::open(&_root.path().join("data"), &_root.path().join("workspace")).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task.id)
        .unwrap();
    assert!(!task.tools);
    let run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert!(!run.tools);
    assert_eq!(run.steps_used, 0);
    assert_eq!(run.requests_used, 0);
    assert_eq!(run.tools_used, 0);
    assert_eq!(run.active_ms, 0);
    let limits: Option<String> = storage
        .db
        .query_row(
            "SELECT limits_json FROM team_member_runs WHERE id=?1",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(limits.is_none());
    assert!(
        storage
            .member_steps(session, run.id, member.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()
            .is_empty()
    );
    let (column, default): (String, Option<String>) = storage
        .db
        .query_row(
            "SELECT name,dflt_value FROM pragma_table_info('team_member_tool_calls')
             WHERE name='counted'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(column, "counted");
    assert_eq!(default.as_deref(), Some("1"));
}

#[test]
fn budget_rejection_is_durable_without_counting_or_overwriting_the_first_call() {
    let (_root, mut storage, session, member) = fixture();
    let limits = tool_limits_with_max_tool_calls(1);
    let run = start_tool_with_limits(&mut storage, session, member.id, &limits);
    let request = json!({"model":"mock","messages":[{"role":"user","content":"do work"}]});
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &request,
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            Some(&json!({"role":"assistant","content":null,"tool_calls":[{"id":"first"},{"id":"second"}]})),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    let first = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            first,
            "first",
            "file.list",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run.id,
            member.id,
            1,
            first,
            "plan-first",
            "allow",
            "none",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, first, None)
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run.id,
            member.id,
            1,
            first,
            &json!({"status":"completed","result":{"files":[]}}),
            "none",
            false,
            None,
        )
        .unwrap();

    let second = Uuid::new_v4();
    let rejected = storage
        .record_member_tool_budget_rejection(
            session,
            run.id,
            member.id,
            1,
            second,
            "second",
            "file.read",
            r#"{"path":"note.txt"}"#,
            &json!({"code":"member_tool_budget","not_executed":true}),
            true,
            None,
        )
        .unwrap();
    assert_eq!(rejected.id, second);
    assert_eq!(rejected.status, "interrupted");
    assert_eq!(rejected.effect.as_deref(), Some("none"));
    assert!(rejected.started_at.is_none());
    assert!(rejected.finished_at.is_some());
    let run_after = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(run_after.tools_used, 1, "a rejected call is not counted");
    let (counted, status, effect, result, started, finished): (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = storage
        .db
        .query_row(
            "SELECT counted,status,effect,result_json,started_at,finished_at
             FROM team_member_tool_calls WHERE id=?1",
            [second.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(counted, 0);
    assert_eq!(status, "interrupted");
    assert_eq!(effect.as_deref(), Some("none"));
    assert!(result.as_deref().unwrap().contains("member_tool_budget"));
    assert!(started.is_none());
    assert!(finished.is_some());

    let same = storage
        .record_member_tool_budget_rejection(
            session,
            run.id,
            member.id,
            1,
            second,
            "second",
            "file.read",
            r#"{"path":"note.txt"}"#,
            &json!({"code":"member_tool_budget","not_executed":true}),
            true,
            None,
        )
        .unwrap();
    assert_eq!(same.id, second);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls.len(), 2, "same-identity rejection is idempotent");
    assert_eq!(calls[0].status, "result");
    assert_eq!(calls[1].status, "interrupted");

    let progress = MemberRunProgress {
        steps_used: 1,
        requests_used: 1,
        tools_used: 1,
        active_ms: 5,
    };
    let finalized = storage
        .complete_member_run_progress(session, run.id, member.id, "done", "stop", None, &progress)
        .unwrap();
    assert_eq!(finalized.run.tools_used, 1);
    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(replay.ok, "{:?}", replay.issues);
    assert_eq!(replay.steps, 1);
    assert_eq!(
        replay.tool_calls, 2,
        "all budget evidence remains visible to replay"
    );
}

#[test]
fn budget_rejection_is_rejected_before_the_budget_is_exhausted() {
    let (_root, mut storage, session, member) = fixture();
    let limits = tool_limits_with_max_tool_calls(1);
    let run = start_tool_with_limits(&mut storage, session, member.id, &limits);
    let request = json!({"model":"mock","messages":[{"role":"user","content":"do work"}]});
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &request,
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let premature = storage
        .record_member_tool_budget_rejection(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "premature",
            "file.read",
            r#"{"path":"note.txt"}"#,
            &json!({"code":"member_tool_budget"}),
            true,
            None,
        )
        .unwrap_err();
    assert_eq!(premature.code, crate::wire::CONFLICT);
    assert!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn budget_rejection_survives_a_progress_failure_finalizer() {
    let (_root, mut storage, session, member) = fixture();
    let limits = tool_limits_with_max_tool_calls(1);
    let run = start_tool_with_limits(&mut storage, session, member.id, &limits);
    let request = json!({"model":"mock","messages":[{"role":"user","content":"do work"}]});
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &request,
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            Some(&json!({"role":"assistant","content":null,"tool_calls":[{"id":"first"},{"id":"second"}]})),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    let first = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            first,
            "first",
            "file.list",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run.id,
            member.id,
            1,
            first,
            "plan-first",
            "allow",
            "none",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, first, None)
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run.id,
            member.id,
            1,
            first,
            &json!({"status":"completed","result":{"files":[]}}),
            "none",
            false,
            None,
        )
        .unwrap();
    storage
        .record_member_tool_budget_rejection(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "second",
            "file.read",
            r#"{"path":"note.txt"}"#,
            &json!({"code":"member_tool_budget","not_executed":true}),
            true,
            None,
        )
        .unwrap();
    let progress = MemberRunProgress {
        steps_used: 1,
        requests_used: 1,
        tools_used: 1,
        active_ms: 5,
    };
    let finalized = storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "budget",
            "member_tool_budget",
            None,
            &progress,
        )
        .unwrap();
    assert_eq!(finalized.run.status, "failed");
    assert_eq!(finalized.run.tools_used, 1);
    let (counted, rejected): (i64, i64) = storage
        .db
        .query_row(
            "SELECT COALESCE(SUM(counted),0),COALESCE(SUM(1-counted),0)
             FROM team_member_tool_calls WHERE run_id=?1 AND member_id=?2",
            params![run.id.to_string(), member.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counted, 1);
    assert_eq!(rejected, 1);
}

#[test]
fn interrupted_evidence_is_terminal_safe_idempotent_and_uncounted() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock","messages":[]}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let call_id = Uuid::new_v4();
    let evidence = storage
        .record_member_tool_interrupted_evidence(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "missing-provider",
            "file.read",
            r#"{"path":"note.txt"}"#,
            &json!({"code":"member_tool_interrupted","not_executed":true}),
            false,
            None,
        )
        .unwrap();
    assert_eq!(evidence.status, "interrupted");
    assert_eq!(evidence.effect.as_deref(), Some("none"));
    assert!(evidence.started_at.is_none());
    assert!(evidence.finished_at.is_some());
    assert_eq!(
        storage
            .run_by_id(session, run.id, member.id)
            .unwrap()
            .unwrap()
            .tools_used,
        0
    );
    let again = storage
        .record_member_tool_interrupted_evidence(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "missing-provider",
            "file.read",
            r#"{"path":"other.txt"}"#,
            &json!({"code":"member_tool_interrupted"}),
            false,
            None,
        )
        .unwrap();
    assert_eq!(again.id, call_id, "same provider id is idempotent");
    assert_eq!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()
            .len(),
        1
    );
    storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "cancelled",
            "member_stopped",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 0,
                active_ms: 1,
            },
        )
        .unwrap();
    let terminal = storage
        .record_member_tool_interrupted_evidence(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "terminal-missing",
            "file.list",
            "{}",
            &json!({"code":"member_tool_interrupted","not_executed":true}),
            false,
            None,
        )
        .unwrap();
    assert_eq!(terminal.status, "interrupted");
    assert_eq!(terminal.effect.as_deref(), Some("none"));
    assert_eq!(
        storage
            .run_by_id(session, run.id, member.id)
            .unwrap()
            .unwrap()
            .tools_used,
        0
    );
    assert_eq!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn interrupted_evidence_does_not_overwrite_result_or_denied() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock","messages":[]}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let done = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            done,
            "done-provider",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, done, "p-done", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, done, None)
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run.id,
            member.id,
            1,
            done,
            &json!({"status":"completed"}),
            "read",
            false,
            None,
        )
        .unwrap();
    let result = storage
        .record_member_tool_interrupted_evidence(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "done-provider",
            "file.read",
            "{}",
            &json!({"code":"member_tool_interrupted"}),
            false,
            None,
        )
        .unwrap();
    assert_eq!(result.id, done);
    assert_eq!(result.status, "result");

    let denied = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            denied,
            "denied-provider",
            "file.write",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_denied(
            session,
            run.id,
            member.id,
            1,
            denied,
            &json!({"code":"member_tool_unsupported"}),
            "none",
            false,
            None,
        )
        .unwrap();
    let denied_again = storage
        .record_member_tool_interrupted_evidence(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "denied-provider",
            "file.write",
            "{}",
            &json!({"code":"member_tool_interrupted"}),
            false,
            None,
        )
        .unwrap();
    assert_eq!(denied_again.id, denied);
    assert_eq!(denied_again.status, "denied");
}

#[test]
fn unresolved_effect_is_forced_for_unknown_and_interrupted() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let unknown = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            unknown,
            "unknown-1",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, unknown, "p1", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, unknown, None)
        .unwrap();
    let unknown = storage
        .mark_member_tool_unknown(
            session,
            run.id,
            member.id,
            1,
            unknown,
            Some("unknown point"),
            None,
        )
        .unwrap();
    assert_eq!(unknown.status, "unknown");
    assert_eq!(unknown.effect.as_deref(), Some("unknown"));

    let interrupted = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            interrupted,
            "interrupt-1",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run.id,
            member.id,
            1,
            interrupted,
            "p2",
            "allow",
            "read",
            None,
        )
        .unwrap();
    let interrupted = storage
        .mark_member_tool_interrupted(
            session,
            run.id,
            member.id,
            1,
            interrupted,
            Some("stopped"),
            None,
        )
        .unwrap();
    assert_eq!(interrupted.status, "interrupted");
    assert_eq!(interrupted.effect.as_deref(), Some("none"));
}

#[test]
fn live_result_requires_started_and_terminal_result_omits_intent() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let call = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            call,
            "r1",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    assert_eq!(
        storage
            .record_member_tool_result(
                session,
                run.id,
                member.id,
                1,
                call,
                &json!({"ok":true}),
                "read",
                false,
                None,
            )
            .unwrap_err()
            .code,
        crate::wire::CONFLICT
    );
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, call, "p", "allow", "read", None,
        )
        .unwrap();
    assert_eq!(
        storage
            .record_member_tool_result(
                session,
                run.id,
                member.id,
                1,
                call,
                &json!({"ok":true}),
                "read",
                false,
                None,
            )
            .unwrap_err()
            .code,
        crate::wire::CONFLICT
    );
    storage
        .record_member_tool_started(session, run.id, member.id, 1, call, None)
        .unwrap();
    assert_eq!(
        storage
            .record_member_tool_result(
                session,
                run.id,
                member.id,
                1,
                call,
                &json!({"ok":true}),
                "read",
                false,
                None,
            )
            .unwrap()
            .status,
        "result"
    );
    storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "done",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 1,
                active_ms: 1,
            },
        )
        .unwrap();

    let late_run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            late_run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    let late_intent = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            late_run.id,
            member.id,
            1,
            late_intent,
            "late-intent",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .fail_member_run_progress(
            session,
            late_run.id,
            member.id,
            "cancelled",
            "member_stopped",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 1,
                active_ms: 1,
            },
        )
        .unwrap();
    assert_eq!(
        storage
            .record_member_tool_result(
                session,
                late_run.id,
                member.id,
                1,
                late_intent,
                &json!({"late":true}),
                "none",
                false,
                None,
            )
            .unwrap_err()
            .code,
        crate::wire::CONFLICT
    );
}

#[test]
fn recovery_inserts_missing_provider_evidence_and_active_ms() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            1,
            Some(&json!({
                "message":{"role":"assistant","content":null,"tool_calls":[
                    {"id":"missing-1","function":{"name":"file.read","arguments":"{}"}}
                ]},
                "finish_reason":"tool_calls"
            })),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    storage
        .prepare_member_step(
            session,
            run.id,
            member.id,
            2,
            &json!({"model":"mock","step":2}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            run.id,
            member.id,
            2,
            Some(&json!({
                "tool_calls":[
                    {"id":"missing-2","function":{"name":"file.list","arguments":"{}"}}
                ]
            })),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let report = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    assert!(report.interrupted_tools >= 2);
    let run_after = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(run_after.status, "failed");
    assert!(run_after.active_ms > 0);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].provider_tool_id, "missing-1");
    assert_eq!(calls[1].provider_tool_id, "missing-2");
    for call in &calls {
        assert_eq!(call.status, "interrupted");
        assert_eq!(call.effect.as_deref(), Some("none"));
        assert!(call.started_at.is_none());
    }
    let second = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(second.orphaned_runs, 0);
    assert_eq!(second.interrupted_tools, 0);
    assert_eq!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn stop_and_recovery_active_ms_are_monotonic_and_legacy_is_zero() {
    let (_root, mut storage, session, member) = fixture();
    let tool_run = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            tool_run.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(2));
    storage.stop_member(session, member.id).unwrap();
    let stopped = storage
        .run_by_id(session, tool_run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stopped.status, "failed");
    assert!(stopped.active_ms > 0);

    let (_legacy_root, mut legacy_storage, legacy_session, legacy_member) = fixture();
    let legacy = legacy_storage
        .start_member_run(legacy_session, legacy_member.id, None, "legacy")
        .unwrap();
    std::thread::sleep(Duration::from_millis(2));
    legacy_storage
        .stop_member(legacy_session, legacy_member.id)
        .unwrap();
    let stopped = legacy_storage
        .run_by_id(legacy_session, legacy.id, legacy_member.id)
        .unwrap()
        .unwrap();
    assert_eq!(stopped.active_ms, 0);
}

#[test]
fn replay_reconciles_provider_ids_missing_duplicate_and_extra_rows() {
    let (_root, mut storage, session, member) = fixture();
    let missing = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            missing.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            missing.id,
            member.id,
            1,
            Some(&json!({
                "message":{"role":"assistant","content":null,"tool_calls":[
                    {"id":"provider-a","function":{"name":"file.read","arguments":"{}"}}
                ]},
                "finish_reason":"tool_calls"
            })),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    storage
        .complete_member_run_progress(
            session,
            missing.id,
            member.id,
            "missing",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 0,
                active_ms: 1,
            },
        )
        .unwrap();
    let report = storage
        .verify_member_run_replay(session, missing.id, member.id)
        .unwrap();
    assert!(report.ok, "{:?}", report.issues);
    assert_eq!(
        report.tool_calls, 1,
        "terminal finalization inserts missing provider evidence"
    );

    let duplicate = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            duplicate.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            duplicate.id,
            member.id,
            1,
            Some(&json!({
                "tool_calls":[{"id":"provider-a","function":{"name":"file.read","arguments":"{}"}}]
            })),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    for _ in 0..2 {
        let call = Uuid::new_v4();
        storage
            .record_member_tool_intent(
                session,
                duplicate.id,
                member.id,
                1,
                call,
                "provider-a",
                "file.read",
                "{}",
                None,
            )
            .unwrap();
        storage
            .record_member_tool_prepared(
                session,
                duplicate.id,
                member.id,
                1,
                call,
                "p",
                "allow",
                "read",
                None,
            )
            .unwrap();
        storage
            .record_member_tool_started(session, duplicate.id, member.id, 1, call, None)
            .unwrap();
        storage
            .record_member_tool_result(
                session,
                duplicate.id,
                member.id,
                1,
                call,
                &json!({"ok":true}),
                "read",
                false,
                None,
            )
            .unwrap();
    }
    storage
        .complete_member_run_progress(
            session,
            duplicate.id,
            member.id,
            "duplicate",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 2,
                active_ms: 1,
            },
        )
        .unwrap();
    let report = storage
        .verify_member_run_replay(session, duplicate.id, member.id)
        .unwrap();
    assert!(!report.ok);
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("duplicate tool rows"))
    );

    let extra = start_tool(&mut storage, session, member.id);
    storage
        .prepare_member_step(
            session,
            extra.id,
            member.id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_step_response(
            session,
            extra.id,
            member.id,
            1,
            Some(&json!({
                "message":{"role":"assistant","content":null,"tool_calls":[
                    {"id":"provider-a","function":{"name":"file.read","arguments":"{}"}}
                ]},
                "finish_reason":"tool_calls"
            })),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();
    for provider in ["provider-a", "provider-extra"] {
        let call = Uuid::new_v4();
        storage
            .record_member_tool_intent(
                session,
                extra.id,
                member.id,
                1,
                call,
                provider,
                "file.read",
                "{}",
                None,
            )
            .unwrap();
        storage
            .record_member_tool_prepared(
                session, extra.id, member.id, 1, call, "p", "allow", "read", None,
            )
            .unwrap();
        storage
            .record_member_tool_started(session, extra.id, member.id, 1, call, None)
            .unwrap();
        storage
            .record_member_tool_result(
                session,
                extra.id,
                member.id,
                1,
                call,
                &json!({"ok":true}),
                "read",
                false,
                None,
            )
            .unwrap();
    }
    storage
        .complete_member_run_progress(
            session,
            extra.id,
            member.id,
            "extra",
            "stop",
            None,
            &MemberRunProgress {
                steps_used: 1,
                requests_used: 1,
                tools_used: 2,
                active_ms: 1,
            },
        )
        .unwrap();
    let report = storage
        .verify_member_run_replay(session, extra.id, member.id)
        .unwrap();
    assert!(!report.ok);
    assert!(
        report
            .issues
            .iter()
            .any(|issue| issue.contains("not a provider call"))
    );
}

#[test]
fn recovery_keeps_legacy_active_ms_zero() {
    let (_root, mut storage, session, member) = fixture();
    let run = storage
        .start_member_run(session, member.id, None, "legacy recovery")
        .unwrap();
    std::thread::sleep(Duration::from_millis(2));
    let report = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    let run = storage
        .run_by_id(session, run.id, member.id)
        .unwrap()
        .unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.active_ms, 0);
}

#[test]
fn existing_v12_reopen_backfills_counted_without_changing_legacy_rows() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    let call = Uuid::new_v4();
    storage
        .db
        .execute(
            "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
             provider_tool_id,tool_name,arguments_raw,status,counted,created_at)
             VALUES (?1,?2,?3,?4,1,'legacy-provider','file.read','{}','intent',1,'now')",
            params![
                call.to_string(),
                run.team_id.to_string(),
                member.id.to_string(),
                run.id.to_string()
            ],
        )
        .unwrap();
    storage
        .db
        .execute_batch(
            "DROP TRIGGER attachment_grants_session_inactive;
             DROP TRIGGER attachment_grants_session_retirement;
             DROP TRIGGER attachment_grants_workspace_inactive;
             DROP TABLE attachment_grants;
             DROP INDEX input_documents_sha256;
             DROP TRIGGER session_history_grants_session_retired;
             DROP TRIGGER session_history_grants_workspace_retired;
             DROP TABLE session_history_grants;
             DROP TABLE session_team_modes;
             DROP TABLE IF EXISTS team_task_claims;
             DROP INDEX IF EXISTS team_task_claims_team;
             ALTER TABLE team_member_tool_calls DROP COLUMN counted;
             DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=12;",
        )
        .unwrap();
    drop(storage);

    let storage =
        Storage::open(&_root.path().join("data"), &_root.path().join("workspace")).unwrap();
    let (counted, default): (i64, Option<String>) = storage
        .db
        .query_row(
            "SELECT counted,(SELECT dflt_value FROM pragma_table_info('team_member_tool_calls')
              WHERE name='counted') FROM team_member_tool_calls WHERE id=?1",
            [call.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counted, 1);
    assert_eq!(default.as_deref(), Some("1"));
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
}

#[test]
fn terminal_evidence_redacts_oversized_provider_fields_and_replays() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    let provider_id = format!("{}\n", "p".repeat(300));
    let tool_name = format!("{}\n", "n".repeat(200));
    let arguments = format!(r#"{{"path":"{}"}}"#, "x".repeat(256 * 1024));
    record_tool_response(
        &mut storage,
        session,
        run.id,
        member.id,
        &json!({"message":{"role":"assistant","tool_calls":[
            {"id":provider_id,"function":{"name":tool_name,"arguments":arguments}},
            {"function":{"name":"file.read","arguments":"{}"}}
        ]}}),
    );
    let direct_id = Uuid::new_v4();
    let direct = storage
        .record_member_tool_interrupted_evidence(
            session,
            run.id,
            member.id,
            1,
            direct_id,
            &provider_id,
            &tool_name,
            &arguments,
            &json!({"code":"member_tool_interrupted","not_executed":true}),
            false,
            None,
        )
        .unwrap();
    assert!(direct.format_error);
    assert!(direct.provider_tool_id.len() <= 256);
    assert!(direct.tool_name.len() <= 128);
    assert!(!direct.provider_tool_id.chars().any(char::is_control));
    assert!(!direct.tool_name.chars().any(char::is_control));

    storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "protocol",
            "member_tool_call_identity",
            None,
            &run_progress(0),
        )
        .unwrap();
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls.len(), 2, "finalization fills the missing identity");
    for call in &calls {
        assert_eq!(call.status, "interrupted");
        assert_eq!(call.effect.as_deref(), Some("none"));
        assert!(call.format_error);
        assert!(call.provider_tool_id.len() <= 256);
        assert!(call.tool_name.len() <= 128);
    }
    let stored_arguments: String = storage
        .db
        .query_row(
            "SELECT arguments_raw FROM team_member_tool_calls WHERE id=?1",
            [direct_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored_arguments.len() < 512);
    assert!(stored_arguments.contains("member_tool_arguments_redacted"));
    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(replay.ok, "{:?}", replay.issues);
    assert_eq!(replay.tool_calls, 2);
}

#[test]
fn budget_rejection_redacts_oversized_provider_fields_without_counting() {
    let (_root, mut storage, session, member) = fixture();
    let limits = tool_limits_with_max_tool_calls(1);
    let run = start_tool_with_limits(&mut storage, session, member.id, &limits);
    let provider_id = "q".repeat(300);
    let tool_name = "n".repeat(200);
    let arguments = "a".repeat(256 * 1024 + 1);
    record_tool_response(
        &mut storage,
        session,
        run.id,
        member.id,
        &json!({"tool_calls":[
            {"id":"first","function":{"name":"file.read","arguments":"{}"}},
            {"id":provider_id,"function":{"name":tool_name,"arguments":arguments}}
        ]}),
    );
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            "first",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    let rejected = storage
        .record_member_tool_budget_rejection(
            session,
            run.id,
            member.id,
            1,
            Uuid::new_v4(),
            &provider_id,
            &tool_name,
            &arguments,
            &json!({"code":"member_tool_budget","not_executed":true}),
            false,
            None,
        )
        .unwrap();
    assert!(rejected.format_error);
    assert!(rejected.provider_tool_id.len() <= 256);
    assert!(rejected.tool_name.len() <= 128);
    storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "budget",
            "member_tool_budget",
            None,
            &run_progress(1),
        )
        .unwrap();
    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(replay.ok, "{:?}", replay.issues);
    assert_eq!(replay.tool_calls, 2);
    assert_eq!(
        storage
            .run_by_id(session, run.id, member.id)
            .unwrap()
            .unwrap()
            .tools_used,
        1
    );
}

#[test]
fn stop_member_inserts_missing_and_settles_started_evidence_immediately() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    record_tool_response(
        &mut storage,
        session,
        run.id,
        member.id,
        &json!({"tool_calls":[
            {"id":"started","function":{"name":"file.read","arguments":"{}"}},
            {"id":"missing","function":{"name":"file.list","arguments":"{}"}}
        ]}),
    );
    let started_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            started_id,
            "started",
            "file.read",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, started_id, "plan", "allow", "read", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, started_id, None)
        .unwrap();

    storage.stop_member(session, member.id).unwrap();
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls.len(), 2);
    let started = calls
        .iter()
        .find(|call| call.provider_tool_id == "started")
        .unwrap();
    assert_eq!(started.status, "unknown");
    assert_eq!(started.effect.as_deref(), Some("unknown"));
    let missing = calls
        .iter()
        .find(|call| call.provider_tool_id == "missing")
        .unwrap();
    assert_eq!(missing.status, "interrupted");
    assert_eq!(missing.effect.as_deref(), Some("none"));
    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(
        !replay
            .issues
            .iter()
            .any(|issue| issue.contains("no tool row") || issue.contains("not settled")),
        "{:?}",
        replay.issues
    );
}

#[test]
fn startup_recovery_bounds_malformed_provider_evidence() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    let arguments = "z".repeat(256 * 1024 + 1);
    record_tool_response(
        &mut storage,
        session,
        run.id,
        member.id,
        &json!({"tool_calls":[{
            "id":format!("{}\n","r".repeat(300)),
            "function":{"name":format!("{}\n","t".repeat(200)),"arguments":arguments}
        }]}),
    );
    let report = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    assert_eq!(report.interrupted_tools, 1);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].format_error);
    assert_eq!(calls[0].status, "interrupted");
    assert!(calls[0].provider_tool_id.len() <= 256);
    assert!(calls[0].tool_name.len() <= 128);
    assert!(!calls[0].provider_tool_id.chars().any(char::is_control));
    assert!(!calls[0].tool_name.chars().any(char::is_control));
    let arguments_raw: String = storage
        .db
        .query_row(
            "SELECT arguments_raw FROM team_member_tool_calls WHERE id=?1",
            [calls[0].id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(arguments_raw.len() < 512);
    assert!(arguments_raw.contains("member_tool_arguments_redacted"));
    storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(
        storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn v14_auto_progress_success_has_derived_notice() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_auto_tool(&mut storage, session, member.id);
    let finalized = storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "done",
            "stop",
            None,
            &MemberRunProgress::default(),
        )
        .unwrap();
    assert!(!finalized.late);
    assert_eq!(finalized.notice_input_id, finalized.completion_id);
    let source = storage
        .team_completion_source(session, finalized.completion_id.unwrap())
        .unwrap();
    assert_eq!(source.status, "completed");
    assert_eq!(source.summary, "done");
}

#[test]
fn v14_auto_progress_failure_has_derived_notice() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_auto_tool(&mut storage, session, member.id);
    let finalized = storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "provider",
            "member_provider_error",
            Some(503),
            &MemberRunProgress::default(),
        )
        .unwrap();
    assert!(!finalized.late);
    assert_eq!(finalized.notice_input_id, finalized.completion_id);
    let source = storage
        .team_completion_source(session, finalized.completion_id.unwrap())
        .unwrap();
    assert_eq!(source.status, "failed");
    assert_eq!(source.error_kind.as_deref(), Some("provider"));
    assert_eq!(source.error_code.as_deref(), Some("member_provider_error"));
}

fn seed_started_kb_and_file_evidence(
    storage: &mut Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
) {
    let response = json!({"role":"assistant","content":null,"tool_calls":[
        {"id":"kb-call","type":"function","function":{"name":"kb_search","arguments":"{}"}},
        {"id":"file-call","type":"function","function":{"name":"file_read","arguments":"{}"}}
    ]});
    record_tool_response(storage, session, run_id, member_id, &response);
    for (provider_id, tool_name, argument) in [
        ("kb-call", "kb.search", "{}"),
        ("file-call", "file.read", r#"{"path":"note.txt"}"#),
    ] {
        let call_id = Uuid::new_v4();
        storage
            .record_member_tool_intent(
                session,
                run_id,
                member_id,
                1,
                call_id,
                provider_id,
                tool_name,
                argument,
                None,
            )
            .unwrap();
        storage
            .record_member_tool_prepared(
                session, run_id, member_id, 1, call_id, "plan", "allow", "none", None,
            )
            .unwrap();
        storage
            .record_member_tool_started(session, run_id, member_id, 1, call_id, None)
            .unwrap();
    }
}

fn assert_kb_interrupted_file_unknown(calls: &[MemberToolCall]) {
    let kb = calls
        .iter()
        .find(|call| call.provider_tool_id == "kb-call")
        .unwrap();
    assert_eq!(kb.status, "interrupted");
    assert_eq!(kb.effect.as_deref(), Some("none"));
    assert!(kb.finished_at.is_some());
    let file = calls
        .iter()
        .find(|call| call.provider_tool_id == "file-call")
        .unwrap();
    assert_eq!(file.status, "unknown");
    assert_eq!(file.effect.as_deref(), Some("unknown"));
    assert!(file.finished_at.is_some());
}

#[test]
fn stop_member_settles_started_kb_interrupted_and_file_unknown() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    seed_started_kb_and_file_evidence(&mut storage, session, run.id, member.id);
    let original = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    storage.stop_member(session, member.id).unwrap();

    #[cfg(target_os = "linux")]
    let storage = {
        let workspace = storage.workspace_id;
        drop(storage);
        // Take both readings from the same read-only snapshot, without recovery.
        let mut snapshot = retention::open_offline(&_root.path().join("data")).unwrap();
        snapshot
            .db
            .execute_batch("BEGIN DEFERRED TRANSACTION")
            .unwrap();
        let report =
            session_retention::inspect_snapshot(&mut snapshot, session, None, None).unwrap();
        assert_eq!(report["session_id"], json!(session));
        assert_eq!(report["workspace_id"], json!(workspace));
        assert_eq!(report["business_state"]["teams"], 1);
        for key in [
            "active_members",
            "active_dispatches",
            "active_runs",
            "active_jobs",
        ] {
            assert_eq!(report["business_state"][key], 0, "{key}");
        }
        assert_eq!(report["controls"]["needs_review"], false);
        let blockers = report["blockers"].as_array().unwrap();
        for blocker in [
            "persisted_execution_requires_recovery",
            "unresolved_effects_require_review",
        ] {
            assert!(!blockers.contains(&json!(blocker)), "{blocker}");
        }
        let runs = snapshot.member_runs(session, member.id).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run.id);
        assert_eq!(runs[0].team_id, run.team_id);
        assert_eq!(runs[0].status, "failed");
        assert_eq!(runs[0].error_code.as_deref(), Some("member_stopped"));
        snapshot
    };

    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert!(
        calls
            .iter()
            .map(|call| call.id)
            .eq(original.iter().map(|call| call.id))
    );
    assert_kb_interrupted_file_unknown(&calls);
}

#[test]
fn success_and_failure_finalizers_settle_started_kb_interrupted_and_file_unknown() {
    for failure in [false, true] {
        let (_root, mut storage, session, member) = fixture();
        let run = start_tool(&mut storage, session, member.id);
        seed_started_kb_and_file_evidence(&mut storage, session, run.id, member.id);
        let progress = run_progress(2);
        let result = if failure {
            storage.fail_member_run_progress(
                session,
                run.id,
                member.id,
                "provider",
                "tool_failure",
                None,
                &progress,
            )
        } else {
            storage.complete_member_run_progress(
                session, run.id, member.id, "done", "stop", None, &progress,
            )
        };
        result.unwrap();
        let calls = storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap();
        assert_kb_interrupted_file_unknown(&calls);
        assert_eq!(calls.len(), 2, "no duplicate evidence rows");
    }
}

#[test]
fn startup_recovery_settles_started_kb_interrupted_and_file_unknown() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    seed_started_kb_and_file_evidence(&mut storage, session, run.id, member.id);
    let report = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    assert_eq!(report.interrupted_tools, 1);
    assert_eq!(report.unknown_tools, 1);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_kb_interrupted_file_unknown(&calls);
    assert_eq!(calls.len(), 2);
}

#[test]
fn startup_recovery_preserves_bound_uninjected_delivery_without_requeueing_it() {
    let (root, mut storage, session, member) = fixture();
    let message = storage
        .send_message(session, None, Some(member.id), "synthetic delivery")
        .unwrap();
    let (_, candidate) = storage
        .pending_member_delivery(session, &BTreeSet::new())
        .unwrap()
        .unwrap();
    assert_eq!(candidate, message.id);
    let run = storage
        .start_member_message_run(
            session,
            Uuid::new_v4(),
            member.id,
            &selection(),
            &tool_limits(),
            message.id,
        )
        .unwrap();
    // Stop after durable admission, with no request or injection recorded.
    drop(storage);
    let mut storage =
        Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    let report = storage.recover_team_dispatches("new epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    let delivery = storage
        .member_wait_result(session, MemberWaitTarget::Message(message.id))
        .unwrap();
    assert_eq!(delivery["message_id"], json!(message.id));
    assert_eq!(delivery["run_id"], json!(run.id));
    assert_eq!(delivery["status"], "orphaned");
    assert_eq!(delivery["injected_at"], Value::Null);
    assert_eq!(storage.message_receipt(message.id).unwrap(), (None, None));
    assert!(
        storage
            .pending_member_delivery_sessions()
            .unwrap()
            .is_empty()
    );
    assert!(
        storage
            .pending_member_delivery(session, &BTreeSet::new())
            .unwrap()
            .is_none()
    );
}

#[test]
fn kb_member_tool_rows_replay_structurally_without_result_semantics() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    let response = json!({"role":"assistant","content":null,"tool_calls":[
        {"id":"kb-replay","type":"function","function":{"name":"kb_search","arguments":"{}"}}
    ]});
    record_tool_response(&mut storage, session, run.id, member.id, &response);
    let call_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "kb-replay",
            "kb.search",
            "{}",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session, run.id, member.id, 1, call_id, "kb-plan", "allow", "none", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, call_id, None)
        .unwrap();
    storage
        .record_member_tool_result(
            session,
            run.id,
            member.id,
            1,
            call_id,
            &json!({"status":"completed","effect":"none","result":{"total":0,"hits":[]},"artifacts":[]}),
            "none",
            false,
            None,
        )
        .unwrap();
    storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            "replay done",
            "stop",
            None,
            &run_progress(1),
        )
        .unwrap();
    let replay = storage
        .verify_member_run_replay(session, run.id, member.id)
        .unwrap();
    assert!(replay.ok, "{:?}", replay.issues);
    assert!(replay.tools);
    assert_eq!(replay.steps, 1);
    assert_eq!(replay.tool_calls, 1);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls[0].tool_name, "kb.search");
    assert_eq!(calls[0].status, "result");
    assert_eq!(calls[0].effect.as_deref(), Some("none"));
}

fn seed_started_pending_and_file_evidence(
    pending_name: &str,
    storage: &mut Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
) -> (Uuid, Uuid) {
    let response = json!({"role":"assistant","content":null,"tool_calls":[
        {"id":"proposal-call","type":"function","function":{"name":pending_name.replace('.', "_"),"arguments":"{}"}},
        {"id":"proposal-file-call","type":"function","function":{"name":"file_read","arguments":"{}"}}
    ]});
    record_tool_response(storage, session, run_id, member_id, &response);
    let mut ids = Vec::new();
    for (provider_id, tool_name, effect) in [
        ("proposal-call", pending_name, "unknown"),
        ("proposal-file-call", "file.read", "none"),
    ] {
        let call_id = Uuid::new_v4();
        ids.push(call_id);
        storage
            .record_member_tool_intent(
                session,
                run_id,
                member_id,
                1,
                call_id,
                provider_id,
                tool_name,
                "{}",
                None,
            )
            .unwrap();
        storage
            .record_member_tool_prepared(
                session, run_id, member_id, 1, call_id, "plan", "allow", effect, None,
            )
            .unwrap();
        storage
            .record_member_tool_started(session, run_id, member_id, 1, call_id, None)
            .unwrap();
    }
    (ids[0], ids[1])
}

fn assert_proposal_unknown_file_unknown(
    storage: &Storage,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
) {
    let calls = storage
        .member_tool_calls(session, run_id, member_id)
        .unwrap();
    let proposal = calls
        .iter()
        .find(|call| call.provider_tool_id == "proposal-call")
        .unwrap();
    assert_eq!(proposal.status, "unknown");
    assert_eq!(proposal.effect.as_deref(), Some("unknown"));
    let file = calls
        .iter()
        .find(|call| call.provider_tool_id == "proposal-file-call")
        .unwrap();
    assert_eq!(file.status, "unknown");
    assert_eq!(file.effect.as_deref(), Some("unknown"));
    assert!(calls.iter().all(|call| call.status != "started"));
    assert!(
        storage
            .member_tool_result_json_for_test(session, run_id, member_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn stop_success_failure_and_startup_keep_started_proposal_unknown() {
    for pending_name in ["kb.proposal.create", "kb.proposal.create_new"] {
        for action in ["stop", "success", "failure", "startup"] {
            let (_root, mut storage, session, member) = fixture();
            let run = start_tool(&mut storage, session, member.id);
            seed_started_pending_and_file_evidence(
                pending_name,
                &mut storage,
                session,
                run.id,
                member.id,
            );
            match action {
                "stop" => {
                    storage.stop_member(session, member.id).unwrap();
                }
                "success" => {
                    storage
                        .complete_member_run_progress(
                            session,
                            run.id,
                            member.id,
                            "done",
                            "stop",
                            None,
                            &run_progress(2),
                        )
                        .unwrap();
                }
                "failure" => {
                    storage
                        .fail_member_run_progress(
                            session,
                            run.id,
                            member.id,
                            "provider",
                            "tool_failure",
                            None,
                            &run_progress(2),
                        )
                        .unwrap();
                }
                "startup" => {
                    let report = storage.recover_team_dispatches("epoch").unwrap();
                    assert_eq!(report.unknown_tools, 2);
                    assert_eq!(report.interrupted_tools, 0);
                }
                _ => unreachable!(),
            };
            assert_proposal_unknown_file_unknown(&storage, session, run.id, member.id);
            let replay = storage
                .verify_member_run_replay(session, run.id, member.id)
                .unwrap();
            assert!(replay.ok, "{action}: {:?}", replay.issues);
        }
    }
}

#[test]
fn late_confirmed_proposal_upgrades_unknown_evidence_without_reviving_run() {
    for pending_name in ["kb.proposal.create", "kb.proposal.create_new"] {
        let (_root, mut storage, session, member) = fixture();
        let run = start_tool(&mut storage, session, member.id);
        let (proposal_call, _) = seed_started_pending_and_file_evidence(
            pending_name,
            &mut storage,
            session,
            run.id,
            member.id,
        );
        storage
            .fail_member_run_progress(
                session,
                run.id,
                member.id,
                "provider",
                "tool_failure",
                None,
                &run_progress(2),
            )
            .unwrap();
        assert_proposal_unknown_file_unknown(&storage, session, run.id, member.id);
        let proposal_id = Uuid::new_v4();
        let confirmed = json!({
            "status":"completed",
            "effect":"confirmed",
            "result":{
                "status":"pending_review","proposal_id":proposal_id,
                "applied":false,"requires_review":true
            },
            "artifacts":[]
        });
        storage
            .record_member_tool_result(
                session,
                run.id,
                member.id,
                1,
                proposal_call,
                &confirmed,
                "confirmed",
                false,
                None,
            )
            .unwrap();
        let calls = storage
            .member_tool_calls(session, run.id, member.id)
            .unwrap();
        assert_eq!(calls[0].status, "result");
        assert_eq!(calls[0].effect.as_deref(), Some("confirmed"));
        let runs = storage.member_runs(session, member.id).unwrap();
        let run_row = runs.iter().find(|row| row.id == run.id).unwrap();
        assert_eq!(run_row.status, "failed");
        let completion = storage.completion_list(session, 10).unwrap();
        assert_eq!(completion.len(), 1);
        assert_eq!(completion[0].status, "failed");
        assert!(!storage.controls(session).unwrap().needs_review);
        let replay = storage
            .verify_member_run_replay(session, run.id, member.id)
            .unwrap();
        assert!(replay.ok, "{:?}", replay.issues);
    }
}

#[test]
fn late_proposal_failure_keeps_unknown_and_confirmed_validation_rejects_malformed_envelopes() {
    for pending_name in ["kb.proposal.create", "kb.proposal.create_new"] {
        let (_root, mut storage, session, member) = fixture();
        let run = start_tool(&mut storage, session, member.id);
        let (proposal_call, file_call) = seed_started_pending_and_file_evidence(
            pending_name,
            &mut storage,
            session,
            run.id,
            member.id,
        );
        storage
            .fail_member_run_progress(
                session,
                run.id,
                member.id,
                "provider",
                "tool_failure",
                None,
                &run_progress(2),
            )
            .unwrap();
        let failed = json!({"status":"failed","effect":"none","result":{"code":"kb_not_found"},"artifacts":[]});
        assert!(
            storage
                .record_member_tool_result(
                    session,
                    run.id,
                    member.id,
                    1,
                    proposal_call,
                    &failed,
                    "none",
                    false,
                    None,
                )
                .is_err()
        );
        assert_proposal_unknown_file_unknown(&storage, session, run.id, member.id);

        let malformed = [
            json!({"status":"completed","effect":"confirmed","result":{
            "status":"pending_review","applied":false,"requires_review":true},"artifacts":[]}),
            json!({"status":"completed","effect":"confirmed","result":{
            "status":"pending_review","proposal_id":Uuid::nil(),"applied":false,
            "requires_review":true},"artifacts":[]}),
            json!({"status":"completed","effect":"confirmed","result":{
            "status":"pending","proposal_id":Uuid::new_v4(),"applied":false,
            "requires_review":true},"artifacts":[]}),
            json!({"status":"completed","effect":"confirmed","result":{
            "status":"pending_review","proposal_id":Uuid::new_v4(),"applied":true,
            "requires_review":true},"artifacts":[]}),
            json!({"status":"completed","effect":"confirmed","result":{
            "status":"pending_review","proposal_id":Uuid::new_v4(),"applied":false,
            "requires_review":false},"artifacts":[]}),
            json!({"status":"failed","effect":"confirmed","result":{
            "status":"pending_review","proposal_id":Uuid::new_v4(),"applied":false,
            "requires_review":true},"artifacts":[]}),
        ];
        for envelope in malformed {
            let error = storage
                .record_member_tool_result(
                    session,
                    run.id,
                    member.id,
                    1,
                    proposal_call,
                    &envelope,
                    "confirmed",
                    false,
                    None,
                )
                .unwrap_err();
            assert_ne!(error.code, 0);
            assert_proposal_unknown_file_unknown(&storage, session, run.id, member.id);
        }

        let wrong_tool = json!({"status":"completed","effect":"confirmed","result":{
        "status":"pending_review","proposal_id":Uuid::new_v4(),"applied":false,
        "requires_review":true},"artifacts":[]});
        assert!(
            storage
                .record_member_tool_result(
                    session,
                    run.id,
                    member.id,
                    1,
                    file_call,
                    &wrong_tool,
                    "confirmed",
                    false,
                    None,
                )
                .is_err()
        );
    }
}

#[test]
fn terminal_unknown_proposal_task_is_blocked_without_main_needs_review() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_auto_tool(&mut storage, session, member.id);
    let response = json!({"role":"assistant","content":null,"tool_calls":[
        {"id":"unknown-proposal","type":"function","function":{"name":"kb_proposal_create","arguments":"{}"}}
    ]});
    record_tool_response_with_epoch(
        &mut storage,
        session,
        run.id,
        member.id,
        &response,
        Some("auto-notice-tool"),
    );
    let call_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "unknown-proposal",
            "kb.proposal.create",
            "{}",
            Some("auto-notice-tool"),
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run.id,
            member.id,
            1,
            call_id,
            "plan",
            "allow",
            "unknown",
            Some("auto-notice-tool"),
        )
        .unwrap();
    storage
        .record_member_tool_started(
            session,
            run.id,
            member.id,
            1,
            call_id,
            Some("auto-notice-tool"),
        )
        .unwrap();
    storage
        .fail_member_run_progress(
            session,
            run.id,
            member.id,
            "tool",
            "member_tool_outcome_unknown",
            None,
            &run_progress(1),
        )
        .unwrap();
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls[0].status, "unknown");
    assert_eq!(calls[0].effect.as_deref(), Some("unknown"));
    let runs = storage.member_runs(session, member.id).unwrap();
    let run_row = runs.iter().find(|row| row.id == run.id).unwrap();
    assert_eq!(run_row.status, "failed");
    assert!(!storage.controls(session).unwrap().needs_review);
    let view = storage.team_view(session).unwrap();
    let blocked = view
        .tasks
        .iter()
        .find(|task| task.status == "blocked")
        .expect("task-linked unknown proposal blocks the task");
    assert!(blocked.owner_member_id.is_none());
    assert_eq!(storage.completion_list(session, 10).unwrap().len(), 1);
}
