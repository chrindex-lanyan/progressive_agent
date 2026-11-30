use super::*;

#[tokio::test]
async fn public_question_rpc_interactive_creation_and_late_cancel_contract() {
    let temp = tempfile::tempdir().unwrap();
    let store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();

    let default = core
        .business(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"default interactive"}),
        )
        .await
        .unwrap();
    assert!(
        default.get("interactive").is_none(),
        "legacy response shape stays unchanged"
    );
    let noninteractive = core
        .business(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"noninteractive","interactive":false}),
        )
        .await
        .unwrap();
    assert_eq!(noninteractive["interactive"], false);
    let info = core.business("system.info", json!({})).await.unwrap();
    for capability in ["question.list", "question.answer", "question.cancel"] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability))
        );
    }

    let session = Uuid::parse_str(default["id"].as_str().unwrap()).unwrap();
    let run = Uuid::new_v4();
    let step = Uuid::new_v4();
    let question = Uuid::new_v4();
    let request = json!({
        "question":"Public RPC question","kind":"single_choice",
        "options":[{"id":"opt_1","label":"one"},{"id":"opt_2","label":"other"}],
        "allow_text":true,"timeout_seconds":30,
        "deadline_utc":(chrono::Utc::now()+chrono::Duration::seconds(30)).to_rfc3339(),
        "run_id":run,"step_id":step
    });
    {
        let mut store = core.storage.lock().unwrap();
        store.create_run(session, run).unwrap();
        store
            .create_question(question, session, run, step, request, "pending")
            .unwrap();
    }
    let operation = Uuid::new_v4();
    let late = core
        .business("question.answer", json!({
            "session_id":session,"question_id":question,"operation_id":operation,"text":"not accepted"
        }))
        .await
        .unwrap();
    assert_eq!(late["accepted"], false);
    assert_eq!(late["late"], true);
    assert_eq!(late["effective"], false);
    assert_eq!(late["question"]["status"], "pending");
    assert!(late["question"]["answer"].is_null());
    let replay = core
        .business("question.answer", json!({
            "session_id":session,"question_id":question,"operation_id":operation,"text":"not accepted"
        }))
        .await
        .unwrap();
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["late"], true);

    let cancelled = core
        .business(
            "question.cancel",
            json!({"session_id":session,"question_id":question}),
        )
        .await
        .unwrap();
    assert_eq!(cancelled["effective"], false);
    assert_eq!(cancelled["question"]["status"], "cancelled");
    let listed = core
        .business("question.list", json!({"session_id":session,"limit":50}))
        .await
        .unwrap();
    assert_eq!(listed["questions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["questions"][0]["id"], json!(question));
    assert_eq!(listed["questions"][0]["status"], "cancelled");
    {
        let store = core.storage.lock().unwrap();
        assert!(store.list_inputs(session).unwrap().is_empty());
        assert!(store.list_approvals(session).unwrap().is_empty());
    }

    assert_eq!(
        core.business("question.list", json!({"session_id":session,"limit":0}))
            .await
            .unwrap_err()
            .code,
        -32602
    );
    assert_eq!(
        core.business(
            "question.answer",
            json!({
                "session_id":session,"question_id":question,"operation_id":Uuid::new_v4(),
                "text":"approved?","approved":true
            })
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
    assert_eq!(
        core.business(
            "question.cancel",
            json!({"session_id":session,"question_id":Uuid::new_v4()})
        )
        .await
        .unwrap_err()
        .code,
        wire::NOT_FOUND
    );
    core.shutdown();
}
