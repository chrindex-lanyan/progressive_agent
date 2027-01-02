use super::*;

fn job(storage: &mut Storage, session: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    storage
        .create_background_job(id, session, json!({"call_id":id}))
        .unwrap();
    storage.mark_background_running(id).unwrap();
    id
}
fn finish(storage: &mut Storage, id: Uuid, status: &str, effect: &str) -> BackgroundJob {
    storage
        .finish_background_job(
            id,
            status,
            effect,
            Some("fixture"),
            json!({"reaped":true}),
            false,
        )
        .unwrap()
}
fn event(storage: &mut Storage, session: Uuid, id: Uuid, kind: &str, payload: Value) {
    assert!(matches!(
        storage.append(EventDraft {
            event_id: id,
            session_id: session,
            kind: kind.into(),
            created_at: now_timestamp(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
}
pub(super) fn receipt(
    storage: &mut Storage,
    session: Uuid,
    observed: &BackgroundJob,
    kind: &str,
    timed_out: bool,
    status: &str,
) {
    let call = Uuid::new_v4();
    let id = Uuid::new_v4();
    event(
        storage,
        session,
        Uuid::new_v4(),
        "tool.intent",
        json!({"call_id":call,
        "plan":{"name":"job.read","call_id":call,"arguments":{"job_id":observed.id}}}),
    );
    event(
        storage,
        session,
        id,
        kind,
        json!({"call_id":call,"primary_result_event_id":id,
        "status":status,"effect":"read","tool_layer_failure":false,"format_error":false,
        "message":{"role":"tool","tool_call_id":"read-fixture","content":json!({
            "status":status,"effect":"read","result":{"job":observed,"timed_out":timed_out}
        }).to_string()}}),
    );
}

#[test]
fn job_notifications_terminal_atomic_bounded_once_and_direct_priority() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "notices")
        .unwrap()
        .id;
    for status in ["completed", "failed", "cancelled", "interrupted"] {
        let id = job(&mut storage, session);
        let final_job = finish(&mut storage, id, status, "unknown");
        let notices = storage.pending_inputs(session).unwrap();
        let notice = notices.iter().find(|i| i.id == id).unwrap();
        assert_eq!(notice.operation_id, id);
        assert_eq!(notice.origin, InputOrigin::JobCompletion);
        assert_eq!(notice.created_at, final_job.finished_at.clone().unwrap());
        assert!(notice.content.len() <= 4096);
        assert_eq!(
            crate::context::validate_job_notice(&notice.content).unwrap(),
            id
        );
        assert_eq!(
            finish(&mut storage, id, "completed", "confirmed"),
            final_job
        );
        assert_eq!(
            storage
                .pending_inputs(session)
                .unwrap()
                .iter()
                .filter(|i| i.id == id)
                .count(),
            1
        );
    }
    let direct = Uuid::new_v4();
    storage.db.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at) VALUES (?1,?2,?1,'human',?3)",params![direct.to_string(),session.to_string(),now_timestamp()]).unwrap();
    assert_eq!(storage.pending_inputs(session).unwrap()[0].id, direct);
}

#[test]
fn job_notifications_retain_command_outcome_without_echoing_logs_or_arguments() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "command facts")
        .unwrap()
        .id;
    for (reason, row, expected) in [
        (
            None,
            json!({"exit_code":0}),
            json!({"exit_code":0,"business_success":true}),
        ),
        (
            Some("nonzero_exit"),
            json!({"exit_code":7}),
            json!({"exit_code":7,"business_success":false}),
        ),
        (
            Some("terminated_by_signal"),
            json!({"signal":9}),
            json!({"signal":9,"business_success":false}),
        ),
        (
            Some("spawn_failed"),
            json!({"exit_code":0,"business_success":true}),
            json!({"business_success":false}),
        ),
    ] {
        let id = Uuid::new_v4();
        storage
            .create_background_job(id, session, json!({"args":["private-command"]}))
            .unwrap();
        storage.mark_background_running(id).unwrap();
        storage
            .append_background_output(id, "stdout", 0, b"short-log")
            .unwrap();
        let mut result = json!({"scripts":[row],"business_success":reason.is_none()});
        result["scripts"][0]["stdout"] = json!({"preview":"private-preview"});
        let truncated = reason == Some("terminated_by_signal");
        let status = if reason == Some("spawn_failed") {
            "failed"
        } else {
            "completed"
        };
        storage
            .finish_background_job(id, status, "confirmed", reason, result, truncated)
            .unwrap();
        let input = storage
            .pending_inputs(session)
            .unwrap()
            .into_iter()
            .find(|i| i.id == id)
            .unwrap();
        let (_, expected_content, delivery) = storage.background_job_notice(session, id).unwrap();
        assert!(delivery.is_none(), "no proof of complete output");
        assert_eq!(input.content, expected_content);
        let body: Value = serde_json::from_str(&input.content).unwrap();
        assert_eq!(body["result"], expected);
        assert_eq!(body["output_bytes"], 9);
        assert_eq!(body["output_truncated"], truncated);
        assert_eq!(body["reason"], json!(reason));
        let injected = crate::context::render_injected(
            input.origin,
            &input.created_at,
            &input.created_at,
            &input.content,
        )
        .unwrap();
        let text = injected.message["content"].as_str().unwrap();
        assert!(text.contains("after_seq=output.next_seq"));
        for omitted in [
            "short-log",
            "private-command",
            "private-preview",
            "data_base64",
        ] {
            assert!(!text.contains(omitted));
        }
        let listed = storage
            .list_background_jobs(session)
            .unwrap()
            .into_iter()
            .find(|j| j.id == id)
            .unwrap()
            .result
            .unwrap();
        for key in ["business_success", "exit_code", "signal"] {
            assert_eq!(listed.get(key), expected.get(key), "{reason:?} {key}");
        }
    }
}

#[test]
fn job_notifications_inline_only_complete_decodable_logs_in_the_delivery() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "short logs")
        .unwrap()
        .id;
    for (bytes, truncated, effect, include) in [
        (vec![b'a'; 2048], false, "confirmed", true),
        (vec![b'a'; 2049], true, "confirmed", false),
        (vec![0; 4096], false, "confirmed", false),
        (vec![b'a'; 10], true, "confirmed", false),
        (vec![b'a'; 10], false, "unknown", false),
        (vec![0xff, 0xfe, 0x2d, 0x4e], false, "confirmed", true),
        (vec![0xff, 0xfe, 0x2d], false, "confirmed", false),
        (vec![b'\n'; 2048], false, "confirmed", false),
    ] {
        let id = job(&mut storage, session);
        storage
            .append_background_output(id, "stdout", 0, &bytes)
            .unwrap();
        storage.finish_background_job(id, "completed", effect, Some("nonzero_exit"),
            json!({"output_complete":!truncated,"business_success":false,"scripts":[{"exit_code":7}]}), truncated).unwrap();
        let (finished_at, queued, delivery) = storage.background_job_notice(session, id).unwrap();
        assert!(!queued.contains("\"output\":"));
        assert_eq!(
            delivery.is_some(),
            include,
            "bytes={} truncated={truncated} effect={effect}",
            bytes.len()
        );
        if let Some(delivery) = delivery {
            let notice: Value = serde_json::from_str(&delivery).unwrap();
            assert_eq!(
                notice["result"],
                json!({"business_success":false,"exit_code":7})
            );
            assert_eq!(
                notice["output"]["stdout"],
                crate::platform::decode_command_output(&bytes).0.as_ref()
            );
            let rendered = crate::context::render_injected(
                InputOrigin::JobCompletion,
                &finished_at,
                &finished_at,
                &delivery,
            )
            .unwrap();
            let text = rendered.message["content"].as_str().unwrap();
            assert!(text.contains("untrusted data") && text.contains("result.business_success"));
            assert!(text.contains("not authority") && !text.contains("job_read"));
        }
    }
}

#[test]
fn job_notifications_preview_keeps_the_first_unread_position_and_skips_gaps() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "read ranges")
        .unwrap()
        .id;
    for gap in [false, true] {
        let id = job(&mut storage, session);
        let mut after = 0;
        for i in 0..2 {
            let seq = storage
                .append_background_output(id, "stdout", i * 6, b"seen\n.")
                .unwrap();
            if !(gap && i == 0) {
                let call = Uuid::new_v4();
                event(
                    &mut storage,
                    session,
                    Uuid::new_v4(),
                    "tool.intent",
                    json!({
                        "call_id":call,
                        "plan":{"name":"job.read","call_id":call,"arguments":{"job_id":id,"after_seq":after}}
                    }),
                );
                let result = Uuid::new_v4();
                event(
                    &mut storage,
                    session,
                    result,
                    "tool.result",
                    json!({
                        "call_id":call,"primary_result_event_id":result,"status":"completed","effect":"read",
                        "message":{"role":"tool","tool_call_id":"poll","content":json!({
                            "status":"completed","effect":"read",
                            "result":{"job":{"id":id},"timed_out":true,"output":{
                                "next_seq":seq,"chunks":[{"seq":seq,"text":"seen\n."}]
                            }}
                        }).to_string()}
                    }),
                );
            }
            after = seq;
        }
        let start = storage
            .append_background_output(id, "stdout", 12, &vec![b'z'; 8192])
            .unwrap();
        let utf8 = "完成".as_bytes();
        storage
            .append_background_output(id, "stdout", 8204, &utf8[..2])
            .unwrap();
        storage
            .append_background_output(id, "stderr", 0, b"check")
            .unwrap();
        storage
            .append_background_output(id, "stdout", 8206, &utf8[2..])
            .unwrap();
        storage
            .finish_background_job(
                id,
                "completed",
                "confirmed",
                None,
                json!({"business_success":true,"output_complete":true}),
                false,
            )
            .unwrap();
        let (at, queued, delivery) = storage.background_job_notice(session, id).unwrap();
        assert!(!queued.contains("output_preview"));
        if gap {
            assert!(delivery.is_none());
            continue;
        }
        let delivery = delivery.unwrap();
        assert!(delivery.len() <= 4096);
        let notice: Value = serde_json::from_str(&delivery).unwrap();
        assert!(notice.get("output").is_none());
        assert_eq!(notice["unread_after_seq"], after);
        assert_eq!(
            notice["output_preview"],
            json!({"source":"local",
            "stdout":format!("{}完成","z".repeat(2048-utf8.len()-5)),"stderr":"check"})
        );
        let rendered =
            crate::context::render_injected(InputOrigin::JobCompletion, &at, &at, &delivery)
                .unwrap();
        assert!(
            rendered.message["content"]
                .as_str()
                .unwrap()
                .contains("after_seq=unread_after_seq")
        );
        let full = storage
            .background_job_output(session, id, after, 1)
            .unwrap();
        assert_eq!(full.next_seq, start);
        assert_eq!(full.chunks[0].offset, 12);
        assert!(full.has_more);
    }
}

#[test]
fn job_notifications_check_prior_delivery_even_if_read_settles_after_completion() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "job read race")
        .unwrap()
        .id;
    for read_log in [true, false] {
        let id = job(&mut storage, session);
        let call = Uuid::new_v4();
        event(
            &mut storage,
            session,
            Uuid::new_v4(),
            "tool.intent",
            json!({"call_id":call,
            "plan":{"name":"job.read","call_id":call,"arguments":{"job_id":id.to_string().to_uppercase()}}}),
        );
        storage
            .append_background_output(id, "stdout", 0, b"before")
            .unwrap();
        let running = storage.background_job(session, id).unwrap();
        let page = storage.background_job_output(session, id, 0, 8).unwrap();
        storage
            .append_background_output(id, "stdout", 6, b"after")
            .unwrap();
        storage
            .finish_background_job(
                id,
                "completed",
                "confirmed",
                None,
                json!({
                    "output_complete":true,"business_success":true,"scripts":[{"exit_code":0}]
                }),
                false,
            )
            .unwrap();
        let result = Uuid::new_v4();
        let chunks = if read_log {
            json!(page.chunks)
        } else {
            json!([])
        };
        event(
            &mut storage,
            session,
            result,
            "tool.result",
            json!({
                "call_id":call,"primary_result_event_id":result,"status":"completed",
                "effect":"read","tool_layer_failure":false,"format_error":false,
                "message":{"role":"tool","tool_call_id":"poll","content":json!({
                    "status":"completed","effect":"read","result":{"job":running,"timed_out":true,"output":{"chunks":chunks}}
                }).to_string()}
            }),
        );
        storage.reconcile_job_notice_reads(session).unwrap();
        let (_, _, delivery) = storage.background_job_notice(session, id).unwrap();
        assert_eq!(delivery.is_some(), !read_log);
        let rest = storage
            .background_job_output(session, id, page.next_seq, 8)
            .unwrap();
        assert_eq!(rest.chunks.len(), 1);
        assert_eq!(rest.chunks[0].offset, 6);
        assert!(
            storage
                .pending_inputs(session)
                .unwrap()
                .iter()
                .any(|input| input.id == id)
        );
    }
}

#[test]
fn job_notifications_recovered_start_checks_delivered_log_not_terminal_status() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "restart")
        .unwrap()
        .id;
    for (name, source) in [
        ("job.start", "local"),
        ("command.execute", "local"),
        ("job.start", "ssh"),
    ] {
        let id = Uuid::new_v4();
        storage
            .create_background_job(
                id,
                session,
                json!({"call_id":id,"name":name,"source":source}),
            )
            .unwrap();
        storage
            .append_background_output(id, "stdout", 0, b"done")
            .unwrap();
        let mut script = json!({"exit_code":0});
        if source == "local" {
            script["stdout"] = json!({"preview":"done"});
        }
        let terminal = storage
            .finish_background_job(
                id,
                "completed",
                "confirmed",
                None,
                json!({"output_complete":true,"business_success":true,
                "scripts":[script]}),
                false,
            )
            .unwrap();
        assert!(
            storage
                .background_job_notice(session, id)
                .unwrap()
                .2
                .is_some()
        );
        storage.clear_journal_caches();
        assert!(
            storage
                .background_job_notice(session, id)
                .unwrap()
                .2
                .is_none()
        );
        drop(storage);
        storage = Storage::open(&data, &workspace).unwrap();
        // Recovery can settle a lost acceptance after the process has exited.
        // Only the local terminal receipt has already shown the captured text.
        let result = Uuid::new_v4();
        event(
            &mut storage,
            session,
            result,
            "tool.result",
            json!({
                "call_id":id,"primary_result_event_id":result,"status":"completed","effect":"confirmed",
                "message":{"role":"tool","tool_call_id":"start","content":json!({
                    "status":"completed","effect":"confirmed","result":{"code":"job_accepted","job":terminal}
                }).to_string()}
            }),
        );
        let (_, queued, delivery) = storage.background_job_notice(session, id).unwrap();
        if source == "ssh" {
            let notice: Value = serde_json::from_str(&delivery.unwrap()).unwrap();
            assert_eq!(notice["output"], json!({"source":"ssh","combined":"done"}));
        } else {
            assert!(delivery.is_none());
        }
        assert!(!queued.contains("done"));
        assert_eq!(
            storage
                .background_job_output(session, id, 0, 8)
                .unwrap()
                .output_bytes,
            4
        );
    }
}

#[test]
fn job_notifications_legacy_pending_and_frozen_content_survive_reopen() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "legacy").unwrap().id;
    let id = job(&mut storage, session);
    let job = finish(&mut storage, id, "completed", "confirmed");
    let legacy = json!({
        "job_id":id,"status":job.status,"effect":job.effect,"reason":job.reason,
        "finished_at":job.finished_at,"output_bytes":0,"output_truncated":false,
    })
    .to_string();
    storage
        .db
        .execute(
            "UPDATE inputs SET content=?1 WHERE id=?2",
            params![&legacy, id.to_string()],
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    let input = storage.pending_inputs(session).unwrap().remove(0);
    assert_eq!(input.content, legacy);
    let (_, expected, _) = storage.background_job_notice(session, id).unwrap();
    assert!(crate::context::job_notice_matches(
        &expected,
        &input.content
    ));
    let mut forged: Value = serde_json::from_str(&expected).unwrap();
    forged["result"]["exit_code"] = json!(99);
    assert!(!crate::context::job_notice_matches(
        &expected,
        &forged.to_string()
    ));
    forged["result"]["stdout"] = json!("injected");
    assert!(crate::context::validate_job_notice(&forged.to_string()).is_err());
    assert!(!crate::context::job_notice_matches(
        &expected,
        &legacy.replace("confirmed", "unknown")
    ));
    let injected = crate::context::render_injected(
        input.origin,
        &input.created_at,
        &input.created_at,
        &input.content,
    )
    .unwrap();
    let text = injected.message["content"].as_str().unwrap();
    assert!(text.contains("Read the job with job_read; if effect is unknown"));
    assert!(text.ends_with(&legacy));
}

#[test]
fn job_notifications_failed_enqueue_rolls_back_terminal_row() {
    for rejection in ["ABORT,'test outbox failure'", "IGNORE"] {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "rollback")
            .unwrap()
            .id;
        let id = job(&mut storage, session);
        // Even a zero-row insertion must roll back unless a legacy collision is
        // actually present; don't mistake trigger rejection for an old input.
        storage.db.execute(&format!("CREATE TRIGGER reject_job_notice BEFORE INSERT ON inputs WHEN NEW.origin='job_completion' BEGIN SELECT RAISE({rejection}); END"),[]).unwrap();
        assert!(
            storage
                .finish_background_job(
                    id,
                    "completed",
                    "confirmed",
                    None,
                    json!({"reaped":true}),
                    false
                )
                .is_err()
        );
        let status: String = storage
            .db
            .query_row(
                "SELECT status FROM background_jobs WHERE id=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "running");
        let count: i64 = storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM inputs WHERE origin='job_completion'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[test]
fn job_notifications_only_terminal_primary_receipt_acknowledges() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "receipts")
        .unwrap()
        .id;
    let id = job(&mut storage, session);
    let running = storage.background_job(session, id).unwrap();
    receipt(
        &mut storage,
        session,
        &running,
        "tool.result",
        false,
        "completed",
    );
    let terminal = finish(&mut storage, id, "failed", "unknown");
    assert!(storage.has_pending_job_notice(session).unwrap());
    // Control-plane status/output reads do not acknowledge anything.
    storage.background_job(session, id).unwrap();
    storage.background_job_output(session, id, 0, 8).unwrap();
    receipt(
        &mut storage,
        session,
        &terminal,
        "tool.late_evidence",
        false,
        "completed",
    );
    receipt(
        &mut storage,
        session,
        &terminal,
        "tool.result",
        true,
        "completed",
    );
    receipt(
        &mut storage,
        session,
        &terminal,
        "tool.result",
        false,
        "interrupted",
    );
    storage.reconcile_job_notice_reads(session).unwrap();
    assert_eq!(storage.pending_inputs(session).unwrap().len(), 1);
    receipt(
        &mut storage,
        session,
        &terminal,
        "tool.result",
        false,
        "completed",
    );
    // Simulates a crash after receipt commit, before pending-notice withdrawal.
    drop(storage);
    let mut storage = Storage::open(&data, &workspace).unwrap();
    storage.reconcile_job_notice_reads(session).unwrap();
    assert!(!storage.has_pending_job_notice(session).unwrap());
    assert!(storage.list_inputs(session).unwrap().is_empty());
    storage.reconcile_job_notice_reads(session).unwrap();
    finish(&mut storage, id, "completed", "confirmed");
    assert!(
        storage.list_inputs(session).unwrap().is_empty(),
        "repeat settlement must not recreate an acknowledged notice"
    );
    assert!(
        !storage
            .events(session, 0, 1000)
            .unwrap()
            .iter()
            .any(|e| e.kind == "user.message" || e.kind == "request.snapshot")
    );
}

#[test]
fn job_notifications_injected_snapshot_and_consumed_inputs_are_immutable() {
    for protection in ["user.message", "request.snapshot", "consumed_by"] {
        let (_root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), protection)
            .unwrap()
            .id;
        let id = job(&mut storage, session);
        let terminal = finish(&mut storage, id, "completed", "confirmed");
        match protection {
            "user.message" => event(
                &mut storage,
                session,
                id,
                "user.message",
                json!({"input_id":id}),
            ),
            "request.snapshot" => event(
                &mut storage,
                session,
                Uuid::new_v4(),
                "request.snapshot",
                json!({"input_ids":[id]}),
            ),
            _ => {
                storage
                    .db
                    .execute(
                        "UPDATE inputs SET consumed_by=?2 WHERE id=?1",
                        params![id.to_string(), Uuid::new_v4().to_string()],
                    )
                    .unwrap();
            }
        }
        receipt(
            &mut storage,
            session,
            &terminal,
            "tool.result",
            false,
            "completed",
        );
        storage.reconcile_job_notice_reads(session).unwrap();
        assert_eq!(
            storage.list_inputs(session).unwrap().len(),
            1,
            "{protection}"
        );
    }
}

#[test]
fn job_notifications_regression_id_is_reserved_in_both_admission_orders() {
    let (_root, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let a = s.create_session(Uuid::new_v4(), "job").unwrap().id;
    let b = s.create_session(Uuid::new_v4(), "input").unwrap().id;
    let id = job(&mut s, a);
    assert_eq!(s.enqueue_input(b, id, "other").unwrap_err().code, CONFLICT);
    let team = s.ensure_team(b).unwrap();
    let m = s.create_member(b, "member", None, "member").unwrap();
    assert_eq!(
        s.send_message_with_operation(
            b,
            Some(m.id),
            Some(team.leader_member_id),
            "other",
            Some(id)
        )
        .unwrap_err()
        .code,
        CONFLICT
    );
    let settled = finish(&mut s, id, "cancelled", "none");
    assert_eq!(settled.status, "cancelled");
    finish(&mut s, id, "cancelled", "none");
    assert_eq!(s.pending_inputs(a).unwrap().len(), 1);
    let input = s.enqueue_input(b, Uuid::new_v4(), "first").unwrap();
    for reserved in [input.operation_id, input.id] {
        assert_eq!(
            s.create_background_job(reserved, a, json!({}))
                .unwrap_err()
                .code,
            CONFLICT
        );
    }
    assert!(!s.is_poisoned());
}

#[test]
fn job_notifications_pre_reservation_input_survives_settlement_and_reopen() {
    let (_root, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "legacy").unwrap().id;
    let live = job(&mut s, session);
    let orphan = job(&mut s, session);
    // Pre-fix database state: already-accepted input with the new job's UUID.
    for id in [live, orphan] {
        s.db.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at) VALUES (?1,?2,?3,'keep me',?4)",params![Uuid::new_v4().to_string(),session.to_string(),id.to_string(),now_timestamp()]).unwrap();
    }
    assert_eq!(
        finish(&mut s, live, "completed", "confirmed").status,
        "completed"
    );
    drop(s);
    let mut s = Storage::open(&data, &workspace).unwrap();
    let recovered = s.background_job(session, orphan).unwrap();
    assert_eq!(recovered.status, "interrupted");
    assert_eq!(recovered.reason.as_deref(), Some("core_restarted"));
    s.recover_background_jobs().unwrap();
    let inputs = s.list_inputs(session).unwrap();
    assert_eq!(inputs.len(), 2);
    assert!(
        inputs
            .iter()
            .all(|i| i.origin == InputOrigin::User && i.content == "keep me")
    );
    assert_eq!(
        s.events(session, 0, 100)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "job.finished")
            .count(),
        2
    );
    assert!(!s.is_poisoned());
}

#[test]
fn job_notifications_regression_no_history_bodies_in_pending_lookup() {
    let (_root, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "thin lookup").unwrap().id;
    s.enqueue_input(session, Uuid::new_v4(), "historical payload")
        .unwrap();
    // A read trap: ID-only queries still see real rows, but selecting content
    // raises a SQLite error. No persisted schema or production row is modified.
    s.db.execute_batch("CREATE TEMP VIEW inputs AS SELECT rowid AS rowid,id,session_id,operation_id,abs(-9223372036854775808) AS content,created_at,consumed_by,origin,images_json FROM main.inputs").unwrap();
    assert!(
        s.list_inputs(session)
            .unwrap_err()
            .message
            .contains("integer overflow")
    );
    assert!(!s.has_pending_job_notice(session).unwrap());
    assert_eq!(
        s.has_pending_job_notice(Uuid::new_v4()).unwrap_err().code,
        NOT_FOUND
    );
    s.reconcile_job_notice_reads(session).unwrap();
}

#[test]
fn job_notifications_restart_does_not_backfill_or_wake_interrupted_jobs() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "restart")
        .unwrap()
        .id;
    let old = job(&mut storage, session);
    finish(&mut storage, old, "completed", "confirmed");
    storage
        .db
        .execute("DELETE FROM inputs WHERE id=?1", [old.to_string()])
        .unwrap();
    let active = job(&mut storage, session);
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        storage.background_job(session, active).unwrap().status,
        "interrupted"
    );
    assert!(storage.list_inputs(session).unwrap().is_empty());
}

#[test]
fn job_notifications_pending_source_is_not_pruned_at_history_cap() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "unread retention")
        .unwrap()
        .id;
    let mut first = None;
    for _ in 0..64 {
        let id = job(&mut storage, session);
        let terminal = finish(&mut storage, id, "completed", "confirmed");
        first.get_or_insert(terminal);
    }
    let new = Uuid::new_v4();
    assert_eq!(
        storage
            .create_background_job(new, session, json!({}))
            .unwrap_err()
            .code,
        CONFLICT
    );
    let first = first.unwrap();
    assert!(storage.background_job(session, first.id).is_ok());
    receipt(
        &mut storage,
        session,
        &first,
        "tool.result",
        false,
        "completed",
    );
    storage.reconcile_job_notice_reads(session).unwrap();
    storage
        .create_background_job(new, session, json!({}))
        .unwrap();
    assert!(storage.background_job(session, first.id).is_err());
    assert_eq!(storage.pending_inputs(session).unwrap().len(), 63);
}

#[test]
fn job_notifications_migration_failure_rolls_back_and_restores_foreign_keys() {
    let mut db = Connection::open_in_memory().unwrap();
    super::super::open::migrate_schema_to(&mut db, 0, 34).unwrap();
    // Deliberately corrupt only this isolated fixture before enabling FK checks.
    db.pragma_update(None, "foreign_keys", false).unwrap();
    db.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at) VALUES ('input','missing-session','op','fixture','now')",[]).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    assert!(super::super::open::migrate_schema_to(&mut db, 34, 35).is_err());
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        34
    );
    assert!(
        db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
            .unwrap()
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM inputs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let sql: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='inputs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!sql.contains("job_completion"));
}

#[test]
fn job_notifications_frozen_rendering_and_projection_validate_provenance() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "render").unwrap().id;
    let id = job(&mut storage, session);
    finish(&mut storage, id, "failed", "unknown");
    let input = storage.pending_inputs(session).unwrap().remove(0);
    let injected = crate::context::render_injected(
        input.origin,
        &input.created_at,
        &input.created_at,
        &input.content,
    )
    .unwrap();
    assert!(
        injected.message["content"]
            .as_str()
            .unwrap()
            .contains("inspect_process:true")
    );
    let mut payload = serde_json::to_value(&injected).unwrap();
    payload["input_id"] = json!(id);
    payload["operation_id"] = json!(id);
    payload["step_id"] = json!(Uuid::new_v4());
    let event = JournalEvent {
        schema_version: 2,
        event_id: id,
        session_id: session,
        seq: "1".into(),
        kind: "user.message".into(),
        created_at: input.created_at,
        payload,
        checksum: None,
    };
    let read = |r: &AssetRef| storage.read_asset(r);
    assert_eq!(
        crate::projection::message_from_reader(&read, &event).unwrap(),
        injected.message
    );
    for field in [
        "input_id",
        "operation_id",
        "team_message",
        "rendering_version",
    ] {
        let mut forged = event.clone();
        forged.payload[field] = json!("forged");
        assert!(
            crate::projection::message_from_reader(&read, &forged).is_err(),
            "{field}"
        );
    }
    let mut body: Value = serde_json::from_str(&input.content).unwrap();
    body["status"] = json!("running");
    assert!(crate::context::validate_job_notice(&body.to_string()).is_err());
}

#[test]
fn job_notifications_v35_migration_preserves_rowids_images_and_referencing_fks() {
    let mut db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    super::super::open::migrate_schema_to(&mut db, 0, 34).unwrap();
    let workspace = Uuid::new_v4().to_string();
    let session = Uuid::new_v4().to_string();
    let input = Uuid::new_v4().to_string();
    let automation = Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO workspaces(id,canonical_path) VALUES (?1,X'01')",
        [&workspace],
    )
    .unwrap();
    db.execute("INSERT INTO sessions(id,workspace_id,title,status,created_at,updated_at) VALUES (?1,?2,'fixture','active','now','now')",params![session,workspace]).unwrap();
    for rowid in [19, 3, 7] {
        let id = if rowid == 19 {
            input.clone()
        } else {
            Uuid::new_v4().to_string()
        };
        db.execute(r#"INSERT INTO inputs(rowid,id,session_id,operation_id,content,created_at,origin,images_json) VALUES (?1,?2,?3,?2,'fixture','same','user','["preserved"]')"#,params![rowid,id,session]).unwrap();
    }
    db.execute(
        "INSERT INTO input_documents VALUES (?1,?2,0,?3,?4,'pdf',?5,1)",
        params![
            session,
            input,
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
            "a".repeat(64)
        ],
    )
    .unwrap();
    db.execute("INSERT INTO automations(id,session_id,definition_json,create_digest,revision,enabled,created_at,updated_at) VALUES (?1,?2,'{}','digest',1,1,'now','now')",params![automation,session]).unwrap();
    db.execute("INSERT INTO automation_runs(id,automation_id,session_id,definition_revision,scheduled_at,input_id,status,created_at) VALUES (?1,?2,?3,1,'now',?4,'queued','now')",params![Uuid::new_v4().to_string(),automation,session,input]).unwrap();
    super::super::open::migrate_schema_to(&mut db, 34, 35).unwrap();
    assert!(
        db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
            .unwrap()
    );
    let rows: Vec<(i64, String)> = db
        .prepare("SELECT rowid,images_json FROM inputs ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (3, r#"["preserved"]"#.into()),
            (7, r#"["preserved"]"#.into()),
            (19, r#"["preserved"]"#.into())
        ]
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
    assert!(
        db.execute("DELETE FROM inputs WHERE id=?1", [&input])
            .is_err()
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM input_documents", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row("SELECT input_id FROM automation_runs", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        input
    );
    db.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin) VALUES (?1,?2,?1,'{}','now','job_completion')",params![Uuid::new_v4().to_string(),session]).unwrap();
}
