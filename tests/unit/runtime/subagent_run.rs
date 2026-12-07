use super::*;

#[tokio::test]
async fn isolated_subagent_runs_once_and_returns_one_parent_tool_receipt() {
    let task = "Count only the supplied tokens: red blue";
    let answer = "child-return-marker";
    let mut f = fixture(
        vec![
            calls(&[(
                "delegate",
                "subagent.run",
                json!({"task":task, "description":"Count tokens"}),
            )]),
            text(answer),
            text("parent finished"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    let private = "parent-history-not-for-delegate";
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), private.into())
        .await
        .unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let tools = requests[0]["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|t| t["function"]["name"] == "subagent_run")
    );
    assert!(
        tools
            .iter()
            .find(|t| t["function"]["name"] == "help")
            .unwrap()["function"]["parameters"]["properties"]["names"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("subagent_run"))
    );
    let child = &requests[1];
    assert!(child.get("tools").is_none());
    assert!(!child.to_string().contains(private));
    let user: Vec<_> = child["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .collect();
    assert_eq!(user.len(), 1);
    assert_eq!(user[0]["role"], "user");
    assert_eq!(user[0]["content"], task);
    let receipt = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "delegate")
        .unwrap();
    let outcome: Value = serde_json::from_str(receipt["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["result"]["untrusted_text"], answer);
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["status"], "completed");
    assert_eq!(outcome["result"]["call_id"], results[0].payload["call_id"]);
    assert!(history.iter().all(|e| !e.kind.starts_with("team.")));
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["requests"], 3);
    let session = f.session;
    f.runtime
        .db(move |s| {
            assert!(s.team(session)?.is_none());
            assert!(s.members(session)?.is_empty());
            assert!(s.tasks(session)?.is_empty());
            let built = crate::bundle::build_export(
                s,
                session,
                crate::bundle::ExportOptions::default(),
                &CancellationToken::new(),
            )?;
            assert_eq!(
                crate::bundle::verify_bundle(&built.bytes)?["verified"],
                true
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn restricted_prefixes_and_unsnapshotted_calls_cannot_delegate() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, mut step) = admission_owner(&f).await;
    let slot = CallSlot {
        index: 0,
        provider_tool_id: "forged".into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "subagent.run".into(),
        provider_tool_name: "subagent_run".into(),
        raw_arguments: json!({"task":"do nothing"}).to_string(),
    };
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    assert!(events(&f).await.iter().any(|e| e.kind == "tool.result"
        && e.payload["effect"] == "none"
        && e.payload["status"] != "completed"));
    assert!(f.mock.requests.lock().unwrap().is_empty());
    for (read_only, approval_only, tools) in [
        (true, false, true),
        (false, true, true),
        (false, false, false),
    ] {
        f.runtime
            .lock()
            .sessions
            .get_mut(&f.session)
            .unwrap()
            .team_read_only = read_only;
        step.approval_only = approval_only;
        step.model.capabilities.tools = tools;
        let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
        assert!(!json!(prefix.tools).to_string().contains("subagent_run"));
        assert!(!json!(prefix.registry).to_string().contains("subagent.run"));
    }
}

#[tokio::test]
async fn subagent_uses_both_the_turn_and_cumulative_request_limits() {
    for settings in [
        RuntimeSettings {
            max_requests: 1,
            ..Default::default()
        },
        RuntimeSettings {
            cumulative: crate::budget::BudgetSettings {
                max_requests: Some(1),
                ..Default::default()
            },
            ..Default::default()
        },
    ] {
        let f = fixture(
            vec![calls(&[(
                "delegate",
                "subagent.run",
                json!({"task":"Must not send", "description":"Ask helper"}),
            )])],
            settings,
        )
        .await;
        submit(&f).await;
        done(&f).await;
        assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
        let history = events(&f).await;
        assert!(!history.iter().any(|e| e.kind == "tool.started"
            || (e.kind == "budget.admitted" && e.payload["purpose"] == "subagent")));
        assert!(controls(&f).await.budget_exhausted);
    }
}

#[tokio::test]
async fn subagent_never_dispatches_its_own_calls_or_retries_a_provider_failure() {
    for (reply, status, code) in [
        (
            calls(&[("forged", "file.list", json!({"description":"Not allowed"}))]),
            "failed",
            "subagent_no_valid_reply",
        ),
        ((503, Value::Null), "interrupted", "subagent_reply_unknown"),
    ] {
        let f = fixture(
            vec![
                calls(&[(
                    "delegate",
                    "subagent.run",
                    json!({"task":"Return text only", "description":"Ask helper"}),
                )]),
                reply,
                text("parent finished"),
            ],
            RuntimeSettings::default(),
        )
        .await;
        submit(&f).await;
        done(&f).await;
        {
            let requests = f.mock.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert!(requests[1].get("tools").is_none());
            assert!(
                requests[2]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| { m["role"] == "tool" && m["tool_call_id"] == "delegate" })
            );
        }
        let history = events(&f).await;
        let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].payload["status"], status);
        let receipt: Value =
            serde_json::from_str(results[0].payload["message"]["content"].as_str().unwrap())
                .unwrap();
        assert_eq!(receipt["result"]["code"], code);
        assert!(receipt["result"].get("untrusted_text").is_none());
    }
}
