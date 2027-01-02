use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn session_history_transport_admission_denies_before_connect_for_all_profiles() {
    for profile in [
        Profile::OpenAi,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = ChatClient::new(
            ProviderConfig {
                profile,
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                ..Default::default()
            },
            "fixture-key".into(),
        )
        .unwrap();
        let body = client
            .build_request(
                &[
                    json!({"role":"system","content":"test instructions"}),
                    json!({"role":"user","content":"private source"}),
                ],
                &[],
            )
            .unwrap();
        let gate = || Err(ProviderError::admission_refused());
        let error = client
            .complete_with_admission(body, CancellationToken::new(), None, Some(&gate))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), "model_admission_refused");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    }
}

fn client(profile: Profile) -> ChatClient {
    ChatClient::new(
        ProviderConfig {
            profile,
            ..ProviderConfig::default()
        },
        "test-only-key".into(),
    )
    .unwrap()
}

fn tools() -> Vec<Value> {
    vec![json!({ "type": "function", "function": {
            "name": "lookup", "description": "Local fixture", "parameters": { "type": "object" }
        } })]
}

fn call(id: &str) -> Value {
    json!({ "id": id, "type": "function", "function": { "name": "lookup", "arguments": "{ not JSON" } })
}

fn chunk(delta: Value, finish: Value) -> Value {
    json!({ "id": "response-fixture", "model": "wire-model", "choices": [{
            "index": 0, "delta": delta, "finish_reason": finish
        }] })
}

fn feed(collector: &mut Collector, value: Value) -> Result<(), ProviderError> {
    collector.data(&value.to_string())
}

fn finish(collector: &mut Collector, reason: &str) {
    feed(collector, chunk(json!({}), reason.into())).unwrap();
    collector.data("[DONE]").unwrap();
}

fn fixture_stream(events: &[Value], done: bool) -> Vec<u8> {
    let mut text = String::from(": heartbeat\r\n\r\n");
    for event in events {
        text.push_str(&format!("data: {event}\r\n\r\n"));
    }
    if done {
        text.push_str("data: [DONE]\r\n\r\n");
    }
    text.into_bytes()
}

fn collect_bytes(bytes: &[u8], width: usize) -> Result<Completion, ProviderError> {
    let mut decoder = Decoder::new(MAX_EVENT_BYTES);
    let mut collector = Collector::new(Profile::DeepSeek);
    for part in bytes.chunks(width) {
        let events = decoder
            .push(part)
            .map_err(|error| collector.attach(sse_error(error)))?;
        consume_events(&mut collector, events, None)?;
    }
    let tail = decoder
        .finish()
        .map_err(|error| collector.attach(sse_error(error)))?;
    consume_events(&mut collector, tail, None)?;
    collector.complete()
}

#[test]
fn config_defaults_serde_and_validation_are_pure() {
    let config: ProviderConfig = serde_json::from_value(json!({})).unwrap();
    assert_eq!(config.profile, Profile::DeepSeek);
    assert_eq!(config.base_url, "https://api.deepseek.com");
    assert_eq!(config.model, "deepseek-flash");
    assert_eq!(config.api_key_env, "PA_PROVIDER_API_KEY");
    assert_eq!(config.max_output_tokens, 128000);
    assert!(!config.max_output_tokens_declared);
    let wire = serde_json::to_value(&config).unwrap();
    assert_eq!(wire["max_output_tokens"], 128000);
    assert!(wire.get("max_output_tokens_declared").is_none());
    let explicit: ProviderConfig =
        serde_json::from_value(json!({"max_output_tokens": 128000})).unwrap();
    assert!(explicit.max_output_tokens_declared);
    assert!(serde_json::from_value::<ProviderConfig>(json!({"max_output_tokens": null})).is_err());
    assert_eq!(
        (
            config.connect_timeout_ms,
            config.idle_timeout_ms,
            config.total_timeout_ms
        ),
        (10_000, 120_000, 600_000)
    );
    assert!(config.thinking.is_none() && config.reasoning_effort.is_none());
    config.validate().unwrap();
    assert_eq!(serde_json::to_value(Profile::OpenAi).unwrap(), "open_ai");
    assert_eq!(
        serde_json::to_value(Profile::DeepSeek).unwrap(),
        "deep_seek"
    );
    assert!(
        serde_json::from_value::<ProviderConfig>(json!({ "api_key": "do-not-accept" })).is_err()
    );
    let mut no_env = config;
    no_env.api_key_env = "PA_NONEXISTENT_TEST_VARIABLE_NO_READ".into();
    no_env.validate().unwrap();
}

#[test]
fn invalid_config_and_url_are_redacted() {
    for base in [
        "ftp://host",
        "https://user:secret@host",
        "https://@host",
        "https://host?q=secret",
        "https://host#secret",
        " https://host",
        "not-a-url-secret",
    ] {
        let config = ProviderConfig {
            base_url: base.into(),
            ..ProviderConfig::default()
        };
        let error = config.validate().err().unwrap();
        assert_eq!(error.kind(), "configuration");
        assert!(!format!("{error} {error:?}").contains("secret"));
    }
    // Empty is a valid absence of an environment reference: a catalog provider
    // may read a 0600 key file instead. Availability is a resolve-time NOT_READY.
    let no_env = ProviderConfig {
        api_key_env: String::new(),
        ..ProviderConfig::default()
    };
    no_env.validate().unwrap();
    for name in ["1BAD", "BAD=KEY", "BAD KEY"] {
        let config = ProviderConfig {
            api_key_env: name.into(),
            ..ProviderConfig::default()
        };
        assert!(config.validate().is_err());
    }
    for model in ["", "model name", "\nsecret", "///"] {
        let config = ProviderConfig {
            model: model.into(),
            ..ProviderConfig::default()
        };
        assert!(config.validate().is_err());
    }
    assert!(
        ProviderConfig {
            max_output_tokens: 0,
            ..ProviderConfig::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        ProviderConfig {
            idle_timeout_ms: 0,
            ..ProviderConfig::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        ProviderConfig {
            total_timeout_ms: 0,
            ..ProviderConfig::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        ProviderConfig {
            connect_timeout_ms: 0,
            ..ProviderConfig::default()
        }
        .validate()
        .is_err()
    );
    for key in ["", "secret\r\nInjected: value", "secret key", "secret\0"] {
        let error = ChatClient::new(ProviderConfig::default(), key.into())
            .err()
            .unwrap();
        assert_eq!(error.code(), "invalid_api_key_header");
        assert!(!format!("{error:?}").contains("secret"));
    }
}

#[test]
fn endpoint_appends_once_without_inventing_v1() {
    for (base, expected) in [
        (
            "https://example.invalid",
            "https://example.invalid/chat/completions",
        ),
        (
            "https://example.invalid/v1/",
            "https://example.invalid/v1/chat/completions",
        ),
        (
            "http://127.0.0.1:1234/chat/completions",
            "http://127.0.0.1:1234/chat/completions",
        ),
        (
            "https://example.invalid/v1/chat/completions/",
            "https://example.invalid/v1/chat/completions",
        ),
    ] {
        let config = ProviderConfig {
            base_url: base.into(),
            ..ProviderConfig::default()
        };
        assert_eq!(config.endpoint().unwrap().as_str(), expected);
    }
}

#[test]
fn both_profiles_build_exact_minimal_parameters() {
    let messages = [json!({ "role": "user", "content": "hello", "internal_permission": "root" })];
    let deepseek = client(Profile::DeepSeek)
        .build_request(&messages, &tools())
        .unwrap();
    assert_eq!(
        deepseek,
        json!({ "model": "deepseek-flash", "messages": [{ "role": "user", "content": "hello" }],
            "stream": true, "n": 1, "stream_options": { "include_usage": true }, "max_tokens": 128000,
            "tools": tools(), "tool_choice": "auto" })
    );
    let openai = client(Profile::OpenAi)
        .build_request(&messages, &[])
        .unwrap();
    assert_eq!(
        openai,
        json!({ "model": "deepseek-flash", "messages": [{ "role": "user", "content": "hello" }],
            "stream": true, "n": 1, "stream_options": { "include_usage": true }, "max_completion_tokens": 128000 })
    );
}

#[test]
fn deepseek_thinking_switch_and_openai_effort_are_separate() {
    for effort in ["none", "low", "high", "max"] {
        let config = ProviderConfig {
            reasoning_effort: Some(effort.into()),
            ..ProviderConfig::default()
        };
        assert_eq!(
            config.deepseek_projection().unwrap().thinking_enabled(),
            effort != "none"
        );
        let adapter = ChatClient::new(config, "fake".into()).unwrap();
        let body = adapter
            .build_request(&[json!({ "role": "user", "content": "x" })], &tools())
            .unwrap();
        assert_eq!(body["reasoning_effort"], effort);
        assert!(body.get("thinking").is_none());
        assert_eq!(body["tool_choice"], "auto");
    }
    for enabled in [true, false] {
        let config = ProviderConfig {
            thinking: Some(enabled),
            reasoning_effort: Some("none".into()),
            ..ProviderConfig::default()
        };
        assert_eq!(
            config.deepseek_projection().unwrap().thinking_enabled(),
            enabled
        );
        let adapter = ChatClient::new(config, "fake".into()).unwrap();
        let body = adapter
            .build_request(&[json!({ "role": "user", "content": null })], &[])
            .unwrap();
        assert_eq!(
            body["thinking"]["type"],
            if enabled { "enabled" } else { "disabled" }
        );
    }
    assert!(
        ProviderConfig {
            reasoning_effort: Some("medium".into()),
            ..ProviderConfig::default()
        }
        .validate()
        .is_err()
    );
    for config in [
        ProviderConfig {
            profile: Profile::OpenAi,
            thinking: Some(false),
            ..ProviderConfig::default()
        },
        ProviderConfig {
            profile: Profile::OpenAi,
            reasoning_effort: Some("unsupported-effort".into()),
            ..ProviderConfig::default()
        },
    ] {
        assert_eq!(config.validate().err().unwrap().kind(), "unsupported");
    }
}

#[test]
fn deepseek_tool_checkpoint_preserves_tail_reasoning_verbatim() {
    let config = ProviderConfig {
        profile: Profile::DeepSeek,
        thinking: Some(true),
        ..Default::default()
    };
    let messages = vec![
        json!({"role":"system","content":"instr"}),
        json!({"role":"user","content":"inspect"}),
        json!({"role":"assistant","content":null,"reasoning_content":"old","tool_calls":[call("a")]}),
        json!({"role":"tool","tool_call_id":"a","content":"first"}),
        json!({"role":"assistant","content":null,"reasoning_content":" live\n","tool_calls":[call("b")]}),
        json!({"role":"tool","tool_call_id":"b","content":"second"}),
    ];
    let view = crate::compaction::view_with_l2_summary(&messages, 0..3, "summary", None, &config);
    let body = build_request(&config, &view, &tools()).unwrap();
    assert_eq!(body["messages"][2]["reasoning_content"], " live\n");
    assert_eq!(body["messages"][3], messages[5]);
    assert_eq!(body["messages"].as_array().unwrap().len(), 4);
}

#[test]
fn all_deepseek_assistant_history_requires_original_reasoning_with_tools() {
    let adapter = client(Profile::DeepSeek);
    let missing = [
        json!({ "role": "assistant", "content": "prior text" }),
        json!({ "role": "user", "content": "next" }),
    ];
    assert_eq!(
        adapter
            .build_request(&missing, &tools())
            .err()
            .unwrap()
            .code(),
        "incompatible_history_missing_reasoning"
    );
    adapter.build_request(&missing, &[]).unwrap();
    let history = [
        json!({ "role": "assistant", "content": "prior", "reasoning_content": "", "usage": { "total_tokens": 7 } }),
        json!({ "role": "user", "content": "next" }),
        json!({ "role": "assistant", "content": null, "reasoning_content": " \noriginal\t ", "tool_calls": [call("id")] }),
        json!({ "role": "tool", "content": "ok", "tool_call_id": "id", "core_status": "trusted" }),
    ];
    let body = adapter.build_request(&history, &tools()).unwrap();
    assert_eq!(body["messages"][0]["reasoning_content"], "");
    assert_eq!(body["messages"][2]["reasoning_content"], " \noriginal\t ");
    assert!(body["messages"][0].get("usage").is_none());
    assert!(body["messages"][3].get("core_status").is_none());
    let openai = client(Profile::OpenAi)
        .build_request(&history, &tools())
        .unwrap();
    assert!(openai["messages"][0].get("reasoning_content").is_none());
    assert!(openai["messages"][2].get("reasoning_content").is_none());
    let disabled = ChatClient::new(
        ProviderConfig {
            thinking: Some(false),
            ..ProviderConfig::default()
        },
        "fake".into(),
    )
    .unwrap();
    disabled.build_request(&missing, &tools()).unwrap();
}

#[test]
fn compact_receipt_remains_a_stable_tool_pair_across_wire_profiles() {
    let text = crate::tool_receipts::model_content(
        "job.read",
        &json!({"status":"completed","effect":"read","result":{
            "job":{"id":"one","request":{"args":["raw-only"]},"status":"completed",
                   "result":{"business_success":false,"scripts":[{"exit_code":7}]}},
            "output":{"next_seq":1,"has_more":false,
                      "chunks":[{"text":"中文","data_base64":"raw-only"}]}
        }}),
    )
    .unwrap();
    assert!(!text.contains("raw-only"));
    let messages = [
        json!({"role":"system","content":"system"}),
        json!({"role":"user","content":"read the job"}),
        json!({"role":"assistant","content":null,"tool_calls":[
            {"id":"call_one","type":"function","function":{"name":"job_read","arguments":r#"{"job_id":"one"}"#}}
        ]}),
        json!({"role":"tool","tool_call_id":"call_one","content":text}),
        json!({"role":"assistant","content":"done"}),
    ];
    for profile in [
        Profile::OpenAi,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
        Profile::DeepSeek,
    ] {
        let config = ProviderConfig {
            profile,
            ..Default::default()
        };
        let mut messages = messages.clone();
        if profile == Profile::DeepSeek {
            messages[2]["reasoning_content"] = json!("check status");
            messages[4]["reasoning_content"] = json!("report failure");
        }
        let initial = build_request(&config, &messages[..4], &[]).unwrap();
        let extended = build_request(&config, &messages, &[]).unwrap();
        let (field, result) = match profile {
            Profile::OpenAiResponses => ("input", &initial["input"][2]["output"]),
            Profile::AnthropicMessages => {
                ("messages", &initial["messages"][2]["content"][0]["content"])
            }
            _ => ("messages", &initial["messages"][3]["content"]),
        };
        assert_eq!(result, &text);
        let before = initial[field].as_array().unwrap();
        assert!(extended[field].as_array().unwrap().starts_with(before));
    }
}

#[test]
fn tool_history_pairs_exactly_and_reuses_ids_only_after_batch_completion() {
    let adapter = client(Profile::OpenAi);
    let history = [
        json!({ "role": "assistant", "content": null, "tool_calls": [call("a"), call("b")] }),
        json!({ "role": "tool", "content": "b", "tool_call_id": "b" }),
        json!({ "role": "tool", "content": "a", "tool_call_id": "a" }),
        json!({ "role": "assistant", "content": null, "tool_calls": [call("a")] }),
        json!({ "role": "tool", "content": "second a", "tool_call_id": "a" }),
    ];
    let body = adapter.build_request(&history, &tools()).unwrap();
    assert_eq!(
        body["messages"][0]["tool_calls"][0]["function"]["arguments"],
        "{ not JSON"
    );
    for messages in [
        vec![history[1].clone()],
        vec![history[0].clone()],
        vec![history[0].clone(), history[1].clone(), history[1].clone()],
        vec![
            history[0].clone(),
            history[1].clone(),
            json!({ "role": "user", "content": "next" }),
        ],
        vec![history[0].clone(), history[3].clone()],
        vec![json!({ "role": "assistant", "content": null, "tool_calls": [call("a"), call("a")] })],
    ] {
        assert!(adapter.build_request(&messages, &tools()).is_err());
    }
}

#[test]
fn unsupported_content_tools_and_roles_are_not_silently_projected() {
    let adapter = client(Profile::OpenAi);
    for message in [
        json!({ "role": "developer", "content": "x" }),
        json!({ "role": "user", "content": [{ "type": "text", "text": "x" }] }),
        json!({ "role": "assistant", "content": "x", "function_call": { "name": "old" } }),
        json!({ "role": "assistant", "content": "x", "audio": {} }),
    ] {
        assert_eq!(
            adapter.build_request(&[message], &[]).err().unwrap().kind(),
            "unsupported"
        );
    }
    let message = [json!({ "role": "user", "content": "x" })];
    let mut duplicate = tools();
    duplicate.extend(tools());
    assert!(adapter.build_request(&message, &duplicate).is_err());
    for tool in [
        json!({ "type": "custom", "function": {} }),
        json!({ "type": "function", "function": { "name": "lookup", "parameters": [] } }),
        json!({ "type": "function", "function": { "name": "bad name", "parameters": {} } }),
        json!({ "type": "function", "function": { "name": "lookup", "parameters": {}, "strict": true } }),
    ] {
        assert!(adapter.build_request(&message, &[tool]).is_err());
    }
    let mut body = adapter.build_request(&message, &[]).unwrap();
    body["tool_choice"] = "required".into();
    assert_eq!(
        adapter.validate_body(&body).err().unwrap().kind(),
        "unsupported"
    );
}

#[tokio::test]
async fn raw_chat_rejects_modified_settings_and_noncanonical_payloads_before_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(format!("http://{}/v1", listener.local_addr().unwrap()));
    let history = [
        json!({"role":"user", "content":"test"}),
        json!({"role":"assistant", "content":null, "reasoning_content":" \nkeep\t ", "tool_calls":[call("one")]}),
        json!({"role":"tool", "content":"done", "tool_call_id":"one"}),
    ];
    let body = client.build_request(&history, &tools()).unwrap();
    let noncanonical = "noncanonical_request_body";
    for (pointer, key, replacement, code) in [
        ("", "model", Some(json!("another-model")), noncanonical),
        ("", "max_tokens", Some(json!(256)), noncanonical),
        (
            "",
            "thinking",
            Some(json!({"type":"disabled"})),
            noncanonical,
        ),
        (
            "",
            "stream_options",
            Some(json!({"include_usage":false})),
            noncanonical,
        ),
        ("", "extra", Some(Value::Null), noncanonical),
        ("", "tools", Some(json!([])), noncanonical),
        (
            "/messages/0",
            "usage",
            Some(json!({"total_tokens":1})),
            noncanonical,
        ),
        ("/messages/0", "tool_calls", Some(Value::Null), noncanonical),
        ("/messages/1", "content", None, noncanonical),
        (
            "/messages/1/tool_calls/0",
            "index",
            Some(json!(0)),
            noncanonical,
        ),
        (
            "/messages/1/tool_calls/0/function",
            "extra",
            Some(Value::Null),
            noncanonical,
        ),
        (
            "/messages/1/tool_calls/0/function",
            "arguments",
            Some(json!({})),
            "arguments_must_be_string",
        ),
        (
            "/messages/1",
            "reasoning_content",
            Some(Value::Null),
            "incompatible_history_missing_reasoning",
        ),
        (
            "/messages/2",
            "tool_call_id",
            Some(json!("orphan")),
            "orphan_or_duplicate_tool_result",
        ),
        (
            "/tools/0/function",
            "strict",
            Some(json!(true)),
            "unknown_tool_definition_field",
        ),
    ] {
        let mut changed = body.clone();
        let object = changed
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap();
        if let Some(value) = replacement {
            object.insert(key.into(), value);
        } else {
            object.remove(key);
        }
        let error = client
            .complete(changed, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), code, "{pointer}/{key}");
    }
    let other = client
        .with_generation_config(ProviderConfig {
            thinking: Some(false),
            reasoning_effort: Some("none".into()),
            ..client.config.clone()
        })
        .unwrap();
    let auxiliary = other.build_request(&history, &tools()).unwrap();
    assert_eq!(other.validate_body(&body).unwrap_err().code(), noncanonical);
    let gate = || Err(ProviderError::admission_refused());
    let error = other
        .complete_with_admission(auxiliary, CancellationToken::new(), None, Some(&gate))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "model_admission_refused");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

#[test]
fn interleaved_calls_keep_full_identities_and_exact_raw_arguments() {
    let mut collector = Collector::new(Profile::DeepSeek);
    feed(&mut collector, chunk(json!({ "content": "answer", "reasoning_content": " \nthink ", "tool_calls": [
            { "index": 1, "id": "b", "type": "function", "function": { "name": "second", "arguments": "[" } },
            { "index": 0, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": " {\"x\":\"" } }
        ] }), Value::Null)).unwrap();
    feed(&mut collector, chunk(json!({ "content": "!", "reasoning_content": "尾\t", "tool_calls": [
            { "index": 0, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": "中\\" } },
            { "index": 1, "id": null, "type": null, "function": { "name": null, "arguments": "not-json" } }
        ] }), Value::Null)).unwrap();
    feed(
        &mut collector,
        chunk(
            json!({ "tool_calls": [
            { "index": 0, "function": { "arguments": "n\" } " } },
            { "index": 1, "function": { "arguments": "" } }
        ] }),
            "tool_calls".into(),
        ),
    )
    .unwrap();
    collector.data("[DONE]").unwrap();
    let completion = collector.complete().unwrap();
    assert_eq!(completion.message["content"], "answer!");
    assert_eq!(completion.message["reasoning_content"], " \nthink 尾\t");
    assert_eq!(
        completion.message["tool_calls"],
        json!([
            { "id": "a", "type": "function", "function": { "name": "lookup", "arguments": " {\"x\":\"中\\n\" } " } },
            { "id": "b", "type": "function", "function": { "name": "second", "arguments": "[not-json" } }
        ])
    );
    assert!(completion.message["tool_calls"][0].get("index").is_none());
}

#[test]
fn deepseek_finish_usage_and_openai_usage_only_tail_keep_total_not_sum() {
    for profile in [Profile::DeepSeek, Profile::OpenAi] {
        let mut collector = Collector::new(profile);
        let mut first = chunk(json!({ "content": "hello" }), Value::Null);
        first["usage"] = json!({ "total_tokens": 3 });
        feed(&mut collector, first).unwrap();
        let usage = json!({ "prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6,
                "prompt_cache_hit_tokens": 0, "extension": { "reasoning": 1 } });
        let mut last = chunk(json!({}), "stop".into());
        if profile == Profile::DeepSeek {
            last["usage"] = usage.clone();
        }
        feed(&mut collector, last).unwrap();
        if profile == Profile::OpenAi {
            feed(&mut collector, json!({ "choices": [], "usage": usage })).unwrap();
        }
        collector.data("[DONE]").unwrap();
        let completion = collector.complete().unwrap();
        let usage = completion.usage.unwrap();
        assert_eq!(usage["total_tokens"], 6);
        assert_eq!(usage["prompt_cache_hit_tokens"], 0);
        assert_eq!(usage["extension"]["reasoning"], 1);
    }
}

#[test]
fn usage_missing_null_and_zero_survive_completion_serde_roundtrip() {
    for usage in [None, Some(Value::Null), Some(json!({ "total_tokens": 0 }))] {
        let mut collector = Collector::new(Profile::DeepSeek);
        let mut event = chunk(json!({ "content": "" }), "stop".into());
        if let Some(value) = &usage {
            event["usage"] = value.clone();
        }
        feed(&mut collector, event).unwrap();
        collector.data("[DONE]").unwrap();
        let completion = collector.complete().unwrap();
        assert_eq!(completion.usage, usage);
        let encoded = serde_json::to_value(&completion).unwrap();
        assert_eq!(encoded.get("usage").is_some(), usage.is_some());
        let decoded: Completion = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.usage, usage);
    }
}

#[test]
fn content_empty_null_missing_and_role_only_never_imply_finish() {
    for content in [None, Some(Value::Null), Some(json!(""))] {
        let mut collector = Collector::new(Profile::DeepSeek);
        let mut delta = json!({ "role": "assistant" });
        if let Some(value) = &content {
            delta["content"] = value.clone();
        }
        feed(&mut collector, chunk(delta, Value::Null)).unwrap();
        assert!(collector.finish.is_none());
        finish(&mut collector, "stop");
        let completion = collector.complete().unwrap();
        assert_eq!(
            completion.message["content"],
            content.unwrap_or(Value::Null)
        );
    }
}

#[test]
fn finish_and_done_are_both_required() {
    let mut collector = Collector::new(Profile::DeepSeek);
    feed(
        &mut collector,
        chunk(json!({ "content": "partial" }), Value::Null),
    )
    .unwrap();
    collector.data("[DONE]").unwrap();
    let error = collector.complete().err().unwrap();
    assert_eq!(error.code(), "missing_finish");
    assert_eq!(error.partial().unwrap()["message"]["content"], "partial");
    let mut collector = Collector::new(Profile::DeepSeek);
    feed(
        &mut collector,
        chunk(json!({ "content": "partial" }), "stop".into()),
    )
    .unwrap();
    let error = collector.complete().err().unwrap();
    assert_eq!(error.code(), "missing_done");
    assert_eq!(error.partial().unwrap()["finish_reason"], "stop");
    let mut collector = Collector::new(Profile::DeepSeek);
    collector.data("[DONE]").unwrap();
    assert_eq!(collector.complete().err().unwrap().kind(), "incomplete");
}

#[test]
fn non_success_finish_preserves_same_frame_content_usage_and_raw_reason() {
    for (reason, kind) in [
        ("length", "incomplete"),
        ("content_filter", "incomplete"),
        ("insufficient_system_resource", "incomplete"),
        ("aborted", "incomplete"),
        ("future-secret-reason", "unsupported"),
    ] {
        let mut collector = Collector::new(Profile::DeepSeek);
        let mut event = chunk(
            json!({ "content": "private text", "reasoning_content": "private thought" }),
            reason.into(),
        );
        event["usage"] = json!({ "total_tokens": 0 });
        let error = feed(&mut collector, event).err().unwrap();
        assert_eq!(error.kind(), kind);
        let partial = error.partial().unwrap();
        assert_eq!(partial["message"]["content"], "private text");
        assert_eq!(partial["message"]["reasoning_content"], "private thought");
        assert_eq!(partial["finish_reason"], reason);
        assert_eq!(partial["usage"]["total_tokens"], 0);
        assert_eq!(partial["audit_only"], true);
        assert!(!format!("{error} {error:?}").contains("private"));
        assert!(!format!("{error} {error:?}").contains("future-secret-reason"));
    }
}

#[test]
fn multiple_choices_unknown_content_and_tool_types_fail_explicitly() {
    let values = [
        json!({ "choices": [{ "index": 0 }, { "index": 1 }] }),
        json!({ "choices": [{ "index": 1, "delta": {} }] }),
        chunk(json!({ "content": [] }), Value::Null),
        chunk(
            json!({ "tool_calls": [{ "index": 0, "type": "custom" }] }),
            Value::Null,
        ),
        chunk(json!({ "audio": { "data": "secret" } }), Value::Null),
        chunk(json!({ "refusal": "private refusal" }), Value::Null),
    ];
    for value in values {
        assert_eq!(
            feed(&mut Collector::new(Profile::DeepSeek), value)
                .err()
                .unwrap()
                .kind(),
            "unsupported"
        );
    }
    let error = feed(
        &mut Collector::new(Profile::OpenAi),
        chunk(json!({ "reasoning_content": "x" }), Value::Null),
    )
    .err()
    .unwrap();
    assert_eq!(error.code(), "openai_reasoning_carrier");
}

#[test]
fn conflicting_id_name_or_type_never_concatenates_or_overwrites() {
    for conflicting in [
        json!({ "index": 0, "id": "different" }),
        json!({ "index": 0, "function": { "name": "different" } }),
        json!({ "index": 0, "type": "custom" }),
    ] {
        let mut collector = Collector::new(Profile::DeepSeek);
        feed(&mut collector, chunk(json!({ "tool_calls": [{ "index": 0, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": "" } }] }), Value::Null)).unwrap();
        let error = feed(
            &mut collector,
            chunk(json!({ "tool_calls": [conflicting] }), Value::Null),
        )
        .err()
        .unwrap();
        assert_eq!(error.code(), "conflicting_tool_identity");
        assert_eq!(error.retry_policy(), RetryPolicy::Once);
        assert_eq!(
            error.partial().unwrap()["message"]["tool_calls"][0]["id"],
            "a"
        );
        assert_eq!(
            error.partial().unwrap()["message"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
    }
}

#[test]
fn missing_identity_duplicate_ids_nonstring_arguments_and_stop_tools_are_errors() {
    for (calls, code) in [
        (
            json!([{ "index": 0, "type": "function", "function": { "name": "lookup", "arguments": "{}" } }]),
            "missing_tool_call_id",
        ),
        (
            json!([{ "index": 0, "id": "a", "function": { "name": "lookup", "arguments": "{}" } }]),
            "missing_tool_type",
        ),
        (
            json!([{ "index": 0, "id": "a", "type": "function", "function": { "arguments": "{}" } }]),
            "missing_function_name",
        ),
        (
            json!([{ "index": 0, "id": "a", "type": "function", "function": { "name": "bad name", "arguments": "{}" } }]),
            "invalid_function_name",
        ),
        (
            json!([{ "index": 0, "id": "a", "type": "function", "function": { "name": "lookup" } }]),
            "missing_tool_arguments",
        ),
        (
            json!([
                { "index": 0, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": "{}" } },
                { "index": 1, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": "{}" } }
            ]),
            "duplicate_tool_call_id",
        ),
    ] {
        let mut collector = Collector::new(Profile::DeepSeek);
        feed(
            &mut collector,
            chunk(json!({ "tool_calls": calls }), "tool_calls".into()),
        )
        .unwrap();
        collector.data("[DONE]").unwrap();
        let error = collector.complete().err().unwrap();
        assert_eq!(error.kind(), "protocol");
        assert_eq!(error.code(), code);
        assert_eq!(error.retry_policy(), RetryPolicy::Once);
    }
    for bad_call in [
        json!({ "id": "a" }),
        json!({ "index": -1 }),
        json!({ "index": 0, "function": { "arguments": {} } }),
    ] {
        assert_eq!(
            feed(
                &mut Collector::new(Profile::DeepSeek),
                chunk(json!({ "tool_calls": [bad_call] }), Value::Null)
            )
            .err()
            .unwrap()
            .kind(),
            "protocol"
        );
    }
    let mut collector = Collector::new(Profile::DeepSeek);
    feed(&mut collector, chunk(json!({ "tool_calls": [{ "index": 0, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": "{}" } }] }), "stop".into())).unwrap();
    collector.data("[DONE]").unwrap();
    assert_eq!(
        collector.complete().err().unwrap().code(),
        "stop_with_tool_calls"
    );
}

#[test]
fn metadata_is_bounded_namespaced_and_not_replayed() {
    let mut collector = Collector::new(Profile::DeepSeek);
    let mut event = chunk(
        json!({ "content": "hello", "reasoning_content": "", "provider_delta": { "x": 1 } }),
        "stop".into(),
    );
    event["unknown"] = json!({ "core_permission": "must not trust" });
    event["choices"][0]["logprobs"] = json!({ "future": 9 });
    feed(&mut collector, event).unwrap();
    collector.data("[DONE]").unwrap();
    let completion = collector.complete().unwrap();
    assert_eq!(completion.metadata["response"]["model"], "wire-model");
    assert_eq!(
        completion.metadata["response"]["unknown"]["core_permission"],
        "must not trust"
    );
    assert_eq!(completion.metadata["delta"]["provider_delta"]["x"], 1);
    assert_eq!(completion.metadata["choice"]["logprobs"]["future"], 9);
    let request = client(Profile::DeepSeek)
        .build_request(&[completion.message], &tools())
        .unwrap();
    assert!(request["messages"][0].get("unknown").is_none());
    assert!(request["messages"][0].get("provider_delta").is_none());
    let mut collector = Collector::new(Profile::DeepSeek);
    let error = feed(
        &mut collector,
        json!({ "choices": [], "big": "x".repeat(MAX_METADATA_BYTES) }),
    )
    .err()
    .unwrap();
    assert_eq!(error.code(), "metadata_too_large");
    assert!(
        serde_json::to_vec(&error.partial().unwrap()["metadata"])
            .unwrap()
            .len()
            <= MAX_METADATA_BYTES
    );
}

#[test]
fn framing_is_chunk_independent_and_rejects_bad_json_utf8_and_unclosed_tail() {
    let bytes = fixture_stream(
        &[chunk(
            json!({ "content": "中文", "reasoning_content": "思考" }),
            "stop".into(),
        )],
        true,
    );
    for width in [1, 2, 3, 7, bytes.len()] {
        let completion = collect_bytes(&bytes, width).unwrap();
        assert_eq!(completion.message["content"], "中文");
        assert_eq!(completion.message["reasoning_content"], "思考");
    }
    for (bytes, kind) in [
        (b"data: not-json\n\n".as_slice(), "protocol"),
        (b"data: \xff\n\n".as_slice(), "protocol"),
        (b"data: {}".as_slice(), "incomplete"),
        (b"data: [DONE]\n".as_slice(), "incomplete"),
    ] {
        assert_eq!(collect_bytes(bytes, 1).err().unwrap().kind(), kind);
    }
    let mut with_bad_tail = bytes;
    with_bad_tail.extend_from_slice(b"data: unfinished");
    assert_eq!(
        collect_bytes(&with_bad_tail, with_bad_tail.len())
            .err()
            .unwrap()
            .kind(),
        "incomplete"
    );
}

#[test]
fn collector_event_and_response_limits_fail_without_unbounded_partial() {
    let mut collector = Collector::new(Profile::DeepSeek);
    let error = collector
        .data(&"x".repeat(MAX_EVENT_BYTES + 1))
        .err()
        .unwrap();
    assert_eq!(error.code(), "response_too_large");
    assert!(error.partial().unwrap()["message"]["content"].is_null());
    let mut collector = Collector::new(Profile::DeepSeek);
    collector.data_bytes = MAX_RESPONSE_BYTES;
    assert_eq!(
        collector.data("[DONE]").err().unwrap().code(),
        "response_too_large"
    );
}

#[test]
fn in_band_errors_and_events_are_never_assistant_text() {
    let mut collector = Collector::new(Profile::DeepSeek);
    let error = feed(
        &mut collector,
        json!({ "error": { "message": "secret-token" } }),
    )
    .err()
    .unwrap();
    assert_eq!(error.code(), "provider_error_event");
    assert!(!format!("{error:?}").contains("secret-token"));
    assert!(error.partial().unwrap()["message"]["content"].is_null());
    let error = consume_events(
        &mut collector,
        vec![SseEvent {
            event: Some("error".into()),
            data: "secret-token".into(),
        }],
        None,
    )
    .err()
    .unwrap();
    assert_eq!(error.code(), "provider_error_event");
    let mut collector = Collector::new(Profile::DeepSeek);
    finish(&mut collector, "stop");
    let late_error = consume_events(
        &mut collector,
        vec![SseEvent {
            event: Some("error".into()),
            data: json!({"error":{"code":"server_error"}}).to_string(),
        }],
        None,
    )
    .err()
    .unwrap();
    assert_eq!(late_error.code(), "provider_error_event");
    assert!(!late_error.is_retryable());
    assert_eq!(
        collector.data("[DONE]").err().unwrap().code(),
        "data_after_done"
    );
}

#[test]
fn slow_or_closed_preview_channel_does_not_block_collection() {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let mut collector = Collector::new(Profile::DeepSeek);
    for text in ["one", "two", "three"] {
        consume_events(
            &mut collector,
            vec![SseEvent {
                event: None,
                data: chunk(json!({ "content": text }), Value::Null).to_string(),
            }],
            Some(&sender),
        )
        .unwrap();
    }
    assert!(receiver.try_recv().is_ok());
    assert!(receiver.try_recv().is_err());
    drop(receiver);
    consume_events(
        &mut collector,
        vec![
            SseEvent {
                event: None,
                data: chunk(json!({}), "stop".into()).to_string(),
            },
            SseEvent {
                event: None,
                data: "[DONE]".into(),
            },
        ],
        Some(&sender),
    )
    .unwrap();
    assert_eq!(
        collector.complete().unwrap().message["content"],
        "onetwothree"
    );
}

// These mock tests use ONLY ephemeral loopback sockets and fabricated keys.
// Each spawned server is explicitly joined; no background collector exists.
async fn serve_once(
    status: u16,
    body: Vec<u8>,
    extra_headers: &str,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let header = format!(
        "HTTP/1.1 {status} Mock\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
        body.len()
    );
    serve_http_once(header, body).await
}

async fn serve_http_once(
    header: String,
    body: Vec<u8>,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        socket.write_all(header.as_bytes()).await.unwrap();
        // Some callers drop the response without consuming the entire body.
        let _ = socket.write_all(&body).await;
        request
    });
    (format!("http://{address}/v1"), handle)
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let count = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert!(count > 0);
        request.extend_from_slice(&buffer[..count]);
        assert!(request.len() < MAX_RESPONSE_BYTES);
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            let header = std::str::from_utf8(&request[..end]).unwrap();
            let length = header
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                return request;
            }
        }
    }
}

fn local_client(base_url: String) -> ChatClient {
    ChatClient::new(
        ProviderConfig {
            base_url,
            idle_timeout_ms: 1000,
            total_timeout_ms: 5000,
            ..ProviderConfig::default()
        },
        "fake-loopback-secret".into(),
    )
    .unwrap()
}

#[tokio::test]
async fn loopback_success_has_one_canonical_post_and_usage_tail() {
    let mut bytes = b": heartbeat \xFF\r\n".to_vec();
    bytes.extend(fixture_stream(
        &[
            chunk(json!({ "content": "ok" }), "stop".into()),
            json!({ "choices": [], "usage": { "total_tokens": 0 } }),
        ],
        true,
    ));
    let (base, server) = serve_once(200, bytes, "").await;
    let adapter = local_client(base);
    let content = "图 块".repeat(150_000);
    let reasoning = " \n original reasoning\t ";
    let history = [
        json!({"role":"user", "content":content}),
        json!({"role":"assistant", "reasoning_content":reasoning, "tool_calls":[call("one")], "usage":{"total_tokens":9}}),
        json!({"role":"tool", "content":"ok", "tool_call_id":"one", "core_status":"local"}),
    ];
    let tools = tools();
    let body = adapter.build_request(&history, &tools).unwrap();
    let expected = json!({
        "model":"deepseek-flash",
        "messages":[
            {"role":"user", "content":content},
            {"role":"assistant", "content":null, "tool_calls":[call("one")], "reasoning_content":reasoning},
            {"role":"tool", "content":"ok", "tool_call_id":"one"}
        ],
        "stream":true, "n":1, "stream_options":{"include_usage":true},
        "max_tokens":128000, "tools":tools, "tool_choice":"auto"
    });
    let expected_bytes = serde_json::to_vec(&expected).unwrap();
    assert!(expected_bytes.len() > 1024 * 1024);
    assert!(
        serde_json::to_vec(&body).unwrap() == expected_bytes,
        "frozen body differs"
    );
    let completion = adapter
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(completion.message["content"], "ok");
    assert_eq!(completion.usage.unwrap()["total_tokens"], 0);
    let request = server.await.unwrap();
    assert!(request.starts_with(b"POST /v1/chat/completions HTTP/1.1\r\n"));
    let end = request
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap()
        + 4;
    assert!(
        request[end..] == expected_bytes,
        "POST differed from the frozen body"
    );
}

#[tokio::test]
async fn loopback_http_errors_and_redirects_keep_status_based_diagnostics() {
    for status in [400, 401, 402, 408, 429, 503, 302] {
        let body = if status == 429 {
            b"fake-loopback-secret response-private".to_vec()
        } else {
            br#"{"error":{"code":"insufficient_quota","message":"fake-loopback-secret response-private"}}"#
                .to_vec()
        };
        let (base, server) = serve_once(
            status,
            body,
            "Location: http://127.0.0.1:1/should-not-follow\r\n",
        )
        .await;
        let adapter = local_client(base);
        let body = adapter
            .build_request(
                &[json!({ "role": "user", "content": "request-private" })],
                &[],
            )
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), "http");
        assert_eq!(error.http_status(), Some(status));
        assert_eq!(error.is_retryable(), matches!(status, 408 | 429 | 503));
        assert!(error.partial().is_none());
        let diagnostic = format!("{error} {error:?}");
        assert!(!diagnostic.contains("private") && !diagnostic.contains("secret"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn loopback_http_429_quota_is_nonretryable_for_all_native_profiles() {
    for profile in [
        Profile::OpenAi,
        Profile::DeepSeek,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        let upstream = if profile == Profile::AnthropicMessages {
            json!({"type":"error","error":{"type":"quota_exceeded","message":"fixture-private"}})
        } else {
            json!({"error":{"code":"insufficient_quota","message":"fixture-private"}})
        };
        let (base_url, server) = serve_once(429, upstream.to_string().into_bytes(), "").await;
        let adapter = ChatClient::new(
            ProviderConfig {
                profile,
                base_url,
                ..Default::default()
            },
            "fixture-key".into(),
        )
        .unwrap();
        let body = adapter
            .build_request(
                &[
                    json!({"role":"system","content":"test instructions"}),
                    json!({"role":"user","content":"fixture"}),
                ],
                &[],
            )
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        server.await.unwrap();
        assert!(!error.is_retryable(), "{profile:?}: {error}");
        assert_eq!(error.code(), "http_status");
        assert_eq!(error.http_status(), Some(429));
        assert!(error.partial().is_none());
        assert!(!format!("{error} {error:?}").contains("fixture-private"));
    }
}

#[tokio::test]
async fn loopback_http_429_quota_requires_complete_json_within_four_kib() {
    let quota = br#"{"type":"quota_exceeded"}"#;
    let mut at_limit = quota.to_vec();
    at_limit.resize(4096, b' ');
    let above_limit = [at_limit.as_slice(), b" "].concat();
    let chunked = [
        b"1000\r\n".as_slice(),
        &at_limit,
        b"\r\n1\r\n \r\n0\r\n\r\n",
    ]
    .concat();
    for (name, bytes, headers, retryable) in [
        ("at limit", at_limit, "Content-Length: 4096\r\n", false),
        ("over limit", above_limit, "Content-Length: 4097\r\n", true),
        (
            "over limit without a declared length",
            chunked,
            "Transfer-Encoding: chunked\r\n",
            true,
        ),
        (
            "truncated after a valid prefix",
            quota.to_vec(),
            "Content-Length: 128\r\n",
            true,
        ),
        (
            "invalid JSON",
            br#"{"type":"quota_exceeded""#.to_vec(),
            "",
            true,
        ),
        (
            "unknown error",
            br#"{"error":{"code":"other","message":"quota_exceeded"}}"#.to_vec(),
            "",
            true,
        ),
    ] {
        let (base, server) = serve_http_once(
            format!("HTTP/1.1 429 Mock\r\nConnection: close\r\n{headers}\r\n"),
            bytes,
        )
        .await;
        let adapter = local_client(base);
        let body = adapter
            .build_request(&[json!({"role":"user","content":"fixture"})], &[])
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        server.await.unwrap();
        assert_eq!(error.http_status(), Some(429), "{name}: {error}");
        assert_eq!(error.is_retryable(), retryable, "{name}: {error}");
    }
}

#[tokio::test]
async fn http_429_probe_stops_at_idle_deadline_or_cancellation() {
    for (idle_ms, total_ms, cancelled) in [(25, 5000, false), (5000, 25, false), (5000, 5000, true)]
    {
        let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>(
            br#"{"error":{"code":"insufficient_quota"}}"#.to_vec(),
        )])
        .chain(futures_util::stream::pending());
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(429)
                .body(reqwest::Body::wrap_stream(chunks))
                .unwrap(),
        );
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_millis(total_ms);
        let (error, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                biased;
                inference_http_error(response, &cancel, deadline, Duration::from_millis(idle_ms)),
                async { if cancelled { cancel.cancel(); } },
            )
        })
        .await
        .unwrap();
        if cancelled {
            assert_eq!(error.kind(), "cancelled");
            assert!(!error.is_retryable());
        } else {
            assert_eq!(error.http_status(), Some(429));
            assert!(error.is_retryable());
        }
    }
}

#[tokio::test]
async fn precancelled_request_never_opens_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter = local_client(format!("http://{}", listener.local_addr().unwrap()));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = adapter
        .complete(Value::Null, cancel, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), "cancelled");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cancellation_during_stream_preserves_partial_and_drops_reader() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter = local_client(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let frame = fixture_stream(
            &[chunk(
                json!({ "content": "partial", "tool_calls": [
                { "index": 0, "id": "a", "type": "function", "function": { "name": "lookup", "arguments": "{" } }
            ] }),
                Value::Null,
            )],
            false,
        );
        socket.write_all(&frame).await.unwrap();
        let mut byte = [0u8; 1];
        let end = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte))
            .await
            .unwrap();
        assert!(matches!(end, Ok(0) | Err(_)));
    });
    let cancel = CancellationToken::new();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let body = adapter
        .build_request(&[json!({ "role": "user", "content": "fixture" })], &tools())
        .unwrap();
    let (result, ()) = tokio::join!(
        adapter.complete(body, cancel.clone(), Some(sender)),
        async {
            tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            cancel.cancel();
        }
    );
    let error = result.err().unwrap();
    assert_eq!(error.kind(), "cancelled");
    assert_eq!(error.partial().unwrap()["message"]["content"], "partial");
    assert_eq!(
        error.partial().unwrap()["message"]["tool_calls"][0]["function"]["arguments"],
        "{"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn idle_timeout_and_total_deadline_stop_unfinished_stream() {
    for total_deadline in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let adapter = ChatClient::new(
            ProviderConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                idle_timeout_ms: if total_deadline { 5000 } else { 100 },
                total_timeout_ms: if total_deadline { 100 } else { 5000 },
                ..ProviderConfig::default()
            },
            "fake-only".into(),
        )
        .unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut byte = [0u8; 1];
            let result = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte))
                .await
                .unwrap();
            assert!(matches!(result, Ok(0) | Err(_)));
        });
        let body = adapter
            .build_request(&[json!({ "role": "user", "content": "x" })], &[])
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), "timeout");
        assert_eq!(
            error.code(),
            if total_deadline {
                "total_deadline"
            } else {
                "stream_idle"
            }
        );
        server.await.unwrap();
    }
}

#[test]
fn retryable_classification_covers_http_and_stream_error_channels() {
    // rate_limit/server reach the runtime with no HTTP status when they arrive
    // as an SSE error event inside a healthy 200 stream; 429/5xx remain
    // retryable on the HTTP path.
    for (error, label) in [
        (fail("transport", "transport_error"), "transport"),
        (fail("rate_limit", "provider_rate_limit"), "rate_limit"),
        (fail("server", "provider_server_error"), "server"),
        (fail("timeout", "transport_timeout"), "transport timeout"),
        (
            fail("timeout", "response_headers_idle"),
            "response headers idle",
        ),
        (fail("timeout", "stream_idle"), "stream idle"),
        (fail("timeout", "total_deadline"), "total deadline"),
        (fail("timeout", "plugin_idle"), "plugin idle"),
        (fail("timeout", "plugin_timeout"), "plugin timeout"),
        (http_error(408), "http 408"),
        (http_error(429), "http 429"),
        (http_error(500), "http 500"),
        (http_error(503), "http 503"),
        (http_error(599), "http 599"),
        (
            tool_call_protocol_error("invalid_function_name"),
            "recoverable tool call",
        ),
    ] {
        assert!(error.is_retryable(), "{label} must be retryable: {error}");
    }
    for (error, label) in [
        (fail("incomplete", "output_length"), "incomplete"),
        (fail("cancelled", "cancelled"), "cancelled"),
        (fail("protocol", "provider_error"), "protocol"),
        (
            fail("protocol", "invalid_function_name"),
            "request-side invalid function name",
        ),
        (fail("unsupported", "response_status"), "unsupported"),
        (fail("configuration", "invalid_base_url"), "configuration"),
        (fail("policy", "model_admission_refused"), "policy"),
        (http_error(400), "http 400"),
        (http_error(401), "http 401"),
        (http_error(403), "http 403"),
        (http_error(404), "http 404"),
        (http_error(422), "http 422"),
    ] {
        assert!(
            !error.is_retryable(),
            "{label} must not be retryable: {error}"
        );
    }
}

#[test]
fn common_transient_provider_error_codes_retry_without_reading_messages() {
    for code in [
        "rate_limit",
        "too_many_requests",
        "throttled",
        "concurrency_limit_exceeded",
        "too_many_concurrent_requests",
        "internal_server_error",
        "service_unavailable_error",
        "server_overloaded",
        "model_overloaded",
        "engine_overloaded",
        "server_busy",
        "gateway_timeout",
        "upstream_error",
        "bad_gateway",
        "capacity_exceeded",
        "temporarily_unavailable",
        "timeout",
        "timeout_error",
    ] {
        let error = classify_provider_error(Some(code), "provider_error");
        assert!(error.is_retryable(), "{code} must be retryable: {error}");
    }
    for code in [
        "missing_done",
        "missing_finish",
        "missing_terminal",
        "missing_stop_reason",
        "unterminated_sse_event",
        "provider_aborted",
        "plugin_exited",
    ] {
        let error = fail("incomplete", code);
        assert!(
            error.is_retryable(),
            "mid-stream incomplete {code} must be retryable"
        );
        assert_eq!(
            error.retry_policy(),
            RetryPolicy::Once,
            "mid-stream incomplete {code} must retry at most once"
        );
    }
    for code in [
        "output_length",
        "restricted_output",
        "context_window_exceeded",
    ] {
        let error = fail("incomplete", code);
        assert!(
            !error.is_retryable(),
            "semantic incomplete {code} must not be retryable"
        );
    }
    let mut headers = HeaderMap::new();
    headers.insert(reqwest::header::RETRY_AFTER, "7".parse().unwrap());
    assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));
    headers.insert(reqwest::header::RETRY_AFTER, "999".parse().unwrap());
    assert_eq!(parse_retry_after(&headers), Some(MAX_RETRY_AFTER));
}

#[tokio::test]
async fn http_400_and_413_structured_context_overflow_maps_without_leaking_body() {
    for profile in [
        Profile::OpenAi,
        Profile::DeepSeek,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        for status in [400u16, 413u16] {
            let upstream = if profile == Profile::AnthropicMessages {
                json!({"type":"error","error":{"type":"model_context_window_exceeded","message":"fixture-private"}})
            } else {
                json!({"error":{"code":"context_length_exceeded","message":"fixture-private"}})
            };
            let (base_url, server) =
                serve_once(status, upstream.to_string().into_bytes(), "").await;
            let adapter = ChatClient::new(
                ProviderConfig {
                    profile,
                    base_url,
                    ..Default::default()
                },
                "fixture-key".into(),
            )
            .unwrap();
            let body = adapter
                .build_request(
                    &[
                        json!({"role":"system","content":"sys"}),
                        json!({"role":"user","content":"hi"}),
                    ],
                    &[],
                )
                .unwrap();
            let error = adapter
                .complete(body, CancellationToken::new(), None)
                .await
                .err()
                .unwrap();
            server.await.unwrap();
            assert_eq!(error.kind(), "context", "{profile:?} {status}");
            assert_eq!(
                error.code(),
                "context_window_exceeded",
                "{profile:?} {status}"
            );
            assert_eq!(error.http_status(), Some(status));
            assert!(!error.is_retryable());
            let diagnostic = format!("{error} {error:?}");
            assert!(!diagnostic.contains("private"));
        }
    }

    // Free-form messages without a structured overflow code and empty 413 bodies
    // must remain generic HTTP status failures.
    for (status, payload) in [
        (
            400u16,
            br#"{"error":{"type":"invalid_request_error","message":"prompt is too long: context_length_exceeded"}}"#.to_vec(),
        ),
        (413u16, Vec::new()),
    ] {
        let (base_url, server) = serve_once(status, payload, "").await;
        let adapter = local_client(base_url);
        let body = adapter
            .build_request(&[json!({"role":"user","content":"hi"})], &[])
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        server.await.unwrap();
        assert_eq!(error.kind(), "http");
        assert_eq!(error.code(), "http_status");
        assert_eq!(error.http_status(), Some(status));
        assert!(!error.is_retryable());
    }

    // Auth error bodies (401/403) must never be read even if the body hangs.
    for status in [401u16, 403u16] {
        let chunks = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(status)
                .body(reqwest::Body::wrap_stream(chunks))
                .unwrap(),
        );
        let error = tokio::time::timeout(
            Duration::from_millis(200),
            inference_http_error(
                response,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(5),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("401/403 must not read response body");
        assert_eq!(error.kind(), "http");
        assert_eq!(error.code(), "http_status");
        assert_eq!(error.http_status(), Some(status));
    }

    // Oversized 400/413 bodies (> 4 KiB) must fall back to plain http_status,
    // and 429 with context_length_exceeded must not classify as context overflow.
    let huge_400 = format!(
        "{{\"error\":{{\"code\":\"context_length_exceeded\",\"pad\":\"{}\"}}}}",
        "x".repeat(4200)
    )
    .into_bytes();
    for (status, payload, expected_retryable) in [
        (400u16, huge_400.clone(), false),
        (413u16, huge_400, false),
        (
            429u16,
            br#"{"error":{"code":"context_length_exceeded","message":"fixture-private"}}"#.to_vec(),
            true,
        ),
    ] {
        let (base_url, server) = serve_once(status, payload, "").await;
        let adapter = local_client(base_url);
        let body = adapter
            .build_request(&[json!({"role":"user","content":"hi"})], &[])
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        server.await.unwrap();
        assert_eq!(error.kind(), "http");
        assert_eq!(error.code(), "http_status");
        assert_eq!(error.http_status(), Some(status));
        assert_eq!(error.is_retryable(), expected_retryable);
    }

    for code in ["context_length_exceeded", "model_context_window_exceeded"] {
        let error = classify_provider_error(Some(code), "provider_error");
        assert_eq!(error.kind(), "context");
        assert_eq!(error.code(), "context_window_exceeded");
        assert!(!error.is_retryable());
    }
}

#[test]
fn chat_sse_ignores_empty_json_keepalive_objects() {
    let mut collector = Collector::new(Profile::OpenAi);
    collector
        .data("{}")
        .expect("empty keepalive object should be ignored");
    collector
        .data(r#"{"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}"#)
        .expect("real chunk should parse");
    collector.data("[DONE]").expect("done marker");
    assert!(collector.done);
    assert_eq!(collector.finish.as_deref(), Some("stop"));
    assert_eq!(collector.message()["content"], "ok");
}
