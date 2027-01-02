use super::legacy_schema;
use super::*;
use crate::team::*;
use serde_json::json;
use std::collections::BTreeSet;
use std::time::Duration;
use tempfile::TempDir;

fn tool_limits() -> Value {
    json!({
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
fn completion_notice_carries_full_report_and_report_endpoint() {
    let (_temp, mut storage, session, member) = fixture();
    let task_id = storage.seed_test_auto_task(session).unwrap();
    let run = storage
        .seed_legacy_dispatch_run(
            session,
            member.id,
            task_id,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "report-test",
            &selection(),
            "do work",
            None,
        )
        .unwrap();
    let report = format!("{}\nfull-tail", "r".repeat(3000));
    storage
        .complete_member_run(session, run.id, member.id, &report, "stop", None)
        .unwrap();

    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    let completion = &completions[0];
    assert!(completion.has_full_report);
    assert_eq!(completion.summary.chars().count(), 1024);
    assert_eq!(
        storage
            .completion_report(session, completion.id)
            .unwrap()
            .unwrap()
            .0
            .as_str(),
        report.as_str()
    );
    assert!(
        !storage
            .completion_report(session, completion.id)
            .unwrap()
            .unwrap()
            .1
    );

    let source = storage
        .team_completion_source(session, completion.id)
        .unwrap();
    assert_eq!(source.untrusted_report.as_deref(), Some(report.as_str()));
    assert!(!source.untrusted_report_truncated);

    let listed = storage
        .list_inputs(session)
        .unwrap()
        .into_iter()
        .find(|input| input.id == completion.id)
        .unwrap();
    assert!(listed.content.chars().count() <= 241);
    let pending = storage
        .pending_inputs(session)
        .unwrap()
        .into_iter()
        .find(|input| input.id == completion.id)
        .unwrap();
    assert!(pending.content.contains("full-tail"));
}

#[test]
fn completion_report_exposes_when_the_notice_was_truncated() {
    let (_temp, mut storage, session, member) = fixture();
    let task_id = storage.seed_test_auto_task(session).unwrap();
    let run = storage
        .seed_legacy_dispatch_run(
            session,
            member.id,
            task_id,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "truncated-report-test",
            &selection(),
            "do work",
            None,
        )
        .unwrap();
    // Quotes double under JSON escaping and force the notice encoder to
    // truncate the report even though the character count is within 256 KiB.
    let report = "\"".repeat(255 * 1024);
    storage
        .complete_member_run(session, run.id, member.id, &report, "stop", None)
        .unwrap();
    let completion = storage
        .completion_list(session, 10)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert!(completion.has_full_report);
    let (text, truncated) = storage
        .completion_report(session, completion.id)
        .unwrap()
        .unwrap();
    assert!(truncated);
    assert!(!text.is_empty());
    assert!(text.len() < report.len());
}

#[test]
fn legacy_completion_notice_without_report_still_resolves_after_upgrade() {
    let (_temp, mut storage, session, member) = fixture();
    let task_id = storage.seed_test_auto_task(session).unwrap();
    let run = storage
        .seed_legacy_dispatch_run(
            session,
            member.id,
            task_id,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "legacy-report-test",
            &selection(),
            "do work",
            None,
        )
        .unwrap();
    let report = "legacy report body";
    storage
        .complete_member_run(session, run.id, member.id, report, "stop", None)
        .unwrap();
    let completion = storage
        .completion_list(session, 10)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let team_id = storage.team(session).unwrap().unwrap().id;
    // Simulate a pre-upgrade notice: run.output is already non-NULL, but the
    // durable input was encoded before the report field existed.
    let old = CompletionNoticeSource::from_completion(team_id, &completion, None).unwrap();
    let old_content = old.notice_content();
    assert!(!old_content.contains("untrusted_report"));
    storage
        .db
        .execute(
            "UPDATE inputs SET content=?1 WHERE id=?2",
            params![old_content, completion.id.to_string()],
        )
        .unwrap();

    let source = storage
        .team_completion_source(session, completion.id)
        .unwrap();
    assert!(source.untrusted_report.is_none());
    assert_eq!(source.notice_content(), old_content);
    assert!(!storage.completion_list(session, 10).unwrap()[0].has_full_report);
}

#[test]
fn completion_report_is_absent_for_failed_and_taskless_notices() {
    let (_temp, mut storage, session, member) = fixture();
    let task_id = storage.seed_test_auto_task(session).unwrap();
    let run = storage
        .seed_legacy_dispatch_run(
            session,
            member.id,
            task_id,
            Uuid::new_v4(),
            Uuid::new_v4(),
            "report-test",
            &selection(),
            "do work",
            None,
        )
        .unwrap();
    storage
        .fail_member_run(
            session,
            run.id,
            member.id,
            "provider",
            "member_provider_error",
            None,
        )
        .unwrap();
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert!(!completions[0].has_full_report);
    assert_eq!(
        storage
            .completion_report(session, completions[0].id)
            .unwrap(),
        None
    );

    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
    let message = storage
        .send_message(session, Some(leader), Some(member.id), "wake")
        .unwrap();
    let message_run = storage
        .start_member_message_run(
            session,
            Uuid::new_v4(),
            member.id,
            &selection(),
            &tool_limits(),
            message.id,
            1,
        )
        .unwrap();
    storage
        .complete_member_run_progress(
            session,
            message_run.id,
            member.id,
            "taskless reply",
            "stop",
            None,
            &MemberRunProgress::default(),
        )
        .unwrap();
    let completions = storage.completion_list(session, 10).unwrap();
    let taskless = completions
        .iter()
        .find(|completion| completion.run_id == message_run.id)
        .expect("taskless completion exists");
    assert!(taskless.has_full_report);
    assert_eq!(
        storage.completion_report(session, taskless.id).unwrap(),
        Some(("taskless reply".to_owned(), false))
    );
}

#[test]
fn taskless_completion_and_wait_preserve_200k_report_and_bound_multi_member_snapshot() {
    let (_temp, mut storage, session, member) = fixture();
    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
    let large_report = "r".repeat(200 * 1024);
    let message = storage
        .send_message(session, Some(leader), Some(member.id), "big task")
        .unwrap();
    let run = storage
        .start_member_message_run(
            session,
            Uuid::new_v4(),
            member.id,
            &selection(),
            &tool_limits(),
            message.id,
            4,
        )
        .unwrap();
    storage
        .complete_member_run_progress(
            session,
            run.id,
            member.id,
            &large_report,
            "stop",
            None,
            &MemberRunProgress::default(),
        )
        .unwrap();
    let completion = storage
        .completion_list(session, 10)
        .unwrap()
        .into_iter()
        .find(|c| c.run_id == run.id)
        .expect("completion row");
    assert!(completion.has_full_report);
    assert_eq!(completion.summary, "r".repeat(1024));
    let notice = storage.team_message_source(session, completion.id).unwrap();
    let body: Value = serde_json::from_str(&notice.content).unwrap();
    assert!(body.get("untrusted_summary").is_none());
    assert_eq!(body["untrusted_report"], large_report);
    assert_eq!(
        storage.completion_report(session, completion.id).unwrap(),
        Some((large_report.clone(), false))
    );
    let snapshot = storage.team_wait_snapshot(session, None, 4).unwrap();
    assert_eq!(
        snapshot["members"][0]["untrusted_text"].as_str(),
        Some(large_report.as_str())
    );
    assert!(
        snapshot["members"][0]
            .get("untrusted_text_truncated")
            .is_none()
    );
    let mut status = storage
        .team_wait_snapshot_for(session, None, 4, None, false)
        .unwrap();
    assert_eq!(status["members"][0]["status"], "completed");
    assert_eq!(status["members"][0]["run_id"], json!(run.id));
    assert!(status["members"][0].get("untrusted_text").is_none());
    assert!(
        status["members"][0]
            .get("untrusted_text_truncated")
            .is_none()
    );
    storage.add_team_wait_reports(session, &mut status).unwrap();
    assert_eq!(status, snapshot);
}

#[test]
fn scoped_wait_keeps_the_bound_delivery_when_a_member_is_reused() {
    let (root, mut storage, session, first) = fixture();
    storage.set_team_mode(session, true).unwrap();
    let second = storage.create_member(session, "beta", None, "").unwrap();
    let finish = |s: &mut Storage, report: &str| {
        let message_id = Uuid::new_v4();
        s.send_leader_message_from_main(session, first.id, "review", message_id)
            .unwrap();
        let run = s
            .start_member_message_run(
                session,
                Uuid::new_v4(),
                first.id,
                &selection(),
                &tool_limits(),
                message_id,
                2,
            )
            .unwrap();
        s.complete_member_run_progress(
            session,
            run.id,
            first.id,
            report,
            "stop",
            None,
            &MemberRunProgress::default(),
        )
        .unwrap();
        (message_id, run.id)
    };
    let (earlier, earlier_run) = finish(&mut storage, "first task");
    let current = HashMap::from([(first.id, earlier)]);
    let mut status = storage
        .team_wait_snapshot_for(session, None, 2, Some(&current), false)
        .unwrap();
    assert_eq!(status["members"].as_array().unwrap().len(), 1);
    assert_eq!(status["quota"], json!({"active":2, "max":2}));
    assert!(status["members"][0].get("untrusted_text").is_none());

    let (_, latest_run) = finish(&mut storage, "second task");
    let all = storage.team_wait_snapshot(session, None, 2).unwrap();
    assert_eq!(all["members"][0]["run_id"], json!(latest_run));
    assert_eq!(all["members"][0]["untrusted_text"], "second task");
    storage.add_team_wait_reports(session, &mut status).unwrap();
    assert_eq!(status["members"][0]["untrusted_text"], "first task");
    drop(storage);

    let storage = Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    let scoped = storage
        .team_wait_snapshot_for(
            session,
            Some(&[second.id, first.id]),
            2,
            Some(&current),
            true,
        )
        .unwrap();
    assert_eq!(scoped, status);
    assert_eq!(scoped["members"][0]["message_id"], json!(earlier));
    assert_eq!(scoped["members"][0]["run_id"], json!(earlier_run));
    let empty = storage
        .team_wait_snapshot_for(session, None, 2, Some(&HashMap::new()), true)
        .unwrap();
    assert_eq!(empty["members"], json!([]));
    let other = storage
        .team_wait_snapshot_for(session, Some(&[second.id]), 2, Some(&current), false)
        .unwrap();
    assert_eq!(other, empty);
    let mismatched = HashMap::from([(second.id, earlier)]);
    assert_eq!(
        storage
            .team_wait_snapshot_for(session, None, 2, Some(&mismatched), true)
            .unwrap_err()
            .code,
        NOT_FOUND
    );
}

#[test]
fn scoped_wait_retains_queued_and_stopped_deliveries_without_old_reports() {
    let (_root, mut storage, session, member) = fixture();
    storage.set_team_mode(session, true).unwrap();
    let message = Uuid::new_v4();
    storage
        .send_leader_message_from_main(session, member.id, "next", message)
        .unwrap();
    let current = HashMap::from([(member.id, message)]);
    let inspect = |s: &Storage| {
        s.team_wait_snapshot_for(session, Some(&[member.id]), 2, Some(&current), true)
            .unwrap()
    };
    let queued = inspect(&storage);
    assert_eq!(queued["members"][0]["status"], "queued");
    assert_eq!(queued["members"][0]["run_id"], Value::Null);
    assert_eq!(queued["members"][0]["untrusted_text"], Value::Null);
    storage.stop_member(session, member.id).unwrap();
    let stopped = inspect(&storage);
    assert_eq!(stopped["members"][0]["status"], "stopped");
    assert_eq!(stopped["members"][0]["error_code"], "member_stopped");
    assert_eq!(stopped["members"][0]["untrusted_text"], Value::Null);
    let active = storage
        .team_wait_snapshot_for(session, None, 2, Some(&current), false)
        .unwrap();
    assert_eq!(active["members"], json!([]));

    // New work can queue before this stopped member can reacquire its slot.
    let next = Uuid::new_v4();
    storage
        .send_leader_message_from_main(session, member.id, "retry", next)
        .unwrap();
    let dispatches = HashMap::from([(member.id, next)]);
    let resumed = storage
        .team_wait_snapshot_for(session, None, 2, Some(&dispatches), false)
        .unwrap();
    let row = &resumed["members"][0];
    assert_eq!(row["status"], "queued", "{resumed}");
    assert_eq!(row["member_status"], "stopped");
    assert_eq!(row["message_id"], json!(next));
    assert_eq!(resumed["quota"]["active"], 0);
    // The regular roster still lists active members only.
    assert_eq!(
        storage.team_wait_snapshot(session, None, 2).unwrap()["members"],
        json!([])
    );
}

#[test]
fn legacy_members_inherit_and_read_only_delivery_survives_restart() {
    let (root, storage, session, original) = fixture();
    legacy_schema::demote_schema_to(&storage.db, 39, "PRAGMA user_version=39;").unwrap();
    drop(storage);
    let reopen =
        || Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    let mut storage = reopen();
    assert_eq!(storage.member(session, original.id).unwrap(), original);
    assert!(!original.read_only);
    storage.set_team_mode(session, true).unwrap();
    let (reviewer, message, _) = storage
        .spawn_member_from_main(
            session,
            "reviewer",
            None,
            None,
            "",
            true,
            "Review only",
            2,
            Uuid::new_v4(),
        )
        .unwrap();
    drop(storage);

    let mut storage = reopen();
    storage.recover_team_dispatches("restarted").unwrap();
    let (pending, trigger) = storage
        .pending_member_delivery(session, &BTreeSet::new())
        .unwrap()
        .unwrap();
    assert_eq!(pending.id, reviewer.id);
    assert!(pending.read_only);
    assert_eq!(trigger, message.id);
    let roster = storage
        .team_wait_snapshot(session, Some(&[pending.id]), 2)
        .unwrap();
    assert_eq!(roster["members"][0]["read_only"], true);
}

#[test]
fn team_wait_lists_idle_workers_and_keeps_stopped_and_archived_workers_addressable() {
    let (_temp, mut storage, session, first) = fixture();
    let second = storage.create_member(session, "beta", None, "").unwrap();
    let both = storage.team_wait_snapshot(session, None, 2).unwrap();
    assert_eq!(both["members"].as_array().unwrap().len(), 2);
    assert_eq!(both["members"][0]["status"], "idle");
    assert_eq!(
        both["quota"],
        storage.team_member_quota(first.team_id, 2).unwrap()
    );

    storage.stop_member(session, first.id).unwrap();
    let remaining = storage.team_wait_snapshot(session, None, 2).unwrap();
    assert_eq!(remaining["members"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["members"][0]["member_id"], json!(second.id));
    assert_eq!(remaining["quota"], json!({"active":1,"max":2}));
    storage.archive_idle_member(session, second.id).unwrap();
    let empty = storage.team_wait_snapshot(session, None, 2).unwrap();
    assert_eq!(empty["members"], json!([]));
    assert_eq!(
        empty["quota"],
        storage.team_member_quota(first.team_id, 2).unwrap()
    );
    let selected = storage
        .team_wait_snapshot(session, Some(&[first.id, second.id]), 2)
        .unwrap();
    assert_eq!(selected["quota"], json!({"active":0,"max":2}));
    for (index, id) in [first.id, second.id].iter().enumerate() {
        assert_eq!(selected["members"][index]["member_id"], json!(id));
        assert_eq!(selected["members"][index]["member_status"], "stopped");
    }
}

#[test]
fn stopping_a_member_cancels_queued_work_without_blocking_later_archive() {
    let (_temp, mut storage, session, member) = fixture();
    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
    start_tool(&mut storage, session, member.id);
    storage
        .send_message(session, Some(leader), Some(member.id), "follow up")
        .unwrap();
    storage.stop_member(session, member.id).unwrap();
    assert!(storage.busy_member_ids(session).unwrap().is_empty());

    let fresh = storage
        .send_message(session, Some(leader), Some(member.id), "new task")
        .unwrap();
    assert!(
        storage
            .busy_member_ids(session)
            .unwrap()
            .contains(&member.id)
    );
    let run = storage
        .start_member_message_run(
            session,
            Uuid::new_v4(),
            member.id,
            &selection(),
            &tool_limits(),
            fresh.id,
            4,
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
            &MemberRunProgress::default(),
        )
        .unwrap();
    assert!(storage.busy_member_ids(session).unwrap().is_empty());
    storage.archive_idle_member(session, member.id).unwrap();
}

#[test]
fn stopped_member_releases_active_quota() {
    let (_temp, mut storage, session, member) = fixture();
    let error = storage
        .create_member_with_options(session, "beta", Some(&selection()), None, "beta", false, 1)
        .unwrap_err();
    assert_eq!(
        error.data.as_ref().and_then(|data| data["code"].as_str()),
        Some("team_member_limit_reached")
    );

    storage.stop_member(session, member.id).unwrap();
    let new_member = storage
        .create_member_with_options(session, "beta", Some(&selection()), None, "beta", false, 1)
        .unwrap();
    assert_eq!(new_member.status, MEMBER_STATUS_ACTIVE);
}

#[test]
fn stopped_member_wake_respects_active_quota() {
    let (_temp, mut storage, session, alpha) = fixture();
    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
    storage.stop_member(session, alpha.id).unwrap();
    storage
        .create_member_with_options(session, "beta", Some(&selection()), None, "beta", false, 1)
        .unwrap();
    let message = storage
        .send_message(session, Some(leader), Some(alpha.id), "wake")
        .unwrap();
    let error = storage
        .start_member_message_run(
            session,
            Uuid::new_v4(),
            alpha.id,
            &selection(),
            &tool_limits(),
            message.id,
            1,
        )
        .unwrap_err();
    assert_eq!(
        error.data.as_ref().and_then(|data| data["code"].as_str()),
        Some("team_member_limit_reached")
    );
}

#[test]
fn stopped_member_wake_rejects_active_duplicate_name_without_poisoning() {
    let (_temp, mut storage, session, alpha) = fixture();
    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
    storage.stop_member(session, alpha.id).unwrap();
    storage
        .create_member_with_options(
            session,
            "alpha",
            Some(&selection()),
            None,
            "replacement",
            false,
            8,
        )
        .unwrap();
    let message = storage
        .send_message(session, Some(leader), Some(alpha.id), "wake")
        .unwrap();
    let error = storage
        .start_member_message_run(
            session,
            Uuid::new_v4(),
            alpha.id,
            &selection(),
            &tool_limits(),
            message.id,
            8,
        )
        .unwrap_err();
    assert_eq!(error.code, crate::wire::CONFLICT);
    assert_eq!(
        error.data.as_ref().and_then(|data| data["code"].as_str()),
        Some("team_member_name_conflict")
    );
    assert!(!storage.is_poisoned());
    assert!(storage.members(session).is_ok());
}

#[test]
fn stop_member_notifies_leader_in_the_same_transaction() {
    let (_temp, mut storage, session, member) = fixture();
    let team = storage.team(session).unwrap().unwrap();
    let leader = team.leader_member_id;
    let run = start_tool(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
             VALUES (?1,?2,?3,?3,NULL,'assistant','last words','delivered',?4)",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                team.id.to_string(),
                member.id.to_string(),
                run.created_at
            ],
        )
        .unwrap();
    storage.stop_member(session, member.id).unwrap();
    let history = storage.messages(session, Some(leader), 10).unwrap();
    let notice = history
        .iter()
        .find(|message| message.content.contains(r#""kind":"member_stopped""#))
        .expect("stop must leave a parent-visible settlement notice");
    assert!(notice.content.contains(&run.id.to_string()));
    assert!(notice.content.contains(r#""reason":"member_stopped""#));
    assert!(notice.content.contains(r#""closing_text":"last words""#));
}

#[test]
fn stop_member_uses_latest_step_text_as_closing_text() {
    let (_temp, mut storage, session, member) = fixture();
    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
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
                "message":{"role":"assistant","content":"last words from the step","tool_calls":[]},
                "finish_reason":"tool_calls",
                "metadata":{}
            })),
            Some("tool_calls"),
            None,
            None,
        )
        .unwrap();

    storage.stop_member(session, member.id).unwrap();
    let history = storage.messages(session, Some(leader), 10).unwrap();
    let notice = history
        .iter()
        .find(|message| message.content.contains(r#""kind":"member_stopped""#))
        .expect("stop must leave a parent-visible settlement notice");
    let notice: Value = serde_json::from_str(&notice.content).unwrap();
    assert_eq!(notice["closing_text"], "last words from the step");
}

#[test]
fn quarantine_member_writes_finalizer_reason() {
    let (_temp, mut storage, session, member) = fixture();
    let leader = storage.team(session).unwrap().unwrap().leader_member_id;
    let run = start_tool(&mut storage, session, member.id);
    storage
        .quarantine_member_with_change(session, member.id)
        .unwrap();
    let history = storage.messages(session, Some(leader), 10).unwrap();
    let notice = history
        .iter()
        .find(|message| message.content.contains(r#""kind":"member_stopped""#))
        .expect("quarantine must leave a parent-visible notice");
    assert!(notice.content.contains(&run.id.to_string()));
    assert!(notice.content.contains(r#""reason":"finalizer_failed""#));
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

fn start_member_message(storage: &mut Storage, session: Uuid, run: &MemberRun) -> Uuid {
    let operation = Uuid::new_v4();
    storage
        .prepare_member_step(
            session,
            run.id,
            run.member_id,
            1,
            &json!({"model":"mock"}),
            &selection(),
            &json!([]),
            None,
        )
        .unwrap();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            run.member_id,
            1,
            operation,
            "share",
            "team.message",
            r#"{"content":"review","evidence":"ev.123456789abc"}"#,
            None,
        )
        .unwrap();
    storage
        .record_member_tool_prepared(
            session,
            run.id,
            run.member_id,
            1,
            operation,
            "plan-send",
            "allow",
            "unknown",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, run.member_id, 1, operation, None)
        .unwrap();
    operation
}

fn add_command_evidence(storage: &mut Storage, run: &MemberRun, call_id: Uuid, stderr: &str) {
    let outcome = json!({
        "status":"completed","effect":"confirmed","artifacts":[],
        "result":{"business_success":false,"scripts":[
            {"ordinal":0,"exit_code":7,"stdout":"","stderr":stderr}
        ]}
    });
    storage
        .db
        .execute(
            "INSERT INTO team_member_tool_calls
             (id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,
              arguments_raw,status,effect,result_json,created_at,started_at,finished_at)
             VALUES (?1,?2,?3,?4,1,?1,'command.execute',?5,'result','confirmed',?6,?7,?7,?7)",
            params![
                call_id.to_string(),
                run.team_id.to_string(),
                run.member_id.to_string(),
                run.id.to_string(),
                r#"{"executor":"sh","args":["-c","exit 7"]}"#,
                outcome.to_string(),
                now_timestamp()
            ],
        )
        .unwrap();
}

#[test]
fn member_message_evidence_retries_and_reopens_with_only_the_selected_command() {
    let (root, mut storage, session, member) = fixture();
    storage.set_team_mode(session, true).unwrap();
    let run = start_tool(&mut storage, session, member.id);
    let selected = Uuid::from_u128(0x123456789abc);
    add_command_evidence(&mut storage, &run, selected, "chosen-output");
    add_command_evidence(&mut storage, &run, Uuid::from_u128(1), "other-output");
    let operation = start_member_message(&mut storage, session, &run);
    let send = |s: &mut Storage, reference: &str| {
        s.send_member_message_from_run(
            session,
            run.id,
            member.id,
            "review",
            operation,
            Some(reference),
        )
    };
    let first = send(&mut storage, "ev.123456789abc").unwrap();
    assert!(first.inserted);
    assert!(first.message.content.contains("chosen-output"));
    assert!(first.message.content.contains(&selected.to_string()));
    assert!(!first.message.content.contains("other-output"));
    assert!(!send(&mut storage, "ev.123456789abc").unwrap().inserted);
    let changed = send(&mut storage, "ev.000000000001").unwrap_err();
    assert_eq!(
        changed.data.unwrap()["code"],
        "team_message_operation_reused"
    );
    drop(storage);
    // Restart immediately after the message commits, before any runtime notification.
    let mut storage =
        Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    let recovered = storage.recover_team_dispatches("restart").unwrap();
    assert_eq!(recovered.unknown_tools, 0);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    let send = calls.iter().find(|call| call.id == operation).unwrap();
    assert_eq!(send.status, "result");
    assert_eq!(send.effect.as_deref(), Some("confirmed"));
    assert_eq!(
        storage.team_message_source(session, operation).unwrap(),
        first.message
    );
    let inputs = storage.list_inputs(session).unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].content, first.message.content);
    assert_eq!(inputs[0].operation_id, operation);
}

#[test]
fn member_message_evidence_is_specific_to_one_command_in_the_sending_run() {
    let (_root, mut storage, session, member) = fixture();
    storage.set_team_mode(session, true).unwrap();
    let earlier = start_tool(&mut storage, session, member.id);
    add_command_evidence(&mut storage, &earlier, Uuid::from_u128(1), "earlier run");
    storage
        .complete_member_run_progress(
            session,
            earlier.id,
            member.id,
            "done",
            "stop",
            None,
            &run_progress(1),
        )
        .unwrap();
    let run = start_tool(&mut storage, session, member.id);
    let other = storage.create_member(session, "beta", None, "").unwrap();
    let sibling = start_tool(&mut storage, session, other.id);
    add_command_evidence(&mut storage, &sibling, Uuid::from_u128(2), "other member");
    add_command_evidence(&mut storage, &run, Uuid::from_u128(3), "same suffix");
    add_command_evidence(
        &mut storage,
        &run,
        Uuid::from_u128((1 << 64) | 3),
        "collision",
    );
    let operation = start_member_message(&mut storage, session, &run);
    for reference in [
        "ev.000000000001",
        "ev.000000000002",
        "ev.000000000003",
        "ev.0",
    ] {
        let err = storage
            .send_member_message_from_run(
                session,
                run.id,
                member.id,
                "report",
                operation,
                Some(reference),
            )
            .unwrap_err();
        assert_eq!(err.message, "invalid_team_evidence");
    }
    let plain = storage
        .send_member_message_from_run(session, run.id, member.id, "report", operation, None)
        .unwrap();
    assert!(plain.inserted);
    assert_eq!(plain.message.content, "report");
}

#[test]
fn member_message_evidence_rolls_back_with_the_send_receipt() {
    let (root, mut storage, session, member) = fixture();
    storage.set_team_mode(session, true).unwrap();
    let run = start_tool(&mut storage, session, member.id);
    add_command_evidence(&mut storage, &run, Uuid::from_u128(1), "result");
    storage
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER reject_send_result BEFORE UPDATE OF status ON team_member_tool_calls
             WHEN NEW.tool_name='team.message' AND NEW.status='result'
             BEGIN SELECT RAISE(ABORT,'receipt fault'); END;",
        )
        .unwrap();
    let operation = start_member_message(&mut storage, session, &run);
    let error = storage
        .send_member_message_from_run(
            session,
            run.id,
            member.id,
            "report",
            operation,
            Some("ev.000000000001"),
        )
        .unwrap_err();
    assert_eq!(error.code, STORAGE_ERROR);
    drop(storage);
    let storage = Storage::open(&root.path().join("data"), &root.path().join("workspace")).unwrap();
    assert_eq!(
        storage
            .team_message_source(session, operation)
            .unwrap_err()
            .code,
        NOT_FOUND
    );
    assert!(storage.list_inputs(session).unwrap().is_empty());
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
        "interrupted"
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
    let ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
    let names = ["file.read", "file.read", "git_diff", "team.message"];
    for (index, id) in ids.iter().enumerate() {
        storage
            .record_member_tool_intent(
                session,
                run.id,
                member.id,
                1,
                *id,
                &format!("call-{index}"),
                names[index],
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
        .record_member_tool_prepared(
            session, run.id, member.id, 1, ids[3], "p3", "allow", "unknown", None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, ids[2], None)
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, ids[3], None)
        .unwrap();
    let first = storage.recover_team_dispatches("epoch").unwrap();
    assert_eq!(first.orphaned_runs, 1);
    assert_eq!(first.interrupted_tools, 3);
    assert_eq!(first.unknown_tools, 1);
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.status == "interrupted")
            .count(),
        3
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
fn tool_progress_fails_closed_without_limits() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    storage
        .db
        .execute(
            "UPDATE team_member_runs SET limits_json=NULL WHERE id=?1",
            [run.id.to_string()],
        )
        .unwrap();
    // Step admission no longer reads count limits; a legacy run without stored
    // limits can still prepare, while progress finalization stays fail-closed.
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
fn member_step_tool_intent_and_progress_ignore_retired_count_limits() {
    let (_root, mut storage, session, member) = fixture();
    let mut limits = tool_limits();
    limits["max_steps"] = json!(1);
    limits["max_requests"] = json!(1);
    limits["max_tool_calls"] = json!(1);
    let run = start_tool_with_limits(&mut storage, session, member.id, &limits);
    for step_index in [1, 2] {
        let step = storage
            .prepare_member_step(
                session,
                run.id,
                member.id,
                step_index,
                &json!({"model":"mock"}),
                &selection(),
                &json!([]),
                None,
            )
            .unwrap();
        assert_eq!(step.step_index, step_index);
    }
    for provider_tool_id in ["call-1", "call-2"] {
        storage
            .record_member_tool_intent(
                session,
                run.id,
                member.id,
                2,
                Uuid::new_v4(),
                provider_tool_id,
                "file.read",
                "{}",
                None,
            )
            .unwrap();
    }
    let progress = MemberRunProgress {
        steps_used: 2,
        requests_used: 2,
        tools_used: 2,
        active_ms: 1,
    };
    storage
        .complete_member_run_progress(session, run.id, member.id, "done", "stop", None, &progress)
        .unwrap();
}

#[test]
fn v11_reopen_adds_v12_defaults_without_fabricating_rows() {
    let (_root, mut storage, session, member) = fixture();
    let task_id = storage.seed_test_auto_task(session).unwrap();
    let _ = task_id;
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
        .find(|candidate| candidate.id == task_id)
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
    let limits = tool_limits();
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
fn budget_rejection_survives_a_progress_failure_finalizer() {
    let (_root, mut storage, session, member) = fixture();
    let limits = tool_limits();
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
fn confirmed_partial_command_requires_completed_scripts_and_an_unstarted_tail() {
    let (_root, mut storage, session, member) = fixture();
    let run = start_tool(&mut storage, session, member.id);
    record_tool_response(&mut storage, session, run.id, member.id, &json!({}));
    for (name, status) in [
        ("command.execute", "failed"),
        ("command.execute", "cancelled"),
        ("file.write", "failed"),
    ] {
        let id = Uuid::new_v4();
        storage
            .record_member_tool_intent(
                session,
                run.id,
                member.id,
                1,
                id,
                &id.to_string(),
                name,
                "{}",
                None,
            )
            .unwrap();
        storage
            .record_member_tool_prepared(
                session, run.id, member.id, 1, id, "p", "allow", "unknown", None,
            )
            .unwrap();
        storage
            .record_member_tool_started(session, run.id, member.id, 1, id, None)
            .unwrap();
        let mut record = |scripts: Value, tail: Value| {
            storage.record_member_tool_result(
                session,
                run.id,
                member.id,
                1,
                id,
                &json!({"status":status,"effect":"confirmed","result":{
                    "business_success":false,"scripts":scripts,"not_started":tail
                }}),
                "confirmed",
                false,
                None,
            )
        };
        let done = json!([{"ordinal":0,"business_success":true,"reaped":true}]);
        let tail = json!([{"ordinal":1,"status":"not_started"}]);
        assert!(record(json!([]), tail.clone()).is_err());
        assert!(record(done.clone(), json!([])).is_err());
        assert!(record(json!([{"business_success":false}]), tail.clone()).is_err());
        let result = record(done, tail);
        if name == "command.execute" {
            assert_eq!(result.unwrap().effect.as_deref(), Some("confirmed"));
        } else {
            assert!(result.is_err());
        }
    }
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
    crate::storage::legacy_schema::demote_schema_to(
        &storage.db,
        12,
        "ALTER TABLE team_member_tool_calls DROP COLUMN counted; PRAGMA user_version=12;",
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
    let arguments = format!(
        r#"{{"path":"{}"}}"#,
        "x".repeat(MAX_MEMBER_TOOL_ARGUMENT_BYTES)
    );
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
    let limits = tool_limits();
    let run = start_tool_with_limits(&mut storage, session, member.id, &limits);
    let provider_id = "q".repeat(300);
    let tool_name = "n".repeat(200);
    let arguments = "a".repeat(MAX_MEMBER_TOOL_ARGUMENT_BYTES + 1);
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
    let effectful_id = Uuid::new_v4();
    storage
        .record_member_tool_intent(
            session,
            run.id,
            member.id,
            1,
            effectful_id,
            "effectful",
            "team.message",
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
            effectful_id,
            "plan-effectful",
            "allow",
            "unknown",
            None,
        )
        .unwrap();
    storage
        .record_member_tool_started(session, run.id, member.id, 1, effectful_id, None)
        .unwrap();

    storage.stop_member(session, member.id).unwrap();
    let calls = storage
        .member_tool_calls(session, run.id, member.id)
        .unwrap();
    assert_eq!(calls.len(), 3);
    let started = calls
        .iter()
        .find(|call| call.provider_tool_id == "started")
        .unwrap();
    assert_eq!(started.status, "interrupted");
    assert_eq!(started.effect.as_deref(), Some("none"));
    let effectful = calls
        .iter()
        .find(|call| call.provider_tool_id == "effectful")
        .unwrap();
    assert_eq!(effectful.status, "unknown");
    assert_eq!(effectful.effect.as_deref(), Some("unknown"));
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
    let arguments = "z".repeat(MAX_MEMBER_TOOL_ARGUMENT_BYTES + 1);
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
            MAX_TEAM_MEMBERS,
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
    let scoped = storage
        .team_wait_snapshot_for(
            session,
            None,
            2,
            Some(&HashMap::from([(member.id, message.id)])),
            true,
        )
        .unwrap();
    assert_eq!(scoped["members"][0]["status"], "orphaned");
    assert_eq!(scoped["members"][0]["run_id"], json!(run.id));
    assert_eq!(scoped["members"][0]["untrusted_text"], Value::Null);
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
