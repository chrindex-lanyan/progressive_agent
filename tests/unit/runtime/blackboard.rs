use super::*;

fn receipt(request: &Value, id: &str) -> Value {
    let content = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|message| {
            (message["role"] == "tool" && message["tool_call_id"] == id)
                .then(|| message["content"].as_str().unwrap())
        })
        .unwrap();
    serde_json::from_str(content).unwrap()
}

#[tokio::test]
async fn blackboard_model_put_get_cas_and_notification_use_one_session_board() {
    const BODY: &str = "  Latest notes\n<literal> https://example.invalid/board\n";
    let mut f = fixture(
        vec![
            calls(&[(
                "put",
                "blackboard.put",
                json!({"key":"notes","text":BODY,"expected_revision":0,
            "description":"Save notes"}),
            )]),
            calls(&[
                (
                    "read",
                    "blackboard.get",
                    json!({"key":"notes", "description":"Read notes"}),
                ),
                (
                    "keys",
                    "blackboard.get",
                    json!({"description":"List notes"}),
                ),
                (
                    "stale",
                    "blackboard.put",
                    json!({"key":"notes","text":"must not overwrite","expected_revision":0,
                "description":"Check revision"}),
                ),
                (
                    "override",
                    "blackboard.get",
                    json!({"session_id":Uuid::new_v4(),"description":"Reject wrong scope"}),
                ),
            ]),
            text("board checked"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    let enabled_session = f.session;
    f.runtime
        .db(move |s| {
            s.set_blackboard_mode(enabled_session, true)?;
            Ok(())
        })
        .await
        .unwrap();
    let mut notifications = f.runtime.events.subscribe();
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for name in ["blackboard_get", "blackboard_put"] {
        assert!(
            requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == name)
        );
    }
    assert_eq!(
        receipt(&requests[1], "put")["result"],
        json!({"key":"notes","revision":1})
    );
    let entry = json!({"key":"notes","text":BODY,"revision":1});
    assert_eq!(
        receipt(&requests[2], "read")["result"],
        json!({"entry":entry})
    );
    assert_eq!(
        receipt(&requests[2], "keys")["result"],
        json!({"entries":[{"key":"notes","revision":1}]})
    );
    assert_eq!(
        receipt(&requests[2], "stale")["result"],
        json!({"code":"blackboard_revision_conflict","current_revision":1})
    );
    assert_eq!(receipt(&requests[2], "override")["status"], "failed");
    let history = events(&f).await;
    let updates: Vec<_> = history
        .iter()
        .filter(|e| e.kind == crate::blackboard::UPDATED_EVENT)
        .collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].payload, entry);
    assert!(
        std::iter::from_fn(|| notifications.try_recv().ok()).any(|n| {
            n["method"] == "session.event"
                && n["params"]["session_id"] == json!(f.session)
                && n["params"]["event"]["event_id"] == json!(updates[0].event_id)
        })
    );
    let session = f.session;
    f.runtime
        .db(move |s| {
            assert!(s.team(session)?.is_none());
            Ok(())
        })
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    let durable = f
        .runtime
        .db(move |s| Ok(json!(s.blackboard(session)?)))
        .await
        .unwrap();
    assert_eq!(
        durable,
        json!({"session_id":session,"enabled":true,"entries":[entry]})
    );
}

#[tokio::test]
async fn blackboard_index_failure_recovers_unknown_without_reexecuting_write() {
    use crate::runtime::plan_tools::{PlanTestGate, install_plan_test_gate, remove_plan_test_gate};
    use tokio::sync::Semaphore;

    let mut f = fixture(
        vec![calls(&[(
            "uncertain",
            "blackboard.put",
            json!({"key":"note","text":"preserve me","expected_revision":0,"description":"Save note"}),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    let enabled_session = f.session;
    f.runtime
        .db(move |s| {
            s.set_blackboard_mode(enabled_session, true)?;
            Ok(())
        })
        .await
        .unwrap();
    let gate = Arc::new(PlanTestGate {
        session: f.session,
        phase: 1,
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    install_plan_test_gate(gate.clone());
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let call: Uuid = serde_json::from_value(
        events(&f)
            .await
            .iter()
            .find(|e| e.kind == "tool.started")
            .unwrap()
            .payload["call_id"]
            .clone(),
    )
    .unwrap();
    let sql = rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    // Fail only the board event's derived index write, after its journal line is synced.
    sql.execute_batch(&format!(
        "CREATE TRIGGER fail_board_index BEFORE INSERT ON event_index WHEN NEW.event_id='{call}'
         BEGIN SELECT RAISE(ABORT, 'injected blackboard receipt failure'); END;"
    ))
    .unwrap();
    gate.release.add_permits(1);
    f.runtime.drain(Duration::from_secs(8)).await;
    assert!(f.runtime.poisoned.load(Ordering::SeqCst));
    remove_plan_test_gate(&gate);
    sql.execute_batch("DROP TRIGGER fail_board_index").unwrap();
    drop(sql);
    f.runtime.shutdown();
    reopen_drained_fixture(&mut f).await;

    let history = events(&f).await;
    let updates: Vec<_> = history
        .iter()
        .filter(|e| e.kind == crate::blackboard::UPDATED_EVENT)
        .collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].event_id, call);
    assert_eq!(
        updates[0].payload,
        json!({"key":"note","text":"preserve me","revision":1})
    );
    let results: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "tool.result" && e.payload["call_id"] == json!(call))
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["effect"], "unknown");
    assert!(controls(&f).await.needs_review);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn blackboard_cannot_write_from_an_unsnapshotted_slot() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let slot = CallSlot {
        index: 0,
        provider_tool_id: "unoffered".into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "blackboard.put".into(),
        provider_tool_name: "blackboard_put".into(),
        raw_arguments: json!({"key":"unoffered","text":"deny","expected_revision":0}).to_string(),
    };
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .any(|e| e.kind == "tool.result" && e.payload["status"] == "denied")
    );
    assert!(
        !history
            .iter()
            .any(|e| e.kind == crate::blackboard::UPDATED_EVENT || e.kind == "tool.started")
    );
}

#[tokio::test]
async fn blackboard_defaults_off_and_denies_forged_calls() {
    let f = fixture(
        vec![
            calls(&[(
                "forged",
                "blackboard.put",
                json!({"key":"k","text":"v","expected_revision":0,"description":"Forged write"}),
            )]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for name in ["blackboard_get", "blackboard_put"] {
        assert!(
            !requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == name),
            "blackboard tool {name} must not be offered when blackboard is off"
        );
    }
    assert_eq!(
        receipt(&requests[1], "forged")["result"]["code"],
        "blackboard_not_offered"
    );
    let session = f.session;
    let board = f.runtime.db(move |s| s.blackboard(session)).await.unwrap();
    assert!(!board.enabled);
    assert!(board.entries.is_empty());
}

#[tokio::test]
async fn blackboard_enabled_appends_one_line_l2_pointer_hint_without_dumping_content() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(16_000),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_enabled: false,
            l2_enabled: true,
            l1_keep_recent_messages: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let f = fixture(
        vec![
            text(
                &json!({
                    "goal": "compact history",
                    "constraints": ["keep paths"],
                    "completed": [],
                    "open": ["continue"],
                    "risks": [],
                    "next": ["check blackboard"]
                })
                .to_string(),
            ),
            text("resumed after compaction"),
        ],
        settings,
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.set_blackboard_mode(session, true)?;
            s.put_blackboard_entry(
                session,
                Uuid::new_v4(),
                "constraints",
                "SECRET_NOTE_CONTENT_DO_NOT_DUMP",
                0,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    for i in 0..5 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(format!("old-{i} {}", "padding ".repeat(1_200))),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime.request_compact(f.session).await.unwrap();
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let main_messages = requests[1]["messages"].to_string();
    assert!(
        main_messages
            .contains("Blackboard: Session blackboard is enabled (1 notes). Call blackboard_get"),
        "L2 summary must include the 1-line blackboard pointer hint: {main_messages}"
    );
    assert!(
        !main_messages.contains("SECRET_NOTE_CONTENT_DO_NOT_DUMP"),
        "L2 compaction hint must never dump raw blackboard contents"
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}
