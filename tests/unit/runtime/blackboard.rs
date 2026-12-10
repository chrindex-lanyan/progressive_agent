use super::*;
use crate::runtime::auto_continue_tools::ControlAction;
use crate::runtime::state::AutoContinueStatus;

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
async fn blackboard_reuses_file_tools_in_read_only_mode_and_notifies() {
    let body = "# Goal\nKeep changes minimal.\nPath: docs/README.md\n";
    let empty_sha = crate::blackboard::EMPTY_SHA256;
    let body_sha = crate::blackboard::sha256_hex(body.as_bytes());
    let mut f = fixture(
        vec![
            calls(&[
                (
                    "read_empty",
                    "file.read",
                    json!({"path": "@blackboard.md", "description": "Read empty blackboard"}),
                ),
                (
                    "write_board",
                    "file.write",
                    json!({
                        "path": "@blackboard.md",
                        "content": body,
                        "expected_sha256": empty_sha,
                        "description": "Write blackboard"
                    }),
                ),
            ]),
            calls(&[
                (
                    "edit_board",
                    "file.edit",
                    json!({
                        "path": "@blackboard.md",
                        "expected_sha256": body_sha,
                        "edits": [{"old": "Keep changes minimal.", "new": "Keep changes minimal and verified."}],
                        "description": "Update constraint"
                    }),
                ),
                (
                    "search_board",
                    "file.search",
                    json!({
                        "path": "@blackboard.md",
                        "query": "verified",
                        "description": "Search blackboard"
                    }),
                ),
                (
                    "list_ws",
                    "file.list",
                    json!({"path": ".", "description": "Verify workspace stays clean"}),
                ),
            ]),
            text("blackboard updated via file tools"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    let sid = f.session;
    f.runtime
        .db(move |s| {
            s.set_blackboard_mode(sid, true)?;
            Ok(())
        })
        .await
        .unwrap();
    // Stay in default ReadOnly permission mode to prove @blackboard.md writes do NOT prompt.
    let mut notifications = f.runtime.events.subscribe();
    submit(&f).await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    // Dedicated blackboard_get / blackboard_put tools are retired.
    let tool_names: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!tool_names.contains(&"blackboard_get"));
    assert!(!tool_names.contains(&"blackboard_put"));
    // System prompt mentions @blackboard.md when enabled.
    assert!(
        requests[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("@blackboard.md")
    );

    let r_empty = receipt(&requests[1], "read_empty");
    assert_eq!(r_empty["status"], "completed");
    assert_eq!(r_empty["result"]["sha256"], empty_sha);
    assert_eq!(r_empty["result"]["preview"], "");

    let r_write = receipt(&requests[1], "write_board");
    assert_eq!(r_write["status"], "completed");
    assert_eq!(r_write["result"]["sha256"], body_sha);

    let r_edit = receipt(&requests[2], "edit_board");
    assert_eq!(r_edit["status"], "completed");
    assert_ne!(r_edit["result"]["sha256"], body_sha);

    let r_search = receipt(&requests[2], "search_board");
    assert_eq!(r_search["status"], "completed");
    assert_eq!(r_search["result"]["matches"][0]["path"], "@blackboard.md");

    // Workspace root must never contain a blackboard file.
    let r_list = receipt(&requests[2], "list_ws");
    assert_eq!(r_list["status"], "completed");
    assert!(
        !r_list["result"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"].as_str().is_some_and(|n| n.contains("blackboard")))
    );

    let board = f.runtime.db(move |s| s.blackboard(sid)).await.unwrap();
    assert!(board.enabled);
    assert!(board.content.contains("Keep changes minimal and verified."));
    assert_eq!(board.lines, 3);

    let mut saw_changed = false;
    while let Ok(note) = notifications.try_recv() {
        if note["method"] == "session.blackboard.changed"
            && note["params"]["session_id"] == json!(sid)
        {
            saw_changed = true;
        }
    }
    assert!(
        saw_changed,
        "expected live session.blackboard.changed event"
    );
}

#[tokio::test]
async fn blackboard_virtual_path_rejected_when_disabled_and_create_new_works_on_empty() {
    let mut f = fixture(
        vec![
            calls(&[(
                "blocked",
                "file.read",
                json!({"path": "@blackboard.md", "description": "Try reading disabled blackboard"}),
            )]),
            text("disabled confirmed"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert!(
        !requests[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("@blackboard.md")
    );
    assert_eq!(
        receipt(&requests[1], "blocked")["result"]["code"],
        "blackboard_disabled"
    );

    // Enable blackboard and verify file_write(create_new=true) works even after an empty read.
    let sid = f.session;
    f.runtime
        .db(move |s| {
            s.set_blackboard_mode(sid, true)?;
            Ok(())
        })
        .await
        .unwrap();
    let mut f2 = fixture(
        vec![
            calls(&[
                (
                    "r",
                    "file.read",
                    json!({"path": "@blackboard.md", "description": "Read empty"}),
                ),
                (
                    "w",
                    "file.write",
                    json!({"path": "@blackboard.md", "content": "fresh notes\n", "create_new": true, "description": "Create notes"}),
                ),
            ]),
            text("created"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f2.session = tool_labels::unmarked_session(&f2.runtime, f2.session).await;
    let sid2 = f2.session;
    f2.runtime
        .db(move |s| {
            s.set_blackboard_mode(sid2, true)?;
            Ok(())
        })
        .await
        .unwrap();
    submit(&f2).await;
    done(&f2).await;
    let req2 = f2.mock.requests.lock().unwrap().clone();
    assert_eq!(receipt(&req2[1], "w")["status"], "completed");
    let saved = f2.runtime.db(move |s| s.blackboard(sid2)).await.unwrap();
    assert_eq!(saved.content, "fresh notes\n");
}

#[test]
fn l2_compaction_hint_names_virtual_file_and_skips_when_disabled() {
    assert_eq!(crate::blackboard::l2_compaction_hint(false, 5, 100), None);
    let empty = crate::blackboard::l2_compaction_hint(true, 0, 0).unwrap();
    assert!(empty.contains("@blackboard.md"));
    assert!(empty.contains("empty"));
    let populated = crate::blackboard::l2_compaction_hint(true, 12, 340).unwrap();
    assert!(populated.contains("@blackboard.md"));
    assert!(populated.contains("12 lines"));
    assert!(populated.contains("file_read"));
}

#[tokio::test]
async fn auto_continue_loops_until_model_stops_and_enforces_user_pause_and_off() {
    let mut f = fixture(
        vec![
            // Run 0: model starts auto_continue and completes its initial turn.
            calls(&[(
                "ac_start",
                "auto.continue",
                json!({"action": "start", "max_rounds": 4, "description": "Start auto-continue"}),
            )]),
            text("Round 0 summary"),
            // Run 1 (auto-continue round 1/4): model does work and calls stop(completed).
            calls(&[
                (
                    "work",
                    "file.list",
                    json!({"path": ".", "description": "Inspect workspace"}),
                ),
                (
                    "ac_stop",
                    "auto.continue",
                    json!({"action": "stop", "status": "completed", "reason": "all verified", "description": "Stop auto-continue"}),
                ),
            ]),
            text("All done and verified"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    submit(&f).await;
    // Wait until both the initial run and auto-continue round 1 settle.
    for _ in 0..200 {
        let state = f.runtime.state_window(f.session).await.unwrap();
        if state["active_run_id"].is_null() && state["auto_continue"]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["auto_continue"]["status"], "completed");
    assert_eq!(state["auto_continue"]["rounds_used"], 1);
    assert_eq!(state["auto_continue"]["max_rounds"], 4);
    assert_eq!(state["auto_continue"]["reason"], "all verified");

    // Verify a durable goal.round reminder was injected for round 1/4.
    let sid = f.session;
    let has_goal_round = f
        .runtime
        .db(move |s| {
            Ok(s.verified_journal(sid)
                .unwrap()
                .iter()
                .any(|e| e.kind == "goal.round" && e.payload["round"] == 1))
        })
        .await
        .unwrap();
    assert!(has_goal_round);

    // Operator turning off resets status back to idle.
    let off = f
        .runtime
        .set_auto_continue(f.session, ControlAction::Off)
        .await
        .unwrap();
    assert_eq!(off["auto_continue"]["status"], "idle");
    assert_eq!(off["auto_continue"]["rounds_used"], 0);
}

#[tokio::test]
async fn auto_continue_no_progress_circuit_breaker_stops_after_three_empty_rounds() {
    let mut f = fixture(
        vec![
            calls(&[(
                "ac_start",
                "auto.continue",
                json!({"action": "start", "max_rounds": 10, "description": "Start auto-continue"}),
            )]),
            text("initial"),
            text("round 1 no tools"),
            text("round 2 no tools"),
            text("round 3 no tools"),
            text("should never run"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    submit(&f).await;
    for _ in 0..200 {
        let state = f.runtime.state_window(f.session).await.unwrap();
        if state["active_run_id"].is_null() && state["auto_continue"]["status"] == "blocked" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["auto_continue"]["status"], "blocked");
    assert_eq!(state["auto_continue"]["rounds_used"], 3);
    assert_eq!(state["auto_continue"]["no_progress_streak"], 3);
    // Initial turn (2 requests) + 3 empty auto-continue rounds (3 requests) = 5 total.
    assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn auto_continue_user_pause_cannot_be_overridden_by_model_and_user_resume_kicks_next_round() {
    let mut f = fixture(
        vec![
            // User-triggered message after user already paused auto_continue: model tries to start again.
            calls(&[(
                "try_start",
                "auto.continue",
                json!({"action": "start", "description": "Try restarting while paused"}),
            )]),
            text("waiting for user"),
            // After user clicks Resume, model gets round 2/5 and stops.
            calls(&[(
                "stop_now",
                "auto.continue",
                json!({"action": "stop", "status": "completed", "description": "Finish"}),
            )]),
            text("resumed and done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    {
        let mut c = f.runtime.lock();
        let s = c.sessions.entry(f.session).or_default();
        s.auto_continue.status = AutoContinueStatus::Active;
        s.auto_continue.rounds_used = 1;
        s.auto_continue.max_rounds = 5;
    }
    let paused = f
        .runtime
        .set_auto_continue(f.session, ControlAction::Pause)
        .await
        .unwrap();
    assert_eq!(paused["auto_continue"]["status"], "paused");

    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        receipt(&requests[1], "try_start")["result"]["code"],
        "auto_continue_paused_by_user"
    );
    let mid_state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(mid_state["auto_continue"]["status"], "paused");

    // User clicks Resume -> kicks round 2/5 immediately.
    let resumed = f
        .runtime
        .set_auto_continue(f.session, ControlAction::Resume)
        .await
        .unwrap();
    assert_eq!(resumed["auto_continue"]["status"], "active");
    assert_eq!(resumed["auto_continue"]["rounds_used"], 2);
    for _ in 0..200 {
        let state = f.runtime.state_window(f.session).await.unwrap();
        if state["active_run_id"].is_null() && state["auto_continue"]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let end_state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(end_state["auto_continue"]["status"], "completed");
    assert_eq!(end_state["auto_continue"]["rounds_used"], 2);
}
