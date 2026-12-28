use super::*;
use crate::providers::chat::{AnthropicThinking, ModelEndpointSupport, RetryPolicy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Test-only unwrap for Result values whose Ok side intentionally has no
/// Debug implementation (Completion carries provider text).
trait UnwrapFailure<E> {
    fn unwrap_failure(self) -> E;
}

impl<T, E> UnwrapFailure<E> for Result<T, E> {
    fn unwrap_failure(self) -> E {
        match self {
            Ok(_) => panic!("expected an error"),
            Err(error) => error,
        }
    }
}

fn config() -> ProviderConfig {
    ProviderConfig {
        profile: Profile::AnthropicMessages,
        base_url: "https://api.anthropic.com/v1".into(),
        model: "claude-test".into(),
        max_output_tokens: 128,
        connect_timeout_ms: 1000,
        idle_timeout_ms: 2000,
        total_timeout_ms: 5000,
        ..ProviderConfig::default()
    }
}

fn system() -> Value {
    json!({ "role": "system", "content": "Be useful." })
}

#[test]
fn explicit_anthropic_adaptive_and_budgeted_request_configuration() {
    let mut value = serde_json::to_value(config()).unwrap();
    value["anthropic_thinking"] = json!({"type":"adaptive"});
    value["reasoning_effort"] = json!("high");
    let selected: ProviderConfig = serde_json::from_value(value).unwrap();
    let body = build_request(&selected, &[system(), user("think explicitly")], &tools()).unwrap();
    assert_eq!(body["thinking"], json!({"type":"adaptive"}));
    assert_eq!(body["output_config"], json!({"effort":"high"}));
    validate_body(&selected, &body).unwrap();
    assert!(
        serde_json::to_value(config())
            .unwrap()
            .get("anthropic_thinking")
            .is_none()
    );
    for effort in [
        None,
        Some("low"),
        Some("medium"),
        Some("high"),
        Some("xhigh"),
        Some("max"),
    ] {
        let manual = ProviderConfig {
            anthropic_thinking: Some(AnthropicThinking::Enabled {
                budget_tokens: 1024,
            }),
            reasoning_effort: effort.map(str::to_owned),
            max_output_tokens: 2048,
            ..selected.clone()
        };
        let body = build_request(&manual, &[system(), user("manual")], &tools()).unwrap();
        assert_eq!(
            body["thinking"],
            json!({"type":"enabled","budget_tokens":1024})
        );
        assert_eq!(
            body["output_config"].get("effort").and_then(Value::as_str),
            effort
        );
        validate_body(&manual, &body).unwrap();
    }
    for budget in [0, 1023, 2048, u32::MAX] {
        let manual = ProviderConfig {
            anthropic_thinking: Some(AnthropicThinking::Enabled {
                budget_tokens: budget,
            }),
            max_output_tokens: 2048,
            ..selected.clone()
        };
        assert_eq!(
            manual.validate().unwrap_err().code(),
            "anthropic_thinking_budget"
        );
    }
    for mode in [
        json!({"type":"adaptive","budget_tokens":1024}),
        json!({"type":"adaptive","future":null}),
        json!({"type":"enabled"}),
        json!({"type":"enabled","budget_tokens":1024,"future":null}),
        json!({"type":"enabled","budget_tokens":1024.5}),
        json!({"type":"disabled"}),
    ] {
        assert!(
            serde_json::from_value::<AnthropicThinking>(mode.clone()).is_err(),
            "{mode}"
        );
    }
    for effort in ["none", "minimal", "ultra", ""] {
        assert!(
            ProviderConfig {
                reasoning_effort: Some(effort.into()),
                ..selected.clone()
            }
            .validate()
            .is_err()
        );
    }
}

fn user(content: &str) -> Value {
    json!({ "role": "user", "content": content })
}

fn assistant(content: &str) -> Value {
    json!({ "role": "assistant", "content": content })
}

fn assistant_call(call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": call_id,
            "type": "function",
            "function": { "name": name, "arguments": arguments },
        }],
    })
}

fn tool_result(call_id: &str, content: &str) -> Value {
    json!({ "role": "tool", "tool_call_id": call_id, "content": content })
}

fn tools() -> Vec<Value> {
    vec![
        json!({ "type": "function", "function": {
            "name": "lookup", "description": "Look up a value",
            "parameters": { "type": "object", "properties": { "q": { "type": "string" } } }
        } }),
        json!({ "type": "function", "function": {
            "name": "write_value", "parameters": { "type": "object" }
        } }),
    ]
}

fn event(name: Option<&str>, value: Value) -> SseEvent {
    SseEvent {
        event: name.map(str::to_owned),
        data: value.to_string(),
    }
}

fn raw(name: Option<&str>, data: &str) -> SseEvent {
    SseEvent {
        event: name.map(str::to_owned),
        data: data.to_owned(),
    }
}

fn start(usage: Value) -> SseEvent {
    event(
        Some("message_start"),
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_test",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": "claude-wire",
                "usage": usage,
            }
        }),
    )
}

fn text_start(index: u64) -> SseEvent {
    event(
        Some("content_block_start"),
        json!({
            "type": "content_block_start",
            "index": index,
            "content_block": { "type": "text", "text": "" },
        }),
    )
}

fn text_delta(index: u64, text: &str) -> SseEvent {
    event(
        Some("content_block_delta"),
        json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "text_delta", "text": text },
        }),
    )
}

fn tool_start(index: u64, id: &str, name: &str, input: Value) -> SseEvent {
    event(
        Some("content_block_start"),
        json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {
                "type": "tool_use", "id": id, "name": name, "input": input,
            },
        }),
    )
}

fn json_delta(index: u64, partial: &str) -> SseEvent {
    event(
        Some("content_block_delta"),
        json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "input_json_delta", "partial_json": partial },
        }),
    )
}

fn block_stop(index: u64) -> SseEvent {
    event(
        Some("content_block_stop"),
        json!({ "type": "content_block_stop", "index": index }),
    )
}

fn delta(stop_reason: Value, usage: Value) -> SseEvent {
    event(
        Some("message_delta"),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": null },
            "usage": usage,
        }),
    )
}

fn stop() -> SseEvent {
    event(Some("message_stop"), json!({ "type": "message_stop" }))
}

fn text_reply(text: &str, stop_reason: &str, usage: Value) -> Vec<SseEvent> {
    vec![
        start(json!({ "input_tokens": 3, "output_tokens": 1 })),
        text_start(0),
        text_delta(0, text),
        block_stop(0),
        delta(json!(stop_reason), usage),
        stop(),
    ]
}

fn collect(events: Vec<SseEvent>) -> Result<Completion, ProviderError> {
    let mut collector = Collector::new();
    for event in events {
        collector.event(&event)?;
        if collector.terminal {
            break;
        }
    }
    collector.complete()
}

// ---------------------------------------------------------------------------
// Profile, endpoint and configuration
// ---------------------------------------------------------------------------

#[test]
fn profile_serde_endpoint_and_reasoning_are_independent_from_chat() {
    assert_eq!(
        serde_json::to_value(Profile::AnthropicMessages).unwrap(),
        "anthropic_messages"
    );
    let parsed: ProviderConfig =
        serde_json::from_value(json!({ "profile": "anthropic_messages" })).unwrap();
    assert_eq!(parsed.profile, Profile::AnthropicMessages);
    assert_eq!(
        serde_json::to_value(parsed).unwrap()["profile"],
        "anthropic_messages"
    );
    // Existing profile bytes keep their meaning.
    assert_eq!(serde_json::to_value(Profile::OpenAi).unwrap(), "open_ai");
    assert_eq!(
        serde_json::to_value(Profile::DeepSeek).unwrap(),
        "deep_seek"
    );
    assert_eq!(
        serde_json::to_value(Profile::OpenAiResponses).unwrap(),
        "open_ai_responses"
    );
    assert!(serde_json::from_value::<Profile>(json!("anthropic_messages_v2")).is_err());

    for (base, expected) in [
        ("https://api.anthropic.com/v1", "/v1/messages"),
        ("https://api.anthropic.com/v1/", "/v1/messages"),
        ("https://api.anthropic.com/v1/messages", "/v1/messages"),
        ("https://api.anthropic.com/v1/messages/", "/v1/messages"),
        ("https://api.anthropic.com", "/v1/messages"),
        ("https://api.anthropic.com/", "/v1/messages"),
        ("https://gateway.example", "/v1/messages"),
        ("https://gateway.example/messages", "/messages"),
        (
            "https://gateway.example/custom/messages",
            "/custom/messages",
        ),
    ] {
        let mut adapter = config();
        adapter.base_url = base.into();
        assert_eq!(adapter.endpoint().unwrap().path(), expected, "{base}");
        adapter.validate().unwrap();
    }
    // Chat and Responses endpoint rules are untouched.
    let chat = ProviderConfig {
        profile: Profile::OpenAi,
        base_url: "https://api.openai.com/v1".into(),
        ..config()
    };
    assert_eq!(chat.endpoint().unwrap().path(), "/v1/chat/completions");
    let responses = ProviderConfig {
        profile: Profile::OpenAiResponses,
        base_url: "https://api.openai.com/v1".into(),
        ..config()
    };
    assert_eq!(responses.endpoint().unwrap().path(), "/v1/responses");

    for reasoning in [
        ProviderConfig {
            thinking: Some(true),
            ..config()
        },
        ProviderConfig {
            reasoning_effort: Some("high".into()),
            ..config()
        },
    ] {
        let error = reasoning.validate().unwrap_failure();
        assert_eq!(error.kind(), "unsupported");
        assert_eq!(error.code(), "anthropic_messages_reasoning_configuration");
        assert!(!format!("{error:?}").contains("high"));
    }
    config().validate().unwrap();
}

// ---------------------------------------------------------------------------
// Request projection
// ---------------------------------------------------------------------------

#[test]
fn build_request_text_is_deterministic_and_uses_top_level_system() {
    let messages = vec![system(), user("hello"), assistant("hi there")];
    let body = build_request(&config(), &messages, &[]).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "claude-test",
            "max_tokens": 128,
            "stream": true,
            "system": "Be useful.",
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hello" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "hi there" }] },
            ],
        })
    );
    for forbidden in [
        "stream_options",
        "n",
        "thinking",
        "tool_choice",
        "max_completion_tokens",
        "instructions",
        "input",
        "temperature",
    ] {
        assert!(body.get(forbidden).is_none(), "{forbidden}");
    }
    assert_eq!(build_request(&config(), &messages, &[]).unwrap(), body);
    assert!(body["messages"].as_array().unwrap().len() == 2);
}

#[test]
fn build_request_merges_consecutive_roles_and_rejects_system_messages() {
    let merged = build_request(
        &config(),
        &[
            system(),
            user("first"),
            user("second"),
            assistant("third"),
            assistant("fourth"),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(
        merged["messages"],
        json!([
            { "role": "user", "content": [
                { "type": "text", "text": "first" },
                { "type": "text", "text": "second" },
            ] },
            { "role": "assistant", "content": [
                { "type": "text", "text": "third" },
                { "type": "text", "text": "fourth" },
            ] },
        ])
    );

    let cases: Vec<(Vec<Value>, &str)> = vec![
        (Vec::new(), "empty_messages"),
        (vec![user("x")], "missing_system_message"),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "system", "content": "again" }),
            ],
            "duplicate_system_message",
        ),
        (
            vec![json!({ "role": "system", "content": "x", "extra": 1 })],
            "unknown_message_field",
        ),
        (vec![system()], "missing_user_message"),
        (vec![system(), user("x"), user("")], "empty_text_block"),
        (
            vec![system(), json!({ "role": "user", "content": 7 })],
            "message_content_type",
        ),
        (
            vec![system(), json!({ "role": "user" })],
            "missing_message_content",
        ),
        (
            vec![
                system(),
                json!({ "role": "system", "content": "x" }),
                user("y"),
            ],
            "duplicate_system_message",
        ),
        (
            vec![system(), json!({ "role": "assistant", "content": "" })],
            "empty_assistant_content",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": "" }),
            ],
            "empty_assistant_content",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": null }),
            ],
            "empty_assistant_content",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": "y", "reasoning_content": "hidden" }),
            ],
            "incompatible_history_reasoning_content",
        ),
    ];
    for (messages, code) in cases {
        let error = build_request(&config(), &messages, &[]).unwrap_failure();
        assert_eq!(error.code(), code, "{messages:?}");
    }
}

#[test]
fn build_request_preserves_assistant_first_history_with_protocol_placeholder() {
    let body = build_request(
        &config(),
        &[system(), assistant("previous answer"), user("next")],
        &[],
    )
    .unwrap();
    assert_eq!(
        body["messages"],
        json!([
            { "role": "user", "content": [{ "type": "text", "text": "(empty)" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "previous answer" }] },
            { "role": "user", "content": [{ "type": "text", "text": "next" }] },
        ])
    );
    validate_body(&config(), &body).unwrap();

    let summary = crate::compaction::l2_summary_message("short goal", &config());
    let body = build_request(&config(), &[system(), summary, user("continue")], &[]).unwrap();
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["text"], "(empty)");
    assert_eq!(body["messages"][1]["role"], "assistant");
    assert_eq!(
        body["messages"][1]["content"][0]["text"],
        format!("{}\nshort goal", crate::compaction::L2_SUMMARY_PREFIX)
    );
    assert!(body["messages"][1].get("reasoning_content").is_none());
    validate_body(&config(), &body).unwrap();

    let assistant_only = build_request(&config(), &[system(), assistant("leading")], &[]).unwrap();
    assert_eq!(
        assistant_only["messages"][0]["content"][0]["text"],
        "(empty)"
    );
    assert_eq!(assistant_only["messages"][1]["role"], "assistant");
}

#[test]
fn build_request_maps_tools_to_input_schema_in_order() {
    let body = build_request(&config(), &[system(), user("hi")], &tools()).unwrap();
    assert_eq!(
        body["tools"],
        json!([
            {
                "name": "lookup",
                "description": "Look up a value",
                "input_schema": {
                    "type": "object",
                    "properties": { "q": { "type": "string" } },
                },
            },
            {
                "name": "write_value",
                "input_schema": { "type": "object" },
            },
        ])
    );
    assert!(body["tools"][0].get("function").is_none());
    assert!(body["tools"][0].get("parameters").is_none());
    let without = build_request(&config(), &[system(), user("hi")], &[]).unwrap();
    assert!(without.get("tools").is_none());
    assert!(without.get("tool_choice").is_none());

    for (tools, code) in [
        (
            vec![json!({ "type": "function", "function": {
                "name": "missing_schema",
            } })],
            "function_schema_must_be_object",
        ),
        (
            vec![
                json!({ "type": "function", "function": {
                    "name": "dup", "parameters": { "type": "object" },
                } }),
                json!({ "type": "function", "function": {
                    "name": "dup", "parameters": { "type": "object" },
                } }),
            ],
            "invalid_or_duplicate_function_name",
        ),
        (
            vec![json!({ "type": "function", "function": {
                "name": "bad name", "parameters": { "type": "object" },
            } })],
            "invalid_or_duplicate_function_name",
        ),
    ] {
        let error = build_request(&config(), &[system(), user("hi")], &tools).unwrap_failure();
        assert_eq!(error.code(), code, "{tools:?}");
    }
}

#[test]
fn build_request_maps_tool_use_and_grouped_tool_results() {
    let messages = vec![
        system(),
        user("find it"),
        json!({
            "role": "assistant",
            "content": "Checking",
            "tool_calls": [
                { "id": "call_a", "type": "function",
                  "function": { "name": "lookup", "arguments": "{\"q\":1}" } },
                { "id": "call_b", "type": "function",
                  "function": { "name": "write_value", "arguments": "{}" } },
            ],
        }),
        tool_result("call_a", "result a"),
        tool_result("call_b", "result b"),
        user("thanks"),
        assistant("done"),
    ];
    let body = build_request(&config(), &messages, &[]).unwrap();
    assert_eq!(
        body["messages"],
        json!([
            { "role": "user", "content": [{ "type": "text", "text": "find it" }] },
            { "role": "assistant", "content": [
                { "type": "text", "text": "Checking" },
                { "type": "tool_use", "id": "call_a", "name": "lookup", "input": { "q": 1 } },
                { "type": "tool_use", "id": "call_b", "name": "write_value", "input": {} },
            ] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "call_a", "content": "result a" },
                { "type": "tool_result", "tool_use_id": "call_b", "content": "result b" },
                { "type": "text", "text": "thanks" },
            ] },
            { "role": "assistant", "content": [{ "type": "text", "text": "done" }] },
        ])
    );

    let cases: Vec<(Vec<Value>, &str)> = vec![
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_a", "type": "function",
                    "function": { "name": "lookup", "arguments": "not-json" },
                }] }),
            ],
            "invalid_tool_arguments",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_a", "type": "function",
                    "function": { "name": "lookup", "arguments": "[1]" },
                }] }),
            ],
            "tool_arguments_must_be_object",
        ),
        (
            vec![system(), tool_result("orphan", "x")],
            "orphan_or_duplicate_tool_result",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call_a", "type": "function",
                      "function": { "name": "lookup", "arguments": "{}" } },
                    { "id": "call_a", "type": "function",
                      "function": { "name": "lookup", "arguments": "{}" } },
                ] }),
            ],
            "duplicate_tool_call_id",
        ),
        (
            vec![
                system(),
                user("x"),
                assistant_call("call_a", "lookup", "{}"),
                user("too early"),
            ],
            "unresolved_tool_results",
        ),
        (
            vec![
                system(),
                user("x"),
                assistant_call("call_a", "lookup", "{}"),
            ],
            "unresolved_tool_results",
        ),
        (
            vec![
                system(),
                user("x"),
                assistant_call("call_a", "lookup", "{}"),
                tool_result("call_b", "wrong"),
            ],
            "orphan_or_duplicate_tool_result",
        ),
        (
            vec![
                system(),
                user("x"),
                assistant_call("call_a", "lookup", "{}"),
                tool_result("call_a", "ok"),
                assistant_call("call_a", "lookup", "{}"),
            ],
            "duplicate_tool_call_id",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_a", "type": "custom",
                    "function": { "name": "lookup", "arguments": "{}" },
                }] }),
            ],
            "tool_type",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_a", "type": "function",
                    "function": { "name": "lookup", "arguments": "{}", "extra": 1 },
                }] }),
            ],
            "unknown_function_call_field",
        ),
        (
            vec![
                system(),
                user("x"),
                json!({ "role": "tool", "tool_call_id": "call_a", "content": null }),
            ],
            "orphan_or_duplicate_tool_result",
        ),
    ];
    for (messages, code) in cases {
        let error = build_request(&config(), &messages, &[]).unwrap_failure();
        assert_eq!(error.code(), code, "{messages:?}");
    }
}

// ---------------------------------------------------------------------------
// Frozen-body validation
// ---------------------------------------------------------------------------

fn canonical_body() -> Value {
    build_request(
        &config(),
        &[
            system(),
            user("find it"),
            assistant_call("call_a", "lookup", "{\"q\":1}"),
            tool_result("call_a", "result a"),
            assistant("done"),
        ],
        &tools(),
    )
    .unwrap()
}

#[test]
fn validate_body_accepts_canonical_and_rejects_closed_world_mutations() {
    let canonical = canonical_body();
    validate_body(&config(), &canonical).unwrap();

    let mut cases: Vec<(Value, &str)> = Vec::new();
    let mut extra = canonical.clone();
    extra["unknown"] = json!(true);
    cases.push((extra, "noncanonical_request_body"));
    let mut wrong_model = canonical.clone();
    wrong_model["model"] = json!("other");
    cases.push((wrong_model, "noncanonical_request_body"));
    let mut wrong_tokens = canonical.clone();
    wrong_tokens["max_tokens"] = json!(1);
    cases.push((wrong_tokens, "noncanonical_request_body"));
    let mut not_stream = canonical.clone();
    not_stream["stream"] = json!(false);
    cases.push((not_stream, "noncanonical_request_body"));
    let mut bad_system = canonical.clone();
    bad_system["system"] = json!(7);
    cases.push((bad_system, "noncanonical_request_body"));
    let mut no_system = canonical.clone();
    no_system.as_object_mut().unwrap().remove("system");
    cases.push((no_system, "noncanonical_request_body"));
    let mut no_messages = canonical.clone();
    no_messages.as_object_mut().unwrap().remove("messages");
    cases.push((no_messages, "invalid_request_messages"));
    let mut empty_messages = canonical.clone();
    empty_messages["messages"] = json!([]);
    cases.push((empty_messages, "invalid_request_messages"));
    let mut wrong_first = canonical.clone();
    wrong_first["messages"][0]["role"] = json!("assistant");
    cases.push((wrong_first, "invalid_message_sequence"));
    let mut empty_text = canonical.clone();
    empty_text["messages"][0]["content"][0]["text"] = json!("");
    cases.push((empty_text, "empty_text_block"));
    let mut unknown_block = canonical.clone();
    unknown_block["messages"][0]["content"][0]["type"] = json!("image");
    cases.push((unknown_block, "image_input_not_enabled"));
    let mut bad_input = canonical.clone();
    bad_input["messages"][1]["content"][0]["input"] = json!([1]);
    cases.push((bad_input, "tool_arguments_must_be_object"));
    let mut orphan = canonical.clone();
    orphan["messages"][2]["content"][0]["tool_use_id"] = json!("unknown");
    cases.push((orphan, "orphan_or_duplicate_tool_result"));
    let mut result_after_text = canonical.clone();
    result_after_text["messages"][2]["content"] = json!([
        { "type": "text", "text": "early" },
        { "type": "tool_result", "tool_use_id": "call_a", "content": "late" },
    ]);
    cases.push((result_after_text, "unresolved_tool_results"));
    let mut unresolved = canonical.clone();
    unresolved["messages"][2] = json!({ "role": "user", "content": [
        { "type": "text", "text": "no result" }
    ] });
    cases.push((unresolved, "unresolved_tool_results"));
    let mut message_extra = canonical.clone();
    message_extra["messages"][0]["extra"] = json!(1);
    cases.push((message_extra, "unknown_message_field"));
    let mut block_extra = canonical.clone();
    block_extra["messages"][1]["content"][0]["extra"] = json!(1);
    cases.push((block_extra, "unknown_content_block_field"));
    let mut bad_name = canonical.clone();
    bad_name["messages"][1]["content"][0]["name"] = json!("bad name");
    cases.push((bad_name, "invalid_function_name"));
    let mut empty_tools = canonical.clone();
    empty_tools["tools"] = json!([]);
    cases.push((empty_tools, "invalid_request_tools"));
    let mut bad_schema = canonical.clone();
    bad_schema["tools"][0]
        .as_object_mut()
        .unwrap()
        .remove("input_schema");
    cases.push((bad_schema, "function_schema_must_be_object"));
    let mut tool_extra = canonical.clone();
    tool_extra["tools"][0]["extra"] = json!(1);
    cases.push((tool_extra, "unknown_tool_definition_field"));
    let mut duplicate_tool = canonical.clone();
    duplicate_tool["tools"][1]["name"] = json!("lookup");
    cases.push((duplicate_tool, "invalid_or_duplicate_function_name"));
    let mut noncanonical_tool = canonical.clone();
    noncanonical_tool["tools"][0]["strict"] = json!(false);
    cases.push((noncanonical_tool, "unknown_tool_definition_field"));
    for (body, code) in cases {
        let error = validate_body(&config(), &body).unwrap_failure();
        assert_eq!(error.code(), code, "{body}");
    }
    let error = validate_body(&config(), &Value::Null).unwrap_failure();
    assert_eq!(error.code(), "invalid_request_body");
    let mut no_tools = canonical.clone();
    no_tools.as_object_mut().unwrap().remove("tools");
    validate_body(&config(), &no_tools).unwrap();
}

// ---------------------------------------------------------------------------
// SSE text, usage and terminal handling
// ---------------------------------------------------------------------------

#[test]
fn stream_text_appends_blocks_and_normalizes_usage_without_aliases() {
    let completion = collect(vec![
        start(json!({
            "input_tokens": 10,
            "cache_read_input_tokens": 3,
            "cache_creation_input_tokens": 2,
            "output_tokens": 1,
        })),
        event(Some("ping"), json!({ "type": "ping" })),
        text_start(0),
        text_delta(0, "Hel"),
        text_delta(0, "lo"),
        block_stop(0),
        text_start(1),
        text_delta(1, " there"),
        block_stop(1),
        delta(
            json!("end_turn"),
            json!({
                "output_tokens": 5,
                "input_tokens": null,
                "cache_read_input_tokens": null,
            }),
        ),
        stop(),
    ])
    .unwrap();
    assert_eq!(completion.message["content"], "Hello there");
    assert_eq!(completion.finish_reason, "stop");
    assert!(completion.message.get("tool_calls").is_none());
    assert_eq!(
        completion.usage,
        Some(json!({
            "prompt_tokens": 15,
            "completion_tokens": 5,
            "total_tokens": 20,
            "prompt_cache_hit_tokens": 3,
        }))
    );
    let usage = completion.usage.unwrap();
    for alias in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "prompt_tokens_details",
    ] {
        assert!(usage.get(alias).is_none(), "{alias}");
    }
    assert_eq!(completion.metadata["profile"], "anthropic_messages");
    assert_eq!(completion.metadata["usage_state"], "value");
    assert_eq!(completion.metadata["message"]["id"], "msg_test");
    assert_eq!(completion.metadata["message"]["model"], "claude-wire");

    // Unknown extension frames and [DONE] are ignored but never terminal.
    let extension = collect(vec![
        start(json!(null)),
        event(
            Some("future.event"),
            json!({ "type": "future.event", "x": 1 }),
        ),
        event(None, json!({ "type": "future.event" })),
        raw(None, "[DONE]"),
        raw(None, ""),
        raw(None, "{}"),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(json!("stop_sequence"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(extension.message["content"], "ok");
    assert_eq!(extension.usage, None);
    assert_eq!(extension.metadata["usage_state"], "missing");
}

#[test]
fn stream_tool_use_accumulates_input_json_and_deltas_win() {
    let completion = collect(vec![
        start(json!({ "input_tokens": 1, "output_tokens": 1 })),
        tool_start(0, "toolu_1", "lookup", json!({})),
        json_delta(0, "{\"q\":"),
        json_delta(0, "1}"),
        block_stop(0),
        delta(json!("tool_use"), json!({ "output_tokens": 2 })),
        stop(),
    ])
    .unwrap();
    assert_eq!(completion.message["content"], Value::Null);
    assert_eq!(completion.finish_reason, "tool_calls");
    assert_eq!(
        completion.message["tool_calls"],
        json!([{
            "id": "toolu_1",
            "type": "function",
            "function": { "name": "lookup", "arguments": "{\"q\":1}" },
        }])
    );

    // Text before a tool_use block is preserved independently.
    let mixed = collect(vec![
        start(json!(null)),
        text_start(0),
        text_delta(0, "thinking"),
        block_stop(0),
        tool_start(1, "toolu_2", "lookup", json!({ "q": 2 })),
        block_stop(1),
        delta(json!("tool_use"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(mixed.message["content"], "thinking");
    assert_eq!(
        mixed.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":2}"
    );

    // A complete start input and identical deltas agree; they are not doubled.
    let agreeing = collect(vec![
        start(json!(null)),
        tool_start(0, "toolu_3", "lookup", json!({ "q": 3 })),
        json_delta(0, "{\"q\":3}"),
        block_stop(0),
        delta(json!("tool_use"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(
        agreeing.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":3}"
    );

    for (events, code) in [
        (
            vec![
                start(json!(null)),
                tool_start(0, "toolu_4", "lookup", json!({ "q": 4 })),
                json_delta(0, "{\"q\":4"),
                block_stop(0),
                delta(json!("tool_use"), json!(null)),
                stop(),
            ],
            "invalid_tool_arguments",
        ),
        (
            vec![
                start(json!(null)),
                tool_start(0, "toolu_5", "lookup", json!({})),
                json_delta(0, "[1]"),
                block_stop(0),
                delta(json!("tool_use"), json!(null)),
                stop(),
            ],
            "tool_arguments_must_be_object",
        ),
        (
            vec![
                start(json!(null)),
                tool_start(0, "toolu_6", "lookup", json!({ "q": 1 })),
                json_delta(0, "{\"q\":2}"),
                block_stop(0),
                delta(json!("tool_use"), json!(null)),
                stop(),
            ],
            "conflicting_tool_arguments",
        ),
        (
            vec![
                start(json!(null)),
                tool_start(0, "toolu_7", "lookup", json!({})),
                stop(),
            ],
            "unclosed_content_block",
        ),
    ] {
        let error = collect(events).unwrap_failure();
        assert_eq!(error.kind(), "protocol", "{code}");
        assert_eq!(error.code(), code);
    }
}

fn block_start(index: u64, block: Value) -> SseEvent {
    event(
        Some("content_block_start"),
        json!({"type":"content_block_start","index":index,"content_block":block}),
    )
}

fn block_delta(index: u64, delta: Value) -> SseEvent {
    event(
        Some("content_block_delta"),
        json!({"type":"content_block_delta","index":index,"delta":delta}),
    )
}

#[test]
fn text_stream_accepts_unsolicited_reasoning_and_initial_text_without_replaying_reasoning() {
    let reply = collect(vec![
        start(json!(null)),
        block_start(
            0,
            json!({"type":"thinking","thinking":"internal ","signature":null}),
        ),
        block_delta(0, json!({"type":"thinking_delta","thinking":"thinking"})),
        block_delta(
            0,
            json!({"type":"signature_delta","signature":"opaque signature"}),
        ),
        block_stop(0),
        block_start(1, json!({"type":"redacted_thinking","data":"opaque data"})),
        block_stop(1),
        block_start(2, json!({"type":"text","text":"normal "})),
        text_delta(2, "reply"),
        block_stop(2),
        delta(json!("end_turn"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(
        reply.message,
        json!({"role":"assistant","content":"normal reply"})
    );
    let body = build_request(
        &config(),
        &[
            json!({"role":"system","content":"base"}),
            json!({"role":"user","content":"first"}),
            reply.message,
            json!({"role":"user","content":"continue"}),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(
        body["messages"][1]["content"],
        json!([{"type":"text","text":"normal reply"}])
    );
    assert!(body.get("thinking").is_none());
    assert!(body.get("tools").is_none());
}

#[test]
fn unsolicited_reasoning_does_not_change_client_tool_pairing() {
    let reply = collect(vec![
        start(json!(null)),
        block_start(0, json!({"type":"thinking"})),
        block_delta(
            0,
            json!({"type":"thinking_delta","thinking":"not a tool call"}),
        ),
        block_stop(0),
        tool_start(1, "call_safe", "file_search", json!({})),
        json_delta(1, r#"{"query":"sample"}"#),
        block_stop(1),
        delta(json!("tool_use"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(reply.finish_reason, "tool_calls");
    assert_eq!(reply.message["tool_calls"].as_array().unwrap().len(), 1);
    assert_eq!(reply.message["tool_calls"][0]["id"], "call_safe");
    assert_eq!(
        reply.message["tool_calls"][0]["function"]["arguments"],
        r#"{"query":"sample"}"#
    );
    assert!(reply.message["content"].is_null());
}

#[test]
fn stream_strict_block_pairing_and_event_types_fail_closed() {
    let cases: Vec<(Vec<SseEvent>, &str, &str)> = vec![
        (
            vec![text_start(0)],
            "protocol",
            "event_before_message_start",
        ),
        (
            vec![start(json!(null)), start(json!(null))],
            "protocol",
            "duplicate_message_start",
        ),
        (
            vec![
                start(json!(null)),
                event(
                    Some("content_block_start"),
                    json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "server_tool_use", "id": "server_only" } }),
                ),
            ],
            "unsupported",
            "content_block_type",
        ),
        (
            vec![
                start(json!(null)),
                event(
                    Some("content_block_start"),
                    json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": {"value":"invalid"} } }),
                ),
            ],
            "protocol",
            "invalid_text_start",
        ),
        (
            vec![start(json!(null)), text_start(0), text_start(0)],
            "protocol",
            "unexpected_block_index",
        ),
        (
            vec![
                start(json!(null)),
                text_start(0),
                text_start(1),
                block_stop(1),
                text_delta(1, "late"),
            ],
            "protocol",
            "unexpected_block_index",
        ),
        (
            vec![
                start(json!(null)),
                text_start(0),
                text_start(1),
                block_stop(1),
                stop(),
            ],
            "protocol",
            "unclosed_content_block",
        ),
        (
            vec![
                start(json!(null)),
                text_start(0),
                tool_start(1, "call_b", "lookup", json!({})),
                text_delta(1, "wrong block"),
            ],
            "unsupported",
            "delta_type",
        ),
        (
            vec![
                start(json!(null)),
                delta(json!("end_turn"), json!(null)),
                text_start(0),
            ],
            "protocol",
            "content_block_after_message_delta",
        ),
        (
            vec![
                start(json!(null)),
                event(
                    Some("content_block_start"),
                    json!({ "type": "content_block_start", "index": 2,
                        "content_block": { "type": "text", "text": "" } }),
                ),
            ],
            "protocol",
            "unexpected_block_index",
        ),
        (
            vec![start(json!(null)), text_start(0), block_stop(1)],
            "protocol",
            "unexpected_block_index",
        ),
        (
            vec![
                start(json!(null)),
                text_start(0),
                block_stop(0),
                text_delta(0, "late"),
            ],
            "protocol",
            "delta_without_content_block",
        ),
        (
            vec![start(json!(null)), block_stop(0)],
            "protocol",
            "stop_without_content_block",
        ),
        (
            vec![start(json!(null)), text_start(0), json_delta(0, "{}")],
            "unsupported",
            "delta_type",
        ),
        (
            vec![
                start(json!(null)),
                text_start(0),
                event(
                    Some("content_block_delta"),
                    json!({ "type": "content_block_delta", "index": 0,
                        "delta": { "type": "thinking_delta", "thinking": "x" } }),
                ),
            ],
            "unsupported",
            "delta_type",
        ),
        (
            vec![
                start(json!(null)),
                event(
                    Some("content_block_start"),
                    json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "tool_use", "id": "toolu_8",
                            "name": "bad name", "input": {} } }),
                ),
            ],
            "protocol",
            "invalid_function_name",
        ),
        (
            vec![
                start(json!(null)),
                tool_start(0, "toolu_9", "lookup", json!({})),
                block_stop(0),
                tool_start(1, "toolu_9", "lookup", json!({})),
            ],
            "protocol",
            "duplicate_tool_use_id",
        ),
        (
            vec![
                start(json!(null)),
                text_start(0),
                block_stop(0),
                event(
                    Some("message_delta"),
                    json!({ "type": "content_block_start", "index": 1,
                        "content_block": { "type": "text", "text": "" } }),
                ),
            ],
            "protocol",
            "event_type_mismatch",
        ),
        (vec![raw(None, "not-json")], "protocol", "invalid_json"),
        (
            vec![event(None, json!({ "no": "type" }))],
            "protocol",
            "missing_event_type",
        ),
        (
            vec![start(json!({ "input_tokens": "ten" }))],
            "protocol",
            "invalid_usage",
        ),
    ];
    for (events, kind, code) in cases {
        let error = collect(events).unwrap_failure();
        assert_eq!(error.kind(), kind, "{code}");
        assert_eq!(error.code(), code);
        if matches!(code, "invalid_function_name" | "duplicate_tool_use_id") {
            assert_eq!(error.retry_policy(), RetryPolicy::Once, "{code}");
        }
        assert!(error.partial().is_some(), "{code}");
    }
}

#[test]
fn stream_message_start_shape_is_strict() {
    let nonempty = collect(vec![event(
        Some("message_start"),
        json!({ "type": "message_start", "message": {
            "role": "assistant", "content": [{ "type": "text", "text": "full" }]
        } }),
    )])
    .unwrap_failure();
    assert_eq!(nonempty.code(), "nonempty_message_start");
    let wrong_role = collect(vec![event(
        Some("message_start"),
        json!({ "type": "message_start", "message": {
            "role": "user", "content": []
        } }),
    )])
    .unwrap_failure();
    assert_eq!(wrong_role.code(), "invalid_message_role");
    let missing = collect(vec![event(
        Some("message_start"),
        json!({ "type": "message_start" }),
    )])
    .unwrap_failure();
    assert_eq!(missing.code(), "missing_message");
}

// ---------------------------------------------------------------------------
// Stop reasons and terminal sequencing
// ---------------------------------------------------------------------------

#[test]
fn stop_reasons_map_and_tool_call_consistency_is_preserved() {
    for (reason, expected) in [("end_turn", "stop"), ("stop_sequence", "stop")] {
        let completion = collect(text_reply("answer", reason, json!(null))).unwrap();
        assert_eq!(completion.finish_reason, expected, "{reason}");
    }
    let tool_completion = collect(vec![
        start(json!(null)),
        tool_start(0, "toolu_1", "lookup", json!({})),
        json_delta(0, "{}"),
        block_stop(0),
        delta(json!("tool_use"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(tool_completion.finish_reason, "tool_calls");

    for (reason, kind, code) in [
        ("max_tokens", "incomplete", "output_length"),
        ("refusal", "incomplete", "restricted_output"),
        (
            "model_context_window_exceeded",
            "incomplete",
            "context_window_exceeded",
        ),
        ("pause_turn", "unsupported", "stop_reason"),
        ("future_reason", "unsupported", "stop_reason"),
    ] {
        let error = collect(text_reply("answer", reason, json!(null))).unwrap_failure();
        assert_eq!(error.kind(), kind, "{reason}");
        assert_eq!(error.code(), code, "{reason}");
        let open = collect(vec![
            start(json!(null)),
            text_start(0),
            delta(json!(reason), json!(null)),
        ])
        .unwrap_failure();
        assert_eq!(open.code(), code, "{reason}");
        assert!(!open.is_retryable(), "{reason}");
    }

    let missing_calls = collect(vec![
        start(json!(null)),
        text_start(0),
        text_delta(0, "answer"),
        block_stop(0),
        delta(json!("tool_use"), json!(null)),
        stop(),
    ])
    .unwrap_failure();
    assert_eq!(missing_calls.code(), "missing_tool_calls");
    assert_eq!(
        missing_calls.retry_policy(),
        crate::providers::chat::RetryPolicy::Once
    );

    let extra_calls = collect(vec![
        start(json!(null)),
        tool_start(0, "toolu_1", "lookup", json!({})),
        json_delta(0, "{}"),
        block_stop(0),
        delta(json!("end_turn"), json!(null)),
        stop(),
    ])
    .unwrap_failure();
    assert_eq!(extra_calls.code(), "stop_with_tool_calls");

    let missing_reason = collect(vec![
        start(json!(null)),
        text_start(0),
        text_delta(0, "partial"),
        block_stop(0),
        event(
            Some("message_delta"),
            json!({ "type": "message_delta", "delta": { "stop_reason": null }, "usage": null }),
        ),
        stop(),
    ])
    .unwrap_failure();
    assert_eq!(missing_reason.kind(), "incomplete");
    assert_eq!(missing_reason.code(), "missing_stop_reason");

    let missing_terminal = collect(vec![
        start(json!(null)),
        text_start(0),
        text_delta(0, "partial"),
        block_stop(0),
    ])
    .unwrap_failure();
    assert_eq!(missing_terminal.kind(), "incomplete");
    assert_eq!(missing_terminal.code(), "missing_terminal");
    let partial = missing_terminal.partial().unwrap();
    assert_eq!(partial["audit_only"], true);
    assert_eq!(partial["message"]["content"], "partial");

    let conflicting = collect(vec![
        start(json!(null)),
        text_start(0),
        text_delta(0, "x"),
        block_stop(0),
        delta(json!("end_turn"), json!(null)),
        delta(json!("max_tokens"), json!(null)),
        stop(),
    ])
    .unwrap_failure();
    assert_eq!(conflicting.code(), "conflicting_stop_reason");

    let open_delta = collect(vec![
        start(json!(null)),
        text_start(0),
        event(
            Some("message_delta"),
            json!({ "type": "message_delta", "delta": { "stop_reason": null } }),
        ),
    ])
    .unwrap_failure();
    assert_eq!(open_delta.code(), "message_delta_with_open_block");
    assert!(open_delta.is_retryable());

    let stop_before_start = collect(vec![stop()]).unwrap_failure();
    assert_eq!(stop_before_start.code(), "event_before_message_start");
    let delta_before_start = collect(vec![delta(json!("end_turn"), json!(null))]).unwrap_failure();
    assert_eq!(delta_before_start.code(), "event_before_message_start");
}

#[test]
fn blank_summary_keeps_its_format_retry_instead_of_using_conversation_retries() {
    let mut summary = Collector::new();
    summary.mode = CompletionMode::StandaloneText;
    for event in text_reply("  ", "end_turn", json!(null)) {
        summary.event(&event).unwrap();
    }
    let message = summary.complete().unwrap().message;
    assert_eq!(
        crate::compaction::parse_l2_reply(message["content"].as_str().unwrap()),
        Err("invalid_json")
    );
    let blank = collect(text_reply("  ", "end_turn", json!(null))).unwrap_failure();
    assert_eq!(
        blank.retry_policy(),
        crate::providers::chat::RetryPolicy::Empty
    );
}

#[test]
fn truncated_messages_json_retries_once_but_invalid_syntax_does_not() {
    for (data, retry) in [(r#"{"type":"message_st"#, true), ("{!}", false)] {
        let error = collect(vec![SseEvent {
            event: None,
            data: data.into(),
        }])
        .unwrap_failure();
        assert_eq!(error.code(), "invalid_json");
        assert_eq!(error.is_retryable(), retry);
    }
    let empty = collect(vec![
        start(json!(null)),
        delta(json!("end_turn"), json!(null)),
        stop(),
    ])
    .unwrap_failure();
    assert_eq!(
        empty.retry_policy(),
        crate::providers::chat::RetryPolicy::Empty
    );
}

// ---------------------------------------------------------------------------
// Usage merging
// ---------------------------------------------------------------------------

#[test]
fn stream_usage_null_merge_and_missing_usage_stay_missing() {
    let missing = collect(vec![
        start(json!(null)),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(json!("end_turn"), json!(null)),
        stop(),
    ])
    .unwrap();
    assert_eq!(missing.usage, None);
    assert_eq!(missing.metadata["usage_state"], "missing");

    let all_null = collect(vec![
        start(json!({ "input_tokens": null, "cache_read_input_tokens": null })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(
            json!("end_turn"),
            json!({ "output_tokens": null, "cache_creation_input_tokens": null }),
        ),
        stop(),
    ])
    .unwrap();
    assert_eq!(all_null.usage, None);

    let partial = collect(vec![
        start(json!({ "input_tokens": null })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(json!("end_turn"), json!({ "output_tokens": 5 })),
        stop(),
    ])
    .unwrap();
    assert_eq!(
        partial.usage,
        Some(json!({
            "completion_tokens": 5,
        }))
    );

    let input_only = collect(vec![
        start(json!({ "input_tokens": 5 })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(json!("end_turn"), json!({ "output_tokens": null })),
        stop(),
    ])
    .unwrap();
    assert_eq!(input_only.usage, Some(json!({ "prompt_tokens": 5 })));

    let merged = collect(vec![
        start(json!({ "input_tokens": 10, "cache_read_input_tokens": 4 })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(
            json!("end_turn"),
            json!({
                "input_tokens": null,
                "cache_read_input_tokens": null,
                "cache_creation_input_tokens": null,
                "output_tokens": 5,
            }),
        ),
        stop(),
    ])
    .unwrap();
    assert_eq!(
        merged.usage,
        Some(json!({
            "prompt_tokens": 14,
            "completion_tokens": 5,
            "total_tokens": 19,
            "prompt_cache_hit_tokens": 4,
        }))
    );

    // A later non-null report is authoritative instead of being additive.
    let overwritten = collect(vec![
        start(json!({ "input_tokens": 10 })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(
            json!("end_turn"),
            json!({ "input_tokens": 20, "output_tokens": 5 }),
        ),
        stop(),
    ])
    .unwrap();
    assert_eq!(overwritten.usage.unwrap()["prompt_tokens"], 20);

    let creation_only = collect(vec![
        start(json!({ "cache_creation_input_tokens": 7 })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(json!("end_turn"), json!({ "output_tokens": 2 })),
        stop(),
    ])
    .unwrap();
    let usage = creation_only.usage.unwrap();
    assert_eq!(usage["prompt_tokens"], 7);
    assert_eq!(usage["completion_tokens"], 2);
    assert_eq!(usage["total_tokens"], 9);
    assert!(usage.get("prompt_cache_hit_tokens").is_none());

    for usage in [
        json!("invalid"),
        json!({ "input_tokens": -1 }),
        json!({ "input_tokens": 1.5 }),
    ] {
        let error = collect(vec![start(usage)]).unwrap_failure();
        assert_eq!(error.kind(), "protocol");
        assert_eq!(error.code(), "invalid_usage");
    }
}

// ---------------------------------------------------------------------------
// Static provider error events
// ---------------------------------------------------------------------------

#[test]
fn stream_error_events_are_static_non_secret_categories() {
    for (error_type, kind, code, retryable) in [
        ("overloaded_error", "server", "provider_server_error", true),
        ("api_error", "server", "provider_server_error", true),
        (
            "rate_limit_error",
            "rate_limit",
            "provider_rate_limit",
            true,
        ),
        (
            "insufficient_quota",
            "rate_limit",
            "provider_rate_limit",
            false,
        ),
        ("invalid_request_error", "protocol", "provider_error", false),
        ("authentication_error", "protocol", "provider_error", false),
    ] {
        let error = collect(vec![
            start(json!({ "input_tokens": 1 })),
            raw(
                Some("error"),
                &json!({
                    "type": "error",
                    "error": { "type": error_type, "message": "secret provider message" },
                })
                .to_string(),
            ),
        ])
        .unwrap_failure();
        assert_eq!(error.kind(), kind, "{error_type}");
        assert_eq!(error.code(), code, "{error_type}");
        assert_eq!(error.is_retryable(), retryable, "{error_type}");
        let diagnostic = format!("{error} {error:?} {}", error.partial().unwrap());
        assert!(!diagnostic.contains("secret"), "{diagnostic}");
        assert!(!diagnostic.contains("provider message"));
        assert!(error.partial().is_some());
    }

    let unnamed = collect(vec![event(
        None,
        json!({ "type": "error", "error": { "type": "rate_limit_error", "message": "secret" } }),
    )])
    .unwrap_failure();
    assert_eq!(unnamed.kind(), "rate_limit");
    assert_eq!(unnamed.code(), "provider_rate_limit");
    assert!(unnamed.is_retryable());

    let malformed = collect(vec![raw(Some("error"), "secret-not-json")]).unwrap_failure();
    assert_eq!(malformed.kind(), "protocol");
    assert_eq!(malformed.code(), "provider_error");
    assert!(!malformed.is_retryable());
    assert!(!format!("{malformed:?}").contains("secret"));

    let untyped = collect(vec![
        start(json!({ "input_tokens": 1 })),
        raw(
            None,
            &json!({"error":{"type":"overloaded_error","message":"secret provider message"}})
                .to_string(),
        ),
    ])
    .unwrap_failure();
    assert_eq!(untyped.kind(), "server");
    assert_eq!(untyped.code(), "provider_server_error");
    assert!(untyped.is_retryable());
    assert!(!format!("{untyped} {untyped:?}").contains("secret"));

    let flat_overloaded = collect(vec![raw(
        None,
        &json!({"code":"overloaded","message":"secret gateway overload"}).to_string(),
    )])
    .unwrap_failure();
    assert_eq!(flat_overloaded.kind(), "server");
    assert_eq!(flat_overloaded.code(), "provider_server_error");
    assert_eq!(flat_overloaded.retry_policy(), RetryPolicy::Bounded);
    assert!(!format!("{flat_overloaded} {flat_overloaded:?}").contains("secret"));

    let flat_http_429 = collect(vec![raw(
        None,
        &json!({"code":429,"msg":"secret throttle"}).to_string(),
    )])
    .unwrap_failure();
    assert_eq!(flat_http_429.kind(), "http");
    assert_eq!(flat_http_429.http_status(), Some(429));
    assert_eq!(flat_http_429.retry_policy(), RetryPolicy::Bounded);

    let flat_http_401 = collect(vec![raw(
        None,
        &json!({"code":401,"msg":"secret unauthorized"}).to_string(),
    )])
    .unwrap_failure();
    assert_eq!(flat_http_401.kind(), "http");
    assert_eq!(flat_http_401.http_status(), Some(401));
    assert_eq!(flat_http_401.retry_policy(), RetryPolicy::Never);

    let missing_type = collect(vec![event(None, json!({"ping": true}))]).unwrap_failure();
    assert_eq!(missing_type.kind(), "protocol");
    assert_eq!(missing_type.code(), "missing_event_type");
    assert_eq!(missing_type.retry_policy(), RetryPolicy::Once);
}

#[test]
fn stream_multiple_tool_use_and_empty_deltas_preserve_order() {
    let completion = collect(vec![
        start(json!({ "input_tokens": 3 })),
        tool_start(0, "call_a", "lookup", json!({})),
        json_delta(0, ""),
        json_delta(0, "{\"x\":"),
        tool_start(1, "call_b", "lookup", json!({ "seed": true })),
        json_delta(1, ""),
        text_start(2),
        text_delta(2, ""),
        text_start(3),
        text_delta(3, "tail"),
        block_stop(3),
        text_delta(2, "head/"),
        block_stop(2),
        block_stop(1),
        json_delta(0, "1}"),
        block_stop(0),
        delta(json!("tool_use"), json!({ "output_tokens": 5 })),
        stop(),
    ])
    .unwrap();
    assert_eq!(completion.message["content"], "head/tail");
    assert_eq!(completion.finish_reason, "tool_calls");
    let calls = completion.message["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "call_a");
    assert_eq!(calls[0]["function"]["arguments"], "{\"x\":1}");
    assert_eq!(calls[1]["id"], "call_b");
    assert_eq!(calls[1]["function"]["arguments"], "{\"seed\":true}");
    assert_eq!(completion.usage.unwrap()["total_tokens"], 8);
}

#[test]
fn stream_usage_only_updates_do_not_end_content_or_hide_failure() {
    let update = event(
        None,
        json!({"type":"message_delta","usage":{"output_tokens":9}}),
    );
    let mut frames = text_reply("ok", "end_turn", Value::Null);
    frames.insert(2, update.clone());
    let reply = collect(frames).unwrap();
    assert_eq!(reply.message["content"], "ok");
    assert_eq!(reply.usage.unwrap()["completion_tokens"], 9);
    let overload = event(
        None,
        json!({"type":"error","error":{"type":"overloaded_error"}}),
    );
    let error = collect(vec![start(Value::Null), update.clone(), overload]).unwrap_failure();
    assert_eq!(error.kind(), "server");
    let error = collect(vec![start(Value::Null), update, stop()]).unwrap_failure();
    assert_eq!(error.code(), "missing_stop_reason");
}

#[test]
fn stream_repeated_message_delta_and_zero_usage_are_stable() {
    let completion = collect(vec![
        start(json!({
            "input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
        })),
        text_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        delta(json!("end_turn"), json!({ "output_tokens": 0 })),
        delta(json!("end_turn"), json!({ "output_tokens": 0 })),
        stop(),
    ])
    .unwrap();
    assert_eq!(
        completion.usage,
        Some(json!({
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
            "prompt_cache_hit_tokens": 0,
        }))
    );
    assert_eq!(completion.metadata["usage_state"], "value");
}

#[test]
fn request_content_and_message_limits_fail_closed() {
    let mut turns = Vec::new();
    push_blocks(
        &mut turns,
        "user",
        (0..MAX_CONTENT_BLOCKS)
            .map(|_| json!({ "type": "text", "text": "x" }))
            .collect(),
    )
    .unwrap();
    let error = push_blocks(
        &mut turns,
        "user",
        vec![json!({ "type": "text", "text": "x" })],
    )
    .unwrap_failure();
    assert_eq!(error.code(), "too_many_content_blocks");

    let mut turns = Vec::with_capacity(MAX_MESSAGES);
    for index in 0..MAX_MESSAGES {
        turns.push((
            if index % 2 == 0 { "user" } else { "assistant" },
            vec![json!({ "type": "text", "text": "x" })],
        ));
    }
    let next_role = if turns.last().unwrap().0 == "user" {
        "assistant"
    } else {
        "user"
    };
    let error = push_blocks(
        &mut turns,
        next_role,
        vec![json!({ "type": "text", "text": "x" })],
    )
    .unwrap_failure();
    assert_eq!(error.code(), "too_many_messages");

    let calls: Vec<Value> = (0..=MAX_TOOL_CALLS)
        .map(|index| {
            json!({ "id": format!("call_{index}"), "type": "function",
                "function": { "name": "lookup", "arguments": "{}" } })
        })
        .collect();
    let error = build_request(
        &config(),
        &[
            system(),
            json!({ "role": "assistant", "content": null, "tool_calls": calls }),
        ],
        &[],
    )
    .unwrap_failure();
    assert_eq!(error.code(), "invalid_tool_call_count");
}

// ---------------------------------------------------------------------------
// Over-wire request authentication and probe
// ---------------------------------------------------------------------------

async fn request_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert!(read > 0);
        bytes.extend_from_slice(&buffer[..read]);
        assert!(bytes.len() < 65536);
        if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            return String::from_utf8(bytes).unwrap();
        }
    }
}

fn sse_frames(events: &[(&str, Value)]) -> Vec<u8> {
    let mut text = String::new();
    for (name, value) in events {
        text.push_str(&format!("event: {name}\ndata: {value}\n\n"));
    }
    text.into_bytes()
}

fn wire_text() -> Vec<u8> {
    sse_frames(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_wire", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire",
                "usage": { "input_tokens": 3, "output_tokens": 1 }
            } }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0,
                "content_block": { "type": "text", "text": "" } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": "Hello" } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": { "output_tokens": 2 } }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

#[tokio::test]
async fn complete_posts_messages_with_api_key_and_version_never_bearer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let body = wire_text();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = request_head(&mut socket).await;
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
        head
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            ..config()
        },
        "wire-secret-key".into(),
    )
    .unwrap();
    let request = client
        .build_request(&[system(), user("hello")], &[])
        .unwrap();
    let completion = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(completion.message["content"], "Hello");
    assert_eq!(completion.finish_reason, "stop");
    let head = server.await.unwrap();
    let lower = head.to_ascii_lowercase();
    assert!(head.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{head}");
    assert!(lower.contains("x-api-key: wire-secret-key\r\n"), "{head}");
    assert!(
        lower.contains("anthropic-version: 2023-06-01\r\n"),
        "{head}"
    );
    assert!(
        !lower.contains("authorization:"),
        "the OpenAI Bearer must never be sent: {head}"
    );
    assert!(lower.contains("accept: text/event-stream\r\n"), "{head}");
}

#[tokio::test]
async fn message_stop_is_terminal_without_eof_or_done() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = wire_text();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = request_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await
            .unwrap();
        socket.write_all(&body).await.unwrap();
        // Deliberately keep the connection open: message_stop must end the
        // attempt without waiting for EOF or [DONE].
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            idle_timeout_ms: 5000,
            total_timeout_ms: 5000,
            ..config()
        },
        "wire-terminal-key".into(),
    )
    .unwrap();
    let request = client
        .build_request(&[system(), user("hello")], &[])
        .unwrap();
    let completion = tokio::time::timeout(
        Duration::from_secs(2),
        client.complete(request, CancellationToken::new(), None),
    )
    .await
    .expect("message_stop must not wait for EOF")
    .unwrap();
    assert_eq!(completion.message["content"], "Hello");
    server.abort();
}

#[tokio::test]
async fn probe_gets_models_with_same_auth_and_never_infers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let body = br#"{"data":[{"id":"claude-test"},{"id":"vendor/claude:v2"}]}"#.to_vec();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = request_head(&mut socket).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
        head
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            ..config()
        },
        "probe-secret-key".into(),
    )
    .unwrap();
    let report = client.probe(CancellationToken::new()).await.unwrap();
    assert!(report.reachable && !report.inference_called);
    assert_eq!(report.http_status, 200);
    assert_eq!(report.model_ids, ["claude-test", "vendor/claude:v2"]);
    assert_eq!(report.model_endpoint, ModelEndpointSupport::Supported);
    let head = server.await.unwrap();
    let lower = head.to_ascii_lowercase();
    assert!(head.starts_with("GET /v1/models HTTP/1.1\r\n"), "{head}");
    assert!(lower.contains("x-api-key: probe-secret-key\r\n"), "{head}");
    assert!(
        lower.contains("anthropic-version: 2023-06-01\r\n"),
        "{head}"
    );
    assert!(
        !lower.contains("authorization:"),
        "the OpenAI Bearer must never be sent: {head}"
    );
    assert!(!format!("{report:?}").contains("probe-secret-key"));
}

#[tokio::test]
async fn probe_http_error_is_static_and_never_reads_the_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = request_head(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 23\r\nConnection: close\r\n\r\nsecret provider error!!",
            )
            .await
            .unwrap();
        head
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            ..config()
        },
        "probe-secret-key".into(),
    )
    .unwrap();
    let report = client.probe(CancellationToken::new()).await.unwrap();
    assert_eq!(report.http_status, 404);
    assert_eq!(report.model_endpoint, ModelEndpointSupport::Unsupported);
    assert_eq!(
        report.diagnostic,
        Some("models_endpoint_unsupported_inference_not_tested")
    );
    assert!(!format!("{report:?}").contains("secret"));
    assert!(!format!("{report:?}").contains("probe-secret-key"));
    server.await.unwrap();
}

#[tokio::test]
async fn precancelled_complete_and_probe_never_connect() {
    for probe in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = ChatClient::new(
            ProviderConfig {
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                ..config()
            },
            "cancelled-key".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = if probe {
            client
                .probe(cancel)
                .await
                .err()
                .map(|error| (error.kind(), error.code()))
        } else {
            let body = client
                .build_request(&[system(), user("hello")], &[])
                .unwrap();
            client
                .complete(body, cancel, None)
                .await
                .err()
                .map(|error| (error.kind(), error.code()))
        };
        assert_eq!(result, Some(("cancelled", "cancelled")));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }
}

#[test]
fn stream_event_size_limit_fails_closed() {
    let oversized = raw(None, &"x".repeat(MAX_EVENT_BYTES + 1));
    let error = collect(vec![oversized]).unwrap_failure();
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "sse_event_too_large");

    let data = json!({ "type": "ping", "pad": "x".repeat(1024 * 1024) }).to_string();
    let mut collector = Collector::new();
    let mut error = None;
    for _ in 0..=MAX_RESPONSE_BYTES / data.len() {
        if let Err(next) = collector.event(&raw(None, &data)) {
            error = Some(next);
            break;
        }
    }
    let error = error.expect("aggregate response limit must be reached");
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "response_too_large");
}

#[tokio::test]
async fn inference_http_error_is_static_and_never_reads_the_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = request_head(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: 23\r\nConnection: close\r\n\r\nsecret provider error!!",
            )
            .await
            .unwrap();
        head
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            ..config()
        },
        "wire-secret-key".into(),
    )
    .unwrap();
    let body = client
        .build_request(&[system(), user("hello")], &[])
        .unwrap();
    let error = client
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap_failure();
    assert_eq!(error.kind(), "http");
    assert_eq!(error.code(), "http_status");
    assert_eq!(error.http_status(), Some(401));
    assert!(error.partial().is_none());
    let diagnostic = format!("{error} {error:?}");
    assert!(!diagnostic.contains("secret"), "{diagnostic}");
    assert!(!diagnostic.contains("wire-secret-key"), "{diagnostic}");
    server.await.unwrap();
}

#[tokio::test]
async fn stream_idle_timeout_and_cancellation_preserve_partial() {
    let partial = sse_frames(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_partial", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire",
                "usage": { "input_tokens": 3, "output_tokens": 1 }
            } }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0,
                "content_block": { "type": "text", "text": "" } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": "partial" } }),
        ),
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = partial.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = request_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n")
            .await
            .unwrap();
        socket.write_all(&body).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            idle_timeout_ms: 50,
            total_timeout_ms: 1000,
            ..config()
        },
        "idle-test-key".into(),
    )
    .unwrap();
    let request = client
        .build_request(&[system(), user("hello")], &[])
        .unwrap();
    let error = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap_failure();
    assert_eq!(error.kind(), "timeout");
    assert_eq!(error.code(), "stream_idle");
    assert_eq!(error.partial().unwrap()["message"]["content"], "partial");
    assert_eq!(error.partial().unwrap()["audit_only"], true);
    server.abort();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = request_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n")
            .await
            .unwrap();
        socket.write_all(&partial).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let client = ChatClient::new(
        ProviderConfig {
            base_url: base,
            idle_timeout_ms: 5000,
            total_timeout_ms: 5000,
            ..config()
        },
        "cancel-test-key".into(),
    )
    .unwrap();
    let request = client
        .build_request(&[system(), user("hello")], &[])
        .unwrap();
    let cancel = CancellationToken::new();
    // Preview delivery is lossy by design. Keep enough capacity for this short
    // fixture and wait for the text-bearing preview instead of assuming that
    // message_start is the only event emitted before cancellation.
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
    let (result, ()) = tokio::join!(
        client.complete(request, cancel.clone(), Some(sender)),
        async {
            let preview = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let preview = receiver.recv().await.unwrap();
                    if preview["message"]["content"] == "partial" {
                        break preview;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(preview["message"]["content"], "partial");
            cancel.cancel();
        }
    );
    let error = result.unwrap_failure();
    assert_eq!(error.kind(), "cancelled");
    assert_eq!(error.code(), "cancelled");
    assert_eq!(error.partial().unwrap()["message"]["content"], "partial");
    server.abort();
}
