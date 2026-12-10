use super::*;

#[tokio::test]
async fn capability_refusal_from_real_provider_remains_full_exportable() {
    let mut f = fixture(
        vec![calls(&[(
            "forbidden",
            "file.write",
            json!({"path":"forbidden.txt","content":"never","create_new":true}),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    let mut catalog = f.runtime.registry().catalog().clone();
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .tools = false;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("fake-capability-test-key".into())),
        )
        .unwrap(),
    );
    let (channel, _) = broadcast::channel(256);
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        crate::prompts::PromptSettings::default(),
        RuntimeSettings::default(),
        channel,
    );
    f.runtime.recover().await.unwrap();
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(f.mock.requests.lock().unwrap()[0].get("tools").is_none());
    assert!(
        history
            .iter()
            .any(|e| e.kind == "model.failed" && e.payload["code"] == "model_tool_calls_forbidden")
    );
    assert!(history.iter().all(|e| !matches!(
        e.kind.as_str(),
        "model.response" | "tool.intent" | "tool.started" | "tool.result"
    )));
    assert!(!f.workspace.join("forbidden.txt").exists());
    let session = f.session;
    let built = f
        .runtime
        .db(move |store| {
            crate::bundle::build_export(
                store,
                session,
                crate::bundle::ExportOptions::default(),
                &CancellationToken::new(),
            )
        })
        .await
        .unwrap();
    let report = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["replay"]["replayable"], true);
    assert_eq!(report["replay"]["projection_versions"], json!([2]));
    let live_replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(live_replay["projection_version"], 2);
    assert_eq!(live_replay["projection_versions"], json!([2]));
    assert_eq!(report["execution_authority"], false);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn builtin_workspace_write_records_the_frozen_policy_without_a_judge() {
    let f = fixture(
        vec![
            calls(&[(
                "write",
                "file.write",
                json!({"path":"local.txt","content":"bounded","create_new":true}),
            )]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("local.txt")).unwrap(),
        "bounded"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert_eq!(
        f.runtime.approvals(f.session).await.unwrap()["approvals"],
        json!([])
    );
    let history = events(&f).await;
    let evaluation = history
        .iter()
        .find(|e| e.kind == "audit.note" && e.payload["category"] == "workspace_builtin_policy")
        .unwrap();
    let started = history.iter().find(|e| e.kind == "tool.started").unwrap();
    assert_eq!(evaluation.payload["decision"], "allow");
    assert_eq!(evaluation.payload["source"], "policy");
    assert!(
        history
            .iter()
            .all(|e| e.payload["purpose"] != "auto_approval")
    );
    assert_eq!(
        evaluation.payload["plan_hash"],
        started.payload["plan_hash"]
    );
    assert_eq!(evaluation.payload["call_id"], started.payload["call_id"]);
}

#[tokio::test]
async fn read_only_writes_each_need_human_even_when_ai_is_enabled() {
    let f = fixture(
        vec![
            calls(&[
                (
                    "first",
                    "file.write",
                    json!({"path":"one.txt","content":"first","create_new":true}),
                ),
                (
                    "second",
                    "file.write",
                    json!({"path":"two.txt","content":"second","create_new":true}),
                ),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    let first = waiting(&f, None).await;
    assert!(!exists(f.workspace.join("one.txt")).await);
    assert_eq!(
        f.runtime
            .approval_window(f.session, false, None)
            .await
            .unwrap()["pending"]["source"],
        "human"
    );
    f.runtime
        .approve(f.session, first, true, "one write".into())
        .await
        .unwrap();
    let second = waiting(&f, Some(first)).await;
    assert!(exists(f.workspace.join("one.txt")).await);
    assert!(!exists(f.workspace.join("two.txt")).await);
    f.runtime
        .approve(f.session, second, false, "one shot only".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!exists(f.workspace.join("two.txt")).await);
    assert_eq!(
        f.runtime.session_configuration(f.session).await.unwrap()["permission_mode"],
        "read-only"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        events(&f)
            .await
            .iter()
            .all(|e| e.payload["purpose"] != "auto_approval")
    );
}
