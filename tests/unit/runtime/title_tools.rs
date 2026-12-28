use super::*;
use crate::storage::TITLE_EVENT;

#[tokio::test]
async fn automatic_title_uses_main_loop_and_frozen_replay() {
    let mut f = fixture(
        vec![
            calls(&[(
                "name",
                "set_session_title",
                json!({"title":"  本地   回放  "}),
            )]),
            text("完成"),
            // Even an unsolicited tool call from a main model without the
            // tool in this other session's frozen snapshot must not rename it.
            calls(&[(
                "unsolicited",
                "set_session_title",
                json!({"title":"wrong session"}),
            )]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let named = f.session;
    f.session = f
        .runtime
        .db(|s| {
            s.create_session_with_title_input(Uuid::new_v4(), None, None, true)
                .map(|v| v.id)
        })
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let updates: Vec<_> = history
        .iter()
        .filter(|event| event.kind == TITLE_EVENT)
        .collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].payload["title"], "本地 回放");
    assert_eq!(history[0].payload["session"]["title"], "Untitled");
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["session"]["title"],
        "本地 回放"
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "only the ordinary tool loop requests");
        let has_title_tool = |request: &Value| {
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "set_session_title")
        };
        assert!(has_title_tool(&requests[0]));
        assert!(!has_title_tool(&requests[1]));
    }
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert!(
        replay["requests"]
            .as_array()
            .is_some_and(|requests| requests.len() == 2
                && requests.iter().all(|request| request["matches"] == true)),
        "{replay}"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);

    f.session = named;
    submit(&f).await;
    done(&f).await;
    assert!(
        events(&f)
            .await
            .iter()
            .all(|event| event.kind != TITLE_EVENT)
    );
    assert_eq!(
        f.runtime.state(named).await.unwrap()["session"]["title"],
        "runtime test"
    );
}

#[tokio::test]
async fn auxiliary_title_inference_stays_out_of_context_and_falls_back_locally() {
    // 1. Out-of-context auxiliary title inference succeeds when the model did not call set_session_title.
    let mut f = fixture(
        vec![
            text("plain reply"),
            text("  \"修复会话标题\"  "),
            text("next reply"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = create_title_session(&f, None, true).await;
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let updates: Vec<_> = history.iter().filter(|e| e.kind == TITLE_EVENT).collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].payload, json!({"title": "修复会话标题"}));
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "request.snapshot")
            .count(),
        1,
        "auxiliary title request must not enter main conversation history"
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "one main turn + one out-of-context title call"
        );
        assert!(has_title_tool(&requests[0]));
        assert!(
            requests[1].get("tools").is_none(),
            "auxiliary title call exposes no tools"
        );
    }
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["requests"].as_array().unwrap().len(), 1);
    assert_eq!(replay["requests"][0]["matches"], true);

    reopen_fixture(&mut f).await;
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["session"]["title"],
        "修复会话标题"
    );
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == TITLE_EVENT)
            .count(),
        1
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "already titled session makes no second auxiliary call"
        );
        assert!(!has_title_tool(&requests[2]));
    }

    // 2. When auxiliary inference returns an unusable placeholder, local body fallback wins.
    let mut fb = fixture(
        vec![text("plain reply"), text("Untitled")],
        RuntimeSettings::default(),
    )
    .await;
    fb.session = create_title_session(&fb, None, true).await;
    let body = format!(" \t修复　<会话>\u{202e}\r\n{}", "界".repeat(100));
    let expected = format!("修复 <会话> {}", "界".repeat(72));
    fb.runtime.activate();
    fb.runtime
        .submit(fb.session, Uuid::new_v4(), body)
        .await
        .unwrap();
    done(&fb).await;
    let history = events(&fb).await;
    let (last_index, update) = history
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == TITLE_EVENT)
        .unwrap();
    assert_eq!(update.payload, json!({"title": expected}));
    assert!(
        history[..last_index]
            .iter()
            .any(|e| e.kind == "run.finished")
    );
    assert_eq!(expected.chars().count(), crate::storage::TITLE_MAX_CHARS);
    assert_eq!(
        fb.runtime.state(fb.session).await.unwrap()["session"]["title"],
        expected
    );
}

async fn create_title_session(f: &Fixture, title: Option<&'static str>, interactive: bool) -> Uuid {
    f.runtime
        .db(move |store| {
            store
                .create_session_with_title_input(Uuid::new_v4(), title, None, interactive)
                .map(|v| v.id)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn optional_title_leaves_the_last_request_for_the_main_turn() {
    for limit in [1, title_tools::STEP_TITLE_TRIGGER] {
        let mut replies = Vec::new();
        for step in 1..limit {
            replies.push(calls(&[(
                &format!("list-{step}"),
                "file.list",
                json!({"path":".","limit":step}),
            )]));
        }
        replies.push(text("done"));
        replies.push(text("over budget title"));
        let mut settings = RuntimeSettings::default();
        settings.cumulative.max_requests = Some(u64::from(limit));
        let mut f = fixture(replies, settings).await;
        f.session = create_title_session(&f, None, true).await;
        submit(&f).await;
        done(&f).await;

        let state = f.runtime.state(f.session).await.unwrap();
        let budget = &state["usage"]["cumulative"];
        assert_eq!(budget["last_run"]["result"]["status"], "completed");
        assert_eq!(state["controls"]["budget_exhausted"], false);
        assert_eq!(
            state["session"]["title"],
            "Please perform this bounded test"
        );
        assert_eq!(budget["by_purpose"], json!({"main":limit}));
        assert_eq!(f.mock.requests.lock().unwrap().len(), limit as usize);
    }
}

#[tokio::test]
async fn optional_title_leaves_budget_for_a_queued_user_input() {
    let mut settings = RuntimeSettings::default();
    settings.cumulative.max_requests = Some(2);
    let mut f = fixture(vec![text("first reply"), text("second reply")], settings).await;
    f.session = create_title_session(&f, None, true).await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.mock.hold_reply.lock().unwrap() = Some((1, gate.clone()));
    submit(&f).await;
    gate.entered.notified().await;
    f.runtime
        .submit(f.session, Uuid::new_v4(), "And one more".into())
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;

    let state = f.runtime.state(f.session).await.unwrap();
    let budget = &state["usage"]["cumulative"];
    assert_eq!(budget["by_purpose"], json!({"main":2}));
    assert_eq!(budget["last_run"]["result"]["status"], "completed");
    assert_eq!(state["controls"]["budget_exhausted"], false);
    assert_eq!(
        state["session"]["title"],
        "Please perform this bounded test"
    );
}

#[tokio::test]
async fn auxiliary_title_reserves_its_own_output_and_settles_success_or_failure() {
    for (reply, expected, failed, reported) in [
        (text("model title"), "model title", 0, 4),
        ((503, Value::Null), "Please perform this bounded test", 1, 2),
    ] {
        let mut settings = RuntimeSettings::default();
        settings.cumulative.max_requests = Some(2);
        let (mut f, _) = fixture_profile_seeded_with_output(
            vec![text("plain reply"), reply],
            settings,
            Profile::OpenAi,
            4096,
            None,
            |_| (),
        )
        .await;
        f.session = create_title_session(&f, None, true).await;
        submit(&f).await;
        done(&f).await;

        let state = f.runtime.state(f.session).await.unwrap();
        let budget = &state["usage"]["cumulative"];
        assert_eq!(state["session"]["title"], expected);
        assert_eq!(budget["by_purpose"], json!({"main":1,"title":1}));
        assert_eq!(budget["pending_requests"], 0);
        assert_eq!(budget["failed_requests"], failed);
        assert_eq!(budget["reported_tokens"], reported);
        let history = events(&f).await;
        let title = history
            .iter()
            .find(|event| event.kind == "budget.admitted" && event.payload["purpose"] == "title")
            .unwrap();
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["max_completion_tokens"], 4096);
        assert_eq!(requests[1]["max_completion_tokens"], 128);
        assert_eq!(title.payload["output_tokens"], 128);
    }
}

#[tokio::test]
async fn boundary_stop_allows_the_main_reply_but_only_a_local_title() {
    let mut f = fixture(
        vec![text("plain reply"), text("unexpected title")],
        RuntimeSettings::default(),
    )
    .await;
    f.session = create_title_session(&f, None, true).await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.mock.hold_reply.lock().unwrap() = Some((1, gate.clone()));
    submit(&f).await;
    gate.entered.notified().await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    gate.release.notify_one();
    done(&f).await;

    // Stop publishes its state before the background local fallback runs.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(event) = events(&f).await.into_iter().find(|e| e.kind == TITLE_EVENT) {
                assert_eq!(event.payload["title"], "Please perform this bounded test");
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

fn has_title_tool(request: &Value) -> bool {
    request["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "set_session_title")
    })
}

#[tokio::test]
async fn untitled_is_rejected_for_new_automatic_writes_but_still_replays() {
    let mut f = fixture(
        vec![
            calls(&[(
                "placeholder",
                "set_session_title",
                json!({"title":" Untitled "}),
            )]),
            text("done"),
            // Auxiliary title call also returns reserved placeholder -> falls back locally.
            text("Untitled"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = create_title_session(&f, None, true).await;
    let rejected = f
        .runtime
        .append(f.session, TITLE_EVENT, json!({"title":"Untitled"}))
        .await
        .unwrap_err();
    assert_eq!(rejected.code, -32602);
    let mut historical = events(&f).await;
    let mut old = historical[0].clone();
    old.kind = TITLE_EVENT.into();
    old.payload = json!({"title":"Untitled"});
    historical.push(old);
    assert_eq!(
        crate::storage::projected_session_title(&historical).unwrap(),
        "Untitled"
    );

    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let updates: Vec<_> = history.iter().filter(|e| e.kind == TITLE_EVENT).collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(
        updates[0].payload,
        json!({"title":"Please perform this bounded test"})
    );
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        3,
        "two main steps + one out-of-context auxiliary title attempt"
    );
}

#[tokio::test]
async fn displaying_untitled_does_not_grant_creation_eligibility() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    for (title, interactive) in [(Some(""), true), (Some("Untitled"), true), (None, false)] {
        f.session = create_title_session(&f, title, interactive).await;
        submit(&f).await;
        done(&f).await;
        assert_eq!(
            f.runtime.state(f.session).await.unwrap()["session"]["title"],
            "Untitled"
        );
        assert!(events(&f).await.iter().all(|e| e.kind != TITLE_EVENT));
    }
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| !has_title_tool(request)));
}

#[tokio::test]
async fn manual_title_is_revision_checked_and_blocks_automatic_replacement() {
    let mut f = fixture(
        vec![
            calls(&[(
                "unsolicited",
                "set_session_title",
                json!({"title":"wrong title"}),
            )]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let named = f.session;
    let creation = Uuid::new_v4();
    f.session = f
        .runtime
        .db(move |s| {
            s.create_session_with_title_input(creation, None, None, true)
                .map(|v| v.id)
        })
        .await
        .unwrap();
    let session = f.session;
    let rename = |session_id, operation_id, expected: &str, title: &str| SetSessionTitle {
        session_id,
        operation_id,
        expected_title: expected.into(),
        title: title.into(),
    };
    let first = Uuid::new_v4();
    let result = f
        .runtime
        .set_session_title(rename(session, first, "Untitled", "  人工   命名  "))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"session_id":session,"title":"人工   命名","replayed":false})
    );
    // Mutating the title neither changes the frozen create receipt nor makes
    // subsequent verified reads (including list/search) use its old title.
    let retry = f
        .runtime
        .db(move |s| s.create_session_with_title_input(creation, None, None, true))
        .await
        .unwrap();
    assert_eq!(retry.title, "Untitled");
    let change = f
        .runtime
        .set_session_title(rename(session, Uuid::new_v4(), "Untitled", "stale"))
        .await
        .unwrap_err();
    assert_eq!(change.code, crate::wire::CONFLICT);
    f.runtime
        .set_session_title(rename(session, Uuid::new_v4(), "人工   命名", "复核后标题"))
        .await
        .unwrap();
    let retry = f
        .runtime
        .set_session_title(rename(session, first, "Untitled", "人工   命名"))
        .await
        .unwrap();
    assert_eq!(retry["replayed"], true);
    f.runtime
        .set_session_title(rename(
            named,
            Uuid::new_v4(),
            "runtime test",
            "自定义会话新标题",
        ))
        .await
        .unwrap();
    assert_eq!(
        f.runtime.state(named).await.unwrap()["session"]["title"],
        "自定义会话新标题"
    );
    assert!(
        f.mock.requests.lock().unwrap().is_empty(),
        "manual rename does not call the model"
    );

    // Even a forged automatic event cannot undo a title the operator set.
    let rejected = f
        .runtime
        .append(session, TITLE_EVENT, json!({"title":"wrong title"}))
        .await
        .unwrap_err();
    assert_eq!(rejected.code, crate::wire::CONFLICT);
    submit(&f).await;
    done(&f).await;
    assert!(f.mock.requests.lock().unwrap().iter().all(|request| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["function"]["name"] != "set_session_title")
    }));
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|event| event.kind == TITLE_EVENT)
            .count(),
        2
    );
    assert_eq!(
        f.runtime.state(session).await.unwrap()["session"]["title"],
        "复核后标题"
    );
    assert!(
        f.runtime.replay(session).await.unwrap()["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|request| request["matches"] == true)
    );

    f.runtime
        .lifecycle(
            session,
            Uuid::new_v4(),
            crate::journal::SessionAction::Archive,
        )
        .await
        .unwrap();
    let archived = f
        .runtime
        .set_session_title(rename(session, Uuid::new_v4(), "复核后标题", "禁止"))
        .await
        .unwrap_err();
    assert_eq!(archived.code, crate::wire::CONFLICT);
}
