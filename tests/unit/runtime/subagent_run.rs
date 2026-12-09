use super::*;

#[tokio::test]
async fn retired_subagent_is_never_offered_and_forged_calls_are_rejected_without_provider_io() {
    let mut f = fixture(
        vec![
            calls(&[(
                "delegate",
                "subagent.run",
                json!({"task":"Count tokens", "description":"Try retired subagent"}),
            )]),
            text("handled rejection cleanly"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "try subagent".into())
        .await
        .unwrap();
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "retired subagent must not call provider");
    let tools = requests[0]["tools"].as_array().unwrap();
    assert!(
        !tools
            .iter()
            .any(|t| t["function"]["name"] == "subagent_run")
    );
    assert!(
        !tools
            .iter()
            .find(|t| t["function"]["name"] == "help")
            .unwrap()["function"]["parameters"]["properties"]["names"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("subagent_run"))
    );
    let receipt = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "delegate")
        .unwrap();
    let outcome: Value = serde_json::from_str(receipt["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["status"], "denied");
    assert_eq!(outcome["result"]["code"], "subagent_not_offered");
    let history = events(&f).await;
    assert!(history.iter().all(|e| e.payload["purpose"] != "subagent"));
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
        (false, false, true),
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
