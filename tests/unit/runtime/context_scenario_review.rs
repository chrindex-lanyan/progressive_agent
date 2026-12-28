use super::*;

async fn responses(State(mock): State<Mock>, Json(body): Json<Value>) -> impl IntoResponse {
    let index = {
        let mut requests = mock.requests.lock().unwrap();
        requests.push(body);
        requests.len()
    };
    let (_, reply) = mock.replies.lock().unwrap().pop_front().unwrap();
    let mut response = json!({
        "id":format!("response_{index}"),"status":"completed",
        "output":[{"type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":reply["content"]}]}]
    });
    if let Some(usage) = reply.get("__mock_usage") {
        response["usage"] = usage.clone();
    }
    let frame = json!({"type":"response.completed","response":response});
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {frame}\n\n"),
    )
}

fn settings() -> RuntimeSettings {
    RuntimeSettings {
        context_budget_tokens: Some(100_000),
        compaction: crate::compaction::CompactionSettings {
            l1_keep_recent_messages: 2,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn metered_reply(content: &str, tokens: u64) -> (u16, Value) {
    let mut reply = text(content);
    reply.1["__mock_usage"] =
        json!({"input_tokens":tokens,"output_tokens":4,"total_tokens":tokens+4});
    reply
}

async fn add_responses(
    f: &Fixture,
    provider_id: &str,
) -> (ModelSelection, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut catalog = f.runtime.registry().catalog().clone();
    let mut provider = catalog.providers["legacy"].clone();
    provider.profile = Profile::OpenAiResponses;
    provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    provider.models.get_mut("default").unwrap().wire_model = "responses-wire".into();
    catalog.providers.insert(provider_id.into(), provider);
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into()))).unwrap(),
    );
    let app = Router::new()
        .route("/responses", post(responses))
        .with_state(f.mock.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    f.runtime.install_catalog(registry, CatalogSource::Config);
    let target = ModelSelection {
        provider_id: provider_id.into(),
        model_id: "default".into(),
    };
    (target, server)
}

async fn reopen_with_catalog(f: &mut Fixture) {
    let registry = f.runtime.registry();
    reopen_fixture(f).await;
    f.runtime.install_catalog(registry, CatalogSource::Config);
    f.runtime.activate();
}

#[tokio::test]
async fn switch_protocol_compact_reopen_and_continue_with_a_protected_tool_pair() {
    let mut f = fixture(
        vec![
            text("original answer"),
            l2_reply("retained goal"),
            metered_reply("first follow-up", 4000),
            text("final follow-up"),
        ],
        settings(),
    )
    .await;
    f.runtime.activate();
    let session = f.session;
    f.runtime
        .submit(session, Uuid::new_v4(), "old working notes ".repeat(3200))
        .await
        .unwrap();
    done(&f).await;

    // Reproduce an old session with a recorded but unresolved file write.
    let slot = f
        .runtime
        .db(move |store| {
            let (mut slots, _) = crate::runtime::management_tests::seed_unknowns(store, session, 1);
            Ok(slots.remove(0))
        })
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    let (target, server) = add_responses(&f, "responses").await;
    f.runtime.activate();
    assert!(controls(&f).await.needs_review);
    assert!(
        f.runtime
            .select_model(session, Uuid::new_v4(), target.clone())
            .await
            .is_err()
    );
    assert!(f.runtime.request_compact(session).await.is_err());
    f.runtime
        .acknowledge_unknown_effect(
            session,
            Uuid::new_v4(),
            slot.call_id,
            slot.primary_result_event_id,
        )
        .await
        .unwrap();
    f.runtime
        .select_model(session, Uuid::new_v4(), target)
        .await
        .unwrap();
    f.runtime.request_compact(session).await.unwrap();
    done(&f).await;
    let checkpoint = events(&f)
        .await
        .into_iter()
        .find(|event| event.kind == "context.checkpoint")
        .unwrap();

    reopen_with_catalog(&mut f).await;
    assert!(controls(&f).await.user_stopped);
    f.runtime
        .submit(session, Uuid::new_v4(), "continue work".into())
        .await
        .unwrap();
    f.runtime.resume(session, false).await.unwrap();
    done(&f).await;
    let first = f.runtime.state_window(session).await.unwrap();
    assert_eq!(first["usage"]["budget"]["remaining_context_tokens"], 96_000);
    f.runtime
        .submit(session, Uuid::new_v4(), "last question".into())
        .await
        .unwrap();
    done(&f).await;
    server.abort();

    let state = f.runtime.state_window(session).await.unwrap();
    let usage = &state["usage"];
    let budget = &usage["budget"];
    let current = usage["compaction"]["predicted_trigger"]["current_input_tokens"]
        .as_u64()
        .unwrap();
    // The historical tool turn also lacks usage, so count the new omission only.
    assert_eq!(
        usage["missing_usage"],
        first["usage"]["missing_usage"].as_u64().unwrap() + 1
    );
    assert_eq!(budget["last_prompt_tokens"], 4000);
    assert_eq!(budget["current_input_estimated"], true);
    assert_eq!(budget["remaining_context_tokens"], 100_000 - current);
    assert!(!exists(f.workspace.join("must-not-run-0.txt")).await);
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let history = events(&f).await;
    let mains: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(mains.len(), 3);
    for main in &mains[1..] {
        assert_eq!(
            main.payload[crate::projection::CHECKPOINT_FIELD],
            json!(checkpoint.event_id)
        );
    }
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0]["messages"].is_array());
    assert!(!requests[1].to_string().contains("outcome_unknown"));
    for request in &requests[2..] {
        assert_eq!(request["model"], "responses-wire");
        let input = &request["input"];
        let body = input.to_string();
        assert!(body.contains("retained goal") && body.contains("continue work"));
        assert!(!body.contains("old working notes"));
        let pair: Vec<_> = input
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["call_id"] == slot.provider_tool_id)
            .collect();
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[0]["type"], "function_call");
        assert_eq!(pair[1]["type"], "function_call_output");
        assert!(
            pair[1]["output"]
                .as_str()
                .unwrap()
                .contains("outcome_unknown")
        );
    }
    assert!(requests[3]["input"].to_string().contains("first follow-up"));
}

#[tokio::test]
async fn manual_tail_matches_the_wire_and_budget_across_protocols_and_restart() {
    use super::manual_l1::{results, tool_history};
    let mut f = tool_history(true, l2_reply("listing goal")).await;
    let session = f.session;
    let (target, server) = add_responses(&f, "responses").await;
    f.runtime
        .select_model(session, Uuid::new_v4(), target)
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    server.abort();
    // Responses omitted usage. The estimate must describe the transmitted
    // preview and its untouched parallel result, not the original full pair.
    let state = f.runtime.state_window(session).await.unwrap();
    let budget = &state["usage"]["budget"];
    reopen_with_catalog(&mut f).await;
    let original = ModelSelection {
        provider_id: "legacy".into(),
        model_id: "default".into(),
    };
    f.runtime
        .select_model(session, Uuid::new_v4(), original)
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);

    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    let sent = &requests[5];
    let estimate = crate::compaction::estimate_request_tokens(sent, &encode(sent).unwrap());
    assert_eq!(budget["current_input_estimated"], true);
    assert_eq!(budget["current_input_tokens"], estimate);
    assert_eq!(budget["remaining_context_tokens"], 256_000 - estimate);
    let outputs: Vec<_> = sent["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    assert_eq!(outputs.len(), 2);
    let preview = outputs[0]["output"].as_str().unwrap();
    assert!(preview.starts_with(crate::compaction::TRUNCATION_PREFIX));
    let right = results(&requests[3])[2];
    assert_eq!(outputs[1]["output"], right);
    assert_eq!(results(&requests[6]), [preview, right]);
    for request in &requests[5..] {
        assert_eq!(request.to_string().matches("listing goal").count(), 1);
    }
}

#[tokio::test]
async fn switching_after_compaction_keeps_the_summary_and_uses_the_new_protocol_budget() {
    verify_protocol_switch_after_compaction("responses").await;
}

#[tokio::test]
async fn editing_the_provider_in_place_after_compaction_resets_calibration() {
    verify_protocol_switch_after_compaction("legacy").await;
}

#[tokio::test]
async fn checkpoint_chain_survives_compacting_with_a_second_provider_and_switching_back() {
    let mut f = super::manual_checkpoint::compacted(true, None).await;
    let session = f.session;
    let (target, server) = add_responses(&f, "responses").await;
    f.runtime
        .select_model(session, Uuid::new_v4(), target)
        .await
        .unwrap();
    f.mock.replies.lock().unwrap().extend([
        l2_reply("second provider goal"),
        text("back on original provider"),
    ]);
    f.runtime
        .submit(
            session,
            Uuid::new_v4(),
            "second provider notes ".repeat(700),
        )
        .await
        .unwrap();
    done(&f).await;
    submit(&f).await;
    done(&f).await;
    f.runtime.request_compact(session).await.unwrap();
    done(&f).await;
    server.abort();

    let history = events(&f).await;
    let checkpoints: Vec<_> = history
        .iter()
        .filter(|e| e.kind == crate::projection::CHECKPOINT_KIND)
        .collect();
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(
        checkpoints[1].payload[crate::projection::CHECKPOINT_FIELD],
        json!(checkpoints[0].event_id)
    );
    reopen_with_catalog(&mut f).await;
    let original = ModelSelection {
        provider_id: "legacy".into(),
        model_id: "default".into(),
    };
    f.runtime
        .select_model(session, Uuid::new_v4(), original)
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    let summary_request = requests[5]["input"].to_string();
    assert!(summary_request.contains("persistent goal"));
    assert!(!summary_request.contains("early-raw-history"));
    let final_request = requests[6]["messages"].to_string();
    assert_eq!(final_request.matches("second provider goal").count(), 1);
    assert!(!final_request.contains("early-raw-history"));
    assert!(!final_request.contains("second provider notes"));
    assert!(final_request.contains("second followup"));
}

async fn verify_protocol_switch_after_compaction(provider_id: &str) {
    // The old 30k reading exceeds the new request's estimate and the 27k soft limit.
    let mut cfg = settings();
    cfg.compaction.soft_trigger_pct = Some(27);
    let mut second = text("prior answer");
    second.1["__mock_usage"] =
        json!({"prompt_tokens":30_000,"completion_tokens":3,"total_tokens":30_003});
    let mut f = fixture(
        vec![
            text("first answer"),
            second,
            l2_reply("old provider summary"),
            text("first reply after switch"),
            metered_reply("final answer", 23_000),
        ],
        cfg,
    )
    .await;
    let session = f.session;
    f.runtime.activate();
    f.runtime
        .submit(
            session,
            Uuid::new_v4(),
            format!("original task {}", "long notes ".repeat(4200)),
        )
        .await
        .unwrap();
    done(&f).await;
    submit(&f).await;
    done(&f).await;
    f.runtime.request_compact(session).await.unwrap();
    done(&f).await;
    let before = f.runtime.state_window(session).await.unwrap();
    assert!(before["usage"]["budget"]["compacted_input_tokens"].is_number());

    // An in-place catalog edit leaves the session binding untouched.
    let (target, server) = add_responses(&f, provider_id).await;
    if provider_id != "legacy" {
        f.runtime
            .select_model(session, Uuid::new_v4(), target)
            .await
            .unwrap();
    }
    reopen_with_catalog(&mut f).await;
    let after = f.runtime.state_window(session).await.unwrap();
    assert!(after["usage"]["budget"]["compacted_input_tokens"].is_null());
    submit(&f).await;
    done(&f).await;
    let missing = f.runtime.state_window(session).await.unwrap();
    let usage = &missing["usage"];
    let current = usage["budget"]["current_input_tokens"].as_u64().unwrap();
    assert!(current < 27_000);
    assert_eq!(
        usage["compaction"]["predicted_trigger"]["soft_pressure_tokens"],
        27_000
    );
    assert_eq!(usage["budget"]["last_prompt_tokens"], 30_000);
    assert_eq!(usage["budget"]["current_input_estimated"], true);
    assert_eq!(
        usage["compaction"]["predicted_trigger"]["current_source"],
        "script_heuristic"
    );
    assert_eq!(
        usage["budget"]["remaining_context_tokens"],
        100_000 - current
    );

    reopen_with_catalog(&mut f).await;
    submit(&f).await;
    done(&f).await;
    server.abort();
    let final_state = f.runtime.state_window(session).await.unwrap();
    let budget = &final_state["usage"]["budget"];
    assert_eq!(budget["current_input_estimated"], false);
    assert_eq!(budget["remaining_context_tokens"], 77_000);
    let summaries = events(&f)
        .await
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .count();
    assert_eq!(
        summaries, 1,
        "only the requested manual summary should have run"
    );
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    for request in &requests[3..] {
        assert_eq!(request["model"], "responses-wire");
        let input = request["input"].to_string();
        assert!(!input.contains("original task"));
        assert!(input.contains("prior answer"));
        assert_eq!(input.matches("old provider summary").count(), 1);
    }
    assert!(
        requests[4]["input"]
            .to_string()
            .contains("first reply after switch")
    );
}
