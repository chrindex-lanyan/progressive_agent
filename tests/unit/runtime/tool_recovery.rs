use super::*;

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
