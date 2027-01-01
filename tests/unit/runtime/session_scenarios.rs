use super::*;

#[tokio::test]
async fn workspace_note_is_frozen_once_per_session_across_compaction_and_fork() {
    let mut f = fixture(
        vec![
            text("one"),
            text("two"),
            l2_reply("condensed"),
            text("after compaction"),
            text("fork"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(100000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let path = {
        let mut store = f.runtime.store.lock().unwrap();
        let path = store
            .prepare_workspace_note_dir()
            .unwrap()
            .join(crate::workspace_note::FILE_NAME);
        std::fs::write(&path, "original-note-123").unwrap();
        f.session = store
            .create_session(Uuid::new_v4(), "with note")
            .unwrap()
            .id;
        path
    };
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "long report ".repeat(5200))
        .await
        .unwrap();
    done(&f).await;
    std::fs::write(&path, "").unwrap();
    submit(&f).await;
    done(&f).await;
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    std::fs::write(&path, "next-note-456").unwrap();
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let source = f.session;
    f.session = f
        .runtime
        .db(move |s| s.fork_session(Uuid::new_v4(), source, None, false, false))
        .await
        .unwrap()
        .id;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    for i in [0, 1, 3] {
        let body = requests[i].to_string();
        assert_eq!(body.matches("original-note-123").count(), 1);
        assert!(!body.contains("next-note-456"));
    }
    assert!(requests[3].to_string().contains("condensed"));
    let branch = requests[4].to_string();
    assert!(!branch.contains("original-note-123"));
    assert_eq!(branch.matches("next-note-456").count(), 1);
}

#[tokio::test]
async fn session_fork_continues_after_a_complete_tool_exchange_without_replaying_it() {
    let f = fixture(
        vec![
            calls(&[("a", "help", json!({}))]),
            text("first answer"),
            text("branch answer"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(HELP_LOOP_BUDGET_TOKENS),
            ..RuntimeSettings::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let source = f.session;
    let end = events(&f)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == "model.response")
        .unwrap()
        .event_id;
    let fork = f
        .runtime
        .db(move |s| s.fork_session(Uuid::new_v4(), source, Some(end), false, false))
        .await
        .unwrap()
        .id;
    let before = f.runtime.state_window(fork).await.unwrap();
    assert_eq!(before["usage"]["requests"], 0);
    assert_eq!(f.runtime.state(fork).await.unwrap()["usage"]["requests"], 0);
    f.runtime
        .submit(fork, Uuid::new_v4(), "continue the branch".into())
        .await
        .unwrap();
    f.runtime.drain(Duration::from_secs(8)).await;
    let after = f.runtime.state_window(fork).await.unwrap();
    assert_eq!(after["usage"]["requests"], 1);
    let history = f
        .runtime
        .db(move |s| s.observed_journal(fork))
        .await
        .unwrap();
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.result").count(),
        1
    );
    assert!(!history.iter().any(|e| e.kind == "tool.started"));
    assert!(
        history
            .iter()
            .any(|e| e.kind == "model.response"
                && e.payload["message"]["content"] == "branch answer")
    );
}

#[tokio::test]
async fn failed_attempt_usage_reaches_both_state_views() {
    for retry in [0, 1] {
        let (status, mut bad) = malformed_tool_call_reply();
        bad["__mock_usage"] =
            json!({"prompt_tokens":100,"completion_tokens":11,"total_tokens":111});
        let f = fixture(
            vec![(status, bad), text("OK")],
            RuntimeSettings {
                model_retry_limit: retry,
                ..Default::default()
            },
        )
        .await;
        submit(&f).await;
        done(&f).await;
        let history = events(&f).await;
        let fail = history.iter().find(|e| e.kind == "model.failed").unwrap();
        let window = f.runtime.state_window(f.session).await.unwrap();
        let full = f.runtime.state(f.session).await.unwrap();
        let observed = super::usage::project(
            &history,
            &full["configuration"],
            &RuntimeSettings::default(),
        );
        assert_eq!(fail.payload["usage"]["total_tokens"], 111);
        assert_eq!(observed["totals"]["total_tokens"], 111 + retry * 2);
        assert_eq!(
            window["usage"]["cumulative"]["reported_tokens"],
            111 + retry * 2
        );
        assert_eq!(window["usage"]["totals"], full["usage"]["totals"]);
        assert_eq!(window["usage"]["totals"], observed["totals"]);
        assert_eq!(window["usage"]["requests"], retry + 1);
    }
}

#[tokio::test]
async fn current_input_after_compaction_follows_the_latest_snapshot() {
    for reports in [true, false] {
        let mut first = text("first");
        first.1["__mock_usage"] =
            json!({"prompt_tokens":20100,"completion_tokens":3,"total_tokens":20103});
        let mut second = text("second");
        second.1["__mock_usage"] =
            json!({"prompt_tokens":20200,"completion_tokens":3,"total_tokens":20203});
        let mut last = text("last");
        last.1["__mock_usage"] = if reports {
            json!({"prompt_tokens":4000,"completion_tokens":2,"total_tokens":4002})
        } else {
            Value::Null
        };
        let f = fixture(
            vec![first, second, l2_reply("short memo"), last],
            RuntimeSettings {
                context_budget_tokens: Some(100000),
                compaction: crate::compaction::CompactionSettings {
                    l1_keep_recent_messages: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        f.runtime.activate();
        f.runtime
            .submit(f.session, Uuid::new_v4(), "long report ".repeat(5200))
            .await
            .unwrap();
        done(&f).await;
        submit(&f).await;
        done(&f).await;
        f.runtime.request_compact(f.session).await.unwrap();
        done(&f).await;
        let checkpoint = f.runtime.state_window(f.session).await.unwrap();
        submit(&f).await;
        done(&f).await;
        let state = f.runtime.state_window(f.session).await.unwrap();
        let u = &state["usage"];
        let reqs = f.mock.requests.lock().unwrap();
        let body = reqs.last().unwrap().to_string();
        assert!(body.contains("short memo") && !body.contains("long report long report"));
        assert!(checkpoint["usage"]["budget"]["compacted_input_tokens"].is_number());
        assert!(checkpoint["usage"]["budget"]["reported_input_tokens"].is_null());
        if reports {
            assert_eq!(u["budget"]["reported_input_tokens"], 4_000);
            assert_eq!(u["budget"]["remaining_context_tokens"], 96000);
            assert_eq!(u["budget"]["current_input_estimated"], false);
        } else {
            assert_eq!(u["missing_usage"], 1);
            let current = u["compaction"]["predicted_trigger"]["current_input_tokens"]
                .as_u64()
                .unwrap();
            assert_eq!(u["budget"]["last_prompt_tokens"], 20_200);
            assert!(u["budget"]["reported_input_tokens"].is_null());
            assert_eq!(u["budget"]["current_input_tokens"], current);
            assert_eq!(u["budget"]["current_input_estimated"], true);
            assert_eq!(u["budget"]["remaining_context_tokens"], 100_000 - current);
        }
    }
}

#[tokio::test]
async fn rejected_selection_keeps_the_original_binding_for_later_submissions() {
    let f = fixture(vec![text("done")], RuntimeSettings::default()).await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime.activate();
    let selection = crate::journal::ModelSelection {
        provider_id: "legacy".into(),
        model_id: "removed".into(),
    };
    f.runtime
        .select_model(f.session, Uuid::new_v4(), selection)
        .await
        .unwrap_err();
    submit(&f).await;
    done(&f).await;
    let reqs = f.mock.requests.lock().unwrap();
    assert_eq!(reqs[0]["model"], "runtime-test");
}
