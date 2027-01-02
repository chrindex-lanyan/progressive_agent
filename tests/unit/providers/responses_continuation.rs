use super::*;

fn config() -> ProviderConfig {
    ProviderConfig {
        profile: Profile::OpenAiResponses,
        base_url: "https://responses.invalid/v1".into(),
        model: "explicit-test-model".into(),
        reasoning_effort: Some("medium".into()),
        ..ProviderConfig::default()
    }
}
fn history() -> Vec<Value> {
    vec![
        json!({"role":"system","content":"stable instructions"}),
        json!({"role":"user","content":"read"}),
    ]
}
fn tools() -> Vec<Value> {
    vec![json!({"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}})]
}
fn reasoning(id: &str) -> Value {
    json!({"type":"reasoning","id":id,"summary":[],"encrypted_content":"OPAQUE_FINAL_SENTINEL","status":"completed"})
}
fn text(id: &str, content: &str) -> Value {
    json!({"type":"message","id":id,"role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":content,"annotations":[]}]})
}
fn call() -> Value {
    json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"{}","status":"completed"})
}
fn terminal(output: Vec<Value>) -> Value {
    json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":output}})
}
fn collect(body: &Value, events: Vec<Value>) -> Result<Completion, ProviderError> {
    collect_with_config(&config(), body, events)
}
fn collect_with_config(
    config: &ProviderConfig,
    body: &Value,
    events: Vec<Value>,
) -> Result<Completion, ProviderError> {
    let mut collector = Collector::for_request(config, body)?;
    for event in events {
        collector.event(&SseEvent {
            event: None,
            data: event.to_string(),
        })?;
    }
    collector.complete()
}
#[test]
fn goal_round_after_a_final_response_requires_checkpoint_support() {
    use crate::compaction::protected_l2_boundary;

    let mut messages = history();
    let body = build_request(&config(), &messages, &[]).unwrap();
    messages.push(
        collect(&body, vec![terminal(vec![text("msg_1", "done")])])
            .unwrap()
            .message,
    );
    messages.push(json!({"role":"user","content":"harness reminder"}));
    let allowed =
        |kind, rebase| protected_l2_boundary(&messages, 2, "model.response", kind, rebase);
    assert!(allowed("goal.round", true));
    assert!(!allowed("goal.round", false));
    assert!(!allowed("reminder.injected", true));
}

#[test]
fn checkpoint_cut_requires_compatible_responses_output_and_known_parallel_results() {
    use crate::compaction::{
        L2_SUMMARY_INPUT_MAX_BYTES, MessageSource, ToolResultFacts, plan_l2_coverage_for_model,
    };
    use uuid::Uuid;
    let config = config();
    let mut messages = history();
    let mut sources = Vec::new();
    let mut record = |kind: &str, id: Option<&str>| {
        sources.push(MessageSource {
            event_id: Uuid::new_v4(),
            seq: (sources.len() + 1).to_string(),
            kind: kind.into(),
            tool_result: id.map(|id| ToolResultFacts {
                call_id: Uuid::new_v4(),
                provider_tool_id: id.into(),
                status: "completed".into(),
                effect: "read".into(),
                verified: false,
                observed: false,
                direct_read: false,
            }),
        });
    };
    record("user.message", None);
    for (index, ids) in [["a", "b"].as_slice(), &["c"]].iter().enumerate() {
        let body = build_request(&config, &messages, &tools()).unwrap();
        let mut output = vec![reasoning(&format!("rs_{index}"))];
        for id in *ids {
            let mut item = call();
            item["id"] = json!(format!("fc_{id}"));
            item["call_id"] = json!(id);
            output.push(item);
        }
        messages.push(collect(&body, vec![terminal(output)]).unwrap().message);
        record("model.response", None);
        for id in *ids {
            messages.push(json!({"role":"tool","tool_call_id":id,"content":"result"}));
            record("tool.result", Some(id));
        }
    }
    let plan = |model, sources: &[MessageSource], keep| {
        plan_l2_coverage_for_model(
            &messages,
            sources,
            keep,
            &[],
            L2_SUMMARY_INPUT_MAX_BYTES,
            None,
            Some(model),
        )
        .unwrap()
    };
    let (coverage, ends) = plan(&config, &sources, 2).unwrap();
    assert_eq!(ends, [4]);
    assert_eq!(coverage.len(), 4);
    assert!(plan(&config, &sources, 3).is_none());
    let switched = ProviderConfig {
        model: "different".into(),
        ..config.clone()
    };
    assert!(plan(&switched, &sources, 2).is_none());
    sources[2].tool_result.as_mut().unwrap().effect = "unknown".into();
    assert!(plan(&config, &sources, 2).is_none());
}

#[test]
fn unencrypted_reasoning_replay_is_opt_in_and_bound_to_the_session() {
    let strict = config();
    let compat = ProviderConfig {
        responses_unencrypted_reasoning_replay: true,
        ..strict.clone()
    };
    let mut messages = vec![
        json!({"role":"system","content":"Use available tools when needed."}),
        json!({"role":"user","content":"Use the tool"}),
    ];
    let strict_first = build_request(&strict, &messages, &tools()).unwrap();
    let first = build_request(&compat, &messages, &tools()).unwrap();
    assert_eq!(
        first, strict_first,
        "compat must still request encryption with store:false"
    );
    let mut unencrypted = reasoning("rs_compat");
    unencrypted["encrypted_content"] = Value::Null;
    unencrypted["content"] = json!([{"type":"reasoning_text","text":"DO_NOT_LOG_REASONING"}]);
    let event = terminal(vec![unencrypted.clone(), call()]);
    assert_eq!(
        failed(collect_with_config(
            &strict,
            &first,
            vec![
                json!({"type":"response.reasoning_part.added","output_index":0,"item_id":"rs_compat",
                    "content_index":0,"part":{"type":"reasoning_text","text":""}}),
                json!({"type":"response.reasoning_part.done","output_index":0,"item_id":"rs_compat",
                    "content_index":0,"part":{"type":"reasoning_text","text":"not terminal authority"}}),
                event.clone(),
            ],
        ))
        .code(),
        "continuation_encrypted_content_missing"
    );
    let completion = collect_with_config(&compat, &first, vec![event]).unwrap();
    assert_eq!(completion.message[FIELD][COMPAT_FIELD], true);
    assert_eq!(completion.message[FIELD]["output"][0], unencrypted);
    assert_eq!(
        completion.metadata[COMPAT_WARNING_FIELD],
        "missing_encrypted_content"
    );
    assert!(
        !completion
            .metadata
            .to_string()
            .contains("DO_NOT_LOG_REASONING")
    );
    validate_metadata(&completion.message, &completion.metadata).unwrap();
    let mut missing_warning = completion.metadata.clone();
    missing_warning
        .as_object_mut()
        .unwrap()
        .remove(COMPAT_WARNING_FIELD);
    assert_eq!(
        failed(validate_metadata(&completion.message, &missing_warning)).code(),
        "continuation_metadata_compat_warning"
    );
    validate_message(&completion.message).unwrap();
    assert_eq!(
        failed(validate_config(&completion.message, &strict)).code(),
        "continuation_configuration_changed"
    );
    let mut tampered = completion.message.clone();
    tampered[FIELD]
        .as_object_mut()
        .unwrap()
        .remove(COMPAT_FIELD);
    assert_eq!(
        failed(validate_message(&tampered)).code(),
        "continuation_encrypted_content_missing"
    );
    messages.push(completion.message);
    messages.push(json!({"role":"tool","tool_call_id":"call_1","content":"trusted result"}));
    let second = build_request(&compat, &messages, &tools()).unwrap();
    validate_body(&compat, &second).unwrap();
    assert_eq!(second["input"][1], unencrypted);
    assert_eq!(second["input"][2], call());
    assert_eq!(
        second["input"][3],
        json!({"type":"function_call_output","call_id":"call_1","output":"trusted result"})
    );
    let finish = collect_with_config(
        &compat,
        &second,
        vec![terminal(vec![text("msg_2", "finished")])],
    )
    .unwrap();
    assert_eq!(finish.message["content"], "finished");
    assert!(finish.metadata.get(COMPAT_WARNING_FIELD).is_none());
    assert_eq!(
        failed(validate_body(&strict, &second)).code(),
        "continuation_encrypted_content_missing"
    );
    let legacy = collect_with_config(
        &strict,
        &first,
        vec![terminal(vec![reasoning("rs_strict"), call()])],
    )
    .unwrap();
    assert!(legacy.message[FIELD].get(COMPAT_FIELD).is_none());
    assert_eq!(
        failed(validate_config(&legacy.message, &compat)).code(),
        "continuation_configuration_changed"
    );
    for malformed in [json!(false), json!("")] {
        let mut item = unencrypted.clone();
        item["encrypted_content"] = malformed;
        assert_eq!(
            failed(collect_with_config(
                &compat,
                &first,
                vec![terminal(vec![item, call()])]
            ))
            .code(),
            "continuation_encrypted_content_missing"
        );
    }
}

fn failed<T>(result: Result<T, ProviderError>) -> ProviderError {
    match result {
        Ok(_) => panic!("unexpected success"),
        Err(error) => error,
    }
}

#[test]
fn continuation_configuration_updates_compose_all_insertions_and_bind_final_sources() {
    let low = ProviderConfig {
        responses_dynamic_tools: true,
        ..configuration_update_config("low")
    };
    let high = ProviderConfig {
        reasoning_effort: Some("high".into()),
        ..low.clone()
    };
    let mut messages = history();
    let first = build_request(&low, &messages, &[]).unwrap();
    let anchor = collect_configuration(&low, &first, vec![text("msg_config_anchor", "first")]);
    let progress = json!({"role":"user","content":"current configuration progress"});
    let failure = json!({"role":"user","content":"current configuration failure advice"});
    let durable = json!({"role":"user","content":"configuration periodic reminder"});
    messages[0]["content"] = json!("updated configuration instructions");
    messages.extend([
        anchor,
        json!({"role":"user","content":"new effort and tools"}),
        progress.clone(),
        failure.clone(),
        durable.clone(),
    ]);
    let body = build_request(&high, &messages, &tools()).unwrap();
    validate_body(&high, &body).unwrap();
    let mut reply = collect_configuration(&high, &body, vec![reasoning("rs_config_combo"), call()]);
    bind_progress(&mut reply, &high, &body, &progress).unwrap();
    bind_failure_reminder(&mut reply, &high, &body, &failure).unwrap();
    assert_eq!(
        reply[FIELD]["contract"],
        configuration_updates::DYNAMIC_CONTRACT
    );
    validate_metadata(
        &reply,
        &json!({"profile":"open_ai_responses","profile_version":6}),
    )
    .unwrap();
    validate_configuration_source(&reply, &high, &body).unwrap();
    validate_tools_source(&reply, &body, &tools()).unwrap();
    validate_instruction_source(&reply, &body, "updated configuration instructions").unwrap();
    validate_progress_source(&reply, &body, Some(&progress)).unwrap();
    validate_failure_reminder_source(&reply, &body, Some(&failure)).unwrap();
    assert_eq!(
        insertions(reply[FIELD].as_object().unwrap()).unwrap().len(),
        5
    );
    let mut next = messages[..4].to_vec();
    next.extend([
        durable,
        reply.clone(),
        json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
    ]);
    let continued = build_request(&high, &next, &tools()).unwrap();
    validate_body(&high, &continued).unwrap();
    let prefix = body["input"].as_array().unwrap();
    assert_eq!(
        &continued["input"].as_array().unwrap()[..prefix.len()],
        prefix.as_slice()
    );
    let mut complete = body.clone();
    project(&reply, &low, &mut complete).unwrap();
    assert_eq!(complete, body);
    // The frozen selected effort is distinct from the immutable HTTP effort.
    assert_eq!(body["reasoning"]["effort"], "low");
    assert_eq!(reply[FIELD]["reasoning_effort"], "high");
    assert!(validate_configuration_source(&reply, &low, &body).is_err());
    assert_eq!(
        failed(build_request(&low, &next, &tools())).code(),
        "continuation_configuration_requires_user_boundary"
    );
    let result_index = continued["input"]
        .as_array()
        .unwrap()
        .iter()
        .position(|item| item["type"] == "function_call_output")
        .unwrap();
    let mut unsettled = continued.clone();
    unsettled["input"].as_array_mut().unwrap().insert(
        result_index,
        json!({"type":"configuration_update","reasoning":{"effort":"high"}}),
    );
    assert_eq!(
        failed(validate_body(&high, &unsettled)).code(),
        "unresolved_tool_results"
    );
    for variant in 0..10 {
        let mut changed = reply.clone();
        let carrier = &mut changed[FIELD];
        match variant {
            0 => carrier["request_reasoning_effort"] = json!("medium"),
            1 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_reasoning_effort");
            }
            2 => carrier["reasoning_effort"] = json!("low"),
            3 => carrier["configuration_update"]["index"] = json!(0),
            4 => carrier["configuration_update"]["item"]["reasoning"]["effort"] = json!("medium"),
            5 => carrier["configuration_update"]["item"]["role"] = json!("developer"),
            6 => {
                carrier["configuration_update"]["item"]["text"] = json!({"format":{"type":"text"}})
            }
            7 => carrier["configuration_update"]["item"]["reasoning"]["mode"] = json!("pro"),
            8 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("configuration_update");
            }
            _ => {
                carrier["contract"] = json!(dynamic_tools::CONTRACT);
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_reasoning_effort");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("configuration_update");
                assert!(
                    validate_response(
                        &changed,
                        &high,
                        reply[FIELD]["request_sha256"].as_str().unwrap()
                    )
                    .is_err()
                );
                assert!(
                    validate_metadata(
                        &changed,
                        &json!({"profile":"open_ai_responses","profile_version":6})
                    )
                    .is_err()
                );
            }
        }
        assert!(
            validate_configuration_source(&changed, &high, &body).is_err(),
            "variant {variant}"
        );
    }
    // Even a historical update must remain immediately before its user input.
    let mut misplaced = continued.clone();
    let items = misplaced["input"].as_array_mut().unwrap();
    let index = items
        .iter()
        .position(|item| item["type"] == "configuration_update")
        .unwrap();
    let item = items.remove(index);
    let call_index = items
        .iter()
        .position(|item| item["type"] == "function_call")
        .unwrap();
    items.insert(call_index, item);
    assert!(validate_body(&high, &misplaced).is_err());
    next.push(json!({"role":"user","content":"now lower the effort"}));
    validate_body(&low, &build_request(&low, &next, &tools()).unwrap()).unwrap();
    assert!(
        build_request(
            &ProviderConfig {
                responses_configuration_updates: false,
                ..high
            },
            &next,
            &tools()
        )
        .is_err()
    );
}

#[test]
fn continuation_configuration_updates_preserve_legacy_and_independent_tool_optins() {
    let legacy = ProviderConfig {
        reasoning_effort: Some("low".into()),
        ..config()
    };
    let selected = configuration_update_config("low");
    let mut messages = history();
    let first = build_request(&legacy, &messages, &tools()).unwrap();
    messages.extend([
        collect_configuration(&legacy, &first, vec![text("msg_before_config", "legacy")]),
        json!({"role":"user","content":"establish configuration anchor"}),
    ]);
    let changed = configuration_update_config("high");
    assert!(build_request(&changed, &messages, &tools()).is_err());
    let second = build_request(&selected, &messages, &tools()).unwrap();
    let reply = collect_configuration(&selected, &second, vec![text("msg_config_only", "anchor")]);
    assert_eq!(reply[FIELD]["contract"], configuration_updates::CONTRACT);
    assert!(reply[FIELD].get("request_tools").is_none());
    validate_metadata(
        &reply,
        &json!({"profile":"open_ai_responses","profile_version":5}),
    )
    .unwrap();
    messages.extend([reply, json!({"role":"user","content":"increase effort"})]);
    let third = build_request(&changed, &messages, &tools()).unwrap();
    validate_body(&changed, &third).unwrap();
    messages.extend([
        collect_configuration(&changed, &third, vec![text("msg_config_high", "high")]),
        json!({"role":"user","content":"also establish the dynamic tools anchor"}),
    ]);
    let combined = ProviderConfig {
        responses_dynamic_tools: true,
        ..changed
    };
    let fourth = build_request(&combined, &messages, &tools()).unwrap();
    let reply = collect_configuration(&combined, &fourth, vec![text("msg_config_both", "both")]);
    assert_eq!(
        reply[FIELD]["contract"],
        configuration_updates::DYNAMIC_CONTRACT
    );
    messages.extend([
        reply,
        json!({"role":"user","content":"disable tools but keep effort"}),
    ]);
    let fifth = build_request(&combined, &messages, &[]).unwrap();
    validate_body(&combined, &fifth).unwrap();
    assert_eq!(fifth["tool_choice"], "none");
    assert_eq!(fifth["reasoning"], first["reasoning"]);
    assert_eq!(fifth["tools"], first["tools"]);
    assert!(
        build_request(
            &ProviderConfig {
                responses_dynamic_tools: false,
                ..combined.clone()
            },
            &messages,
            &tools()
        )
        .is_err()
    );
    assert!(
        build_request(
            &ProviderConfig {
                reasoning_effort: None,
                ..combined
            },
            &history(),
            &tools()
        )
        .is_err()
    );
}

#[test]
fn continuation_null_text_logprobs_match_absence_in_both_frames() {
    let config = config();
    let first = build_request(&config, &history(), &tools()).unwrap();
    // Published Responses output_text shape, with synthetic text and neighbors.
    let message = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"checking","annotations":[]}]});
    let replay = |done_null, terminal_null| {
        let mut done = message.clone();
        let mut final_item = message.clone();
        if done_null {
            done["content"][0]["logprobs"] = Value::Null;
        }
        if terminal_null {
            final_item["content"][0]["logprobs"] = Value::Null;
        }
        let output = vec![reasoning("rs_1"), final_item, call()];
        let completion = collect(
            &first,
            vec![
                json!({"type":"response.content_part.done","output_index":1,"item_id":"msg_1",
                    "content_index":0,"part":done["content"][0]}),
                json!({"type":"response.output_item.done","output_index":1,"item":done}),
                terminal(output),
            ],
        )?;
        validate_message(&completion.message)?;
        validate_metadata(&completion.message, &completion.metadata)?;
        let mut messages = history();
        messages.extend([
            completion.message.clone(),
            json!({"role":"tool","tool_call_id":"call_1","content":"synthetic result"}),
        ]);
        let second = build_request(&config, &messages, &tools())?;
        validate_body(&config, &second)?;
        Ok::<_, ProviderError>((completion, second))
    };
    let (expected, expected_body) = replay(false, false).unwrap();
    assert_eq!(
        expected.message[FIELD]["output"],
        json!([reasoning("rs_1"), message, call()])
    );
    assert_eq!(expected.message["content"], "checking");
    for (done_null, terminal_null) in [(true, false), (false, true), (true, true)] {
        let (actual, body) = replay(done_null, terminal_null).unwrap();
        assert_eq!(actual.message, expected.message);
        assert_eq!(actual.metadata, expected.metadata);
        assert_eq!(body.to_string(), expected_body.to_string());
    }

    let mut tampered = expected.message;
    tampered[FIELD]["output"][1]["content"][0]["logprobs"] = Value::Null;
    assert_eq!(
        failed(validate_message(&tampered)).code(),
        "continuation_content_part"
    );
    let mut raw = expected_body;
    let message_index = first["input"].as_array().unwrap().len() + 1;
    raw["input"][message_index]["content"][0]["logprobs"] = Value::Null;
    assert_eq!(
        failed(validate_body(&config, &raw)).code(),
        "continuation_content_part"
    );
}

#[test]
fn continuation_inbound_normalizes_null_optional_fields_and_unknown_extensions() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let replay = |done, final_item| {
        collect(
            &body,
            vec![
                json!({"type":"response.output_item.done","output_index":0,"item":done}),
                terminal(vec![final_item]),
            ],
        )
    };
    let mut null_fields = text("msg_1", "answer");
    null_fields["content"][0]["logprobs"] = Value::Null;
    null_fields["content"][0]["annotations"] = Value::Null;
    null_fields["gateway_meta"] = json!({"hop": 1});
    // Terminal output controls replay when optional metadata differs between frames.
    for entries in [
        json!([]),
        json!([{"token":"answer","logprob":-0.25,"bytes":[97,110,115,119,101,114],"top_logprobs":[]}]),
    ] {
        let mut populated = text("msg_1", "answer");
        populated["content"][0]["logprobs"] = entries;
        let completion = replay(null_fields.clone(), populated.clone()).unwrap();
        assert_eq!(completion.message[FIELD]["output"][0], populated);
    }
    // Unknown vendor fields on reasoning/function_call are stripped cleanly before replay.
    let mut extra_reasoning = reasoning("rs_1");
    extra_reasoning["provider_trace_id"] = json!("gw_123");
    let mut extra_call = call();
    extra_call["namespace"] = json!("default");
    extra_call["logprobs"] = Value::Null;
    let completion = collect(&body, vec![terminal(vec![extra_reasoning, extra_call])]).unwrap();
    assert!(
        completion.message[FIELD]["output"][0]
            .get("provider_trace_id")
            .is_none()
    );
    assert!(
        completion.message[FIELD]["output"][1]
            .get("namespace")
            .is_none()
    );
    validate_message(&completion.message).unwrap();

    // Missing encrypted_content still fails closed when unencrypted replay is not opted in.
    let mut missing = reasoning("rs_1");
    missing["encrypted_content"] = Value::Null;
    assert_eq!(
        failed(collect(
            &body,
            vec![terminal(vec![text("msg_1", "answer"), missing])]
        ))
        .code(),
        "continuation_encrypted_content_missing"
    );
}

#[test]
fn continuation_null_text_logprobs_count_towards_raw_output_limit() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let mut visible = text("msg_1", "");
    let overhead = serde_json::to_vec(std::slice::from_ref(&visible))
        .unwrap()
        .len();
    visible["content"][0]["text"] = json!("x".repeat(MAX_BYTES - overhead));
    // Removing this field would bring the output back to exactly MAX_BYTES.
    visible["content"][0]["logprobs"] = Value::Null;
    assert_eq!(
        failed(collect(&body, vec![terminal(vec![visible])])).code(),
        "continuation_limit"
    );
}

#[test]
fn continuation_null_reasoning_content_matches_absence_in_both_frames() {
    for compat in [false, true] {
        let config = ProviderConfig {
            responses_unencrypted_reasoning_replay: compat,
            ..config()
        };
        let first = build_request(&config, &history(), &tools()).unwrap();
        let mut reasoning = reasoning("rs_1");
        // The public SSE example has no ciphertext. Keep that shape behind the
        // existing opt-in; use synthetic ciphertext for the default path.
        if compat {
            reasoning["encrypted_content"] = Value::Null;
        } else {
            reasoning["summary"] = json!([{"type":"summary_text","text":"synthetic summary"}]);
        }
        let replay = |done_null, terminal_null| {
            let mut done = reasoning.clone();
            let mut final_item = reasoning.clone();
            if done_null {
                done["content"] = Value::Null;
            }
            if terminal_null {
                final_item["content"] = Value::Null;
            }
            let completion = collect_with_config(
                &config,
                &first,
                vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":done}),
                    terminal(vec![final_item, text("msg_1", "checking"), call()]),
                ],
            )?;
            validate_message(&completion.message)?;
            validate_metadata(&completion.message, &completion.metadata)?;
            let mut messages = history();
            messages.extend([
                completion.message.clone(),
                json!({"role":"tool","tool_call_id":"call_1","content":"synthetic result"}),
            ]);
            let second = build_request(&config, &messages, &tools())?;
            validate_body(&config, &second)?;
            Ok::<_, ProviderError>((completion, second))
        };
        let (expected, expected_body) = replay(false, false).unwrap();
        assert_eq!(
            expected.message[FIELD]["output"],
            json!([reasoning, text("msg_1", "checking"), call()])
        );
        assert_eq!(expected.message["content"], "checking");
        let index = first["input"].as_array().unwrap().len();
        assert_eq!(expected_body["input"][index], reasoning);
        for (done_null, terminal_null) in [(true, false), (false, true), (true, true)] {
            let (actual, body) = replay(done_null, terminal_null).unwrap();
            assert_eq!(actual.message, expected.message);
            assert_eq!(actual.metadata, expected.metadata);
            assert_eq!(body.to_string(), expected_body.to_string());
        }
        let mut tampered = expected.message;
        tampered[FIELD]["output"][0]["content"] = Value::Null;
        assert_eq!(
            failed(validate_message(&tampered)).code(),
            "continuation_reasoning_parts"
        );
        let mut raw = expected_body;
        raw["input"][index]["content"] = Value::Null;
        assert_eq!(
            failed(validate_body(&config, &raw)).code(),
            "continuation_reasoning_parts"
        );
    }
}

#[test]
fn continuation_null_reasoning_content_preserves_encryption_and_type_boundaries() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let replay = |done, final_item| {
        collect(
            &body,
            vec![
                json!({"type":"response.output_item.done","output_index":0,"item":done}),
                terminal(vec![final_item, text("msg_1", "answer")]),
            ],
        )
    };
    let mut null = reasoning("rs_1");
    null["content"] = Value::Null;
    // Gateways omitting summary or sending type="text" in reasoning.content normalize cleanly.
    let mut gateway_reasoning = reasoning("rs_1");
    gateway_reasoning["summary"] = Value::Null;
    gateway_reasoning["content"] = json!([{"type":"text","text":"thinking text","extra":1}]);
    let normalized_reply = collect(
        &body,
        vec![terminal(vec![gateway_reasoning, text("msg_1", "answer")])],
    )
    .unwrap();
    assert_eq!(
        normalized_reply.message[FIELD]["output"][0]["summary"],
        json!([])
    );
    assert_eq!(
        normalized_reply.message[FIELD]["output"][0]["content"],
        json!([{"type":"reasoning_text","text":"thinking text"}])
    );
    validate_message(&normalized_reply.message).unwrap();

    // Non-array reasoning.content still fails closed.
    let mut bad_content = null.clone();
    bad_content["content"] = json!({});
    assert_eq!(
        failed(replay(bad_content, null.clone())).code(),
        "continuation_reasoning_parts"
    );

    // Missing or conflicting encrypted_content MUST still fail closed.
    let mut no_ciphertext = null.clone();
    no_ciphertext["encrypted_content"] = Value::Null;
    assert_eq!(
        failed(replay(no_ciphertext.clone(), no_ciphertext)).code(),
        "continuation_encrypted_content_missing"
    );
    let mut conflicting = null.clone();
    conflicting["encrypted_content"] = json!("CONFLICT");
    assert_eq!(
        failed(replay(conflicting, null)).code(),
        "continuation_output_mismatch"
    );
    let mut bad_message = text("msg_2", "unexpected");
    bad_message["content"] = Value::Null;
    assert_eq!(
        failed(collect(&body, vec![terminal(vec![bad_message])])).code(),
        "continuation_message_content"
    );
}

#[test]
fn continuation_null_reasoning_content_counts_towards_raw_output_limit() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let mut item = reasoning("rs_1");
    let mut visible = text("msg_1", "");
    let overhead = serde_json::to_vec(&[item.clone(), visible.clone()])
        .unwrap()
        .len();
    visible["content"][0]["text"] = json!("x".repeat(MAX_BYTES - overhead));
    item["content"] = Value::Null;
    assert_eq!(
        failed(collect(&body, vec![terminal(vec![item, visible])])).code(),
        "continuation_limit"
    );
}

#[test]
fn reasoning_only_terminal_recovers_complete_message_items_and_replays() {
    let config = config();
    let mut messages = history();
    let body = build_request(&config, &messages, &tools()).unwrap();
    let mut early = reasoning("rs");
    early.as_object_mut().unwrap().remove("encrypted_content");
    let answer = text("msg", "finished");
    let reply = collect(
        &body,
        vec![
            json!({"type":"response.output_item.done","output_index":0,"item":early}),
            json!({"type":"response.output_item.done","output_index":1,"item":answer}),
            json!({"type":"response.output_item.done","output_index":1,"item":answer}),
            terminal(vec![reasoning("rs")]),
        ],
    )
    .unwrap();
    assert_eq!(reply.message["content"], "finished");
    assert_eq!(
        reply.message[FIELD]["output"],
        json!([reasoning("rs"), answer])
    );
    validate_message(&reply.message).unwrap();
    messages.push(reply.message);
    messages.push(json!({"role":"user","content":"next"}));
    let next = build_request(&config, &messages, &tools()).unwrap();
    validate_body(&config, &next).unwrap();
    assert_eq!(next["input"][1], reasoning("rs"));
    assert_eq!(next["input"][2], answer);
}

#[test]
fn reasoning_only_terminal_distinguishes_empty_replies_from_incomplete_streams() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let blank = failed(collect(&body, vec![terminal(vec![])]));
    assert_eq!(blank.code(), "responses_empty_output");
    assert!(blank.is_retryable());
    let whitespace = failed(collect(&body, vec![terminal(vec![text("m", "   ")])]));
    assert_eq!(whitespace.code(), "responses_empty_output");
    let partial = failed(collect(
        &body,
        vec![
            json!({"type":"response.output_text.delta","delta":"unfinished"}),
            terminal(vec![]),
        ],
    ));
    assert_eq!(partial.code(), "continuation_output_missing");
    assert_eq!(
        partial.retry_policy(),
        crate::providers::chat::RetryPolicy::Once
    );
    let end = terminal(vec![reasoning("rs")]);
    for event in [end.clone(), terminal(vec![reasoning("rs"), text("m", "")])] {
        let error = failed(collect(&body, vec![event]));
        assert_eq!(error.kind(), "incomplete");
        assert_eq!(error.code(), "responses_empty_output");
        assert!(error.is_retryable());
        let counts = &error.partial().unwrap()["metadata"]["responses_output"];
        assert_eq!(counts["terminal"]["reasoning"], 1);
        assert_eq!(counts["streamed_text"], false);
        assert!(!counts.to_string().contains("OPAQUE"));
    }
    let finished_text = json!({"type":"response.output_text.done","item_id":"m",
        "output_index":1,"content_index":0,"text":"finished"});
    let blank = json!({"type":"response.output_text.done","text":" "});
    let empty = failed(collect(&body, vec![blank, end.clone()]));
    assert_eq!(empty.code(), "responses_empty_output");
    let error = failed(collect(&body, vec![finished_text.clone(), end.clone()]));
    assert_eq!(error.code(), "continuation_missing_visible_output");
    assert!(error.is_retryable());
    for preview in [
        json!({"type":"response.content_part.done","item_id":"m","output_index":1,
            "content_index":0,"part":{"type":"output_text","text":"preview"}}),
        json!({"type":"response.output_text.delta","delta":"preview"}),
        json!({"type":"response.output_item.added","output_index":1,"item":call()}),
    ] {
        let error = failed(collect(&body, vec![preview, end.clone()]));
        assert_eq!(error.code(), "continuation_missing_visible_output");
        let counts = &error.partial().unwrap()["metadata"]["responses_output"];
        assert_eq!(error.is_retryable(), counts["streamed_calls"] == 0);
        assert!(counts["streamed_text"] == true || counts["streamed_calls"] == 1);
        assert!(!counts.to_string().contains("preview"));
    }
    let error = failed(collect(
        &body,
        vec![
            finished_text,
            json!({"type":"response.output_item.added","output_index":2,"item":call()}),
            end.clone(),
        ],
    ));
    assert_eq!(error.code(), "continuation_missing_visible_output");
    assert!(!error.is_retryable());
    let done = json!({"type":"response.output_item.done","output_index":1,"item":text("m","one")});
    let conflict =
        json!({"type":"response.output_item.done","output_index":1,"item":text("m","two")});
    let error = failed(collect(&body, vec![done.clone(), conflict, end.clone()]));
    assert_eq!(error.code(), "continuation_output_mismatch");
    let error = failed(collect(
        &body,
        vec![
            done.clone(),
            json!({"type":"response.output_item.added","output_index":2,"item":call()}),
            end.clone(),
        ],
    ));
    assert_eq!(error.code(), "continuation_missing_visible_output");
    let error = failed(collect(
        &body,
        vec![
            json!({"type":"response.refusal.done","refusal":"private"}),
            done,
            end,
        ],
    ));
    assert_eq!(error.code(), "restricted_output");
}

#[test]
fn observed_rejection_keeps_the_bound_reasoning_prefix() {
    let config = config();
    let mut messages = history();
    let tools = tools();
    let first = build_request(&config, &messages, &tools).unwrap();
    let failed_call = collect(&first, vec![terminal(vec![reasoning("rs_1"), call()])]).unwrap();
    messages.push(failed_call.message);
    messages.push(
        json!({"role":"tool","tool_call_id":"call_1","content":json!({
        "status":"failed","effect":"none","result":{"code":"invalid_arguments","format_error":true}
    }).to_string()}),
    );
    let second = build_request(&config, &messages, &tools).unwrap();
    let ack = collect(
        &second,
        vec![terminal(vec![reasoning("rs_2"), text("msg_2", "done")])],
    )
    .unwrap();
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
fn continuation_preserves_complete_order_across_tool_results_and_new_user() {
    let config = config();
    let mut messages = history();
    let tools = tools();
    let first = build_request(&config, &messages, &tools).unwrap();
    assert_eq!(first["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(first["reasoning"], json!({"effort":"medium"}));
    let output = vec![reasoning("rs_1"), text("msg_1", "checking"), call()];
    let mut early_item = output[0].clone();
    early_item
        .as_object_mut()
        .unwrap()
        .remove("encrypted_content");
    let completion = collect(
        &first,
        vec![
            json!({"type":"response.output_item.done","output_index":0,"item":early_item}),
            terminal(output.clone()),
        ],
    )
    .unwrap();
    assert_eq!(completion.metadata["profile_version"], 3);
    validate_message(&completion.message).unwrap();
    messages.push(completion.message.clone());
    messages.push(json!({"role":"tool","tool_call_id":"call_1","content":"result"}));
    let second = build_request(&config, &messages, &tools).unwrap();
    validate_body(&config, &second).unwrap();
    let mut out_of_order = second.clone();
    out_of_order["input"].as_array_mut().unwrap().insert(4,json!({"type":"message","role":"user","content":[{"type":"input_text","text":"too early"}]}));
    assert_eq!(
        failed(validate_body(&config, &out_of_order)).code(),
        "unresolved_tool_results"
    );
    let mut expected = first["input"].as_array().unwrap().clone();
    expected.extend(output);
    expected.push(json!({"type":"function_call_output","call_id":"call_1","output":"result"}));
    assert_eq!(second["input"], json!(expected));
    let final_output = vec![reasoning("rs_2"), text("msg_2", "done")];
    let final_completion = collect(&second, vec![terminal(final_output.clone())]).unwrap();
    messages.push(final_completion.message);
    messages.push(json!({"role":"user","content":"next turn"}));
    let third = build_request(&config, &messages, &tools).unwrap();
    validate_body(&config, &third).unwrap();
    expected.extend(final_output);
    expected.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next turn"}]}));
    assert_eq!(third["input"], json!(expected));
    // Declared tools without actual calls still preserve reasoning.
    assert!(third.to_string().contains("OPAQUE_FINAL_SENTINEL"));
}

#[test]
fn continuation_uses_completed_encryption_and_never_previews_opaque_data() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let mut done = reasoning("rs_1");
    done["content"] = json!([{"type":"reasoning_text","text":"AUTHORITATIVE_PRIVATE_TEXT"}]);
    let mut early_done = done.clone();
    early_done["encrypted_content"] = Value::Null;
    let mut added = done.clone();
    added["encrypted_content"] = json!("EARLY_NOT_AUTHORITY");
    added["status"] = json!("in_progress");
    let mut collector = Collector::for_request(&config(), &body).unwrap();
    for event in [
        json!({"type":"response.output_item.added","output_index":0,"item":added}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","delta":"PRIVATE_SUMMARY"}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"rs_1","content_index":0,"part":{"type":"reasoning_text","text":""}}),
        json!({"type":"response.content_part.done","output_index":0,"item_id":"rs_1","content_index":0,"part":{"type":"reasoning_text","text":"PRIVATE_PREVIEW_ONLY"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":early_done}),
    ] {
        collector
            .event(&SseEvent {
                event: None,
                data: event.to_string(),
            })
            .unwrap();
        let preview = collector.message().to_string();
        assert!(
            !preview.contains("OPAQUE")
                && !preview.contains("PRIVATE_SUMMARY")
                && !preview.contains("EARLY")
                && !preview.contains("PRIVATE_PREVIEW_ONLY")
                && !preview.contains("AUTHORITATIVE_PRIVATE_TEXT")
        );
    }
    collector
        .event(&SseEvent {
            event: None,
            data: terminal(vec![done.clone(), text("msg_1", "visible")]).to_string(),
        })
        .unwrap();
    let result = collector.complete().unwrap();
    assert_eq!(result.message[FIELD]["output"][0], done);
    assert_eq!(result.message["content"], "visible");
    for preview in ["EARLY_NOT_AUTHORITY", "PRIVATE_PREVIEW_ONLY"] {
        assert!(!result.message.to_string().contains(preview));
    }
}

#[test]
fn continuation_recovers_only_missing_ciphertext_for_a_unique_completed_id() {
    let done = json!({"type":"response.output_item.done","output_index":0,"item":reasoning("rs")});
    for compat in [false, true] {
        let cfg = ProviderConfig {
            responses_unencrypted_reasoning_replay: compat,
            ..config()
        };
        let body = build_request(&cfg, &history(), &tools()).unwrap();
        for mut item in [
            json!({"type":"reasoning","id":"rs"}),
            json!({"type":"reasoning","id":"rs","encrypted_content":null}),
        ] {
            item["summary"] = json!([{"type":"summary_text","text":"final summary"}]);
            let reply = collect_with_config(
                &cfg,
                &body,
                vec![done.clone(), terminal(vec![item.clone(), call()])],
            )
            .unwrap();
            item["encrypted_content"] = reasoning("rs")["encrypted_content"].clone();
            assert_eq!(reply.message[FIELD]["output"][0], item);
            assert!(reply.metadata.get(COMPAT_WARNING_FIELD).is_none());
            let mut messages = history();
            messages.push(reply.message);
            messages.push(json!({"role":"tool","tool_call_id":"call_1","content":"result"}));
            let next = build_request(&cfg, &messages, &tools()).unwrap();
            validate_body(&cfg, &next).unwrap();
            assert_eq!(next["input"][1], item);
        }
        for mut items in [
            vec![json!({"type":"reasoning"})],
            vec![json!({"type":"reasoning","id":"rs","encrypted_content":""})],
            vec![json!({"type":"reasoning","id":"rs"}), reasoning("rs")],
        ] {
            items.push(text("msg", "answer"));
            let error = failed(collect_with_config(
                &cfg,
                &body,
                vec![done.clone(), terminal(items)],
            ));
            assert_eq!(error.code(), "continuation_output_mismatch");
        }
    }
}

#[test]
fn continuation_empty_done_ciphertext_is_only_a_placeholder() {
    for compat in [false, true] {
        let cfg = ProviderConfig {
            responses_unencrypted_reasoning_replay: compat,
            ..config()
        };
        let body = build_request(&cfg, &history(), &tools()).unwrap();
        let mut placeholder = reasoning("rs");
        placeholder["encrypted_content"] = json!("");
        let replay = |item, end| {
            collect_with_config(
                &cfg,
                &body,
                vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.output_item.done","output_index":1,"item":call()}),
                    terminal(end),
                ],
            )
        };
        let complete = vec![reasoning("rs"), call()];
        let reply = replay(placeholder.clone(), complete.clone()).unwrap();
        assert_eq!(reply.message[FIELD]["output"], json!(complete));
        for end in [vec![], vec![placeholder.clone(), call()]] {
            assert_eq!(
                failed(replay(placeholder.clone(), end)).code(),
                "continuation_encrypted_content_missing"
            );
        }
        placeholder["encrypted_content"] = json!(true);
        assert_eq!(
            failed(replay(placeholder, complete)).code(),
            "continuation_encrypted_content_missing"
        );
    }
}

#[test]
fn continuation_rejects_configuration_prefix_and_normalized_output_changes() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let completion = collect(
        &body,
        vec![terminal(vec![reasoning("rs_1"), text("msg_1", "answer")])],
    )
    .unwrap();
    let mut messages = history();
    messages.push(completion.message.clone());
    messages.push(json!({"role":"user","content":"more"}));
    let mut prompt = messages.clone();
    prompt[0]["content"] = json!("changed instructions");
    prompt[2] = legacy(prompt[2].clone());
    assert_eq!(
        failed(build_request(&config(), &prompt, &tools())).code(),
        "continuation_prefix_changed"
    );
    let mut prior = messages.clone();
    prior[1]["content"] = json!("edited prior user");
    assert_eq!(
        failed(build_request(&config(), &prior, &tools())).code(),
        "continuation_prefix_changed"
    );
    assert_eq!(
        failed(build_request(&config(), &messages, &[])).code(),
        "continuation_prefix_changed"
    );
    for variant in [
        ProviderConfig {
            model: "other-model".into(),
            ..config()
        },
        ProviderConfig {
            base_url: "https://other.invalid".into(),
            ..config()
        },
        ProviderConfig {
            reasoning_effort: Some("low".into()),
            ..config()
        },
        ProviderConfig {
            reasoning_effort: None,
            ..config()
        },
    ] {
        assert_eq!(
            failed(build_request(&variant, &messages, &tools())).code(),
            "continuation_configuration_changed"
        );
    }
    for (pointer, value) in [
        ("/contract", json!("future-contract")),
        ("/input_count", json!(999)),
        ("/request_sha256", json!("0".repeat(64))),
        ("/output/0/encrypted_content", Value::Null),
    ] {
        let mut mutated = messages.clone();
        *mutated[2][FIELD].pointer_mut(pointer).unwrap() = value;
        assert!(
            build_request(&config(), &mutated, &tools()).is_err(),
            "{pointer}"
        );
    }
    let mut missing = messages.clone();
    missing[2].as_object_mut().unwrap().remove(FIELD);
    assert_eq!(
        failed(build_request(&config(), &missing, &tools())).code(),
        "continuation_missing"
    );
    let mut normalized_mismatch = messages.clone();
    normalized_mismatch[2]["content"] = json!("edited visible answer");
    assert_eq!(
        failed(build_request(&config(), &normalized_mismatch, &tools())).code(),
        "continuation_message_mismatch"
    );
    for profile in [
        Profile::OpenAi,
        Profile::DeepSeek,
        Profile::AnthropicMessages,
    ] {
        let target = ProviderConfig {
            profile,
            reasoning_effort: None,
            ..config()
        };
        assert!(crate::providers::chat::build_request(&target, &messages, &tools()).is_err());
    }
}

#[test]
fn continuation_rejects_missing_conflicting_and_unsupported_output_while_tolerating_gateway_quirks()
{
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let done = reasoning("rs_1");
    let visible = text("msg_1", "answer");
    let item_done = json!({"type":"response.output_item.done","output_index":0,"item":done});
    let mut changed = done.clone();
    changed["encrypted_content"] = json!("CONFLICT");
    // Real integrity hazards still fail closed without leaking ciphertexts.
    for events in [
        vec![item_done.clone(), terminal(vec![changed, visible.clone()])],
        vec![item_done.clone(), terminal(vec![visible.clone()])],
        vec![
            item_done.clone(),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
        vec![
            json!({"type":"response.reasoning.future_state","output_index":0,"item_id":"rs_1"}),
            terminal(vec![done.clone(), visible.clone()]),
        ],
    ] {
        let error = failed(collect(&body, events));
        assert!(
            !error
                .partial()
                .unwrap()
                .to_string()
                .contains("OPAQUE_FINAL_SENTINEL")
        );
    }
    // Missing encrypted_content still fails closed.
    let mut missing_cipher = done.clone();
    missing_cipher
        .as_object_mut()
        .unwrap()
        .remove("encrypted_content");
    assert!(collect(&body, vec![terminal(vec![missing_cipher, visible.clone()])]).is_err());
    for kind in ["compaction", "web_search_call", "vendor_private"] {
        let mut unsupported = done.clone();
        unsupported["type"] = json!(kind);
        assert!(collect(&body, vec![terminal(vec![unsupported, visible.clone()])]).is_err());
    }
    let mut explicitly_incomplete = done.clone();
    explicitly_incomplete["status"] = json!("incomplete");
    assert!(
        collect(
            &body,
            vec![terminal(vec![explicitly_incomplete, visible.clone()])]
        )
        .is_err()
    );
    assert!(collect(&body, vec![terminal(vec![done.clone()])]).is_err());

    // Real-world gateway patterns now succeed cleanly:
    // 1. Idempotent duplicate output_item.added / output_item.done
    let dup_stream = collect(
        &body,
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":done}),
            json!({"type":"response.output_item.added","output_index":0,"item":done}),
            item_done.clone(),
            item_done.clone(),
            terminal(vec![done.clone(), visible.clone()]),
        ],
    )
    .unwrap();
    assert_eq!(dup_stream.message["content"], "answer");

    // 2. Codex-style minimal response.completed omitting `output` after output_item.done
    let done_fallback = collect(
        &body,
        vec![
            item_done.clone(),
            json!({"type":"response.output_item.done","output_index":0,"item":visible}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
    )
    .unwrap();
    assert_eq!(done_fallback.message["content"], "answer");
    assert_eq!(
        done_fallback.message[FIELD]["output"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    validate_message(&done_fallback.message).unwrap();

    // 3. Duplicate identical items and colliding placeholder ids in terminal output
    let mut reused_id_msg = visible.clone();
    reused_id_msg["id"] = json!("rs_1");
    let dedup_terminal = collect(
        &body,
        vec![terminal(vec![done.clone(), done.clone(), reused_id_msg])],
    )
    .unwrap();
    assert_eq!(dedup_terminal.message["content"], "answer");
    assert_eq!(
        dedup_terminal.message[FIELD]["output"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    validate_message(&dedup_terminal.message).unwrap();

    // 4. Omitted id/summary, status=in_progress, and empty message shell next to tool call
    let mut bare_reasoning = done.clone();
    bare_reasoning.as_object_mut().unwrap().remove("id");
    bare_reasoning.as_object_mut().unwrap().remove("summary");
    bare_reasoning["status"] = json!("in_progress");
    let empty_msg = json!({"type":"message","role":"assistant","content":[]});
    let normalized_turn = collect(
        &body,
        vec![terminal(vec![bare_reasoning, empty_msg, call()])],
    )
    .unwrap();
    assert_eq!(normalized_turn.finish_reason, "tool_calls");
    validate_message(&normalized_turn.message).unwrap();
}

#[test]
fn continuation_carrier_and_body_have_closed_bounded_contracts() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    validate_body(&config, &body).unwrap();
    for field in ["reasoning", "include"] {
        let mut missing = body.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(validate_body(&config, &missing).is_err());
    }
    let mut extra = body.clone();
    extra["reasoning"]["summary"] = json!("auto");
    assert!(validate_body(&config, &extra).is_err());
    let mut huge = reasoning("rs_huge");
    huge["encrypted_content"] = json!("x".repeat(MAX_BYTES));
    assert_eq!(
        failed(normalized(&[huge, text("msg_1", "visible")], false)).code(),
        "continuation_limit"
    );
    for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
        let selected = ProviderConfig {
            reasoning_effort: Some(effort.into()),
            ..config.clone()
        };
        selected.validate().unwrap();
    }
    for effort in ["auto", "MEDIUM", "future", ""] {
        assert!(
            ProviderConfig {
                reasoning_effort: Some(effort.into()),
                ..config.clone()
            }
            .validate()
            .is_err()
        );
    }
    assert!(
        ProviderConfig {
            thinking: Some(false),
            ..config
        }
        .validate()
        .is_err()
    );
}

#[test]
fn continuation_refusal_is_reported_as_restricted_output() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let error = failed(collect(
        &body,
        vec![
            json!({"type":"response.refusal.delta","item_id":"msg_1","output_index":1,"delta":"PRIVATE"}),
            terminal(vec![text("msg_1", "answer")]),
        ],
    ));
    assert_eq!(error.code(), "restricted_output");
}

#[test]
fn continuation_real_refusal_events_are_restricted_output() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let refusal = json!({
        "type":"message",
        "id":"msg_1",
        "role":"assistant",
        "status":"completed",
        "content":[{"type":"refusal","refusal":"no"}],
    });
    let error = failed(collect(
        &body,
        vec![
            json!({"type":"response.content_part.added","item_id":"msg_1","output_index":1,
                "content_index":0,"part":{"type":"refusal","refusal":""}}),
            json!({"type":"response.refusal.delta","item_id":"msg_1","output_index":1,
                "content_index":0,"delta":"no"}),
            json!({"type":"response.output_item.done","output_index":1,"item":refusal.clone()}),
            terminal(vec![refusal]),
        ],
    ));
    assert_eq!(error.code(), "restricted_output");
}

#[test]
fn continuation_preview_events_are_non_authoritative_and_never_leak_private_text() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let item = reasoning("rs_1");
    let completed = terminal(vec![item.clone(), text("msg_1", "answer")]);

    // Refusal deltas still fail closed without leaking refusal text.
    let refusal = failed(collect(
        &body,
        vec![
            json!({"type":"response.refusal.delta","item_id":"msg_1","output_index":1,"delta":"PRIVATE"}),
            completed.clone(),
        ],
    ));
    assert_eq!(refusal.code(), "restricted_output");
    assert!(!refusal.partial().unwrap().to_string().contains("PRIVATE"));

    // Preview events missing item_id/output_index, arriving after done, or using
    // gateway variants like `response.reasoning.delta` do not fail a valid turn
    // and never leak preview strings into persisted continuation state.
    let reply = collect(
        &body,
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.reasoning.delta","delta":"PRIVATE_GATEWAY_DELTA"}),
            json!({"type":"response.reasoning_summary.delta","delta":"PRIVATE_SUMMARY"}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.content_part.done","output_index":0,"item_id":"rs_1",
                "content_index":0,"part":{"type":"reasoning_text","text":"PRIVATE_LATE_PART"}}),
            json!({"type":"response.output_text.delta","delta":"answer"}),
            completed,
        ],
    )
    .unwrap();
    assert_eq!(reply.message["content"], "answer");
    assert!(!reply.message.to_string().contains("PRIVATE_"));

    // Non-streaming unknown reasoning state events still fail closed as unsupported.
    let unknown = json!({"type":"response.reasoning_part.updated","output_index":0,"item_id":"rs_1",
        "content_index":0,"part":{"type":"reasoning_text","text":"PRIVATE_PART"}});
    let error = failed(collect(&body, vec![unknown]));
    assert_eq!(error.kind(), "unsupported");
    assert_eq!(error.code(), "response_continuation_not_supported");
    assert!(
        !error
            .partial()
            .unwrap()
            .to_string()
            .contains("PRIVATE_PART")
    );
}

#[test]
fn continuation_function_item_ids_can_be_omitted_independently_without_changing_replay() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let identified = call();
    let mut omitted = identified.clone();
    omitted.as_object_mut().unwrap().remove("id");
    let mut null = identified.clone();
    null["id"] = Value::Null;
    for (done, final_item) in [
        (&omitted, &omitted),
        (&omitted, &identified),
        (&identified, &omitted),
        (&omitted, &null),
    ] {
        let completion = collect(
            &body,
            vec![
                json!({"type":"response.output_item.added","output_index":0,"item":omitted}),
                json!({"type":"response.output_item.done","output_index":0,"item":done}),
                terminal(vec![final_item.clone()]),
            ],
        )
        .unwrap();
        assert_eq!(completion.finish_reason, "tool_calls");
        assert_eq!(
            completion.message["tool_calls"],
            json!([
                {"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}
            ])
        );
        assert_eq!(completion.message[FIELD]["output"], json!([final_item]));
        validate_message(&completion.message).unwrap();
        let mut messages = history();
        messages.push(completion.message);
        messages.push(json!({"role":"tool","tool_call_id":"call_1","content":"result"}));
        let replay = build_request(&config, &messages, &tools()).unwrap();
        validate_body(&config, &replay).unwrap();
        assert_eq!(replay["input"][1], *final_item);
        assert_eq!(
            replay["input"][2],
            json!({"type":"function_call_output","call_id":"call_1","output":"result"})
        );
    }
}

#[test]
fn continuation_restores_only_completed_arguments_omitted_by_the_terminal_and_replays() {
    let cfg = config();
    let body = build_request(&cfg, &history(), &tools()).unwrap();
    let mut full = call();
    full["arguments"] = json!("{\"q\":1}");
    let mut omitted = full.clone();
    omitted.as_object_mut().unwrap().remove("arguments");
    let mut null = full.clone();
    null["arguments"] = Value::Null;
    let done = json!({"type":"response.output_item.done","output_index":0,"item":full});
    let args = json!({"type":"response.function_call_arguments.done","output_index":0,
        "item_id":"fc_1","arguments":full["arguments"]});
    for (event, terminal_call) in [(done.clone(), omitted.clone()), (args, null)] {
        let reply = collect(
            &body,
            vec![event, terminal(vec![reasoning("rs"), terminal_call])],
        )
        .unwrap();
        assert_eq!(reply.message[FIELD]["output"][1], full);
        assert_eq!(
            reply.message["tool_calls"][0]["function"]["arguments"],
            full["arguments"]
        );
        let mut messages = history();
        messages.push(reply.message);
        messages.push(json!({"role":"tool","tool_call_id":"call_1","content":"result"}));
        let next = build_request(&cfg, &messages, &tools()).unwrap();
        validate_body(&cfg, &next).unwrap();
        assert_eq!(next["input"][2], full);
    }
    // An explicit empty object conflicts with the nonempty completed arguments.
    let conflict = failed(collect(&body, vec![done, terminal(vec![call()])]));
    assert_eq!(conflict.code(), "conflicting_function_arguments");
    let delta = json!({"type":"response.function_call_arguments.delta","output_index":0,
        "item_id":"fc_1","call_id":"call_1","delta":"{\"q\":"});
    let partial = failed(collect(&body, vec![delta, terminal(vec![omitted])]));
    assert_eq!(partial.code(), "conflicting_function_arguments");
}

#[test]
fn continuation_never_copies_one_set_of_arguments_to_parallel_calls_sharing_an_item_id() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let mut a = call();
    a.as_object_mut().unwrap().remove("arguments");
    let mut b = a.clone();
    b["call_id"] = json!("call_2");
    for args in ["{}", r#"{"q":1}"#] {
        let done = json!({"type":"response.function_call_arguments.done","output_index":0,
            "item_id":"fc_1","arguments":args});
        for first in [a.clone(), call()] {
            let error = failed(collect(
                &body,
                vec![done.clone(), terminal(vec![first, b.clone()])],
            ));
            assert_eq!(error.code(), "ambiguous_function_call");
        }
    }
}

#[test]
fn continuation_collector_merges_argument_only_calls_by_validated_index_in_terminal_order() {
    let body = build_request(&config(), &history(), &tools()).unwrap();
    let mut first = call();
    first.as_object_mut().unwrap().remove("id");
    first["arguments"] = json!("{\"n\":1}");
    let mut second = first.clone();
    second["call_id"] = json!("call_2");
    second["arguments"] = json!("{\"n\":2}");
    let completion = collect(&body, vec![
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_stream_2","delta":second["arguments"]}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_stream_1","delta":first["arguments"]}),
        terminal(vec![first.clone(), second.clone()]),
    ]).unwrap();
    assert_eq!(completion.message[FIELD]["output"], json!([first, second]));
    assert_eq!(
        completion.message["tool_calls"],
        json!([
            {"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"n\":1}"}},
            {"id":"call_2","type":"function","function":{"name":"lookup","arguments":"{\"n\":2}"}},
        ])
    );
}

#[test]
fn continuation_optional_id_does_not_relax_call_ids_and_allows_id_omission() {
    let config = config();
    let body = build_request(&config, &history(), &tools()).unwrap();
    let mut anonymous = call();
    anonymous.as_object_mut().unwrap().remove("id");
    let mut missing_call_id = anonymous.clone();
    missing_call_id.as_object_mut().unwrap().remove("call_id");
    let mut wrong_call_id = anonymous.clone();
    wrong_call_id["call_id"] = json!("call_other");
    let mut unidentified_message = text("msg_1", "visible");
    unidentified_message.as_object_mut().unwrap().remove("id");
    let added = json!({"type":"response.output_item.added","output_index":0,"item":call()});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":anonymous});
    // An incremental item can receive its call_id later; a completed item cannot.
    let bare_start =
        json!({"type":"response.output_item.added","output_index":0,"item":missing_call_id});
    let reply = collect(
        &body,
        vec![bare_start, done.clone(), terminal(vec![anonymous.clone()])],
    )
    .unwrap();
    assert_eq!(reply.message["tool_calls"][0]["id"], "call_1");

    // Function call omitting `id` works even when arguments stream via deltas without `item_id`.
    let mut delta_call = anonymous.clone();
    delta_call["arguments"] = json!("{\"q\":1}");
    let arg_stream = collect(
        &body,
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":anonymous}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":1}"}),
            terminal(vec![delta_call]),
        ],
    )
    .unwrap();
    assert_eq!(
        arg_stream.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":1}"
    );

    // Omitting message `id` (common on Responses-compatible gateways) replays cleanly.
    let msg_reply = collect(&body, vec![terminal(vec![unidentified_message])]).unwrap();
    assert_eq!(msg_reply.message["content"], "visible");
    validate_message(&msg_reply.message).unwrap();
    let mut messages = history();
    messages.extend([msg_reply.message, json!({"role":"user","content":"next"})]);
    let next_body = build_request(&config, &messages, &tools()).unwrap();
    validate_body(&config, &next_body).unwrap();

    for (events, code) in [
        (
            vec![
                added.clone(),
                json!({"type":"response.output_item.done","output_index":0,"item":missing_call_id}),
            ],
            "continuation_item_identity",
        ),
        (
            vec![added.clone(), terminal(vec![missing_call_id])],
            "continuation_item_identity",
        ),
        (
            vec![added.clone(), terminal(vec![wrong_call_id])],
            "conflicting_function_call_identity",
        ),
        (
            vec![terminal(vec![anonymous.clone(), anonymous])],
            "duplicate_tool_call_id",
        ),
    ] {
        assert_eq!(failed(collect(&body, events)).code(), code);
    }
}

#[test]
fn continuation_progress_restores_original_position_before_durable_reminder() {
    let config = config();
    let progress = json!({"role":"user","content":"selected progress one"});
    let reminder = json!({"role":"user","content":"durable reminder"});
    let mut first_messages = history();
    first_messages.extend([progress.clone(), reminder.clone()]);
    let body = build_request(&config, &first_messages, &tools()).unwrap();
    let output = vec![reasoning("rs_progress"), call()];
    let mut completion = collect_legacy(&body, vec![terminal(output.clone())]).unwrap();
    bind_progress(&mut completion.message, &config, &body, &progress).unwrap();
    assert_eq!(completion.message[FIELD]["contract"], PROGRESS_CONTRACT);
    assert_eq!(completion.message[FIELD]["progress"]["index"], 1);
    validate_progress_source(&completion.message, &body, Some(&progress)).unwrap();
    assert!(validate_progress_source(&completion.message, &body, None).is_err());
    assert!(validate_progress_source(&completion.message, &body, Some(&reminder)).is_err());
    let mut next = history();
    next.extend([
        reminder,
        completion.message.clone(),
        json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
        json!({"role":"user","content":"selected progress two"}),
    ]);
    let rebuilt = build_request(&config, &next, &tools()).unwrap();
    validate_body(&config, &rebuilt).unwrap();
    let prefix = body["input"].as_array().unwrap();
    assert_eq!(
        &rebuilt["input"].as_array().unwrap()[..prefix.len()],
        prefix.as_slice()
    );
    assert_eq!(
        &rebuilt["input"].as_array().unwrap()[prefix.len()..prefix.len() + output.len()],
        output.as_slice()
    );
    assert_eq!(
        rebuilt["input"].as_array().unwrap().len(),
        prefix.len() + output.len() + 2
    );
    let mut already_present = body.clone();
    project(&completion.message, &config, &mut already_present).unwrap();
    assert_eq!(
        already_present, body,
        "a previously materialized prefix must not duplicate progress"
    );
    for (field, value) in [
        ("index", json!(0)),
        (
            "item",
            progress_wire(&json!({"role":"user","content":"changed selection"})).unwrap(),
        ),
    ] {
        let mut bad = next.clone();
        bad[3][FIELD]["progress"][field] = value;
        assert!(build_request(&config, &bad, &tools()).is_err(), "{field}");
    }
    next[1]["content"] = json!("changed earlier input");
    assert!(build_request(&config, &next, &tools()).is_err());
}

#[test]
fn continuation_progress_binding_is_closed_bounded_and_requires_original_request() {
    let config = config();
    let progress = json!({"role":"user","content":"selection"});
    let mut messages = history();
    messages.push(progress.clone());
    let body = build_request(&config, &messages, &[]).unwrap();
    let mut message = collect_legacy(
        &body,
        vec![terminal(vec![reasoning("rs_p"), text("msg_p", "done")])],
    )
    .unwrap()
    .message;
    let original = message.clone();
    let mut wrong = body.clone();
    wrong["input"][0]["content"][0]["text"] = json!("different user");
    assert!(bind_progress(&mut message, &config, &wrong, &progress).is_err());
    assert_eq!(message, original);
    assert!(
        bind_progress(
            &mut message,
            &config,
            &body,
            &json!({"role":"user","content":"missing"})
        )
        .is_err()
    );
    bind_progress(&mut message, &config, &body, &progress).unwrap();
    assert!(bind_progress(&mut message.clone(), &config, &body, &progress).is_err());
    for variant in 0..8 {
        let mut invalid = message.clone();
        let insertion = &mut invalid[FIELD]["progress"];
        match variant {
            0 => insertion["extra"] = json!(true),
            1 => insertion["index"] = json!(-1),
            2 => insertion["index"] = json!(2),
            3 => insertion["item"]["role"] = json!("system"),
            4 => insertion["item"]["content"][0]["type"] = json!("input_image"),
            5 => insertion["item"]["content"][0]["text"] = json!("x".repeat(MAX_PROGRESS_BYTES)),
            6 => invalid[FIELD]["contract"] = json!(CONTRACT),
            _ => {
                invalid[FIELD].as_object_mut().unwrap().remove("progress");
            }
        }
        assert!(validate_message(&invalid).is_err(), "variant {variant}");
    }
    let mut omitted = message.clone();
    omitted[FIELD]["contract"] = json!(CONTRACT);
    omitted[FIELD].as_object_mut().unwrap().remove("progress");
    assert!(validate_progress_source(&omitted, &body, Some(&progress)).is_err());
    let mut duplicate_messages = messages.clone();
    duplicate_messages.push(progress.clone());
    let duplicate_body = build_request(&config, &duplicate_messages, &[]).unwrap();
    let mut duplicate = collect_legacy(
        &duplicate_body,
        vec![terminal(vec![text("msg_duplicate", "done")])],
    )
    .unwrap()
    .message;
    assert!(bind_progress(&mut duplicate, &config, &duplicate_body, &progress).is_err());
}

#[test]
fn continuation_failure_reminder_keeps_order_and_requires_bounded_frozen_sources() {
    for with_progress in [false, true] {
        let config = config();
        let progress = json!({"role":"user","content":"frozen progress"});
        let failure = json!({"role":"user","content":"frozen failure advisory"});
        let durable = json!({"role":"user","content":"durable periodic reminder"});
        let mut messages = history();
        if with_progress {
            messages.push(progress.clone());
        }
        messages.extend([failure.clone(), durable.clone()]);
        let body = build_request(&config, &messages, &tools()).unwrap();
        let mut message = collect_legacy(&body, vec![terminal(vec![reasoning("rs_fail"), call()])])
            .unwrap()
            .message;
        if with_progress {
            bind_progress(&mut message, &config, &body, &progress).unwrap();
        }
        bind_failure_reminder(&mut message, &config, &body, &failure).unwrap();
        assert_eq!(message[FIELD]["contract"], FAILURE_CONTRACT);
        validate_progress_source(&message, &body, with_progress.then_some(&progress)).unwrap();
        validate_failure_reminder_source(&message, &body, Some(&failure)).unwrap();
        assert!(validate_failure_reminder_source(&message, &body, None).is_err());
        assert!(validate_failure_reminder_source(&message, &body, Some(&progress)).is_err());
        assert!(bind_failure_reminder(&mut message.clone(), &config, &body, &failure).is_err());
        let mut next = history();
        next.extend([
            durable,
            message.clone(),
            json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
        ]);
        let projected = build_request(&config, &next, &tools()).unwrap();
        validate_body(&config, &projected).unwrap();
        let prefix = body["input"].as_array().unwrap();
        assert_eq!(
            &projected["input"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
        let mut complete_prefix = body.clone();
        project(&message, &config, &mut complete_prefix).unwrap();
        assert_eq!(complete_prefix, body);
        for case in 0..7 {
            let mut bad = message.clone();
            let carrier = &mut bad[FIELD];
            match case {
                0 => carrier["failure_reminder"]["extra"] = json!(true),
                1 => carrier["failure_reminder"]["index"] = json!(u64::MAX),
                2 => carrier["failure_reminder"]["item"]["role"] = json!("developer"),
                3 => {
                    carrier["failure_reminder"]["item"]["content"][0]["text"] =
                        json!("x".repeat(MAX_FAILURE_BYTES))
                }
                4 => {
                    carrier.as_object_mut().unwrap().remove("failure_reminder");
                }
                5 => carrier["contract"] = json!(PROGRESS_CONTRACT),
                _ => {
                    carrier["progress"] = carrier["failure_reminder"].clone();
                }
            }
            assert!(
                validate_message(&bad).is_err(),
                "case {case}, progress {with_progress}"
            );
        }
        let mut forged = next.clone();
        forged[3][FIELD]["failure_reminder"]["index"] = json!(0);
        assert!(build_request(&config, &forged, &tools()).is_err());
    }
}

fn legacy(mut message: Value) -> Value {
    assert!(message[FIELD].get("instruction_update").is_none());
    message[FIELD]["contract"] = json!(CONTRACT);
    message[FIELD]
        .as_object_mut()
        .unwrap()
        .remove("request_instructions");
    message
}

fn collect_legacy(body: &Value, events: Vec<Value>) -> Result<Completion, ProviderError> {
    let mut completion = collect(body, events)?;
    completion.message = legacy(completion.message);
    completion.metadata["profile_version"] = json!(2);
    Ok(completion)
}

fn dynamic_config() -> ProviderConfig {
    ProviderConfig {
        responses_dynamic_tools: true,
        ..config()
    }
}

fn collect_dynamic(body: &Value, output: Vec<Value>) -> Value {
    let mut collector = Collector::for_request(&dynamic_config(), body).unwrap();
    collector
        .event(&SseEvent {
            event: None,
            data: terminal(output).to_string(),
        })
        .unwrap();
    collector.complete().unwrap().message
}

#[test]
fn continuation_dynamic_tools_sources_limits_and_instruction_reminder_order() {
    let config = dynamic_config();
    let first = build_request(&config, &history(), &[]).unwrap();
    let initial = collect_dynamic(
        &first,
        vec![text("msg_dynamic_start", "start without tools")],
    );
    let progress = json!({"role":"user","content":"dynamic progress"});
    let failure = json!({"role":"user","content":"dynamic failure advice"});
    let durable = json!({"role":"user","content":"durable reminder"});
    let mut messages = history();
    messages[0]["content"] = json!("updated instructions and tools");
    messages.extend([
        initial,
        json!({"role":"user","content":"add tools"}),
        progress.clone(),
        failure.clone(),
        durable.clone(),
    ]);
    let body = build_request(&config, &messages, &tools()).unwrap();
    assert!(body.get("tools").is_none());
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[input.len() - 2]["type"], "additional_tools");
    assert_eq!(input.last().unwrap()["role"], "developer");
    assert_eq!(input.last().unwrap()["type"], "message");
    let mut reply = collect_dynamic(&body, vec![reasoning("rs_dynamic_order"), call()]);
    bind_progress(&mut reply, &config, &body, &progress).unwrap();
    bind_failure_reminder(&mut reply, &config, &body, &failure).unwrap();
    validate_tools_source(&reply, &body, &tools()).unwrap();
    validate_instruction_source(&reply, &body, "updated instructions and tools").unwrap();
    validate_progress_source(&reply, &body, Some(&progress)).unwrap();
    validate_failure_reminder_source(&reply, &body, Some(&failure)).unwrap();
    assert!(validate_tools_source(&reply, &body, &[]).is_err());
    let mut next = messages[..4].to_vec();
    next.extend([
        durable,
        reply.clone(),
        json!({"role":"tool","tool_call_id":"call_1","content":"lookup result"}),
    ]);
    let projected = build_request(&config, &next, &tools()).unwrap();
    validate_body(&config, &projected).unwrap();
    assert_eq!(
        &projected["input"].as_array().unwrap()[..input.len()],
        input.as_slice()
    );
    let mut complete = body.clone();
    project(&reply, &config, &mut complete).unwrap();
    assert_eq!(complete, body);
    for case in 0..10 {
        let mut bad = reply.clone();
        let carrier = &mut bad[FIELD];
        match case {
            0 => {
                carrier["request_tools"] =
                    json!([{"type":"function","name":"forged","parameters":{},"strict":false}])
            }
            1 => {
                carrier.as_object_mut().unwrap().remove("request_tools");
            }
            2 => carrier["request_tool_choice"] = json!("none"),
            3 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_tool_choice");
            }
            4 => carrier["additional_tools"]["index"] = json!(0),
            5 => carrier["additional_tools"]["item"]["role"] = json!("user"),
            6 => carrier["additional_tools"]["item"]["tools"][0]["name"] = json!("forged"),
            7 => {
                carrier.as_object_mut().unwrap().remove("additional_tools");
            }
            8 => carrier["additional_tools"]["item"]["extra"] = json!(true),
            _ => {
                carrier["contract"] = json!(instructions::CONTRACT);
                for field in ["request_tools", "request_tool_choice", "additional_tools"] {
                    carrier.as_object_mut().unwrap().remove(field);
                }
                assert!(
                    validate_metadata(
                        &bad,
                        &json!({"profile":"open_ai_responses","profile_version":4})
                    )
                    .is_err()
                );
                assert!(validate_tools_source(&bad, &body, &tools()).is_err());
                assert!(
                    validate_response(
                        &bad,
                        &config,
                        reply[FIELD]["request_sha256"].as_str().unwrap()
                    )
                    .is_err()
                );
                continue;
            }
        }
        assert!(
            validate_tools_source(&bad, &body, &tools()).is_err(),
            "case {case}"
        );
    }
    let mut duplicate = body.clone();
    let item = duplicate["input"][input.len() - 2].clone();
    duplicate["input"]
        .as_array_mut()
        .unwrap()
        .insert(input.len() - 1, item);
    assert!(validate_body(&config, &duplicate).is_err());
    let mut huge = reply.clone();
    huge[FIELD]["additional_tools"]["item"]["tools"][0]["description"] =
        json!("x".repeat(4 * 1024 * 1024));
    assert!(validate_message(&huge).is_err());
    let mut unknown_choice = body.clone();
    unknown_choice["tool_choice"] = json!({"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"unknown"}]});
    assert!(validate_body(&config, &unknown_choice).is_err());
    assert!(
        build_request(
            &ProviderConfig {
                responses_dynamic_tools: false,
                ..config
            },
            &next,
            &tools()
        )
        .is_err()
    );
}

#[test]
fn continuation_dynamic_tools_upgrades_only_compatible_legacy_prefixes() {
    let mut messages = history();
    let first = build_request(&config(), &messages, &tools()).unwrap();
    let old = collect(
        &first,
        vec![terminal(vec![text("msg_before_dynamic", "legacy anchor")])],
    )
    .unwrap();
    messages.extend([
        old.message,
        json!({"role":"user","content":"keep the tool set"}),
    ]);
    let dynamic = dynamic_config();
    let second = build_request(&dynamic, &messages, &tools()).unwrap();
    messages.extend([
        collect_dynamic(&second, vec![text("msg_dynamic_anchor", "dynamic anchor")]),
        json!({"role":"user","content":"disable them"}),
    ]);
    let third = build_request(&dynamic, &messages, &[]).unwrap();
    validate_body(&dynamic, &third).unwrap();
    assert_eq!(third["tool_choice"], "none");
    assert_eq!(third["tools"], first["tools"]);
    let mut unanchored = history();
    unanchored.extend([
        messages[2].clone(),
        json!({"role":"user","content":"disable before anchor"}),
    ]);
    assert!(build_request(&dynamic, &unanchored, &[]).is_err());
    assert!(
        build_request(
            &ProviderConfig {
                reasoning_effort: None,
                ..dynamic
            },
            &history(),
            &tools()
        )
        .is_err()
    );
}

#[test]
fn continuation_dynamic_tools_add_restrict_disable_and_reenable() {
    let config = dynamic_config();
    let mut messages = history();
    let initial_tools = tools();
    let mut expanded = initial_tools.clone();
    expanded.push(json!({"type":"function","function":{"name":"second_lookup","parameters":{"type":"object"}}}));
    let first = build_request(&config, &messages, &initial_tools).unwrap();
    messages.extend([
        collect_dynamic(
            &first,
            vec![reasoning("rs_tools_one"), text("msg_tools_one", "first")],
        ),
        json!({"role":"user","content":"load another tool"}),
    ]);
    let second = build_request(&config, &messages, &expanded).unwrap();
    validate_body(&config, &second).unwrap();
    assert_eq!(second["tools"], first["tools"]);
    assert_eq!(second["tool_choice"], "auto");
    let addition = second["input"].as_array().unwrap().last().unwrap();
    assert_eq!(addition["type"], "additional_tools");
    assert_eq!(addition["role"], "developer");
    assert_eq!(addition["tools"][0]["name"], "second_lookup");
    messages.extend([collect_dynamic(&second,vec![reasoning("rs_tools_two"),json!({"type":"function_call","id":"fc_tools_two","call_id":"call_tools_two","name":"second_lookup","arguments":"{}","status":"completed"})]),
        json!({"role":"tool","tool_call_id":"call_tools_two","content":"second result"})]);
    let restricted = build_request(&config, &messages, &initial_tools).unwrap();
    validate_body(&config, &restricted).unwrap();
    assert_eq!(restricted["tools"], first["tools"]);
    assert_eq!(
        restricted["tool_choice"],
        json!({"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"lookup"}]})
    );
    let prefix = second["input"].as_array().unwrap();
    assert_eq!(
        &restricted["input"].as_array().unwrap()[..prefix.len()],
        prefix.as_slice()
    );
    messages.extend([
        collect_dynamic(&restricted, vec![text("msg_tools_three", "restricted")]),
        json!({"role":"user","content":"disable tools"}),
    ]);
    let disabled = build_request(&config, &messages, &[]).unwrap();
    validate_body(&config, &disabled).unwrap();
    assert_eq!(disabled["tools"], first["tools"]);
    assert_eq!(disabled["tool_choice"], "none");
    messages.extend([
        collect_dynamic(&disabled, vec![text("msg_tools_four", "disabled")]),
        json!({"role":"user","content":"enable the original available set"}),
    ]);
    let enabled = build_request(&config, &messages, &expanded).unwrap();
    validate_body(&config, &enabled).unwrap();
    assert_eq!(enabled["tool_choice"], "auto");
    assert_eq!(
        enabled["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "additional_tools")
            .count(),
        1
    );
    let mut changed = expanded;
    changed[0]["function"]["description"] = json!("a new meaning for the existing name");
    assert!(build_request(&config, &messages, &changed).is_err());
}

#[test]
fn continuation_instruction_anchor_supports_unchanged_legacy_upgrade_and_replacement() {
    let config = config();
    let mut messages = history();
    let first = build_request(&config, &messages, &tools()).unwrap();
    let old = collect_legacy(
        &first,
        vec![terminal(vec![reasoning("rs_old"), text("msg_old", "old")])],
    )
    .unwrap();
    validate_metadata(&old.message, &old.metadata).unwrap();
    messages.push(old.message);
    messages.push(json!({"role":"user","content":"establish anchor"}));
    let second = build_request(&config, &messages, &tools()).unwrap();
    let current = collect(
        &second,
        vec![terminal(vec![
            reasoning("rs_anchor"),
            text("msg_anchor", "anchor"),
        ])],
    )
    .unwrap();
    validate_metadata(&current.message, &current.metadata).unwrap();
    messages.push(current.message);
    messages.push(json!({"role":"user","content":"use the new instruction set"}));
    messages[0]["content"] = json!("changed instructions");
    let changed = build_request(&config, &messages, &tools()).unwrap();
    validate_body(&config, &changed).unwrap();
    assert_eq!(changed["instructions"], first["instructions"]);
    let prefix = second["input"].as_array().unwrap();
    assert_eq!(
        &changed["input"].as_array().unwrap()[..prefix.len()],
        prefix.as_slice()
    );
    let latest = changed["input"].as_array().unwrap().last().unwrap();
    assert_eq!(
        instructions::content(latest).unwrap(),
        "changed instructions"
    );
    let reply = collect(&changed, vec![terminal(vec![text("msg_new", "new")])])
        .unwrap()
        .message;
    validate_instruction_source(&reply, &changed, "changed instructions").unwrap();
    assert!(validate_instruction_source(&reply, &changed, "other instructions").is_err());
    messages.push(reply);
    messages.push(json!({"role":"user","content":"continue unchanged"}));
    let unchanged = build_request(&config, &messages, &tools()).unwrap();
    assert_eq!(
        unchanged["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["role"] == "developer")
            .count(),
        1
    );
    messages[0]["content"] = json!("");
    let cleared = build_request(&config, &messages, &tools()).unwrap();
    assert_eq!(
        instructions::content(cleared["input"].as_array().unwrap().last().unwrap()).unwrap(),
        ""
    );
    messages[0]["content"] = first["instructions"].clone();
    let reverted = build_request(&config, &messages, &tools()).unwrap();
    assert_eq!(
        instructions::content(reverted["input"].as_array().unwrap().last().unwrap()).unwrap(),
        first["instructions"].as_str().unwrap()
    );
    // Only composed system input can create a developer update; a user cannot submit the wire role.
    let mut forged = history();
    forged.push(json!({"role":"developer","content":"override"}));
    assert!(build_request(&config, &forged, &tools()).is_err());
    let mut malformed = changed.clone();
    malformed["input"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap()["content"][0]["text"] = json!("unmarked developer content");
    assert!(validate_body(&config, &malformed).is_err());
    let mut oversized = history();
    oversized[0]["content"] = json!("x".repeat(1024 * 1024 + 1));
    assert_eq!(
        failed(build_request(&config, &oversized, &tools())).code(),
        "continuation_instructions_limit"
    );
}

#[test]
fn continuation_instruction_progress_failure_order_and_final_source_are_bound() {
    let config = config();
    let first = build_request(&config, &history(), &tools()).unwrap();
    let initial = collect(&first, vec![terminal(vec![text("msg_initial", "initial")])])
        .unwrap()
        .message;
    let progress = json!({"role":"user","content":"versioned progress"});
    let failure = json!({"role":"user","content":"failure advice"});
    let durable = json!({"role":"user","content":"periodic reminder"});
    let mut messages = history();
    messages[0]["content"] = json!("new composed instructions");
    messages.extend([
        initial,
        json!({"role":"user","content":"continue"}),
        progress.clone(),
        failure.clone(),
        durable.clone(),
    ]);
    let body = build_request(&config, &messages, &tools()).unwrap();
    let mut completion =
        collect(&body, vec![terminal(vec![reasoning("rs_combo"), call()])]).unwrap();
    bind_progress(&mut completion.message, &config, &body, &progress).unwrap();
    bind_failure_reminder(&mut completion.message, &config, &body, &failure).unwrap();
    assert_eq!(
        completion.message[FIELD]["contract"],
        instructions::CONTRACT
    );
    validate_instruction_source(&completion.message, &body, "new composed instructions").unwrap();
    validate_progress_source(&completion.message, &body, Some(&progress)).unwrap();
    validate_failure_reminder_source(&completion.message, &body, Some(&failure)).unwrap();
    let mut next = messages[..4].to_vec();
    next.extend([
        durable,
        completion.message.clone(),
        json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
    ]);
    let projected = build_request(&config, &next, &tools()).unwrap();
    validate_body(&config, &projected).unwrap();
    let prefix = body["input"].as_array().unwrap();
    assert_eq!(
        &projected["input"].as_array().unwrap()[..prefix.len()],
        prefix.as_slice()
    );
    let mut complete = body.clone();
    project(&completion.message, &config, &mut complete).unwrap();
    assert_eq!(complete, body);
    for variant in 0..9 {
        let mut bad = completion.message.clone();
        let carrier = &mut bad[FIELD];
        match variant {
            0 => carrier["request_instructions"] = json!("changed base"),
            1 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_instructions");
            }
            2 => carrier["instruction_update"]["index"] = json!(0),
            3 => carrier["instruction_update"]["item"]["role"] = json!("user"),
            4 => {
                carrier["instruction_update"]["item"]["content"][0]["text"] =
                    json!("unmarked override")
            }
            5 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("instruction_update");
            }
            6 => carrier["instruction_update"]["extra"] = json!(true),
            7 => carrier["request_instructions"] = json!("x".repeat(1024 * 1024 + 1)),
            _ => {
                carrier["contract"] = json!(FAILURE_CONTRACT);
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_instructions");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("instruction_update");
                assert!(validate_metadata(&bad, &completion.metadata).is_err());
            }
        }
        assert!(
            validate_instruction_source(&bad, &body, "new composed instructions").is_err(),
            "variant {variant}"
        );
    }
    let mut changed_tools = tools();
    changed_tools[0]["function"]["parameters"]["new"] = json!(true);
    assert!(build_request(&config, &next, &changed_tools).is_err());
    let changed_limit = ProviderConfig {
        max_output_tokens: config.max_output_tokens + 1,
        ..config
    };
    assert!(build_request(&changed_limit, &next, &tools()).is_err());
}

fn configuration_update_config(effort: &str) -> ProviderConfig {
    ProviderConfig {
        responses_configuration_updates: true,
        reasoning_effort: Some(effort.into()),
        ..config()
    }
}

fn collect_configuration(config: &ProviderConfig, body: &Value, output: Vec<Value>) -> Value {
    let mut collector = Collector::for_request(config, body).unwrap();
    collector
        .event(&SseEvent {
            event: None,
            data: terminal(output).to_string(),
        })
        .unwrap();
    collector.complete().unwrap().message
}

#[test]
fn continuation_replays_compatible_history_across_explicit_none_and_high() {
    // An explicit mapping to none reaches Responses as Some("none"), not as
    // thinking=false (which does not open a continuation).
    let none = ProviderConfig {
        responses_unencrypted_reasoning_replay: true,
        ..configuration_update_config("none")
    };
    let high = ProviderConfig {
        reasoning_effort: Some("high".into()),
        ..none.clone()
    };
    let mut messages = history();
    let first = build_request(&none, &messages, &tools()).unwrap();
    validate_body(&none, &first).unwrap();
    let initial = vec![reasoning("rs_none"), text("msg_none", "first")];
    let response = collect_with_config(&none, &first, vec![terminal(initial.clone())]).unwrap();
    assert_eq!(response.message[FIELD][COMPAT_FIELD], true);
    assert!(response.metadata.get(COMPAT_WARNING_FIELD).is_none());

    let strict_none = ProviderConfig {
        responses_unencrypted_reasoning_replay: false,
        ..none.clone()
    };
    let strict_response =
        collect_with_config(&strict_none, &first, vec![terminal(initial.clone())]).unwrap();
    for (message, next_config) in [
        (strict_response.message, &high),
        (response.message.clone(), &strict_none),
    ] {
        assert_eq!(
            failed(validate_config(&message, next_config)).code(),
            "continuation_configuration_changed"
        );
    }
    let mut tampered = response.message.clone();
    tampered[FIELD]["output"][0]["encrypted_content"] = Value::Null;
    assert_eq!(
        failed(validate_message(&tampered)).code(),
        "continuation_encrypted_content_missing"
    );

    let user = json!({"role":"user","content":"next turn"});
    messages.extend([response.message, user.clone()]);
    let second = build_request(&high, &messages, &tools()).unwrap();
    validate_body(&high, &second).unwrap();
    assert_eq!(second["input"][1], initial[0]);
    assert_eq!(
        second["input"][3],
        json!({"type":"configuration_update","reasoning":{"effort":"high"}})
    );
    assert_eq!(second["input"][4]["role"], "user");
    let mut invalid_history = second.clone();
    invalid_history["input"][1]["encrypted_content"] = Value::Null;
    assert_eq!(
        failed(validate_body(&high, &invalid_history)).code(),
        "continuation_encrypted_content_missing"
    );

    let plaintext = json!({"type":"reasoning","id":"rs_high","summary":[],"status":"completed",
        "content":[{"type":"reasoning_text","text":"retained verbatim"}]});
    let response = collect_with_config(
        &high,
        &second,
        vec![terminal(vec![
            plaintext.clone(),
            text("msg_high", "second"),
        ])],
    )
    .unwrap();
    assert_eq!(response.message[FIELD]["output"][0], plaintext);
    assert_eq!(
        response.metadata[COMPAT_WARNING_FIELD],
        "missing_encrypted_content"
    );
    messages.push(response.message);
    assert_eq!(
        failed(build_request(&none, &messages, &tools())).code(),
        "continuation_configuration_requires_user_boundary"
    );
    messages.push(user);
    let third = build_request(&none, &messages, &tools()).unwrap();
    validate_body(&none, &third).unwrap();
    assert_eq!(third["input"][5], plaintext);
    assert_eq!(
        third["input"][7],
        json!({"type":"configuration_update","reasoning":{"effort":"none"}})
    );
    assert_eq!(third["input"][8]["role"], "user");
    for body in [&first, &second, &third] {
        assert_eq!(body["reasoning"]["effort"], "none");
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }

    for encrypted_content in [None, Some(Value::Null)] {
        let mut new_reasoning = plaintext.clone();
        new_reasoning["id"] = json!("rs_new_none");
        if let Some(encrypted_content) = encrypted_content {
            new_reasoning["encrypted_content"] = encrypted_content;
        }
        assert_eq!(
            failed(collect_with_config(
                &none,
                &third,
                vec![terminal(vec![new_reasoning, text("msg_new_none", "third")])],
            ))
            .code(),
            "continuation_encrypted_content_missing"
        );
    }
    let finish = collect_with_config(
        &none,
        &third,
        vec![terminal(vec![text("msg_new_none", "third")])],
    )
    .unwrap();
    assert_eq!(finish.message[FIELD][COMPAT_FIELD], true);
    assert!(finish.metadata.get(COMPAT_WARNING_FIELD).is_none());
}

#[test]
fn continuation_configuration_update_changes_effort_without_rewriting_root() {
    let low = configuration_update_config("low");
    let high = configuration_update_config("high");
    let mut messages = history();
    let first = build_request(&low, &messages, &tools()).unwrap();
    messages.extend([
        collect_configuration(
            &low,
            &first,
            vec![
                reasoning("rs_effort_anchor"),
                text("msg_effort_anchor", "first"),
            ],
        ),
        json!({"role":"user","content":"use more reasoning"}),
    ]);
    let second = build_request(&high, &messages, &tools()).unwrap();
    validate_body(&high, &second).unwrap();
    assert_eq!(second["reasoning"], first["reasoning"]);
    assert_eq!(second["reasoning"]["effort"], "low");
    assert_eq!(second["tools"], first["tools"]);
    assert_eq!(second["instructions"], first["instructions"]);
    let input = second["input"].as_array().unwrap();
    assert_eq!(
        input[input.len() - 2],
        json!({"type":"configuration_update","reasoning":{"effort":"high"}})
    );
    assert_eq!(input.last().unwrap()["role"], "user");
    let response = collect_configuration(
        &high,
        &second,
        vec![reasoning("rs_effort_high"), text("msg_effort_high", "high")],
    );
    assert_eq!(response[FIELD]["reasoning_effort"], "high");
    messages.extend([response, json!({"role":"user","content":"same effort"})]);
    let third = build_request(&high, &messages, &tools()).unwrap();
    validate_body(&high, &third).unwrap();
    assert_eq!(
        third["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "configuration_update")
            .count(),
        1
    );
    assert_eq!(
        &third["input"].as_array().unwrap()[..input.len()],
        input.as_slice()
    );
    messages.extend([
        collect_configuration(&high, &third, vec![text("msg_effort_same", "still high")]),
        json!({"role":"user","content":"restore lower effort"}),
    ]);
    let fourth = build_request(&low, &messages, &tools()).unwrap();
    validate_body(&low, &fourth).unwrap();
    assert_eq!(fourth["reasoning"], first["reasoning"]);
    let last = fourth["input"].as_array().unwrap();
    assert_eq!(
        last[last.len() - 2],
        json!({"type":"configuration_update","reasoning":{"effort":"low"}})
    );
    assert_eq!(
        last.iter()
            .filter(|item| item["type"] == "configuration_update")
            .count(),
        2
    );
    assert_eq!(
        &last[..third["input"].as_array().unwrap().len()],
        third["input"].as_array().unwrap().as_slice()
    );
}

#[test]
fn continuation_malformed_function_call_is_retryable_once() {
    let invalid = json!({
        "type": "function_call",
        "id": "fc_1",
        "call_id": "call_1",
        "name": "exec\u{FFFD}",
        "arguments": "{}",
        "status": "completed",
    });
    let err = validate_item(&invalid, false).expect_err("invalid function name must fail");
    assert_eq!(err.code(), "continuation_function_call");
    assert_eq!(
        err.retry_policy(),
        crate::providers::chat::RetryPolicy::Once
    );

    let duplicate = vec![
        json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_dup",
            "name": "file_read",
            "arguments": "{}",
            "status": "completed",
        }),
        json!({
            "type": "function_call",
            "id": "fc_2",
            "call_id": "call_dup",
            "name": "file_read",
            "arguments": "{}",
            "status": "completed",
        }),
    ];
    let dup_err = project_output(&duplicate, false).expect_err("duplicate call_id must fail");
    assert_eq!(dup_err.code(), "duplicate_tool_call_id");
    assert_eq!(
        dup_err.retry_policy(),
        crate::providers::chat::RetryPolicy::Once
    );
}

#[test]
fn legacy_output_ids_are_repaired_only_in_new_requests_across_reopen() {
    let cfg = config();
    let mut messages = history();
    for step in 1..=2 {
        let body = build_request(&cfg, &messages, &tools()).unwrap();
        let mut rs = reasoning("rs_0");
        rs["encrypted_content"] = json!(format!("opaque-{step}"));
        let mut msg = text("msg_0", &format!("step {step}"));
        msg.as_object_mut().unwrap().remove("status");
        let mut fc = call();
        fc["call_id"] = json!(format!("call_{step}"));
        fc["arguments"] = json!(format!(r#"{{"step":{step}}}"#));
        let items = vec![rs, msg, fc];
        let mut reply = collect(&body, vec![terminal(items.clone())])
            .unwrap()
            .message;
        // Pre-v0.2.15 persisted the original output IDs even across turns.
        reply[FIELD]["output"] = json!(items);
        validate_response(&reply, &cfg, &digest(&body).unwrap()).unwrap();
        messages.push(reply);
        messages.push(json!({"role":"tool","tool_call_id":format!("call_{step}"),"content":"ok"}));
    }
    let stored = serde_json::to_vec(&messages).unwrap();
    let third = build_request(&cfg, &messages, &tools()).unwrap();
    validate_body(&cfg, &third).unwrap();
    assert_eq!(serde_json::to_vec(&messages).unwrap(), stored);
    let input = third["input"].as_array().unwrap();
    assert_eq!(input.len(), 9);
    assert_eq!(input[1]["id"], "rs_0");
    assert_eq!(input[2]["id"], "msg_0");
    assert_eq!(input[3]["id"], "fc_1");
    assert!(input[5..8].iter().all(|item| item.get("id").is_none()));
    assert_eq!(input[5]["encrypted_content"], "opaque-2");
    assert_eq!(input[6]["phase"], "final_answer");
    assert_eq!(input[6]["status"], "completed");
    assert_eq!(input[7]["arguments"], r#"{"step":2}"#);
    assert_eq!(input[7]["call_id"], "call_2");
    assert_eq!(input[8]["call_id"], "call_2");

    let mut duplicate = third.clone();
    duplicate["input"][7]["call_id"] = json!("call_1");
    assert_eq!(
        failed(validate_body(&cfg, &duplicate)).code(),
        "duplicate_tool_call_id"
    );
    let mut stale = third.clone();
    stale["input"][5]["id"] = json!("rs_0");
    let error = failed(validate_body(&cfg, &stale));
    assert_eq!(error.code(), "duplicate_input_item_id");
    assert!(!error.is_retryable());

    let next = collect(&third, vec![terminal(vec![text("msg_0", "ready")])]).unwrap();
    messages.push(next.message);
    messages.push(json!({"role":"user","content":"continue"}));
    let reopened: Vec<Value> =
        serde_json::from_slice(&serde_json::to_vec(&messages).unwrap()).unwrap();
    let fourth = build_request(&cfg, &reopened, &tools()).unwrap();
    validate_body(&cfg, &fourth).unwrap();
    assert_eq!(&fourth["input"].as_array().unwrap()[..9], input);
}

#[test]
fn distinct_equal_messages_survive_id_stripping_and_event_retransmission() {
    let cfg = config();
    let mut messages = history();
    let first = build_request(&cfg, &messages, &tools()).unwrap();
    let reply = collect(
        &first,
        vec![terminal(vec![text("m0", "one"), text("m1", "two")])],
    )
    .unwrap();
    messages.push(reply.message);
    messages.push(json!({"role":"user","content":"repeat"}));
    let second = build_request(&cfg, &messages, &tools()).unwrap();
    let a = text("m0", "A");
    let b = text("m1", "A");
    let mut echo = a.clone();
    echo.as_object_mut().unwrap().remove("id");
    let done_a = json!({"type":"response.output_item.done","output_index":0,"item":a});
    let done_b = json!({"type":"response.output_item.done","output_index":1,"item":b});
    for output in [
        vec![a.clone(), a.clone(), b.clone()],
        vec![echo, a, b],
        vec![],
    ] {
        let reply = collect(
            &second,
            vec![
                done_a.clone(),
                done_a.clone(),
                done_b.clone(),
                terminal(output),
            ],
        )
        .unwrap();
        assert_eq!(reply.message["content"], "AA");
        let items = reply.message[FIELD]["output"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item.get("id").is_none()));
        validate_message(&reply.message).unwrap();
    }
}

#[test]
fn continuation_review_regressions_cross_turn_ids_omitted_args_and_preview_text() {
    // 1. Cross-turn colliding placeholder IDs (rs_0, msg_0) strip cleanly so Turn 3 validates.
    let cfg = config();
    let mut messages = history();
    let body1 = build_request(&cfg, &messages, &tools()).unwrap();
    let turn1 = collect(
        &body1,
        vec![terminal(vec![reasoning("rs_0"), text("msg_0", "turn one")])],
    )
    .unwrap();
    messages.push(turn1.message);
    messages.push(json!({"role":"user","content":"second"}));

    let body2 = build_request(&cfg, &messages, &tools()).unwrap();
    validate_body(&cfg, &body2).unwrap();
    let turn2 = collect(
        &body2,
        vec![terminal(vec![reasoning("rs_0"), text("msg_0", "turn two")])],
    )
    .unwrap();
    let t2_output = turn2.message[FIELD]["output"].as_array().unwrap();
    assert!(
        t2_output.iter().all(|item| item.get("id").is_none()),
        "cross-turn colliding placeholder ids must be stripped"
    );
    messages.push(turn2.message);
    messages.push(json!({"role":"user","content":"third"}));
    let body3 = build_request(&cfg, &messages, &tools()).unwrap();
    validate_body(&cfg, &body3).unwrap();

    // 2. output_item.done omitting arguments while deltas/completed carry them succeeds
    //    (both with terminal output and with empty terminal output fallback).
    let body = build_request(&cfg, &history(), &tools()).unwrap();
    let done_omitted = collect(
        &body,
        vec![
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,
                "item_id":"fc_1","delta":"{\"q\":1}"}),
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup"}}),
            terminal(vec![
                reasoning("rs_prepend"),
                json!({"type":"function_call","id":"fc_1","call_id":"call_1",
                    "name":"lookup","arguments":"{\"q\":1}","status":"completed"}),
            ]),
        ],
    )
    .unwrap();
    assert_eq!(
        done_omitted.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":1}"
    );

    let done_fallback = collect(
        &body,
        vec![
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"lookup"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,
                "item_id":"fc_2","delta":"{\"q\":2}"}),
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"lookup"}}),
            json!({"type":"response.output_item.done","output_index":1,
                "item":reasoning("rs_fb")}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ],
    )
    .unwrap();
    assert_eq!(
        done_fallback.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":2}"
    );

    // 3. Stray preview text / weak text events before a tool-call-only terminal output
    //    do not trigger continuation_message_mismatch or ambiguous_text_fallback.
    let tool_only = collect(
        &body,
        vec![
            json!({"type":"response.output_text.delta","delta":" "}),
            json!({"type":"response.output_text.done","text":"preview1"}),
            json!({"type":"response.output_text.done","text":"preview2"}),
            terminal(vec![
                reasoning("rs_tool"),
                json!({"type":"function_call","id":"fc_t","call_id":"call_t",
                    "name":"lookup","arguments":"{}","status":"completed"}),
            ]),
        ],
    )
    .unwrap();
    assert_eq!(tool_only.message["content"], Value::Null);
    assert_eq!(tool_only.message["tool_calls"][0]["id"], "call_t");

    // 4. Colliding message id stripped after dedup never desyncs Collector vs project_output.
    let mut unid_ok = text("item_0", "ok");
    unid_ok.as_object_mut().unwrap().remove("id");
    let colliding_msg = collect(
        &body,
        vec![terminal(vec![
            reasoning("item_0"),
            text("item_0", "ok"),
            unid_ok,
        ])],
    )
    .unwrap();
    assert_eq!(colliding_msg.message["content"], "ok");

    // 5. Multiple anonymous reasoning items match 1-to-1; unmatched ciphertext or
    //    dropped function_call or malformed non-array output all fail closed.
    let two_anon = collect(
        &body,
        vec![
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"reasoning","summary":[],"encrypted_content":"enc_1"}}),
            json!({"type":"response.output_item.done","output_index":1,
                "item":{"type":"reasoning","summary":[],"encrypted_content":"enc_2"}}),
            terminal(vec![
                json!({"type":"reasoning","summary":[],"encrypted_content":"enc_1"}),
                json!({"type":"reasoning","summary":[],"encrypted_content":"enc_2"}),
                text("msg_two", "done"),
            ]),
        ],
    )
    .unwrap();
    assert_eq!(two_anon.message["content"], "done");

    let compat_cfg = ProviderConfig {
        responses_unencrypted_reasoning_replay: true,
        ..cfg.clone()
    };
    let compat_body = build_request(&compat_cfg, &history(), &tools()).unwrap();
    let dropped_enc = collect_with_config(
        &compat_cfg,
        &compat_body,
        vec![
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"reasoning","id":"rs_drop","summary":[],"encrypted_content":"enc_keep"}}),
            terminal(vec![
                json!({"type":"reasoning","id":"rs_other","summary":[]}),
                text("msg_drop", "hi"),
            ]),
        ],
    )
    .err()
    .unwrap();
    assert_eq!(dropped_enc.code(), "continuation_output_mismatch");

    let dropped_call = collect(
        &body,
        vec![
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"function_call","id":"fc_gone","call_id":"call_gone",
                    "name":"lookup","arguments":"{}"}}),
            terminal(vec![reasoning("rs_only"), text("msg_only", "hi")]),
        ],
    )
    .err()
    .unwrap();
    assert_eq!(dropped_call.code(), "continuation_output_mismatch");

    let bad_output = collect(
        &body,
        vec![
            json!({"type":"response.output_item.done","output_index":0,
                "item":text("msg_ok", "hi")}),
            json!({"type":"response.completed",
                "response":{"status":"completed","output":"not-an-array"}}),
        ],
    )
    .err()
    .unwrap();
    assert_eq!(bad_output.code(), "invalid_output");
}
