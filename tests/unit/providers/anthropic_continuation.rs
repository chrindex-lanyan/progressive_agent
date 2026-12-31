use super::*;

fn config() -> ProviderConfig {
    ProviderConfig {
        profile: Profile::AnthropicMessages,
        model: "explicit-model".into(),
        base_url: "https://example.invalid/v1".into(),
        max_output_tokens: 4096,
        anthropic_thinking: Some(crate::providers::chat::AnthropicThinking::Adaptive {}),
        reasoning_effort: Some("high".into()),
        ..Default::default()
    }
}
fn history() -> Vec<Value> {
    vec![
        json!({"role":"system","content":"fixed instructions"}),
        json!({"role":"user","content":"first"}),
    ]
}
fn tools() -> Vec<Value> {
    vec![
        json!({"type":"function","function":{"name":"read","description":"read","parameters":{"type":"object"}}}),
    ]
}
fn visible(text: &str) -> Value {
    json!({"type":"text","text":text})
}
fn thinking(text: &str, signature: &str) -> Value {
    json!({"type":"thinking","thinking":text,"signature":signature})
}
fn tool() -> Value {
    json!({"type":"tool_use","id":"call_1","name":"read","input":{"path":"file"}})
}
fn event(value: Value) -> SseEvent {
    SseEvent {
        event: None,
        data: value.to_string(),
    }
}
fn stream(content: &[Value]) -> Vec<SseEvent> {
    let mut events = vec![event(
        json!({"type":"message_start","message":{"id":"message_1","type":"message","role":"assistant","content":[],"model":"explicit-model","usage":{"input_tokens":10}}}),
    )];
    for (index, block) in content.iter().enumerate() {
        let (start, deltas) = match block["type"].as_str().unwrap() {
            "thinking" => (
                json!({"type":"thinking","thinking":"","signature":""}),
                vec![
                    json!({"type":"thinking_delta","thinking":block["thinking"]}),
                    json!({"type":"signature_delta","signature":block["signature"]}),
                ],
            ),
            "text" => {
                let mut start = visible("");
                if let Some(citations) = block.get("citations") {
                    start["citations"] = citations.clone();
                }
                (
                    start,
                    vec![json!({"type":"text_delta","text":block["text"]})],
                )
            }
            "tool_use" => {
                let mut start =
                    json!({"type":"tool_use","id":block["id"],"name":block["name"],"input":{}});
                if let Some(caller) = block.get("caller") {
                    start["caller"] = caller.clone();
                }
                (
                    start,
                    vec![
                        json!({"type":"input_json_delta","partial_json":block["input"].to_string()}),
                    ],
                )
            }
            _ => (block.clone(), vec![]),
        };
        events.push(event(
            json!({"type":"content_block_start","index":index,"content_block":start}),
        ));
        events.extend(
            deltas.into_iter().map(|delta| {
                event(json!({"type":"content_block_delta","index":index,"delta":delta}))
            }),
        );
        events.push(event(json!({"type":"content_block_stop","index":index})));
    }
    events.push(event(json!({"type":"message_delta","delta":{"stop_reason":if content.iter().any(|block|block["type"]=="tool_use"){"tool_use"}else{"end_turn"},"stop_sequence":null},"usage":{"output_tokens":4}})));
    events.push(event(json!({"type":"message_stop"})));
    events
}
fn collect(config: &ProviderConfig, body: &Value, content: Vec<Value>) -> Completion {
    let mut collector = Collector::for_request(config, body).unwrap();
    for event in stream(&content) {
        collector.event(&event).unwrap();
    }
    match collector.complete() {
        Ok(done) => done,
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn observed_rejection_keeps_the_bound_reasoning_prefix() {
    let config = config();
    let mut messages = history();
    let tools = tools();
    let first = build_request(&config, &messages, &tools).unwrap();
    let failed_call = collect(
        &config,
        &first,
        vec![thinking("first", "signature-1"), tool()],
    );
    messages.push(failed_call.message);
    messages.push(
        json!({"role":"tool","tool_call_id":"call_1","content":json!({
        "status":"failed","effect":"none","result":{"code":"invalid_arguments","format_error":true}
    }).to_string()}),
    );
    let second = build_request(&config, &messages, &tools).unwrap();
    let ack = collect(
        &config,
        &second,
        vec![thinking("second", "signature-2"), visible("done")],
    );
    messages.push(ack.message);
    messages.push(json!({"role":"user","content":"continue"}));
    let body = crate::providers::chat::build_request_for_snapshot(
        &config,
        &messages,
        &tools,
        false,
        crate::providers::responses::ProjectionOptions {
            rejections: crate::providers::rejections::RejectionHistory::live(&config),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(body, build_request(&config, &messages, &tools).unwrap());
    validate_body(&config, &body).unwrap();
}

#[test]
fn thinking_signature_at_start_allows_text_until_the_final_delta() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let blocks = vec![thinking("reason", "signed"), tool()];
    for final_signature in [None, Some("signed"), Some("conflicting")] {
        let mut frames = stream(&blocks);
        change_event(&mut frames, 1, |e| {
            e["content_block"]["signature"] = json!("signed")
        });
        if let Some(value) = final_signature {
            change_event(&mut frames, 3, |e| e["delta"]["signature"] = json!(value));
        } else {
            frames.remove(3);
        }
        let mut collector = Collector::for_request(&config, &body).unwrap();
        let result = consume_events(&mut collector, frames, None);
        if final_signature == Some("conflicting") {
            assert_eq!(
                result.unwrap_err().code(),
                "continuation_duplicate_signature"
            );
            continue;
        }
        result.unwrap();
        let reply = collector.complete().unwrap();
        assert_eq!(reply.message[FIELD]["content"], json!(blocks));
        validate_source(&reply.message, &config, &body).unwrap();
    }
}

#[test]
fn anthropic_signed_stream_keeps_usage_cumulative_across_updates_and_pings() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let blocks = vec![thinking("reason", "sig"), tool()];
    let mut events = stream(&blocks);
    change_event(&mut events, 0, |e| {
        e["message"]["stop_details"] = Value::Null;
        e["message"]["usage"]["output_tokens"] = json!(1);
    });
    events.insert(2, event(json!({"type":"ping"})));
    events.insert(3, event(json!({"type":"diagnostics","latency_ms":10})));
    events.insert(
        events.len() - 2,
        event(json!({
            "type":"message_delta","delta":{"stop_reason":null, "stop_details":null},
            "usage":{"output_tokens":3}
        })),
    );
    let mut collector = Collector::for_request(&config, &body).unwrap();
    consume_events(&mut collector, events, None).unwrap();
    let reply = collector.complete().unwrap();
    assert_eq!(reply.message[FIELD]["content"], json!(blocks));
    assert_eq!(reply.usage.unwrap()["completion_tokens"], 4);
    validate_source(&reply.message, &config, &body).unwrap();
}

#[test]
fn anthropic_direct_caller_metadata_keeps_normal_tool_replay() {
    let plain = ProviderConfig {
        anthropic_thinking: None,
        reasoning_effort: None,
        ..config()
    };
    for config in [config(), plain] {
        let mut messages = history();
        let body = build_request(&config, &messages, &tools()).unwrap();
        let thought = thinking("private reasoning", "OPAQUE_SIGNATURE");
        let baseline = collect(&config, &body, vec![thought.clone(), tool()]);
        let with_caller = |caller: Value| {
            let mut called = tool();
            called["caller"] = caller;
            let mut collector = Collector::for_request(&config, &body)?;
            for frame in stream(&[thought.clone(), called]) {
                collector.event(&frame)?;
            }
            collector.complete()
        };

        // The official SDK SSE tool-use fixture includes this direct caller object.
        let reply = with_caller(json!({"type":"direct"})).unwrap();
        assert_eq!(reply.message, baseline.message);
        messages.extend([
            reply.message,
            json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
        ]);
        let next = build_request(&config, &messages, &tools()).unwrap();
        let replay = if config.anthropic_thinking.is_some() {
            vec![thought.clone(), tool()]
        } else {
            vec![tool()]
        };
        assert_eq!(next["messages"][1]["content"], json!(replay));
        assert_eq!(next["messages"][2]["content"][0]["tool_use_id"], "call_1");
        validate_body(&config, &next).unwrap();

        for caller in [
            json!({"type":"code_execution_20260120","tool_id":"srvtoolu_fixture"}),
            json!({"type":"direct","tool_id":"srvtoolu_fixture"}),
            json!("direct"),
        ] {
            assert!(with_caller(caller).is_err());
        }
    }
}

#[test]
fn anthropic_text_start_empty_citations_do_not_change_replay() {
    let plain = ProviderConfig {
        anthropic_thinking: None,
        reasoning_effort: None,
        ..config()
    };
    let output = vec![
        thinking("private reasoning", "OPAQUE_SIGNATURE"),
        json!({"type":"redacted_thinking","data":"OPAQUE_REDACTED"}),
        visible("before tool"),
        tool(),
    ];
    for config in [config(), plain] {
        let tools = tools();
        let body = build_request(&config, &history(), &tools).unwrap();
        let next_request = |reply: Value| {
            let mut messages = history();
            messages.extend([
                reply,
                json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
            ]);
            build_request(&config, &messages, &tools).unwrap()
        };
        let baseline = collect(&config, &body, output.clone());
        let expected = next_request(baseline.message.clone());
        let with_citations = |citations: Value| {
            let mut blocks = output.clone();
            blocks[2]["citations"] = citations;
            let mut collector = Collector::for_request(&config, &body)?;
            consume_events(&mut collector, stream(&blocks), None)?;
            collector.complete()
        };

        // Empty text-start shapes in the official SDK fixture and the public Anthropic cassette.
        for placeholder in [Value::Null, json!([])] {
            let reply = with_citations(placeholder).unwrap();
            assert_eq!(reply.message, baseline.message);
            assert_eq!(reply.metadata, baseline.metadata);
            if config.anthropic_thinking.is_some() {
                assert_eq!(reply.message[FIELD]["content"], json!(output));
                validate_source(&reply.message, &config, &body).unwrap();
            }
            let next = next_request(reply.message);
            assert_eq!(next, expected);
            assert_eq!(next["messages"][2]["content"][0]["tool_use_id"], "call_1");
            validate_body(&config, &next).unwrap();
        }
        for malformed in [
            json!([{"type":"char_location"}]),
            json!([null]),
            json!({}),
            json!(false),
        ] {
            let error = with_citations(malformed).err().unwrap();
            let code = if config.anthropic_thinking.is_some() {
                "continuation_unknown_field"
            } else {
                "unknown_content_block_field"
            };
            assert_eq!(error.code(), code);
        }
    }
}

#[test]
fn anthropic_text_start_does_not_enable_citation_deltas() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let mut text = visible("cited");
    text["citations"] = json!([]);
    let mut frames = stream(&[text]);
    frames.insert(
        3,
        event(json!({"type":"content_block_delta","index":0,"delta":{
            "type":"citations_delta","citation":{"type":"char_location","cited_text":"source"}
        }})),
    );
    let mut collector = Collector::for_request(&config, &body).unwrap();
    let error = consume_events(&mut collector, frames, None).unwrap_err();
    assert_eq!(error.code(), "delta_type");
}

#[test]
fn anthropic_max_signed_start_placeholder_survives_two_tool_continuations() {
    let config = ProviderConfig {
        reasoning_effort: Some("max".into()),
        ..config()
    };
    let mut messages = history();
    let mut outputs = Vec::new();
    for n in 0..3 {
        let body = build_request(&config, &messages, &tools()).unwrap();
        assert_eq!(body["output_config"]["effort"], "max");
        for (i, previous) in outputs.iter().enumerate() {
            assert_eq!(body["messages"][1 + 2 * i]["content"], json!(previous));
            assert_eq!(
                body["messages"][2 + 2 * i]["content"][0]["type"],
                "tool_result"
            );
        }
        let call_id = format!("fixture_call_{n}");
        let mut content = vec![thinking(
            &format!("summary {n}"),
            &format!(" opaque-signature-{n}== "),
        )];
        if n < 2 {
            let mut next_tool = tool();
            next_tool["id"] = json!(call_id);
            content.push(next_tool);
        } else {
            content.push(visible("done"));
        }
        let mut events = stream(&content);
        if n > 0 {
            let mut start: Value = serde_json::from_str(&events[1].data).unwrap();
            start["content_block"]["signature"] = Value::Null;
            events[1] = event(start);
        }
        let mut collector = Collector::for_request(&config, &body).unwrap();
        consume_events(&mut collector, events, None).unwrap();
        let done = collector.complete().unwrap();
        assert_eq!(done.message[FIELD]["content"], json!(content));
        validate_source(&done.message, &config, &body).unwrap();
        outputs.push(content);
        messages.push(done.message);
        if n < 2 {
            messages.push(json!({"role":"tool","content":"fixture result","tool_call_id":call_id}));
        }
    }
}

#[test]
fn anthropic_distinguishes_invalid_start_delta_and_missing_final_signature() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    for (bad_start, bad_delta, missing, want) in [
        (true, false, false, "continuation_thinking_signature_start"),
        (false, true, false, "continuation_thinking_signature_delta"),
        (
            false,
            false,
            true,
            "continuation_thinking_signature_missing",
        ),
    ] {
        let mut frames = stream(&[thinking("private", "fixed"), visible("unused")]);
        let mut start: Value = serde_json::from_str(&frames[1].data).unwrap();
        start["content_block"]["signature"] = if bad_start {
            json!(["not a signature"])
        } else {
            Value::Null
        };
        frames[1] = event(start);
        if bad_delta {
            let mut delta: Value = serde_json::from_str(&frames[3].data).unwrap();
            delta["delta"]["signature"] = Value::Null;
            frames[3] = event(delta);
        }
        if missing {
            frames.remove(3);
        }
        let mut collector = Collector::for_request(&config, &body).unwrap();
        let error = consume_events(&mut collector, frames, None).unwrap_err();
        assert_eq!(error.code(), want);
        assert!(!error.to_string().contains("private"));
    }
}

#[test]
fn anthropic_signed_content_preserves_every_block_and_hides_opaque_previews() {
    let config = config();
    let mut messages = history();
    let body = build_request(&config, &messages, &tools()).unwrap();
    let output = vec![
        thinking("", "OPAQUE_EMPTY"),
        json!({"type":"redacted_thinking","data":"OPAQUE_REDACTED"}),
        visible("before"),
        tool(),
        thinking("PRIVATE_SUMMARY", "OPAQUE_AFTER"),
        visible("after"),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut collector = Collector::for_request(&config, &body).unwrap();
    consume_events(&mut collector, stream(&output), Some(&tx)).unwrap();
    let done = match collector.complete() {
        Ok(done) => done,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(done.metadata["profile_version"], 2);
    assert_eq!(done.message["content"], "beforeafter");
    assert_eq!(done.message[FIELD]["content"], json!(output));
    let mut displayed = false;
    while let Ok(preview) = rx.try_recv() {
        let text = preview.to_string();
        assert!(!text.contains("OPAQUE_") && !text.contains(FIELD));
        let thinking = preview["message"]["reasoning_content"].clone();
        displayed |= thinking == "PRIVATE_SUMMARY";
        let mut scoped = json!({"method":"model.preview","params":{"preview":preview}});
        let mut generic = scoped.clone();
        scope_preview_event(&mut generic, false);
        scope_preview_event(&mut scoped, true);
        assert!(
            generic["params"]["preview"]["message"]
                .get("reasoning_content")
                .is_none()
        );
        assert_eq!(
            scoped["params"]["preview"]["message"]["reasoning_content"],
            thinking
        );
        for event in [&generic, &scoped] {
            assert!(
                event["params"]["preview"]
                    .get("anthropic_operator_thinking")
                    .is_none()
            );
        }
    }
    assert!(displayed);
    assert!(done.message.get("reasoning_content").is_none());
    validate_metadata(&done.message, &done.metadata).unwrap();
    validate_source(&done.message, &config, &body).unwrap();
    messages.extend([
        done.message.clone(),
        json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
    ]);
    let next = build_request(&config, &messages, &tools()).unwrap();
    assert_eq!(next["messages"][1]["content"], json!(output));
    assert_eq!(next["messages"][0], body["messages"][0]);
    assert_eq!(next["messages"][2]["content"][0]["type"], "tool_result");
    validate_body(&config, &next).unwrap();
    messages.push(
        collect(
            &config,
            &next,
            vec![thinking("summary", "OPAQUE_FINAL"), visible("done")],
        )
        .message,
    );
    messages.push(json!({"role":"user","content":"new turn"}));
    let last = build_request(&config, &messages, &tools()).unwrap();
    assert_eq!(
        &last["messages"].as_array().unwrap()[..3],
        next["messages"].as_array().unwrap().as_slice()
    );
    assert_eq!(last["system"], body["system"]);
    // A level change that only moves the per-request effort keeps the signed
    // history replayable: Anthropic prefix rules ignore \`output_config\`.
    let lower = ProviderConfig {
        reasoning_effort: Some("low".into()),
        ..config.clone()
    };
    let replayed = build_request(&lower, &messages, &tools()).unwrap();
    assert_eq!(replayed["output_config"], json!({"effort":"low"}));
    assert_eq!(replayed["thinking"], json!({"type":"adaptive"}));
    assert_eq!(replayed["messages"], last["messages"]);
    assert_eq!(replayed["system"], last["system"]);
    validate_body(&lower, &replayed).unwrap();
    // Dropping the thinking mode still invalidates the signed carriers.
    assert!(
        build_request(
            &ProviderConfig {
                reasoning_effort: None,
                anthropic_thinking: None,
                ..config.clone()
            },
            &messages,
            &tools()
        )
        .is_err()
    );
    assert!(
        build_request(
            &ProviderConfig {
                anthropic_thinking: None,
                reasoning_effort: None,
                ..config
            },
            &messages,
            &tools()
        )
        .is_err()
    );
}

#[test]
fn anthropic_reminders_restore_merged_and_missing_user_turns_with_final_source_checks() {
    for standalone in [false, true] {
        let config = config();
        let mut original = history();
        if standalone {
            let body = build_request(&config, &original, &tools()).unwrap();
            original.push(
                collect(
                    &config,
                    &body,
                    vec![thinking("prior", "OPAQUE_PRIOR"), visible("prior answer")],
                )
                .message,
            );
        }
        let progress = json!({"role":"user","content":"selected progress"});
        let failure = json!({"role":"user","content":"selected failure"});
        let mut selected = original.clone();
        selected.extend([progress.clone(), failure.clone()]);
        let body = build_request(&config, &selected, &tools()).unwrap();
        let mut reply = collect(
            &config,
            &body,
            vec![thinking("", "OPAQUE_SELECTED"), tool()],
        )
        .message;
        bind_input(&mut reply, &config, &body, &progress, "progress").unwrap();
        bind_input(&mut reply, &config, &body, &failure, "failure_reminder").unwrap();
        validate_input_source(&reply, &body, Some(&progress), "progress").unwrap();
        validate_input_source(&reply, &body, Some(&failure), "failure_reminder").unwrap();
        let mut complete = body.clone();
        project(&reply, &config, &mut complete).unwrap();
        assert_eq!(complete, body);
        let mut stored = original;
        stored.extend([
            reply.clone(),
            json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
        ]);
        let next = build_request(&config, &stored, &tools()).unwrap();
        let prefix = body["messages"].as_array().unwrap();
        assert_eq!(
            &next["messages"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
        // Only the effort may drift between steps; every other carrier field
        // stays bound to the frozen request.
        for variant in 0..8 {
            let mut bad = reply.clone();
            let carrier = &mut bad[FIELD];
            match variant {
                0 => carrier["progress"]["block_index"] = json!(999),
                1 => carrier["progress"]["message_index"] = json!(99),
                2 => carrier["progress"]["item"]["text"] = json!("forged"),
                3 => {
                    carrier.as_object_mut().unwrap().remove("progress");
                }
                4 => {
                    carrier["failure_reminder"]["block_index"] =
                        carrier["progress"]["block_index"].clone()
                }
                5 => carrier["thinking"] = json!({"type":"enabled","budget_tokens":1024}),
                6 => carrier["message_count"] = json!(0),
                _ => carrier["content"][0]["signature"] = json!(""),
            }
            let valid = validate_source(&bad, &config, &body)
                .and_then(|()| validate_input_source(&bad, &body, Some(&progress), "progress"))
                .and_then(|()| {
                    validate_input_source(&bad, &body, Some(&failure), "failure_reminder")
                });
            assert!(valid.is_err(), "variant {variant}");
            let mut bad_history = stored.clone();
            let index = bad_history.len() - 2;
            bad_history[index] = bad;
            assert!(
                build_request(&config, &bad_history, &tools()).is_err(),
                "history variant {variant}"
            );
        }
        let mut missing = reply.clone();
        missing.as_object_mut().unwrap().remove(FIELD);
        assert!(
            validate_response(
                &missing,
                &config,
                reply[FIELD]["request_sha256"].as_str().unwrap()
            )
            .is_err()
        );
        assert!(
            validate_metadata(
                &reply,
                &json!({"profile":"anthropic_messages","profile_version":1})
            )
            .is_err()
        );
        assert!(crate::providers::continuation::validate_tools_source(&reply, &body, &[]).is_err());
        assert!(
            crate::providers::continuation::validate_instruction_source(&reply, &body, "changed")
                .is_err()
        );
    }
}

#[test]
fn anthropic_signature_and_semantic_stream_failures_never_expose_or_complete_partial_state() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let original = stream(&[thinking("PRIVATE_SUMMARY", "OPAQUE_SIGNATURE"), tool()]);
    for variant in 0..9 {
        let mut events: Vec<Value> = original
            .iter()
            .map(|event| serde_json::from_str(&event.data).unwrap())
            .collect();
        match variant {
            0 => {
                events.remove(3);
            }
            1 => events.insert(4, events[3].clone()),
            2 => events.insert(4, events[2].clone()),
            3 => events[3]["delta"]["signature"] = json!(""),
            4 => events[1]["content_block"]["future_semantics"] = json!(null),
            5 => events[2]["delta"]["redaction"] = json!(true),
            6 => events.insert(5, json!({"type":"content_block_replaced","index":0})),
            7 => {
                events[0]["message"]["input_transformations"] = json!([{"type":"thinking_dropped"}])
            }
            _ => {
                events.pop();
            }
        }
        let mut collector = Collector::for_request(&config, &body).unwrap();
        let mut failure = None;
        for value in events {
            if let Err(error) = collector.event(&event(value)) {
                failure = Some(error);
                break;
            }
        }
        let error = match failure {
            Some(error) => error,
            None => match collector.complete() {
                Ok(_) => panic!("variant {variant} completed"),
                Err(error) => error,
            },
        };
        let exposed = format!("{error:?} {error}");
        assert!(!exposed.contains("OPAQUE_") && !exposed.contains("PRIVATE_SUMMARY"));
        if let Some(partial) = error.partial() {
            assert!(
                !partial.to_string().contains("OPAQUE_")
                    && !partial.to_string().contains("PRIVATE_SUMMARY")
            );
        }
    }
    let mut text_mode = Collector::new();
    for event in &original {
        text_mode.event(event).unwrap();
        assert!(!text_mode.message().to_string().contains("PRIVATE_SUMMARY"));
    }
    let reply = text_mode.complete().unwrap();
    assert_eq!(reply.metadata["profile_version"], 1);
    assert_eq!(reply.finish_reason, "tool_calls");
    assert!(reply.message.get(FIELD).is_none());
    assert!(!reply.message.to_string().contains("OPAQUE_SIGNATURE"));
}

#[test]
fn anthropic_opaque_limits_and_cross_protocol_configuration_are_closed() {
    let config = config();
    let messages = history();
    let body = build_request(&config, &messages, &tools()).unwrap();
    let reply = collect(
        &config,
        &body,
        vec![thinking("", "OPAQUE_SIGNATURE"), visible("done")],
    )
    .message;
    // Adaptive mode can legitimately skip thinking. Its text-only completion
    // still binds the explicit configuration and the whole request prefix.
    let text_only = collect(&config, &body, vec![visible("no thinking needed")]);
    validate_source(&text_only.message, &config, &body).unwrap();
    assert_eq!(text_only.metadata["profile_version"], 2);
    assert_eq!(
        text_only.message[FIELD]["content"],
        json!([visible("no thinking needed")])
    );
    let manual = ProviderConfig {
        anthropic_thinking: Some(crate::providers::chat::AnthropicThinking::Enabled {
            budget_tokens: 1024,
        }),
        reasoning_effort: None,
        ..config.clone()
    };
    let manual_body = build_request(&manual, &messages, &tools()).unwrap();
    let manual_reply = collect(
        &manual,
        &manual_body,
        vec![
            thinking("manual summary", "OPAQUE_MANUAL"),
            visible("manual done"),
        ],
    );
    validate_source(&manual_reply.message, &manual, &manual_body).unwrap();
    let mut manual_history = messages.clone();
    manual_history.extend([
        manual_reply.message,
        json!({"role":"user","content":"next"}),
    ]);
    let next = build_request(&manual, &manual_history, &tools()).unwrap();
    assert_eq!(
        next["messages"][1]["content"][0]["signature"],
        "OPAQUE_MANUAL"
    );
    assert!(next.get("output_config").is_none());
    for field in ["tools", "system", "max_tokens", "thinking", "output_config"] {
        let mut changed = body.clone();
        changed[field] = Value::Null;
        assert!(
            validate_source(&reply, &config, &changed).is_err(),
            "{field}"
        );
    }
    let mut changed = reply.clone();
    changed[FIELD]["content"][0]["extra"] = json!(null);
    assert!(validate_message(&changed).is_err());
    changed = reply.clone();
    changed[FIELD]["content"][0]["signature"] = json!("x".repeat(MAX_BYTES));
    assert!(validate_message(&changed).is_err());
    changed = reply.clone();
    changed[FIELD]["content"] = json!(vec![visible("x"); MAX_BLOCKS + 1]);
    assert!(validate_message(&changed).is_err());
    assert!(
        crate::providers::responses::build_request(
            &ProviderConfig {
                profile: Profile::OpenAiResponses,
                anthropic_thinking: None,
                ..config.clone()
            },
            &[messages[0].clone(), messages[1].clone(), reply],
            &tools()
        )
        .is_err()
    );
    for wrong in [Profile::OpenAi, Profile::OpenAiResponses, Profile::DeepSeek] {
        assert!(
            ProviderConfig {
                profile: wrong,
                ..config.clone()
            }
            .validate()
            .is_err()
        );
    }
}

fn compat_config() -> ProviderConfig {
    ProviderConfig {
        anthropic_allow_empty_signature: true,
        ..config()
    }
}

fn change_event(events: &mut [SseEvent], index: usize, change: impl FnOnce(&mut Value)) {
    let mut value = serde_json::from_str(&events[index].data).unwrap();
    change(&mut value);
    events[index] = event(value);
}

#[test]
fn anthropic_compat_replays_missing_signatures_in_place_without_exposing_them() {
    use crate::providers::continuation as shared;
    let strict = config();
    let config = compat_config();
    for omitted in [true, false] {
        let mut messages = history();
        let progress = json!({"role":"user","content":"frozen progress"});
        let reminder = json!({"role":"user","content":"frozen failure reminder"});
        let mut with_insertions = messages.clone();
        with_insertions.extend([progress.clone(), reminder.clone()]);
        let body = build_request(&config, &with_insertions, &tools()).unwrap();
        let blocks = vec![
            thinking("PRIVATE_UNSIGNED", ""),
            json!({"type":"redacted_thinking","data":"OPAQUE_REDACTED"}),
            thinking("PRIVATE_SIGNED", "OPAQUE_REAL_SIGNATURE"),
            visible("visible text"),
            tool(),
        ];
        let mut frames = stream(&blocks);
        frames.remove(3); // missing signature_delta for first thinking block
        if omitted {
            change_event(&mut frames, 1, |start| {
                start["content_block"]
                    .as_object_mut()
                    .unwrap()
                    .remove("signature");
            });
        }
        let mut collector = Collector::for_request(&config, &body).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        consume_events(&mut collector, frames, Some(&tx)).unwrap();
        let mut displayed = false;
        while let Ok(preview) = rx.try_recv() {
            displayed |=
                preview["message"]["reasoning_content"] == "PRIVATE_UNSIGNED\n\nPRIVATE_SIGNED";
            let preview = preview.to_string();
            for hidden in ["OPAQUE_", FIELD, COMPAT_WARNING_FIELD] {
                assert!(!preview.contains(hidden));
            }
        }
        assert!(displayed);
        let mut done = collector.complete().unwrap();
        assert!(done.message.get("reasoning_content").is_none());
        assert_eq!(done.message["content"], "visible text");
        assert_eq!(done.message[FIELD]["contract"], COMPAT_CONTRACT);
        assert_eq!(done.message[FIELD]["content"], json!(blocks));
        assert_eq!(done.metadata["profile_version"], 3);
        assert_eq!(done.metadata[COMPAT_WARNING_FIELD], "missing_signature");

        shared::bind_progress(&mut done.message, &config, &body, &progress).unwrap();
        shared::bind_failure_reminder(&mut done.message, &config, &body, &reminder).unwrap();
        shared::validate_message(&done.message).unwrap();
        shared::validate_metadata(&done.message, &done.metadata).unwrap();
        shared::validate_input_count(&done.message, &body).unwrap();
        shared::validate_tools_source(&done.message, &body, &tools()).unwrap();
        shared::validate_instruction_source(&done.message, &body, "fixed instructions").unwrap();
        shared::validate_configuration_source(&done.message, &config, &body).unwrap();
        shared::validate_progress_source(&done.message, &body, Some(&progress)).unwrap();
        shared::validate_failure_reminder_source(&done.message, &body, Some(&reminder)).unwrap();
        messages.extend([
            done.message,
            json!({"role":"tool","content":"result","tool_call_id":"call_1"}),
        ]);
        let replay = build_request(&config, &messages, &tools()).unwrap();
        assert_eq!(replay["messages"][0], body["messages"][0]);
        assert_eq!(replay["messages"][1]["content"], json!(blocks));
        assert_eq!(replay["messages"][2]["content"][0]["type"], "tool_result");
        assert!(validate_body(&strict, &replay).is_err());
    }
}

#[test]
fn anthropic_compat_freezes_policy_even_when_all_blocks_are_signed() {
    use crate::providers::continuation as shared;
    let strict = config();
    let compat = compat_config();
    let first = history();
    let body = build_request(&strict, &first, &tools()).unwrap();
    assert_eq!(build_request(&compat, &first, &tools()).unwrap(), body);
    for (initial, changed, contract, version) in [
        (&strict, &compat, CONTRACT, 2),
        (&compat, &strict, COMPAT_CONTRACT, 3),
    ] {
        let done = collect(
            initial,
            &body,
            vec![thinking("PRIVATE", "REAL"), visible("ok")],
        );
        assert_eq!(done.message[FIELD]["contract"], contract);
        assert_eq!(done.metadata["profile_version"], version);
        assert!(done.metadata.get(COMPAT_WARNING_FIELD).is_none());
        shared::validate_message(&done.message).unwrap();
        shared::validate_metadata(&done.message, &done.metadata).unwrap();
        let request_digest = digest(&body).unwrap();
        shared::validate_response(&done.message, initial, &request_digest).unwrap();
        assert!(shared::validate_response(&done.message, changed, &request_digest).is_err());
        assert!(shared::validate_response(&done.message, initial, &"0".repeat(64)).is_err());
        for different in [
            ProviderConfig {
                base_url: "https://other.invalid/v1".into(),
                ..initial.clone()
            },
            ProviderConfig {
                model: "other".into(),
                ..initial.clone()
            },
            ProviderConfig {
                anthropic_thinking: Some(crate::providers::chat::AnthropicThinking::Enabled {
                    budget_tokens: 1024,
                }),
                reasoning_effort: None,
                ..initial.clone()
            },
        ] {
            assert!(shared::validate_config(&done.message, &different).is_err());
        }
        // The effort travels on each request as output_config; it may change
        // between steps without invalidating the signed history.
        let effort_only = ProviderConfig {
            reasoning_effort: Some("low".into()),
            ..initial.clone()
        };
        shared::validate_config(&done.message, &effort_only).unwrap();
        let mut forged = done.metadata.clone();
        forged[COMPAT_WARNING_FIELD] = json!("missing_signature");
        assert!(shared::validate_metadata(&done.message, &forged).is_err());
        let mut next = first.clone();
        next.extend([done.message, json!({"role":"user","content":"next"})]);
        assert!(build_request(initial, &next, &tools()).is_ok());
        assert!(build_request(changed, &next, &tools()).is_err());
    }
}

#[test]
fn anthropic_compat_warning_requires_exact_value_and_valid_carrier() {
    use crate::providers::continuation as shared;
    let config = compat_config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let mut collector = Collector::for_request(&config, &body).unwrap();
    let mut frames = stream(&[thinking("PRIVATE", ""), visible("ok")]);
    frames.remove(3);
    consume_events(&mut collector, frames, None).unwrap();
    let done = collector.complete().unwrap();
    shared::validate_message(&done.message).unwrap();
    shared::validate_metadata(&done.message, &done.metadata).unwrap();
    for warning in [
        None,
        Some(Value::Null),
        Some(json!(false)),
        Some(json!("other")),
    ] {
        let mut wrong = done.metadata.clone();
        wrong.as_object_mut().unwrap().remove(COMPAT_WARNING_FIELD);
        if let Some(warning) = warning {
            wrong[COMPAT_WARNING_FIELD] = warning;
        }
        assert!(shared::validate_metadata(&done.message, &wrong).is_err());
    }
    let mut wrong = done.metadata.clone();
    wrong["responses_reasoning_compat"] = json!("missing_encrypted_content");
    assert!(shared::validate_metadata(&done.message, &wrong).is_err());
    for profile in ["anthropic_messages", "open_ai_responses"] {
        let mut wrong = done.metadata.clone();
        wrong["profile"] = json!(profile);
        wrong["profile_version"] = json!(2);
        assert!(shared::validate_metadata(&done.message, &wrong).is_err());
    }
    let mut without_carrier = done.message.clone();
    without_carrier.as_object_mut().unwrap().remove(FIELD);
    assert!(shared::validate_metadata(&without_carrier, &done.metadata).is_err());
    for signature in [None, Some(Value::Null), Some(json!(false))] {
        let mut invalid = done.message.clone();
        let block = invalid[FIELD]["content"][0].as_object_mut().unwrap();
        block.remove("signature");
        if let Some(signature) = signature {
            block.insert("signature".into(), signature);
        }
        assert!(shared::validate_message(&invalid).is_err());
    }
}

#[test]
fn anthropic_compat_rejects_malformed_streams_and_non_success_terminals() {
    let config = compat_config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    for (case, expected) in [
        ("null_start", "continuation_thinking_signature_start"),
        ("boolean_start", "continuation_thinking_signature_start"),
        ("empty_delta", "continuation_thinking_signature_delta"),
        ("null_delta", "continuation_thinking_signature_delta"),
        ("duplicate", "continuation_duplicate_signature"),
        ("unclosed_block", "message_delta_with_open_block"),
        ("no_terminal", "missing_terminal"),
        ("limited_terminal", "output_length"),
        ("no_visible_output", "continuation_missing_visible_output"),
        ("too_large", "continuation_limit"),
    ] {
        let mut collector = Collector::for_request(&config, &body).unwrap();
        let mut content = vec![thinking("PRIVATE", "OPAQUE_REAL"), visible("ok")];
        if case == "no_visible_output" {
            content.pop();
        } else if case == "too_large" {
            content[0]["thinking"] = json!("x".repeat(MAX_BYTES));
        }
        let mut frames = stream(&content);
        match case {
            "null_start" => change_event(&mut frames, 1, |v| v["content_block"]["signature"] = Value::Null),
            "boolean_start" => change_event(&mut frames, 1, |v| v["content_block"]["signature"] = json!(false)),
            "empty_delta" => change_event(&mut frames, 3, |v| v["delta"]["signature"] = json!("")),
            "null_delta" => change_event(&mut frames, 3, |v| v["delta"]["signature"] = Value::Null),
            "duplicate" => frames.insert(4, event(json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"again"}}))),
            _ => {
                frames.remove(3);
                match case {
                    "unclosed_block" => { frames.remove(3); }
                    "no_terminal" => { frames.pop(); }
                    "limited_terminal" => {
                        let index = frames.len() - 2;
                        change_event(&mut frames, index, |v| v["delta"]["stop_reason"] = json!("max_tokens"));
                    }
                    _ => {}
                }
            }
        }
        let failed =
            consume_events(&mut collector, frames, None).and_then(|()| collector.complete());
        let error = match failed {
            Ok(_) => panic!("{case} unexpectedly completed"),
            Err(error) => error,
        };
        assert_eq!(error.code(), expected, "{case}");
        if case == "no_visible_output" {
            assert_eq!(error.kind(), "incomplete");
            assert_eq!(
                error.retry_policy(),
                crate::providers::chat::RetryPolicy::Empty
            );
        }
        let partial = error.partial().unwrap().to_string();
        for hidden in ["PRIVATE", "OPAQUE_REAL", FIELD, COMPAT_WARNING_FIELD] {
            assert!(!partial.contains(hidden), "{case}");
        }
    }
}

#[test]
fn anthropic_compat_flag_is_inert_in_text_mode() {
    let flag = ProviderConfig {
        anthropic_thinking: None,
        reasoning_effort: None,
        ..compat_config()
    };
    let ordinary = ProviderConfig {
        anthropic_allow_empty_signature: false,
        ..flag.clone()
    };
    let body = build_request(&flag, &history(), &tools()).unwrap();
    assert_eq!(
        body,
        build_request(&ordinary, &history(), &tools()).unwrap()
    );
    for config in [&flag, &ordinary] {
        let mut collector = Collector::for_request(config, &body).unwrap();
        let mut frames = stream(&[thinking("UNSOLICITED", ""), visible("ok")]);
        change_event(&mut frames, 1, |v| {
            v["content_block"]["signature"] = Value::Null
        });
        frames.remove(3);
        consume_events(&mut collector, frames, None).unwrap();
        let done = collector.complete().unwrap();
        assert_eq!(done.message, json!({"role":"assistant","content":"ok"}));
        assert_eq!(done.metadata["profile_version"], 1);
        assert!(done.metadata.get(COMPAT_WARNING_FIELD).is_none());
    }
}

/// The effort is a per-request parameter, so it may appear or disappear between
/// steps. The carrier itself stays bound: rewriting the recorded effort is still
/// a prefix change and must be rejected.
#[test]
fn anthropic_effort_may_appear_or_disappear_but_the_carrier_stays_bound() {
    let high = config();
    let none = ProviderConfig {
        reasoning_effort: None,
        ..high.clone()
    };
    // A reply produced with no explicit effort at all.
    let plain_body = build_request(&none, &history(), &tools()).unwrap();
    assert!(plain_body.get("output_config").is_none());
    let plain = collect(
        &none,
        &plain_body,
        vec![thinking("first", "SIG-A"), visible("ok")],
    )
    .message;
    assert!(plain[FIELD]["reasoning_effort"].is_null());
    let mut stored = history();
    stored.push(plain);
    stored.push(json!({"role":"user","content":"next"}));
    // Turning an effort on keeps the signed history replayable.
    let enabled = build_request(&high, &stored, &tools()).unwrap();
    assert_eq!(enabled["output_config"], json!({"effort":"high"}));
    // Reverse: a carrier that recorded an effort may be replayed without one.
    let low = ProviderConfig {
        reasoning_effort: Some("low".into()),
        ..high.clone()
    };
    let low_body = build_request(&low, &history(), &tools()).unwrap();
    let reply = collect(
        &low,
        &low_body,
        vec![thinking("second", "SIG-B"), visible("ok")],
    )
    .message;
    assert_eq!(reply[FIELD]["reasoning_effort"], json!("low"));
    let mut stored = history();
    stored.push(reply.clone());
    stored.push(json!({"role":"user","content":"next"}));
    let dropped = build_request(&none, &stored, &tools()).unwrap();
    assert!(dropped.get("output_config").is_none());
    // Rewriting the recorded effort is still rejected: only the *request* may
    // move the effort, never the stored carrier.
    let mut tampered = reply;
    tampered[FIELD]["reasoning_effort"] = json!("high");
    let mut stored = history();
    stored.push(tampered);
    stored.push(json!({"role":"user","content":"next"}));
    assert!(build_request(&low, &stored, &tools()).is_err());
}
