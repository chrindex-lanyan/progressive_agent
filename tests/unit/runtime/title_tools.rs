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
async fn local_fallback_uses_original_body_without_a_model_request_and_survives_reopen() {
    let mut f = fixture(vec![text("plain reply")], RuntimeSettings::default()).await;
    f.session = create_title_session(&f, None, true).await;
    let body = format!(" \t修复　<会话>\u{202e}\r\n{}", "界".repeat(100));
    let expected = format!("修复 <会话> {}", "界".repeat(72));
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), body)
        .await
        .unwrap();
    done(&f).await;

    let history = events(&f).await;
    let (last_index, update) = history
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == TITLE_EVENT)
        .unwrap();
    assert_eq!(update.payload, json!({"title":expected}));
    assert!(
        history[..last_index]
            .iter()
            .any(|e| e.kind == "run.finished")
    );
    assert_eq!(expected.chars().count(), crate::storage::TITLE_MAX_CHARS);
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["session"]["title"],
        expected
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "no auxiliary title inference request");
        assert!(has_title_tool(&requests[0]));
        assert!(requests[0]["tool_choice"].is_null() || requests[0]["tool_choice"] == "auto");
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["requests"][0]["matches"],
        true
    );
    reopen_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["session"]["title"],
        expected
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
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!has_title_tool(&requests[1]));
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
        2,
        "only the ordinary tool loop"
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
async fn automation_and_recovered_worker_completion_do_not_supply_a_local_title() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    f.session = create_title_session(&f, None, true).await;
    let id = Uuid::new_v4();
    f.runtime
        .save_automation(crate::storage::SaveAutomation {
            id,
            session_id: f.session,
            expected_revision: 0,
            title: "scheduled".into(),
            prompt: "Do not title from this scheduled input".into(),
            due_at: (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
            interval_seconds: None,
            timezone: "UTC".into(),
            enabled: true,
        })
        .await
        .unwrap();
    f.runtime.ready.store(true, Ordering::SeqCst);
    f.runtime.automation_tick(chrono::Utc::now()).await.unwrap();
    done(&f).await;
    assert_eq!(
        f.runtime
            .automation_results(f.session, id, 0, 20)
            .await
            .unwrap()["runs"][0]["status"],
        "completed"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(events(&f).await.iter().all(|e| e.kind != TITLE_EVENT));

    let worker = seed_leader_completion(&f).await;
    reopen_fixture(&mut f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "recovery is network-free"
    );
    f.runtime.activate();
    done(&f).await;
    let history = events(&f).await;
    assert!(history.iter().any(|e| e.event_id == worker
        && e.kind == "user.message"
        && e.payload["origin"] == "team_completion"));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(history.iter().all(|e| e.kind != TITLE_EVENT));

    submit(&f).await;
    done(&f).await;
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["session"]["title"],
        "Please perform this bounded test"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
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
