use super::*;

// Observe how far each commit advances the durable receipt. This also catches
// a regression where the runtime silently falls back to individual appends.
pub(super) fn track_group_commits(f: &Fixture) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TABLE read_groups(width INTEGER);
         CREATE TRIGGER record_group AFTER UPDATE ON journal_heads WHEN NEW.seq > OLD.seq + 1
         BEGIN INSERT INTO read_groups VALUES (NEW.seq - OLD.seq); END;",
    )
    .unwrap();
    db
}

pub(super) fn group_sizes(db: &rusqlite::Connection) -> Vec<usize> {
    db.prepare("SELECT width FROM read_groups ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn ssh_read_batch_publishes_each_receipt_in_recovered_order() {
    let mut f = fixture(
        vec![
            calls(&[
                (
                    "lines",
                    "file.read",
                    json!({"path":"hello.txt","start_line":2,"end_line":2}),
                ),
                (
                    "meta",
                    "file.read",
                    json!({"path":"hello.txt","metadata_only":true}),
                ),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let db = track_group_commits(&f);
    let mut notices = f.runtime.events.subscribe();
    submit(&f).await;
    done(&f).await;
    supervisor.shutdown().await;
    assert_eq!(group_sizes(&db), [2]);
    drop(db);

    let mut published = Vec::new();
    while let Ok(frame) = notices.try_recv() {
        let event = &frame["params"]["event"];
        if frame["method"] == "session.event" && event["type"] == "tool.result" {
            published.push(event.clone());
        }
    }
    assert_eq!(published.len(), 2);
    assert_eq!(published[0]["payload"]["provider_tool_id"], "lines");
    assert_eq!(published[1]["payload"]["provider_tool_id"], "meta");
    for event in &published {
        assert_eq!(event["payload"]["status"], "completed");
        assert_eq!(event["payload"]["effect"], "read");
    }
    reopen_fixture(&mut f).await;
    let recovered: Vec<_> = events(&f)
        .await
        .into_iter()
        .filter(|e| e.kind == "tool.result")
        .collect();
    assert_eq!(json!(recovered), json!(published));
}

#[tokio::test]
async fn observed_rejections_keep_the_current_feedback_and_replay_every_snapshot() {
    let bad = |id| calls(&[(id, "execute", json!({"scripts":["-lc"]}))]);
    let f = fixture(
        vec![
            bad("bad1"),
            bad("bad2"),
            calls(&[("ok", "file.list", json!({"path":"."}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "tool.result" && e.payload["format_error"] == true)
            .count(),
        2
    );
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["matches"] == true)
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let ids = |i: usize| {
        requests[i]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["tool_call_id"].as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(1), ["bad1"]);
    assert_eq!(ids(2), ["bad2"]);
    assert_eq!(ids(3), ["ok"]);
    let prefix = requests[0]["messages"].as_array().unwrap();
    for body in &requests[1..] {
        assert!(body["messages"].as_array().unwrap().starts_with(prefix));
    }
    assert!(
        history
            .iter()
            .filter(|e| e.kind == "request.snapshot")
            .all(|e| e.payload["omit_observed_rejections"] == true)
    );
}

fn write_pair() -> (u16, Value) {
    calls(&[
        (
            "a",
            "file.write",
            json!({"path":"a.txt","content":"first","create_new":true}),
        ),
        (
            "b",
            "file.write",
            json!({"path":"b.txt","content":"second","create_new":true}),
        ),
    ])
}

async fn resume_and_check_batch(f: &Fixture, prior_requests: usize) {
    f.runtime.activate();
    done(f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), prior_requests);
    f.runtime.resume(f.session, false).await.unwrap();
    done(f).await;
    let history = events(f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .map(|e| &e.payload["message"])
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_call_id"], "a");
    assert_eq!(results[1]["tool_call_id"], "b");
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), prior_requests + 1);
    let messages = requests.last().unwrap()["messages"].as_array().unwrap();
    let sent: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(sent, results);
}

#[tokio::test]
async fn stop_during_second_approval_then_reopen_and_resume() {
    for mode in [StopMode::Boundary, StopMode::Immediate] {
        let mut f = fixture(vec![write_pair(), text("done")], RuntimeSettings::default()).await;
        set_fixture_read_only(&f).await;
        submit(&f).await;
        let a = waiting(&f, None).await;
        f.runtime
            .approve(f.session, a, true, "allow first".into())
            .await
            .unwrap();
        let b = waiting(&f, Some(a)).await;
        let path = f.workspace.join("a.txt");
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "first");
        f.runtime.stop(f.session, mode).await.unwrap();
        if mode == StopMode::Boundary {
            f.runtime
                .approve(f.session, b, true, "finish batch".into())
                .await
                .unwrap();
        }
        done(&f).await;
        tokio::fs::write(&path, "operator edit").await.unwrap();
        reopen_fixture(&mut f).await;
        assert!(controls(&f).await.user_stopped);
        let stale = f.runtime.approve(f.session, b, true, "stale".into()).await;
        if mode == StopMode::Boundary {
            let previous = stale.unwrap();
            assert_eq!(previous["already_decided"], true);
            assert_eq!(previous["effective"], false);
        } else {
            assert!(stale.is_err());
        }
        resume_and_check_batch(&f, 1).await;
        assert_eq!(
            tokio::fs::read_to_string(path).await.unwrap(),
            "operator edit"
        );
        let completed = mode == StopMode::Boundary;
        assert_eq!(exists(f.workspace.join("b.txt")).await, completed);
        assert_eq!(
            events(&f)
                .await
                .iter()
                .filter(|e| e.kind == "tool.started")
                .count(),
            if completed { 2 } else { 1 }
        );
        let replay = f.runtime.replay(f.session).await.unwrap();
        let requests = replay["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|req| req["matches"] == true));
    }
}

#[tokio::test]
async fn immediate_stop_closes_unstarted_batch_suffix_without_dispatch() {
    let batch = calls(&[
        (
            "first",
            "file.write",
            json!({"path":"first.txt","content":"a","create_new":true}),
        ),
        ("read1", "file.list", json!({"path":"."})),
        ("read2", "file.list", json!({"path":"."})),
        ("read3", "file.list", json!({"path":"."})),
        (
            "last",
            "file.write",
            json!({"path":"last.txt","content":"b","create_new":true}),
        ),
    ]);
    let mut f = fixture(vec![batch], RuntimeSettings::default()).await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    let _approval = waiting(&f, None).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    done(&f).await;
    reopen_fixture(&mut f).await;
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 5);
    for (row, id) in results[1..].iter().zip(["read1", "read2", "read3", "last"]) {
        assert_eq!(row.payload["provider_tool_id"], id);
        assert_eq!(row.payload["status"], "interrupted");
        assert_eq!(row.payload["effect"], "none");
    }
    assert!(
        !history
            .iter()
            .any(|e| matches!(e.kind.as_str(), "tool.started" | "tool.late_evidence"))
    );
    assert!(!exists(f.workspace.join("last.txt")).await);
    assert!(!controls(&f).await.needs_review);
}

#[tokio::test]
async fn joined_read_failures_share_evidence_and_keep_real_results() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[
        ("a", "file.read", json!({"path":"a"})),
        ("b", "file.read", json!({"path":"b"})),
        ("c", "file.read", json!({"path":"c"})),
    ])
    .1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    for slot in &slots[..2] {
        f.runtime
            .append(
                f.session,
                "tool.started",
                json!({"call_id":slot.call_id,"generation":Uuid::new_v4()}),
            )
            .await
            .unwrap();
    }
    let mut evidence = None;
    f.runtime
        .recover_failed_slot(f.session, &slots[0], problem("cancelled"), &mut evidence)
        .await
        .unwrap();
    assert!(evidence.is_some());
    f.runtime
        .settle(
            f.session,
            &slots[1],
            ToolOutcome {
                status: "completed".into(),
                effect: "read".into(),
                result: json!({"content":"kept"}),
                artifacts: Vec::new(),
            },
            false,
            false,
        )
        .await
        .unwrap();
    f.runtime
        .recover_failed_slot(f.session, &slots[2], problem("cancelled"), &mut evidence)
        .await
        .unwrap();
    f.runtime.reconcile_calls(f.session).await.unwrap();
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].payload["effect"], "read");
    assert_eq!(results[1].payload["status"], "completed");
    assert_eq!(results[2].payload["effect"], "none");
    assert!(!history.iter().any(|e| e.kind == "tool.late_evidence"));
}

#[tokio::test]
async fn recorded_job_admission_survives_receipt_loss_without_respawn_or_reread() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    let message = calls(&[
        (
            "launch",
            "job.start",
            json!({"scripts":[{"executor":"sh","args":["-c","echo unexpected > duplicate"]}]}),
        ),
        ("read", "job.read", json!({"job_id":Uuid::new_v4()})),
    ])
    .1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    let job = slots[0].call_id;
    for slot in &slots {
        f.runtime
            .append(
                session,
                "tool.started",
                json!({"call_id":slot.call_id,"generation":f.runtime.generation}),
            )
            .await
            .unwrap();
    }
    f.runtime
        .db(move |store| {
            store.create_background_job(
                job,
                session,
                json!({"call_id":job,"name":"job.start","source":"ssh"}),
            )
        })
        .await
        .unwrap();
    for _ in 0..2 {
        reopen_fixture(&mut f).await;
        assert!(!controls(&f).await.needs_review);
        assert!(!exists(f.workspace.join("duplicate")).await);
        let history = events(&f).await;
        assert_eq!(
            history.iter().filter(|e| e.kind == "job.started").count(),
            1
        );
        assert_eq!(
            history.iter().filter(|e| e.kind == "job.finished").count(),
            1
        );
        let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].event_id, slots[0].primary_result_event_id);
        let message = message_from(&f.runtime.store.lock().unwrap(), results[0]).unwrap();
        let receipt: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["result"]["code"], "job_accepted");
        assert_eq!(receipt["result"]["job"]["id"], json!(job));
        assert_eq!(receipt["result"]["job"]["status"], "interrupted");
        assert!(
            receipt["result"]["hint"]
                .as_str()
                .unwrap()
                .contains("job.effect")
        );
        assert_eq!(receipt["result"]["job"]["effect"], "unknown");
        assert_eq!(results[1].payload["effect"], "read");
        assert_eq!(results[1].payload["status"], "interrupted");
        assert!(!history.iter().any(|e| e.kind == "tool.late_evidence"));
    }
}

#[tokio::test]
async fn promoted_job_recovers_missing_command_receipt_and_wakes_once() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    // A real command always has earlier user history.
    submit(&f).await;
    done(&f).await;
    let before = f.mock.requests.lock().unwrap().len();
    let message = calls(&[(
        "build",
        "command.execute",
        json!({"scripts":[{"executor":"sh","args":["-c","echo done"]}]}),
    )])
    .1;
    let slots = call_slots(&message).unwrap();
    let id = slots[0].call_id;
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "tool.started",
            json!({"call_id":id,"generation":f.runtime.generation}),
        )
        .await
        .unwrap();
    f.runtime
        .db(move |store| {
            store.create_background_job(
                id,
                session,
                json!({"call_id":id,"name":"command.execute"}),
            )?;
            store.mark_background_running(id)?;
            store.append_background_output(id, "stdout", 0, b"done")?;
            store.finish_background_job(
                id,
                "completed",
                "confirmed",
                None,
                json!({"business_success":true,"reaped":true,"output_complete":true}),
                false,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // Crash after terminal persistence, before handoff receipt and wake.
    for _ in 0..2 {
        reopen_fixture(&mut f).await;
        let history = events(&f).await;
        let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
        assert_eq!(results.len(), 1);
        let message = message_from(&f.runtime.store.lock().unwrap(), results[0]).unwrap();
        let receipt: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["result"]["promoted_from_foreground"], true);
        assert_eq!(receipt["result"]["job"]["id"], json!(id));
        assert_eq!(receipt["result"]["job"]["status"], "completed");
        assert!(
            receipt["result"]["hint"]
                .as_str()
                .unwrap()
                .contains("Job ended")
        );
        assert!(!controls(&f).await.needs_review);
        f.runtime.activate();
        done(&f).await;
        let history = events(&f).await;
        assert_eq!(
            f.mock.requests.lock().unwrap().len(),
            before + 1,
            "{:?}",
            history
                .iter()
                .map(|e| (&e.kind, &e.payload["reason"], &e.payload["code"]))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "user.message" && e.event_id == id)
                .count(),
            1
        );
        assert_eq!(
            history.iter().filter(|e| e.kind == "tool.started").count(),
            1
        );
    }
}

#[tokio::test]
async fn host_once_approval_does_not_survive_as_a_launch_permit_after_restart() {
    for started in [false, true] {
        let mut f = fixture(vec![], RuntimeSettings::default()).await;
        let session = f.session;
        let run = Uuid::new_v4();
        let id = Uuid::new_v4();
        let args = json!({"executor":"sh","command":"printf x >> once", "escalate":"host_once",
            "justification":"Record one invocation"});
        let message = calls(&[("once", "command.execute", args.clone())]).1;
        let slots = call_slots(&message).unwrap();
        let call = slots[0].call_id;
        let plan = json!({"name":"command.execute","arguments":args,
            "command_escalation":{"scope":"host_once","justification":"Record one invocation"}});
        f.runtime
            .db(move |s| s.create_run(session, run))
            .await
            .unwrap();
        f.runtime
            .append(
                session,
                "model.response",
                json!({"purpose":"main","run_id":run,
            "message":message,"call_slots":slots}),
            )
            .await
            .unwrap();
        f.runtime
            .append(
                session,
                "tool.intent",
                json!({"run_id":run,"call_id":call,"plan":plan}),
            )
            .await
            .unwrap();
        f.runtime
            .db(move |s| {
                s.create_approval(id, session, call, json!({"run_id":run,"plan":plan}))?;
                s.decide_approval(id, true, "approved")
            })
            .await
            .unwrap();
        if started {
            f.runtime
                .append(
                    session,
                    "tool.started",
                    json!({"call_id":call,
                "run_id":run,"generation":f.runtime.generation}),
                )
                .await
                .unwrap();
        }
        for _ in 0..2 {
            reopen_fixture(&mut f).await;
            let events = events(&f).await;
            assert_eq!(
                events.iter().filter(|e| e.kind == "tool.started").count(),
                usize::from(started)
            );
            assert_eq!(events.iter().filter(|e| e.kind == "tool.result").count(), 1);
            assert_eq!(
                events
                    .iter()
                    .find(|e| e.kind == "tool.result")
                    .unwrap()
                    .event_id,
                slots[0].primary_result_event_id
            );
            let receipt = result(&events, call);
            assert_eq!(receipt["effect"], if started { "unknown" } else { "none" });
            assert_eq!(
                receipt["result"]["code"],
                if started {
                    "outcome_unknown"
                } else {
                    "interrupted"
                }
            );
            assert_eq!(
                f.runtime
                    .approve(session, id, true, String::new())
                    .await
                    .unwrap()["effective"],
                false
            );
            assert!(!f.workspace.join("once").exists());
        }
    }
}

#[tokio::test]
async fn legacy_job_with_no_bound_row_still_requires_review_after_restart() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[("launch", "job.start", json!({}))]).1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    f.runtime
        .append(
            f.session,
            "tool.started",
            json!({"call_id":slots[0].call_id,"generation":f.runtime.generation}),
        )
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    assert!(controls(&f).await.needs_review);
    let history = events(&f).await;
    let result = history.iter().find(|e| e.kind == "tool.result").unwrap();
    assert_eq!(result.payload["effect"], "unknown");
}

#[tokio::test]
async fn offline_ssh_job_read_uses_session_cursor_and_acknowledges_terminal_notice() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
    backend.apply_ssh_open_outcome(None);
    drop(opening);
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    f.runtime.install_jobs(jobs);
    let (run, step) = admission_owner(&f).await;
    let session = f.session;
    let id = Uuid::new_v4();
    let cursor = f
        .runtime
        .db(move |store| {
            store.create_background_job(
                id,
                session,
                json!({"name":"job.start","call_id":id,"source":"ssh"}),
            )?;
            let cursor = store.append_background_output(id, "stdout", 0, b"abc")?;
            store.append_background_output(id, "stdout", 3, b"def")?;
            store.finish_background_job(
                id,
                "failed",
                "unknown",
                Some("timeout"),
                json!({"business_success":false,"reaped":true,"scripts":[{
                    "execution_boundary":"bubblewrap_writable_workspace","reaped":true,"timed_out":true
                }]}),
                false,
            )?;
            assert!(store.has_pending_job_notice(session)?);
            Ok(cursor)
        })
        .await
        .unwrap();
    let message = calls(&[(
        "read",
        "job.read",
        json!({"job_id":id,"after_seq":cursor,"limit":1}),
    )])
    .1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    f.runtime
        .call(session, run, &step, &slots[0])
        .await
        .unwrap();
    let history = events(&f).await;
    let result = history.iter().find(|e| e.kind == "tool.result").unwrap();
    let message = message_from(&f.runtime.store.lock().unwrap(), result).unwrap();
    let receipt: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["status"], "completed", "{receipt}");
    assert_eq!(receipt["result"]["job"]["reason"], "timeout");
    assert!(
        receipt["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("fresh /tmp")
    );
    assert_eq!(receipt["result"]["output"]["chunks"][0]["text"], "def");
    assert_eq!(receipt["result"]["timed_out"], false);
    assert!(
        !f.runtime
            .db(move |s| s.has_pending_job_notice(session))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn written_file_without_result_requires_review_across_restarts() {
    let mut f = fixture(vec![text("done")], RuntimeSettings::default()).await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    // Seed the durable state at interruption, after the write but before its receipt.
    let message = write_pair().1;
    let slots = call_slots(&message).unwrap();
    let session = f.session;
    let run = Uuid::new_v4();
    f.runtime
        .db(move |s| s.create_run(session, run))
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "model.response",
            json!({"run_id":run,"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "tool.started",
            json!({"call_id":slots[0].call_id,"generation":f.runtime.generation}),
        )
        .await
        .unwrap();
    let path = f.workspace.join("a.txt");
    tokio::fs::write(&path, "first").await.unwrap();
    for _ in 0..2 {
        reopen_fixture(&mut f).await;
        assert!(controls(&f).await.needs_review);
        assert!(f.runtime.resume(session, true).await.is_err());
    }
    let history = events(&f).await;
    for (slot, effect) in slots.iter().zip(["unknown", "none"]) {
        let receipt = history
            .iter()
            .find(|e| e.event_id == slot.primary_result_event_id)
            .unwrap();
        assert_eq!(receipt.payload["effect"], effect);
    }
    f.runtime
        .acknowledge_unknown_effect(
            session,
            Uuid::new_v4(),
            slots[0].call_id,
            slots[0].primary_result_event_id,
        )
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    let state = controls(&f).await;
    assert!(!state.needs_review && state.user_stopped);
    resume_and_check_batch(&f, 0).await;
    assert_eq!(tokio::fs::read_to_string(path).await.unwrap(), "first");
    assert!(!exists(f.workspace.join("b.txt")).await);
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == "tool.started")
            .count(),
        1
    );
}
