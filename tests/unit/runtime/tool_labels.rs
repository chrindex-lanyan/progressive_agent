use super::*;

pub(in crate::runtime) async fn unmarked_session(runtime: &RuntimeService, template: Uuid) -> Uuid {
    runtime
        .db(move |store| {
            Ok(store
                .seed_unmarked_test_session(template, Uuid::new_v4())
                .id)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn tool_label_v2_strips_only_decoration_even_in_deepseek_reasoning_history() {
    let raws = [
        r#"{ "limit":1 }"#,
        r#"{"description":"private ordinary label","limit":1}"#,
        r#"{"description":1e999,"limit":1}"#,
        r#"{"description":"first","description":"second","limit":1}"#,
        r#"{"description":"a\nb","limit":1}"#,
        r#"{"description":"ok","limit":"bad"}"#,
    ];
    let specs: Vec<_> = [
        "no-label",
        "ordinary",
        "wrong",
        "duplicate",
        "control",
        "bad-business",
    ]
    .iter()
    .map(|id| (*id, "file.list", json!({})))
    .collect();
    let mut first = calls(&specs);
    first.1["reasoning_content"] = json!("opaque synthetic reasoning fixture");
    for (call, raw) in first.1["tool_calls"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(raws)
    {
        call["function"]["arguments"] = json!(raw);
    }
    let mut last = text("done");
    last.1["reasoning_content"] = json!("synthetic final fixture");
    let (f, _) = fixture_profile_seeded_with_output(
        vec![first, last],
        RuntimeSettings::default(),
        Profile::DeepSeek,
        128,
        Some(true),
        |_| (),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let schemas = requests[0]["tools"].as_array().unwrap();
    for entry in schemas {
        let parameters = &entry["function"]["parameters"];
        let name = entry["function"]["name"].as_str().unwrap();
        assert!(
            !parameters["required"]
                .as_array()
                .is_some_and(|v| v.contains(&json!("description"))),
            "{name}"
        );
        assert_eq!(
            parameters["properties"].get("description").is_some(),
            matches!(name, "command_execute" | "job_start"),
            "{name}"
        );
    }
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    let prior = requests[0]["messages"].as_array().unwrap();
    let next = requests[1]["messages"].as_array().unwrap();
    assert_eq!(&next[..prior.len()], prior);
    let assistant = &next[prior.len()];
    assert_eq!(
        assistant["reasoning_content"],
        "opaque synthetic reasoning fixture"
    );
    for (call, raw) in assistant["tool_calls"].as_array().unwrap().iter().zip(raws) {
        assert_eq!(call["function"]["arguments"], raw);
    }
    let history = events(&f).await;
    let snapshots: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert!(
        snapshots
            .iter()
            .all(|e| e.payload[tool_description::VERSION_FIELD] == 2)
    );
    let response = history.iter().find(|e| e.kind == "model.response").unwrap();
    for (slot, raw) in response.payload["call_slots"]
        .as_array()
        .unwrap()
        .iter()
        .zip(raws)
    {
        assert_eq!(slot["raw_arguments"], raw);
    }
    let intents: Vec<_> = history.iter().filter(|e| e.kind == "tool.intent").collect();
    assert_eq!(intents.len(), 5);
    assert!(
        intents
            .iter()
            .all(|e| e.payload["plan"]["arguments"] == json!({"limit":1}))
    );
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 6);
    assert!(
        results[..5]
            .iter()
            .all(|e| e.payload["status"] == "completed")
    );
    assert_eq!(results[5].payload["format_error"], true);
    assert_eq!(results[5].payload["effect"], "none");
    let page = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let msg = &page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["type"] == "model.response")
        .unwrap()["message"];
    for call in msg["tool_calls"].as_array().unwrap() {
        assert_eq!(call["display_title_policy"], "optional_v2");
        assert!(call.get("display_description").is_none());
        assert!(
            !call["function"]["arguments"]
                .as_str()
                .unwrap()
                .contains("description")
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn tool_label_v2_approval_inspection_never_promotes_ineligible_or_oversized_purposes() {
    let valid = "界".repeat(32);
    let too_long = "界".repeat(33);
    let mut x = printf_call("valid");
    x.2["description"] = json!(valid);
    let mut y = printf_call("long");
    y.2["description"] = json!(too_long);
    let mut z = printf_call("missing");
    z.2.as_object_mut().unwrap().remove("description");
    let mut job = printf_call("background");
    job.1 = "job.start";
    let job_title = "检查后台输出";
    job.2["description"] = json!(job_title);
    let titles = [Some(valid.as_str()), None, None, Some(job_title), None];
    let f = fixture_with_printf(
        vec![
            calls(&[
                x,
                y,
                z,
                job,
                (
                    "fake-purpose",
                    "file.list",
                    json!({"limit":1,"description":"pretend this was approved"}),
                ),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .force_manual = true;
    submit(&f).await;
    let mut prev = None;
    for title in titles {
        let id = waiting(&f, prev).await;
        let view = f.runtime.inspect_approval(f.session, id).await.unwrap();
        assert_eq!(view["can_allow"], true);
        assert_eq!(view["display"]["description"].as_str(), title);
        let history = events(&f).await;
        let eval = history
            .iter()
            .rev()
            .find(|e| e.kind == "audit.note" && e.payload["action"] == "approval_evaluation")
            .unwrap();
        let audit = f
            .runtime
            .inspect_approval_evaluation(f.session, eval.event_id)
            .await
            .unwrap();
        assert_eq!(audit["can_allow"], false);
        assert_eq!(audit["display"]["description"].as_str(), title);
        if title.is_some() {
            assert!(view["display"]["commands"].to_string().contains("printf"));
            assert_eq!(audit["display"]["commands"], view["display"]["commands"]);
        }
        f.runtime
            .approve(f.session, id, false, "fixture denial".into())
            .await
            .unwrap();
        prev = Some(id);
    }
    done(&f).await;
    let history = events(&f).await;
    assert!(!history.iter().any(|e| e.kind == "tool.started"));
    for e in history.iter().filter(|e| e.kind == "tool.intent") {
        assert!(e.payload["plan"]["arguments"].get("description").is_none());
    }
    let page = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let row = page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["type"] == "model.response")
        .unwrap();
    for (call, title) in row["message"]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .zip(titles)
    {
        assert_eq!(call["display_description"].as_str(), title);
        assert_eq!(call["display_title_policy"], "optional_v2");
    }
}

#[tokio::test]
async fn tool_label_transcript_uses_each_responses_owning_snapshot_not_the_session_default() {
    let ordinary =
        |id: &str, title: &str| calls(&[(id, "file.list", json!({"description":title,"limit":1}))]);
    let f = fixture(
        vec![
            ordinary("before", "Old visible label"),
            text("done"),
            ordinary("after", "New ineligible label"),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    // The creation is V2, but this test deliberately emits an actual older
    // V1 snapshot before the normal V2 turn. Presentation never uses today's
    // creation marker to retroactively redact or rename historical cards.
    let old = turn::legacy_prefix_fixture::Guard::previous_examples(f.session);
    submit(&f).await;
    done(&f).await;
    drop(old);
    submit(&f).await;
    done(&f).await;
    let page = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let calls: Vec<_> = page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["message"]["tool_calls"].as_array())
        .flatten()
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "before");
    assert_eq!(calls[0]["display_description"], "Old visible label");
    assert!(calls[0].get("display_title_policy").is_none());
    assert_eq!(calls[1]["id"], "after");
    assert!(calls[1].get("display_description").is_none());
    assert_eq!(calls[1]["display_title_policy"], "optional_v2");
}

#[tokio::test]
async fn tool_label_v2_empty_protected_snapshot_remains_explicit_when_preflighting() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, mut step) = admission_owner(&f).await;
    step.model.capabilities.tools = false;
    let (id, _) = f
        .runtime
        .snapshot(f.session, run, &step, "main", vec![], None)
        .await
        .unwrap();
    let mut history = events(&f).await;
    let snapshot = history.iter_mut().find(|e| e.event_id == id).unwrap();
    assert_eq!(snapshot.payload["tool_name_mapping"], json!({}));
    assert_eq!(snapshot.payload[tool_description::VERSION_FIELD], 2);
    let session = f.session;
    let mut config = step.model.config.clone();
    config.profile = Profile::AnthropicMessages;
    config.anthropic_thinking = Some(chat::AnthropicThinking::Adaptive {});
    // A hypothetical imported older creation with a newer explicit empty
    // snapshot must use the snapshot generation, not misinfer V0 from [].
    snapshot.payload["provider_config"] = json!(config);
    history[0]
        .payload
        .as_object_mut()
        .unwrap()
        .remove(tool_description::VERSION_FIELD);
    f.runtime.db(move |store| {
        let layout = RuntimeService::request_prefix_layout(store, &history, &config)?;
        assert_eq!(layout.title_version, tool_description::Version::OptionalV2);
        let defs = wire_definitions_with_version(vec![json!({"function":{"name":"help","parameters":{"type":"object","properties":{}}}})], layout.title_version);
        // Unlike schemas, examples are not bound by an unsent snapshot.
        assert!(layout.compose("fixture", &json!({}), &defs).contains("Use exact tool names and JSON arguments."));
        assert_eq!(tool_description::session_version(store, session)?, tool_description::Version::OptionalV2);
        Ok(())
    }).await.unwrap();
}

#[tokio::test]
async fn main_prefix_reuses_the_verified_views_creation_generation() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (_, step) = admission_owner(&f).await;
    assert!(!crate::providers::continuation::enabled(&step.model.config));
    let mut history = events(&f).await;
    // A supplied, already verified view is the sole generation source. Reading
    // session_version again would instead return this fixture's persisted V2.
    history[0].payload[tool_description::VERSION_FIELD] = json!(1);
    let prefix = f
        .runtime
        .main_prefix_from_history(f.session, &step, &mut history)
        .await
        .unwrap();
    let read = prefix
        .tools
        .iter()
        .find(|tool| tool["function"]["name"] == "job_read")
        .unwrap();
    assert!(
        read["function"]["parameters"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("description"))
    );
    history[0].payload[tool_description::VERSION_FIELD] = json!(99);
    assert!(
        f.runtime
            .main_prefix_from_history(f.session, &step, &mut history)
            .await
            .is_err()
    );
    assert!(
        f.runtime
            .main_prefix_from_history(f.session, &step, &mut Vec::new())
            .await
            .is_err()
    );
}
