use super::*;
use crate::providers::chat::{ModelEndpointSupport, RetryPolicy};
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

fn config(profile: Profile) -> ProviderConfig {
    ProviderConfig {
        profile,
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-5-responses-test".into(),
        max_output_tokens: 128,
        ..ProviderConfig::default()
    }
}

fn responses_config() -> ProviderConfig {
    config(Profile::OpenAiResponses)
}

fn system() -> Value {
    json!({ "role": "system", "content": "Be useful." })
}

fn user(content: &str) -> Value {
    json!({ "role": "user", "content": content })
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

fn completed(output: Value, usage: Value) -> SseEvent {
    event(
        None,
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_test",
                "model": "wire-model",
                "status": "completed",
                "output": output,
                "usage": usage,
            }
        }),
    )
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

fn usage() -> Value {
    json!({
        "input_tokens": 10,
        "input_tokens_details": { "cached_tokens": 2 },
        "output_tokens": 5,
        "output_tokens_details": { "reasoning_tokens": 1 },
        "total_tokens": 15,
    })
}

fn message_output(text: &str) -> Value {
    json!({
        "type": "message",
        "id": "msg_test",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": text }],
    })
}

fn reasoning_part(kind: &str, text: &str) -> Value {
    json!({"type":kind,"output_index":0,"item_id":"rs_step","content_index":0,
        "part":{"type":"reasoning_text","text":text}})
}

#[test]
fn stream_unsupported_output_items_never_become_successful_completions() {
    for (kind, code) in [
        ("compaction", "response_continuation_not_supported"),
        ("image_generation_call", "output_item_type"),
        ("vendor_private_state", "output_item_type"),
    ] {
        let item = json!({"type":kind,"id":"opaque_1","summary":[],
            "encrypted_content":"UNSUPPORTED_OPAQUE_SENTINEL"});
        for phase in [
            "response.output_item.added",
            "response.output_item.done",
            "response.completed",
        ] {
            let carrier = if phase == "response.completed" {
                completed(json!([message_output("visible"), item.clone()]), usage())
            } else {
                event(None, json!({"type":phase,"output_index":1,"item":item}))
            };
            let error = collect(vec![
                carrier,
                completed(json!([message_output("visible")]), usage()),
            ])
            .unwrap_failure();
            assert_eq!(error.code(), code, "{kind} at {phase}");
            assert_eq!(error.kind(), "unsupported");
            assert_eq!(error.partial().unwrap()["audit_only"], true);
            assert!(
                !error
                    .partial()
                    .unwrap()
                    .to_string()
                    .contains("UNSUPPORTED_OPAQUE_SENTINEL")
            );
        }
    }
}

#[test]
fn stream_reasoning_previews_and_extension_heartbeats_do_not_affect_text() {
    let private = "PRIVATE_REASONING_SENTINEL";
    let other_reasoning = [
        "response.reasoning_summary_part.added",
        "response.reasoning_summary_text.delta",
        "response.reasoning_summary_text.done",
        "response.reasoning_text.delta",
        "response.reasoning_text.done",
    ]
    .into_iter()
    .map(|kind| json!({"type":kind,"delta":private}));
    for frame in other_reasoning.chain([
        reasoning_part("response.reasoning_part.added", private),
        reasoning_part("response.reasoning_part.done", private),
        json!({"type":"response.output_item.added","item":{"type":"reasoning","summary":[]}}),
        json!({"type":"vendor.heartbeat","counter":1}),
    ]) {
        let reply = collect(vec![
            event(None, frame),
            completed(json!([message_output("visible")]), usage()),
        ])
        .unwrap();
        assert_eq!(
            reply.message,
            json!({"role":"assistant","content":"visible"})
        );
        assert!(!reply.metadata.to_string().contains(private));
    }
}

#[test]
fn text_mode_distinguishes_previews_from_completed_reasoning_before_tool_dispatch() {
    let reasoning =
        json!({"type":"reasoning","id":"rs","summary":[],"encrypted_content":"PRIVATE"});
    let call = json!({"type":"function_call","name":"lookup","call_id":"c","arguments":"{}"});
    let completion = collect(vec![
        event(
            None,
            json!({"type":"response.output_item.added","item":reasoning}),
        ),
        event(
            None,
            json!({"type":"response.reasoning_text.delta","delta":"PRIVATE"}),
        ),
        completed(json!([call]), usage()),
    ])
    .unwrap();
    assert_eq!(completion.message["tool_calls"][0]["id"], "c");
    assert!(!completion.message.to_string().contains("PRIVATE"));

    let error = collect(vec![
        event(
            None,
            json!({"type":"response.output_item.done","item":reasoning}),
        ),
        completed(json!([call]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(error.code(), "response_continuation_not_supported");
    assert!(!error.partial().unwrap().to_string().contains("PRIVATE"));

    let preview = collect(vec![
        event(
            None,
            json!({"type":"response.output_text.delta","delta":"partial"}),
        ),
        completed(json!([reasoning]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(preview.code(), "continuation_missing_visible_output");
    assert_eq!(preview.retry_policy(), RetryPolicy::Once);
    let empty = collect(vec![completed(json!([reasoning]), usage())]).unwrap_failure();
    assert_eq!(empty.code(), "responses_empty_output");
    assert!(empty.is_retryable());
    assert_eq!(
        empty.partial().unwrap()["metadata"]["responses_output"]["completed_reasoning"],
        true
    );
    assert!(!empty.partial().unwrap().to_string().contains("PRIVATE"));
    let blank = collect(vec![completed(json!([]), usage())]).unwrap_failure();
    assert_eq!(blank.code(), "responses_empty_output");
    assert_eq!(
        blank.partial().unwrap()["metadata"]["responses_output"]["completed_reasoning"],
        false
    );
}

#[test]
fn profile_serde_and_endpoint_projection_are_independent_from_chat() {
    assert_eq!(
        serde_json::to_value(Profile::OpenAiResponses).unwrap(),
        "open_ai_responses"
    );
    let parsed: ProviderConfig =
        serde_json::from_value(json!({ "profile": "open_ai_responses" })).unwrap();
    assert_eq!(parsed.profile, Profile::OpenAiResponses);
    assert_eq!(
        serde_json::to_value(parsed).unwrap()["profile"],
        "open_ai_responses"
    );
    // Chat profile bytes are unchanged.
    assert_eq!(serde_json::to_value(Profile::OpenAi).unwrap(), "open_ai");
    assert_eq!(
        serde_json::to_value(Profile::DeepSeek).unwrap(),
        "deep_seek"
    );

    for (base, expected) in [
        ("https://api.openai.com/v1", "/v1/responses"),
        ("https://api.openai.com/v1/", "/v1/responses"),
        ("https://api.openai.com/v1/responses", "/v1/responses"),
        ("https://api.openai.com/v1/responses/", "/v1/responses"),
        ("https://api.openai.com", "/responses"),
        ("https://api.openai.com/", "/responses"),
    ] {
        let config = ProviderConfig {
            base_url: base.into(),
            ..responses_config()
        };
        assert_eq!(config.endpoint().unwrap().path(), expected, "{base}");
        config.validate().unwrap();
    }
    // Chat endpoint rules are untouched.
    assert_eq!(
        config(Profile::OpenAi).endpoint().unwrap().path(),
        "/v1/chat/completions"
    );
    assert_eq!(
        ProviderConfig {
            base_url: "https://api.openai.com/v1/chat/completions".into(),
            ..config(Profile::DeepSeek)
        }
        .endpoint()
        .unwrap()
        .path(),
        "/v1/chat/completions"
    );

    let reasoning = ProviderConfig {
        thinking: Some(true),
        ..responses_config()
    };
    assert_eq!(
        reasoning.validate().unwrap_failure().code(),
        "openai_responses_reasoning_configuration"
    );
    let effort = ProviderConfig {
        reasoning_effort: Some("high".into()),
        ..responses_config()
    };
    effort.validate().unwrap();
}

#[test]
fn explicit_reasoning_off_is_canonical_without_opt_in_to_continuation() {
    let legacy = responses_config();
    let off = ProviderConfig {
        thinking: Some(false),
        ..legacy.clone()
    };
    let messages = [system(), user("hello")];
    let legacy_body = build_request(&legacy, &messages, &[]).unwrap();
    let off_body = build_request(&off, &messages, &[]).unwrap();
    assert!(legacy_body.get("reasoning").is_none());
    assert_eq!(off_body["reasoning"], json!({"effort":"none"}));
    assert!(off_body.get("include").is_none());
    assert!(!continuation::enabled(&off));
    validate_body(&legacy, &legacy_body).unwrap();
    validate_body(&off, &off_body).unwrap();
    assert!(validate_body(&legacy, &off_body).is_err());
    assert!(validate_body(&off, &legacy_body).is_err());

    let mut modified = off_body.clone();
    modified["reasoning"]["effort"] = json!("high");
    assert!(validate_body(&off, &modified).is_err());
    let mut modified = off_body;
    modified["include"] = json!(["reasoning.encrypted_content"]);
    assert!(validate_body(&off, &modified).is_err());
    let conflicting = ProviderConfig {
        reasoning_effort: Some("high".into()),
        ..off
    };
    assert_eq!(
        conflicting.validate().unwrap_failure().code(),
        "openai_responses_reasoning_configuration"
    );
}

#[test]
fn build_request_text_is_deterministic_and_contains_no_chat_fields() {
    let messages = vec![
        system(),
        user("hello"),
        json!({ "role": "assistant", "content": "hi there" }),
    ];
    let body = build_request(&responses_config(), &messages, &[]).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "gpt-5-responses-test",
            "instructions": "Be useful.",
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hello" }] },
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "hi there" }] },
            ],
            "max_output_tokens": 128,
            "stream": true,
            "store": false,
        })
    );
    for forbidden in [
        "messages",
        "stream_options",
        "n",
        "max_tokens",
        "max_completion_tokens",
        "reasoning",
        "reasoning_effort",
        "previous_response_id",
        "background",
    ] {
        assert!(body.get(forbidden).is_none(), "{forbidden}");
    }
    assert_eq!(
        build_request(&responses_config(), &messages, &[]).unwrap(),
        body
    );

    let null_assistant = build_request(
        &responses_config(),
        &[system(), json!({ "role": "assistant", "content": null })],
        &[],
    )
    .unwrap();
    assert_eq!(
        null_assistant["input"],
        json!([{
            "type": "message", "role": "assistant",
            "content": [{ "type": "output_text", "text": "" }]
        }])
    );
}

#[test]
fn build_request_tools_are_flat_ordered_and_conditional() {
    let body = build_request(&responses_config(), &[system(), user("hi")], &tools()).unwrap();
    assert_eq!(
        body["tools"],
        json!([
            {
                "type": "function",
                "name": "lookup",
                "description": "Look up a value",
                "parameters": { "type": "object", "properties": { "q": { "type": "string" } } },
                "strict": false,
            },
            {
                "type": "function",
                "name": "write_value",
                "parameters": { "type": "object" },
                "strict": false,
            },
        ])
    );
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["parallel_tool_calls"], false);
    assert!(body["tools"][0].get("function").is_none());

    let without = build_request(&responses_config(), &[system(), user("hi")], &[]).unwrap();
    assert!(without.get("tools").is_none());
    assert!(without.get("tool_choice").is_none());
    assert!(without.get("parallel_tool_calls").is_none());
}

#[test]
fn build_request_maps_function_calls_and_outputs_in_order() {
    let messages = vec![
        system(),
        user("find it"),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [
                { "id": "call_a", "type": "function", "function": { "name": "lookup", "arguments": "{\"q\":1}" } },
                { "id": "call_b", "type": "function", "function": { "name": "write_value", "arguments": "{}" } },
            ]
        }),
        json!({ "role": "tool", "tool_call_id": "call_a", "content": "result a" }),
        json!({ "role": "tool", "tool_call_id": "call_b", "content": "result b" }),
        json!({ "role": "assistant", "content": "done" }),
    ];
    let body = build_request(&responses_config(), &messages, &[]).unwrap();
    assert_eq!(
        body["input"],
        json!([
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "find it" }] },
            { "type": "function_call", "call_id": "call_a", "name": "lookup", "arguments": "{\"q\":1}" },
            { "type": "function_call", "call_id": "call_b", "name": "write_value", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "call_a", "output": "result a" },
            { "type": "function_call_output", "call_id": "call_b", "output": "result b" },
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "done" }] },
        ])
    );
}

#[test]
fn build_request_rejects_unpaired_duplicates_and_extensions() {
    let cases: Vec<(Vec<Value>, &str)> = vec![
        (Vec::new(), "empty_messages"),
        (vec![user("x")], "missing_system_instructions"),
        (
            vec![system(), json!({ "role": "system", "content": "again" })],
            "duplicate_system_message",
        ),
        (
            vec![json!({ "role": "system", "content": "x", "reasoning": "y" })],
            "unknown_message_field",
        ),
        (
            vec![
                system(),
                json!({ "role": "user", "content": "x", "reasoning_content": "r" }),
            ],
            "unknown_message_field",
        ),
        (
            vec![
                system(),
                json!({ "role": "assistant", "content": "x", "reasoning_content": "r" }),
            ],
            "incompatible_history_reasoning_content",
        ),
        (
            vec![
                system(),
                json!({ "role": "assistant", "content": [{ "type": "text", "text": "x" }] }),
            ],
            "message_content_type",
        ),
        (
            vec![
                system(),
                json!({ "role": "user", "content": { "text": "x" } }),
            ],
            "message_content_type",
        ),
        (
            vec![system(), json!({ "role": "user" })],
            "missing_message_content",
        ),
        (
            vec![
                system(),
                json!({ "role": "tool", "tool_call_id": "call_x", "content": "y" }),
            ],
            "orphan_or_duplicate_tool_result",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": "{}" } },
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": "{}" } },
                    ]
                }),
            ],
            "duplicate_tool_call_id",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": "{}" } },
                    ]
                }),
                user("too early"),
            ],
            "unresolved_tool_results",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": "{}" } },
                    ]
                }),
            ],
            "unresolved_tool_results",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": 7 } },
                    ]
                }),
            ],
            "arguments_must_be_string",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": "{}", "extra": 1 } },
                    ]
                }),
            ],
            "unknown_function_call_field",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "bad name", "arguments": "{}" } },
                    ]
                }),
            ],
            "invalid_function_name",
        ),
        (
            vec![system(), json!({ "role": "developer", "content": "x" })],
            "message_role",
        ),
        (
            vec![
                system(),
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [
                        { "id": "call_x", "type": "function", "function": { "name": "lookup", "arguments": "{}" } },
                    ]
                }),
                json!({ "role": "tool", "tool_call_id": "call_x", "content": null }),
            ],
            "missing_message_content",
        ),
        (
            vec![
                system(),
                json!({ "role": "assistant", "content": null, "tool_call_id": "call_x" }),
            ],
            "unknown_message_field",
        ),
        (
            vec![
                system(),
                json!({ "role": "user", "content": "x", "tool_calls": [] }),
            ],
            "unknown_message_field",
        ),
        (
            vec![
                system(),
                json!({ "role": "assistant", "content": "x", "tool_calls": [] }),
            ],
            "invalid_tool_call_count",
        ),
    ];
    for (messages, code) in cases {
        let error = build_request(&responses_config(), &messages, &[]).unwrap_failure();
        assert_eq!(error.code(), code, "{messages:?}");
        assert!(!format!("{error:?}").contains("secret"));
    }
}

#[test]
fn validate_body_accepts_canonical_and_rejects_closed_world_mutations() {
    let config = responses_config();
    let canonical = build_request(&config, &[system(), user("hi")], &tools()).unwrap();
    validate_body(&config, &canonical).unwrap();

    let mut extra = canonical.clone();
    extra["unknown"] = json!(true);
    let mut missing_instructions = canonical.clone();
    let _ = missing_instructions
        .as_object_mut()
        .unwrap()
        .remove("instructions");
    let mut wrong_model = canonical.clone();
    wrong_model["model"] = json!("other");
    let mut wrong_output = canonical.clone();
    wrong_output["max_output_tokens"] = json!(1);
    let mut not_stream = canonical.clone();
    not_stream["stream"] = json!(false);
    let mut not_store = canonical.clone();
    not_store["store"] = json!(true);
    let mut empty_input = canonical.clone();
    empty_input["input"] = json!([]);
    let mut unknown_item = canonical.clone();
    unknown_item["input"] = json!([{ "type": "reasoning", "id": "rs_1" }]);
    let mut orphan_output = canonical.clone();
    orphan_output["input"] = json!([
        { "type": "function_call_output", "call_id": "call_x", "output": "y" }
    ]);
    let mut unpaired_call = canonical.clone();
    unpaired_call["input"] = json!([
        { "type": "function_call", "call_id": "call_x", "name": "lookup", "arguments": "{}" }
    ]);
    let mut unknown_part = canonical.clone();
    unknown_part["input"] = json!([{
        "type": "message", "role": "user",
        "content": [{ "type": "text", "text": "x" }]
    }]);
    let mut strict_true = canonical.clone();
    strict_true["tools"][0]["strict"] = json!(true);
    let mut duplicate_tool = canonical.clone();
    duplicate_tool["tools"][1]["name"] = json!("lookup");
    let mut orphan_choice = canonical.clone();
    let _ = orphan_choice.as_object_mut().unwrap().remove("tools");
    let mut missing_parallel = canonical.clone();
    let _ = missing_parallel
        .as_object_mut()
        .unwrap()
        .remove("parallel_tool_calls");
    let mut no_description_ok = canonical.clone();
    let _ = no_description_ok["tools"][1]
        .as_object_mut()
        .unwrap()
        .remove("description");

    for (body, code) in [
        (extra, "noncanonical_request_body"),
        (missing_instructions, "invalid_request_instructions"),
        (wrong_model, "noncanonical_request_body"),
        (wrong_output, "noncanonical_request_body"),
        (not_stream, "noncanonical_request_body"),
        (not_store, "noncanonical_request_body"),
        (empty_input, "empty_input"),
        (unknown_item, "input_item_type"),
        (orphan_output, "orphan_or_duplicate_tool_result"),
        (unpaired_call, "unresolved_tool_results"),
        (unknown_part, "content_part_type"),
        (strict_true, "noncanonical_request_body"),
        (duplicate_tool, "invalid_or_duplicate_function_name"),
        (orphan_choice, "noncanonical_request_body"),
        (missing_parallel, "noncanonical_request_body"),
    ] {
        assert_eq!(
            validate_body(&config, &body).unwrap_failure().code(),
            code,
            "{body}"
        );
    }
    validate_body(&config, &no_description_ok).unwrap();
    assert_eq!(
        validate_body(&config, &Value::Null).unwrap_failure().code(),
        "invalid_request_body"
    );
}

#[test]
fn stream_text_deltas_done_and_item_fallbacks_do_not_double_count() {
    let events = vec![
        event(
            None,
            json!({ "type": "response.created", "response": { "id": "resp_1", "model": "m", "status": "in_progress" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] } }),
        ),
        event(
            None,
            json!({ "type": "response.content_part.added", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "part": { "type": "output_text", "text": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "delta": "Hel" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "delta": "lo" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "text": "Hello" }),
        ),
        event(
            None,
            json!({ "type": "response.content_part.done", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "part": { "type": "output_text", "text": "Hello" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "Hello" }] } }),
        ),
        completed(json!([message_output("Hello")]), usage()),
    ];
    let completion = collect(events).unwrap();
    assert_eq!(completion.message["content"], "Hello");
    assert_eq!(completion.finish_reason, "stop");
    assert!(completion.message.get("tool_calls").is_none());
    assert_eq!(
        completion.usage,
        Some(json!({
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15,
            "prompt_tokens_details": { "cached_tokens": 2 },
            "completion_tokens_details": { "reasoning_tokens": 1 },
        }))
    );
    let usage_value = completion.usage.unwrap();
    for alias in [
        "input_tokens",
        "output_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(usage_value.get(alias).is_none(), "{alias}");
    }
    assert_eq!(completion.metadata["profile"], "open_ai_responses");
    assert_eq!(completion.metadata["usage_state"], "value");

    let done_only = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_1", "output_index": 0,
                "content_index": 0, "text": "From done" }),
        ),
        completed(json!([message_output("From done")]), usage()),
    ])
    .unwrap();
    assert_eq!(done_only.message["content"], "From done");

    let item_only = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "From item" }] } }),
        ),
        completed(json!([message_output("From item")]), usage()),
    ])
    .unwrap();
    assert_eq!(item_only.message["content"], "From item");

    let completed_only = collect(vec![completed(
        json!([message_output("From completed")]),
        usage(),
    )])
    .unwrap();
    assert_eq!(completed_only.message["content"], "From completed");

    let refusal = collect(vec![
        event(
            None,
            json!({ "type": "response.refusal.delta", "item_id": "msg_1", "output_index": 0, "delta": "no" }),
        ),
        completed(json!([message_output("")]), usage()),
    ])
    .err()
    .expect("refusal delta must fail the completion");
    assert_eq!(refusal.kind(), "incomplete");
    assert_eq!(refusal.code(), "restricted_output");

    let refusal_part = collect(vec![completed(
        json!([{
            "type": "message",
            "id": "msg_refusal",
            "role": "assistant",
            "content": [{ "type": "refusal", "refusal": "no" }],
        }]),
        usage(),
    )])
    .err()
    .expect("refusal content part must fail the completion");
    assert_eq!(refusal_part.kind(), "incomplete");
    assert_eq!(refusal_part.code(), "restricted_output");
}

#[test]
fn stream_function_calls_preserve_order_ids_and_empty_arguments() {
    let events = vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a",
                "output_index": 0, "delta": "{\"q\":" }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a",
                "output_index": 0, "delta": "1}" }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.done", "item_id": "fc_a",
                "output_index": 0, "arguments": "{\"q\":1}" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{\"q\":1}", "status": "completed" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 1,
                "item": { "type": "function_call", "id": "fc_b", "call_id": "call_b",
                    "name": "write_value", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 1,
                "item": { "type": "function_call", "id": "fc_b", "call_id": "call_b",
                    "name": "write_value", "arguments": "", "status": "completed" } }),
        ),
        completed(json!([]), usage()),
    ];
    let completion = collect(events).unwrap();
    assert_eq!(completion.finish_reason, "tool_calls");
    assert_eq!(completion.message["content"], Value::Null);
    assert_eq!(
        completion.message["tool_calls"],
        json!([
            { "id": "call_a", "type": "function",
              "function": { "name": "lookup", "arguments": "{\"q\":1}" } },
            { "id": "call_b", "type": "function",
              "function": { "name": "write_value", "arguments": "{}" } },
        ])
    );

    // Terminal output fallback closes a call whose incremental events were lost.
    let fallback = collect(vec![completed(
        json!([{
            "type": "function_call", "id": "fc_c", "call_id": "call_c",
            "name": "lookup", "arguments": "{\"q\":2}"
        }]),
        usage(),
    )])
    .unwrap();
    assert_eq!(fallback.finish_reason, "tool_calls");
    assert_eq!(fallback.message["tool_calls"][0]["id"], "call_c");
    assert_eq!(
        fallback.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":2}"
    );
}

#[test]
fn completed_envelopes_cannot_finish_explicitly_unsuccessful_calls() {
    for status in ["incomplete", "failed"] {
        let call = json!({"type":"function_call","id":"fc","call_id":"call",
            "name":"lookup","arguments":"{}","status":status});
        let done = event(
            None,
            json!({"type":"response.output_item.done","output_index":0,"item":call}),
        );
        for frames in [
            vec![done, completed(json!([]), usage())],
            vec![completed(json!([call]), usage())],
        ] {
            let error = collect(frames).unwrap_failure();
            assert_eq!(error.code(), "incomplete_tool_call");
            assert_eq!(error.partial().unwrap()["audit_only"], true);
        }
    }
}

#[test]
fn stream_function_arguments_done_is_used_when_no_deltas_arrive() {
    let completion = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_d", "call_id": "call_d",
                    "name": "lookup", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_d",
                "output_index": 0, "delta": "" }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.done", "item_id": "fc_d",
                "output_index": 0, "arguments": "{\"q\":3}" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_d", "call_id": "call_d",
                    "name": "lookup", "arguments": "{\"q\":3}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(
        completion.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":3}"
    );
}

#[test]
fn stream_usage_missing_null_unknown_and_invalid() {
    let text = || {
        event(
            None,
            json!({"type":"response.output_text.delta","delta":"ok"}),
        )
    };
    let missing = collect(vec![
        text(),
        event(
            None,
            json!({ "type": "response.completed", "response": { "status": "completed" } }),
        ),
    ])
    .unwrap();
    assert_eq!(missing.usage, None);

    let null = collect(vec![text(), event(
        None,
        json!({ "type": "response.completed", "response": { "status": "completed", "usage": null } }),
    )])
    .unwrap();
    assert_eq!(null.usage, Some(Value::Null));
    assert_eq!(null.metadata["usage_state"], "null");

    // A non-terminal envelope's null usage is not a terminal report.
    let non_terminal_null = collect(vec![
        text(),
        event(
            None,
            json!({ "type": "response.created", "response": { "usage": null } }),
        ),
        event(
            None,
            json!({ "type": "response.completed", "response": { "status": "completed" } }),
        ),
    ])
    .unwrap();
    assert_eq!(non_terminal_null.usage, None);

    let unknown = collect(vec![
        text(),
        completed(json!([]), json!({ "unexpected": 3 })),
    ])
    .unwrap();
    assert_eq!(unknown.usage, Some(json!({})));

    let invalid = collect(vec![completed(json!([]), json!("not-an-object"))]).unwrap_failure();
    assert_eq!(invalid.kind(), "protocol");
    assert_eq!(invalid.code(), "invalid_usage");
    assert_eq!(invalid.partial().unwrap()["audit_only"], true);
}

#[test]
fn terminal_incomplete_failed_and_error_categories_are_static() {
    for (reason, kind, code) in [
        ("max_output_tokens", "incomplete", "output_length"),
        ("content_filter", "incomplete", "restricted_output"),
        ("other_reason", "unsupported", "incomplete_reason"),
    ] {
        let error = collect(vec![event(
            None,
            json!({ "type": "response.incomplete", "response": {
                "id": "resp_1", "status": "incomplete",
                "incomplete_details": { "reason": reason }, "usage": usage()
            } }),
        )])
        .unwrap_failure();
        assert_eq!(error.kind(), kind, "{reason}");
        assert_eq!(error.code(), code, "{reason}");
        assert!(!error.is_retryable(), "{reason}");
        assert!(error.partial().is_some());
    }

    for (failure, kind, code, retryable) in [
        (
            "rate_limit_exceeded",
            "rate_limit",
            "provider_rate_limit",
            true,
        ),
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
        ("quota_exceeded", "rate_limit", "provider_rate_limit", false),
        ("server_error", "server", "provider_server_error", true),
        ("overloaded", "server", "provider_server_error", true),
        ("invalid_request_error", "protocol", "provider_error", false),
    ] {
        // Only a structured provider code may affect the retry decision.
        let private = "secret provider message: test-only-key, insufficient_quota";
        for terminal in [
            json!({"type":"response.failed", "response":{"id":"resp_1", "status":"failed",
                "error":{"code":failure, "message":private}}}),
            json!({"type":"error", "code":failure, "message":private}),
        ] {
            let error = collect(vec![
                event(
                    None,
                    json!({"type":"response.output_text.delta", "delta":"partial output"}),
                ),
                event(None, terminal),
            ])
            .unwrap_failure();
            assert_eq!(error.kind(), kind, "{failure}");
            assert_eq!(error.code(), code, "{failure}");
            assert_eq!(error.http_status(), None, "{failure}");
            assert_eq!(error.is_retryable(), retryable, "{failure}");
            let diagnostic = format!("chat provider {kind} ({code})");
            assert_eq!(error.to_string(), diagnostic);
            assert_eq!(format!("{error:?}"), diagnostic);
            let partial = error.partial().unwrap();
            assert_eq!(partial["audit_only"], true);
            assert_eq!(partial["message"]["content"], "partial output");
            let audit = partial.to_string();
            assert!(!audit.contains("secret"));
            assert!(!audit.contains("test-only-key"));
        }
    }

    let named = collect(vec![SseEvent {
        event: Some("error".into()),
        data: json!({ "code": "server_error", "message": "secret-message" }).to_string(),
    }])
    .unwrap_failure();
    assert_eq!(named.kind(), "server");
    assert_eq!(named.code(), "provider_server_error");
    assert!(named.is_retryable());

    let untyped = collect(vec![event(
        None,
        json!({"error":{"type":"overloaded_error","message":"secret-message"}}),
    )])
    .unwrap_failure();
    assert_eq!(untyped.kind(), "server");
    assert_eq!(untyped.code(), "provider_server_error");
    assert!(untyped.is_retryable());
    assert!(!format!("{untyped} {untyped:?}").contains("secret"));

    let flat_rate_limit = collect(vec![event(
        None,
        json!({"code":"rate_limit_exceeded","message":"secret-throttle"}),
    )])
    .unwrap_failure();
    assert_eq!(flat_rate_limit.kind(), "rate_limit");
    assert_eq!(flat_rate_limit.code(), "provider_rate_limit");
    assert_eq!(flat_rate_limit.retry_policy(), RetryPolicy::Bounded);
    assert!(!format!("{flat_rate_limit} {flat_rate_limit:?}").contains("secret"));

    let flat_http_503 = collect(vec![event(
        None,
        json!({"code":503,"message":"secret-upstream"}),
    )])
    .unwrap_failure();
    assert_eq!(flat_http_503.kind(), "http");
    assert_eq!(flat_http_503.http_status(), Some(503));
    assert_eq!(flat_http_503.retry_policy(), RetryPolicy::Bounded);

    let keepalive_ping = collect(vec![
        event(None, json!({"ping": true})),
        SseEvent {
            event: None,
            data: "keep-alive".into(),
        },
        completed(json!([message_output("alive")]), usage()),
    ])
    .unwrap();
    assert_eq!(keepalive_ping.message["content"], "alive");

    let missing_type = collect(vec![event(None, json!({"unexpected": true}))]).unwrap_failure();
    assert_eq!(missing_type.kind(), "protocol");
    assert_eq!(missing_type.code(), "missing_event_type");
    assert_eq!(missing_type.retry_policy(), RetryPolicy::Once);
}

#[test]
fn missing_terminal_and_malformed_calls_fail_closed() {
    let missing = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.delta", "delta": "partial" }),
        ),
        SseEvent {
            event: None,
            data: "[DONE]".into(),
        },
    ])
    .unwrap_failure();
    assert_eq!(missing.kind(), "incomplete");
    assert_eq!(missing.code(), "missing_terminal");
    assert_eq!(missing.partial().unwrap()["message"]["content"], "partial");

    let unclosed = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(unclosed.kind(), "protocol");
    assert_eq!(unclosed.code(), "incomplete_tool_call");
    assert_eq!(unclosed.retry_policy(), RetryPolicy::Once);

    let duplicate = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 1,
                "item": { "type": "function_call", "id": "fc_b", "call_id": "call_a",
                    "name": "lookup", "arguments": "{}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 1,
                "item": { "type": "function_call", "id": "fc_b", "call_id": "call_a",
                    "name": "lookup", "arguments": "{}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(duplicate.kind(), "protocol");
    assert_eq!(duplicate.code(), "duplicate_tool_call_id");
    assert_eq!(duplicate.retry_policy(), RetryPolicy::Once);
}

#[test]
fn stream_authoritative_terminal_output_wins_over_partial_text_previews() {
    let mixed_items = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.delta", "item_id": "msg_a",
                "output_index": 0, "delta": "A" }),
        ),
        completed(
            json!([
                { "type": "message", "id": "msg_a", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "A" }] },
                { "type": "message", "id": "msg_b", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "B" }] }
            ]),
            usage(),
        ),
    ])
    .unwrap();
    assert_eq!(mixed_items.message["content"], "AB");

    let authoritative_done = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.delta", "item_id": "msg_a",
                "output_index": 0, "delta": "partial" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "text": "complete answer" }),
        ),
        completed(json!([message_output("complete answer")]), usage()),
    ])
    .unwrap();
    assert_eq!(authoritative_done.message["content"], "complete answer");
}

#[test]
fn stream_conflicting_function_arguments_and_identity_fail_closed() {
    let arguments = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a",
                "output_index": 0, "delta": "{\"x\":1}" }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.done", "item_id": "fc_a",
                "output_index": 0, "arguments": "{\"x\":2}" }),
        ),
    ])
    .unwrap_failure();
    assert_eq!(arguments.kind(), "protocol");
    assert_eq!(arguments.code(), "conflicting_function_arguments");

    let identity = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_b",
                "output_index": 0, "delta": "{}" }),
        ),
    ])
    .unwrap_failure();
    assert_eq!(identity.kind(), "protocol");
    assert_eq!(identity.code(), "conflicting_function_call_identity");
}

#[test]
fn stream_duplicate_terminal_call_ids_fail_closed() {
    let duplicate = json!({
        "type": "function_call", "call_id": "call_dup", "name": "lookup",
        "arguments": "{\"x\":1}"
    });
    let error = collect(vec![completed(
        json!([duplicate.clone(), duplicate]),
        usage(),
    )])
    .unwrap_failure();
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "duplicate_tool_call_id");
}

#[test]
fn stream_duplicate_terminal_items_deduplicate_idempotently_while_calls_stay_strict() {
    // Missing call_id still fails closed even if placeholder item.id is repeated.
    let missing_call_id = collect(vec![completed(
        json!([
            { "type": "function_call", "id": "fc_dup", "name": "lookup", "arguments": "{}" },
            { "type": "function_call", "id": "fc_dup", "name": "lookup", "arguments": "{}" }
        ]),
        usage(),
    )])
    .unwrap_failure();
    assert_eq!(missing_call_id.kind(), "protocol");
    assert_eq!(missing_call_id.code(), "missing_tool_call_id");
    assert_eq!(missing_call_id.retry_policy(), RetryPolicy::Once);

    // Distinct function calls sharing a gateway placeholder item.id both succeed.
    let reused_item_id = collect(vec![completed(
        json!([
            { "type": "function_call", "id": "fc_0", "call_id": "call_1", "name": "lookup", "arguments": "{\"q\":1}" },
            { "type": "function_call", "id": "fc_0", "call_id": "call_2", "name": "lookup", "arguments": "{\"q\":2}" }
        ]),
        usage(),
    )])
    .unwrap();
    assert_eq!(
        reused_item_id.message["tool_calls"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Identical duplicate message items in terminal output deduplicate instead of failing or doubling.
    let duplicate_message = collect(vec![completed(
        json!([
            { "type": "message", "id": "msg_dup", "role": "assistant",
                "content": [{ "type": "output_text", "text": "A" }] },
            { "type": "message", "id": "msg_dup", "role": "assistant",
                "content": [{ "type": "output_text", "text": "A" }] }
        ]),
        usage(),
    )])
    .unwrap();
    assert_eq!(duplicate_message.message["content"], "A");
}

#[test]
fn stream_idempotent_duplicate_function_item_done_succeeds_and_conflicts_fail() {
    let item = json!({ "type": "function_call", "id": "fc_a", "call_id": "call_a",
        "name": "lookup", "arguments": "{\"q\": 1}" });
    let completion = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{\"q\":1}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(
        completion.message["tool_calls"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        completion.message["tool_calls"][0]["function"]["arguments"],
        "{\"q\":1}"
    );

    let conflicting = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{\"q\":1}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{\"q\":2}" } }),
        ),
    ])
    .unwrap_failure();
    assert_eq!(conflicting.kind(), "protocol");
    assert_eq!(conflicting.code(), "conflicting_function_arguments");
}

#[test]
fn stream_missing_text_identity_preserves_distinct_parts() {
    let multipart = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "text": "A" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "text": "B" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "message", "id": "msg_a", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "A" },
                        { "type": "output_text", "text": "B" }] } }),
        ),
        completed(json!([message_output("AB")]), usage()),
    ])
    .unwrap();
    assert_eq!(multipart.message["content"], "AB");

    let weak_messages = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done",
                "item": { "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "A" }] } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done",
                "item": { "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "B" }] } }),
        ),
        completed(json!([message_output("AB")]), usage()),
    ])
    .unwrap();
    assert_eq!(weak_messages.message["content"], "AB");

    let single_weak = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.done", "text": "A" }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(single_weak.message["content"], "A");
}

#[test]
fn completed_content_parts_supply_text_without_duplicating_other_events() {
    let part = |index, text: &str| {
        event(
            None,
            json!({
                "type":"response.content_part.done","item_id":"msg","output_index":1,
                "content_index":index,"part":{"type":"output_text","text":text}
            }),
        )
    };
    let end = || {
        completed(
            json!([{"type":"reasoning","id":"rs","summary":[]}]),
            usage(),
        )
    };
    let response = collect(vec![part(1, " two"), part(0, "one"), part(0, "one"), end()]).unwrap();
    assert_eq!(response.message["content"], "one two");

    let reply = collect(vec![
        event(
            None,
            json!({"type":"response.output_text.done","text":"one"}),
        ),
        part(0, "one"),
        end(),
    ])
    .unwrap();
    assert_eq!(reply.message["content"], "one");
    let reply = collect(vec![
        event(
            None,
            json!({"type":"response.output_text.done","item_id":"msg",
            "output_index":1,"content_index":0,"text":"one"}),
        ),
        part(0, "preview"),
        part(1, " two"),
        end(),
    ])
    .unwrap();
    assert_eq!(reply.message["content"], "one two");
    let refused = collect(vec![
        event(None, json!({"type":"response.content_part.done","part":{"type":"refusal","refusal":"PRIVATE"}})),
        end(),
    ]).unwrap_failure();
    assert_eq!(refused.code(), "restricted_output");
    assert!(!refused.partial().unwrap().to_string().contains("PRIVATE"));
    let reply = collect(vec![
        part(0, "preview"),
        completed(json!([message_output("final")]), usage()),
    ])
    .unwrap();
    assert_eq!(reply.message["content"], "final");
}

#[test]
fn stream_weak_duplicate_text_without_terminal_is_rejected() {
    let weak_done = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.done", "text": "A" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.done", "text": "A" }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(weak_done.kind(), "protocol");
    assert_eq!(weak_done.code(), "ambiguous_text_fallback");

    // Identical anonymous `output_item.done` frames deduplicate safely without doubling text.
    let deduped_items = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done",
                "item": { "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "A" }] } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done",
                "item": { "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "A" }] } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(deduped_items.message["content"], "A");
}

#[test]
fn stream_duplicate_anonymous_terminal_messages_deduplicate_without_doubling() {
    let duplicate = collect(vec![completed(
        json!([
            { "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": "A" }] },
            { "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": "A" }] }
        ]),
        usage(),
    )])
    .unwrap();
    assert_eq!(duplicate.message["content"], "A");

    let distinct = collect(vec![completed(
        json!([
            { "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": "A" }] },
            { "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": "B" }] }
        ]),
        usage(),
    )])
    .unwrap();
    assert_eq!(distinct.message["content"], "AB");
}

#[test]
fn stream_done_before_delta_cannot_complete_with_prefix_arguments() {
    let error = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.done", "item_id": "fc_a",
                "output_index": 0, "arguments": "{\"q\":1}" }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a",
                "output_index": 0, "delta": "{\"q\":" }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "conflicting_function_arguments");
}

#[test]
fn stream_duplicate_text_done_events_deduplicate_idempotently_and_reject_conflicts() {
    let duplicate_done = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "content_index": 0, "text": "A" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "content_index": 0, "text": "A" }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(duplicate_done.message["content"], "A");

    let conflicting_done = collect(vec![
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "content_index": 0, "text": "A" }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.done", "item_id": "msg_a",
                "output_index": 0, "content_index": 0, "text": "B" }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(conflicting_done.kind(), "protocol");
    assert_eq!(conflicting_done.code(), "duplicate_text_fallback");

    let item = json!({ "type": "message", "id": "msg_a", "role": "assistant",
        "content": [{ "type": "output_text", "text": "A" }] });
    let duplicate_item = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "message", "id": "msg_a", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "A" }] } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(duplicate_item.message["content"], "A");
}

#[test]
fn stream_added_placeholder_arguments_and_remarshaled_json_succeed() {
    // Gateways often initialize `output_item.added` with `{}` before streaming
    // real deltas, and re-marshal JSON keys/whitespace in `output_item.done`.
    let completion = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{}" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a",
                "output_index": 0, "delta": "{\"b\": 2, \"a\": 1}" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a",
                    "name": "lookup", "arguments": "{\"a\":1,\"b\":2}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(
        completion.message["tool_calls"][0]["function"]["arguments"],
        "{\"a\":1,\"b\":2}"
    );
}

#[test]
fn stream_constant_output_index_zero_for_sequential_tool_calls_succeeds() {
    let completion = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "lookup", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1",
                "output_index": 0, "delta": "{\"q\":1}" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "lookup", "arguments": "{\"q\":1}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_2", "call_id": "call_2",
                    "name": "write_value", "arguments": "" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_2",
                "output_index": 0, "delta": "{\"v\":2}" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_2", "call_id": "call_2",
                    "name": "write_value", "arguments": "{\"v\":2}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    let calls = completion.message["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "call_1");
    assert_eq!(calls[1]["id"], "call_2");
}

#[tokio::test]
async fn loopback_non_stream_json_response_and_gateway_error_are_handled() {
    let json_reply = json!({
        "id": "resp_json_1",
        "object": "response",
        "status": "completed",
        "error": null,
        // Compatible gateways can omit both message.id and output_text.annotations.
        "output": [{"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":"non-stream reply"}]}],
        "usage": usage(),
    });
    let (base, server) = serve_once(
        200,
        serde_json::to_vec(&json_reply).unwrap(),
        "application/json",
        "",
    )
    .await;
    let adapter = local_client(base);
    let body = adapter.build_request(&[system(), user("hi")], &[]).unwrap();
    let completion = adapter
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(completion.message["content"], "non-stream reply");
    server.await.unwrap();

    // Standard incomplete JSON payload with `"error": null` preserves incomplete classification.
    let incomplete_reply = json!({
        "id": "resp_json_2",
        "object": "response",
        "status": "incomplete",
        "error": null,
        "incomplete_details": { "reason": "max_output_tokens" },
        "output": [],
    });
    let (base, server) = serve_once(
        200,
        serde_json::to_vec(&incomplete_reply).unwrap(),
        "application/json",
        "",
    )
    .await;
    let adapter = local_client(base);
    let body = adapter.build_request(&[system(), user("hi")], &[]).unwrap();
    let err = adapter
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap_failure();
    assert_eq!(err.kind(), "incomplete");
    assert_eq!(err.code(), "output_length");
    server.await.unwrap();

    // HTTP 200 application/json flat gateway error is classified as retryable rate limit.
    let (base, server) = serve_once(
        200,
        br#"{"code":"rate_limited","message":"secret-gateway-detail"}"#.to_vec(),
        "application/json",
        "",
    )
    .await;
    let adapter = local_client(base);
    let body = adapter.build_request(&[system(), user("hi")], &[]).unwrap();
    let err = adapter
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap_failure();
    assert_eq!(err.kind(), "rate_limit");
    assert_eq!(err.retry_policy(), RetryPolicy::Bounded);
    assert!(!format!("{err}").contains("secret"));
    server.await.unwrap();

    // Nested numeric gateway error code (e.g. `{"error":{"code":503}}`) is retryable HTTP 503.
    let (base, server) = serve_once(
        200,
        br#"{"error":{"code":503,"message":"secret-upstream-overload"}}"#.to_vec(),
        "application/json",
        "",
    )
    .await;
    let adapter = local_client(base);
    let body = adapter.build_request(&[system(), user("hi")], &[]).unwrap();
    let err = adapter
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap_failure();
    assert_eq!(err.kind(), "http");
    assert_eq!(err.http_status(), Some(503));
    assert_eq!(err.retry_policy(), RetryPolicy::Bounded);
    assert!(!format!("{err}").contains("secret"));
    server.await.unwrap();
}

#[test]
fn event_names_types_unknown_events_and_trailing_tail_are_tolerated() {
    let by_event_name = collect(vec![
        SseEvent {
            event: Some("response.output_text.delta".into()),
            data: json!({ "delta": "A" }).to_string(),
        },
        SseEvent {
            event: Some("response.completed".into()),
            data: json!({ "response": { "status": "completed" } }).to_string(),
        },
    ])
    .unwrap();
    assert_eq!(by_event_name.message["content"], "A");

    let data_type_wins = collect(vec![
        SseEvent {
            event: Some("vendor.ignored".into()),
            data: json!({ "type": "response.output_text.delta", "delta": "B" }).to_string(),
        },
        event(
            None,
            json!({ "type": "response.completed", "response": { "status": "completed" } }),
        ),
    ])
    .unwrap();
    assert_eq!(data_type_wins.message["content"], "B");

    let tolerated = collect(vec![
        event(
            None,
            json!({ "type": "response.unknown.event", "payload": 1 }),
        ),
        event(None, json!({ "type": "vendor.custom.event", "payload": 2 })),
        event(None, json!({})),
        event(
            None,
            json!({"type":"response.output_text.delta","delta":"accepted"}),
        ),
        SseEvent {
            event: None,
            data: "[DONE]".into(),
        },
        event(
            None,
            json!({ "type": "response.completed", "response": { "status": "completed" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_text.delta", "delta": "ignored" }),
        ),
    ])
    .unwrap();
    assert_eq!(tolerated.message["content"], "accepted");
}

#[test]
fn protocol_errors_include_bounded_audit_partial() {
    let mut collector = Collector::new();
    let first = SseEvent {
        event: None,
        data: json!({ "type": "response.output_text.delta", "delta": "Hel" }).to_string(),
    };
    collector.event(&first).unwrap();
    let error = collector
        .event(&SseEvent {
            event: None,
            data: "{".into(),
        })
        .unwrap_failure();
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "invalid_json");
    let partial = error.partial().unwrap();
    assert_eq!(partial["audit_only"], true);
    assert_eq!(partial["message"]["content"], "Hel");
    assert_eq!(partial["usage"], Value::Null);
}

#[test]
fn responses_single_event_limit_is_eight_mebibytes() {
    assert_eq!(MAX_EVENT_BYTES, 8 * 1024 * 1024);
    assert_eq!(MAX_RESPONSE_BYTES, 16 * 1024 * 1024);
    let mut decoder = Decoder::new(MAX_EVENT_BYTES);
    let too_large = vec![b'a'; MAX_EVENT_BYTES + 1];
    assert_eq!(
        decoder.push(&too_large).unwrap_failure(),
        crate::providers::sse::SseError::TooLarge
    );
}

#[test]
fn total_stream_bound_is_enforced() {
    let padding = "x".repeat(MAX_RESPONSE_BYTES);
    let data = format!("{{\"type\":\"response.unknown\",\"pad\":\"{padding}\"}}");
    let error = collect(vec![SseEvent { event: None, data }]).unwrap_failure();
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "response_too_large");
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

async fn serve_once(
    status: u16,
    body: Vec<u8>,
    content_type: &str,
    extra: &str,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let content_type = content_type.to_owned();
    let extra = extra.to_owned();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let header = format!(
            "HTTP/1.1 {status} Mock\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
            body.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        let _ = socket.write_all(&body).await;
        request
    });
    (format!("http://{address}/v1"), handle)
}

fn local_client(base_url: String) -> ChatClient {
    ChatClient::new(
        ProviderConfig {
            base_url,
            idle_timeout_ms: 500,
            total_timeout_ms: 3000,
            ..responses_config()
        },
        "fake-loopback-secret".into(),
    )
    .unwrap()
}

fn sse_bytes(events: &[Value]) -> Vec<u8> {
    let mut text = String::from(": heartbeat\r\n\r\n");
    for event in events {
        text.push_str(&format!("data: {event}\r\n\r\n"));
    }
    text.into_bytes()
}

fn text_stream(text: &str) -> Vec<u8> {
    sse_bytes(&[
        json!({ "type": "response.created", "response": { "id": "resp_loop", "model": "m", "status": "in_progress" } }),
        json!({ "type": "response.output_text.delta", "delta": text }),
        json!({ "type": "response.output_text.done", "text": text }),
        json!({ "type": "response.completed", "response": {
            "id": "resp_loop", "model": "m", "status": "completed",
            "output": [{ "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": text }] }],
            "usage": usage()
        } }),
    ])
}

#[tokio::test]
async fn probe_uses_base_models_for_responses_and_legacy_suffixes() {
    for (suffix, expected_path) in [
        ("", "/models"),
        ("/", "/models"),
        ("/v1", "/v1/models"),
        ("/responses", "/models"),
        ("/v1/responses", "/v1/models"),
        ("/v1/responses/", "/v1/models"),
    ] {
        let (base, server) = serve_once(
            200,
            br#"{"data":[{"id":"responses-model"}]}"#.to_vec(),
            "application/json",
            "",
        )
        .await;
        let root = base.strip_suffix("/v1").unwrap().to_owned();
        let adapter = local_client(format!("{root}{suffix}"));
        let report = adapter.probe(CancellationToken::new()).await.unwrap();
        assert!(report.reachable && !report.inference_called);
        assert_eq!(report.http_status, 200);
        assert_eq!(report.model_endpoint, ModelEndpointSupport::Supported);
        assert_eq!(report.model_ids, ["responses-model"]);
        let head = server.await.unwrap();
        let head = String::from_utf8(head).unwrap();
        assert!(
            head.starts_with(&format!("GET {expected_path} HTTP/1.1\r\n")),
            "{suffix}: {head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer fake-loopback-secret\r\n")
        );
        assert!(!format!("{report:?}").contains("fake-loopback-secret"));
    }

    let (base, server) = serve_once(404, b"private-body".to_vec(), "application/json", "").await;
    let report = local_client(base)
        .probe(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(report.model_endpoint, ModelEndpointSupport::Unsupported);
    assert_eq!(
        report.diagnostic,
        Some("models_endpoint_unsupported_inference_not_tested")
    );
    server.await.unwrap();
}

#[tokio::test]
async fn text_completions_discard_unrequested_reasoning_from_json() {
    let response = json!({"status":"completed","usage":usage(),"output":[
        {"type":"reasoning","id":"rs_aux","summary":[{"type":"summary_text","text":"PRIVATE_TRACE"}]},
        message_output("visible")
    ]});
    for mode in [CompletionMode::StandaloneText, CompletionMode::Conversation] {
        let (url, server) = serve_once(
            200,
            response.to_string().into_bytes(),
            "application/json",
            "",
        )
        .await;
        let client = local_client(url);
        let body = client
            .build_request(&[system(), user("summarize")], &[])
            .unwrap();
        let result = client
            .complete_for(mode, None, body, CancellationToken::new(), None, None)
            .await;
        server.await.unwrap();
        let reply = result.unwrap();
        assert_eq!(
            reply.message,
            json!({"role":"assistant","content":"visible"})
        );
        assert_eq!(reply.usage.unwrap()["prompt_tokens"], 10);
        assert!(!reply.metadata.to_string().contains("PRIVATE_TRACE"));
    }
}

#[test]
fn standalone_reasoning_cannot_supply_visible_text_or_replace_a_terminal() {
    let mut collector = Collector::new();
    collector.mode = CompletionMode::StandaloneText;
    collector
        .event(&event(
            None,
            json!({"type":"response.reasoning_summary_text.delta","delta":"PRIVATE_TRACE"}),
        ))
        .unwrap();
    let error = collector.complete().unwrap_failure();
    assert_eq!(error.code(), "missing_terminal");
    assert!(
        !error
            .partial()
            .unwrap()
            .to_string()
            .contains("PRIVATE_TRACE")
    );

    let mut collector = Collector::new();
    collector.mode = CompletionMode::StandaloneText;
    collector.event(&completed(json!([{"type":"reasoning","summary":[{"type":"summary_text","text":"PRIVATE_TRACE"}]}]), usage())).unwrap();
    assert!(collector.complete().unwrap().message["content"].is_null());
}

#[tokio::test]
async fn loopback_posts_canonical_body_and_completes_on_terminal_without_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let frame = text_stream("streamed");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
            )
            .await
            .unwrap();
        socket.write_all(&frame).await.unwrap();
        // Keep the connection open: a client that waits for EOF must time out.
        let mut byte = [0u8; 1];
        let _ = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte)).await;
        request
    });
    let adapter = local_client(format!("http://{address}/v1"));
    let messages = [system(), user("stream please")];
    let body = adapter.build_request(&messages, &[]).unwrap();
    let completion = tokio::time::timeout(
        Duration::from_secs(1),
        adapter.complete(body.clone(), CancellationToken::new(), None),
    )
    .await
    .expect("terminal event must end collection without EOF or [DONE]")
    .unwrap();
    assert_eq!(completion.message["content"], "streamed");
    assert_eq!(completion.finish_reason, "stop");
    assert_eq!(completion.usage.as_ref().unwrap()["prompt_tokens"], 10);
    let request = server.await.unwrap();
    let head = String::from_utf8_lossy(&request);
    assert!(head.starts_with("POST /v1/responses HTTP/1.1\r\n"));
    let end = request
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap()
        + 4;
    assert_eq!(
        serde_json::from_slice::<Value>(&request[end..]).unwrap(),
        body
    );
}

#[tokio::test]
async fn loopback_reasoning_parts_are_preview_only_and_replay_terminal_output() {
    let reasoning = json!({"type":"reasoning","id":"rs_step","status":"completed","summary":[],
        "content":[{"type":"reasoning_text","text":"TERMINAL_REASONING"}],
        "encrypted_content":"TERMINAL_CIPHERTEXT"});
    let mut before_terminal = reasoning.clone();
    before_terminal
        .as_object_mut()
        .unwrap()
        .remove("encrypted_content");
    let output = json!([reasoning, message_output("visible")]);
    let stream = sse_bytes(&[
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"reasoning","id":"rs_step","status":"in_progress","summary":[]}}),
        reasoning_part("response.reasoning_part.added", "PRIVATE_PART_ADDED"),
        json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"rs_step",
            "content_index":0,"delta":"PRIVATE_DELTA"}),
        json!({"type":"response.reasoning_text.done","output_index":0,"item_id":"rs_step",
            "content_index":0,"text":"PRIVATE_TEXT_DONE"}),
        reasoning_part("response.reasoning_part.done", "PRIVATE_PART_DONE"),
        json!({"type":"response.output_item.done","output_index":0,"item":before_terminal}),
        json!({"type":"response.output_text.delta","output_index":1,"item_id":"msg_test",
            "content_index":0,"delta":"visible"}),
        json!({"type":"response.completed","response":{"id":"resp_step","status":"completed",
            "output":output,"usage":usage()}}),
    ]);
    let (base_url, server) = serve_once(200, stream, "text/event-stream", "").await;
    let config = ProviderConfig {
        reasoning_effort: Some("medium".into()),
        ..local_client(base_url).config.clone()
    };
    let adapter = ChatClient::new(config, "fake-loopback-secret".into()).unwrap();
    let mut messages = vec![system(), user("first turn")];
    let body = adapter.build_request(&messages, &[]).unwrap();
    let (sender, mut previews) = tokio::sync::mpsc::channel(16);
    let completion = adapter
        .complete(body.clone(), CancellationToken::new(), Some(sender))
        .await
        .unwrap();
    let empty = json!({"type":"preview","message":{"role":"assistant","content":null}});
    let visible = json!({"type":"preview","message":{"role":"assistant","content":"visible"}});
    let mut last = None;
    while let Ok(preview) = previews.try_recv() {
        assert!(preview == empty || preview == visible, "{preview}");
        last = Some(preview);
    }
    assert_eq!(last, Some(visible));
    assert_eq!(completion.message["content"], "visible");
    assert_eq!(completion.message[continuation::FIELD]["output"], output);
    assert!(!completion.message.to_string().contains("PRIVATE_"));

    let post = String::from_utf8(server.await.unwrap()).unwrap();
    let (head, sent) = post.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("POST /v1/responses HTTP/1.1\r\n"));
    assert_eq!(serde_json::from_str::<Value>(sent).unwrap(), body);
    let next = user("next turn");
    messages.extend([completion.message, next]);
    let replay = adapter.build_request(&messages, &[]).unwrap();
    let mut expected = body["input"].as_array().unwrap().clone();
    expected.extend(output.as_array().unwrap().iter().cloned());
    expected.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next turn"}]}));
    assert_eq!(replay["input"], json!(expected));
    assert!(!replay.to_string().contains("PRIVATE_"));
}

#[tokio::test]
async fn loopback_http_errors_are_redacted_without_retry() {
    for status in [400, 401, 402, 429, 503, 302] {
        let (base, server) = serve_once(
            status,
            b"fake-loopback-secret private-body".to_vec(),
            "text/event-stream",
            "Location: http://127.0.0.1:1/should-not-follow\r\n",
        )
        .await;
        let adapter = local_client(base);
        let body = adapter
            .build_request(&[system(), user("request-private")], &[])
            .unwrap();
        let error = adapter
            .complete(body, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), "http");
        assert_eq!(error.http_status(), Some(status));
        assert!(error.partial().is_none());
        let diagnostic = format!("{error} {error:?}");
        assert!(!diagnostic.contains("private"));
        assert!(!diagnostic.contains("secret"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn cancellation_during_responses_stream_preserves_partial() {
    for effort in [None, Some("medium")] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let frame = sse_bytes(&[json!({
            "type": "response.output_text.delta", "item_id":"msg_partial","output_index":0,"delta": "partial"
        })]);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
            )
            .await
            .unwrap();
            let _ = socket.write_all(&frame).await;
            let mut byte = [0u8; 1];
            let _ = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte)).await;
        });
        let mut config = local_client(format!("http://{address}/v1")).config.clone();
        config.reasoning_effort = effort.map(str::to_owned);
        let adapter = ChatClient::new(config, "loopback-only".into()).unwrap();
        let body = adapter
            .build_request(&[system(), user("cancel please")], &[])
            .unwrap();
        let cancel = CancellationToken::new();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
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
        server.await.unwrap();
    }
}

#[tokio::test]
async fn loopback_stream_idle_timeout_preserves_partial_audit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let frame = sse_bytes(&[json!({
        "type": "response.output_text.delta", "delta": "partial"
    })]);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
            )
            .await
            .unwrap();
        let _ = socket.write_all(&frame).await;
        let mut byte = [0u8; 1];
        let _ = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte)).await;
    });
    let adapter = local_client(format!("http://{address}/v1"));
    let body = adapter
        .build_request(&[system(), user("time out please")], &[])
        .unwrap();
    let error = adapter
        .complete(body, CancellationToken::new(), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), "timeout");
    assert_eq!(error.code(), "stream_idle");
    assert_eq!(error.partial().unwrap()["message"]["content"], "partial");
    server.await.unwrap();
}

#[test]
fn ensure_call_persists_call_id_enforces_duplicates_and_strict_anonymous_routing() {
    // Parallel calls streamed via arguments.delta keyed solely by call_id stay isolated.
    let parallel = collect(vec![
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta",
                "call_id": "call_1", "delta": "{\"a\":1}" }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta",
                "call_id": "call_2", "delta": "{\"b\":2}" }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done",
                "item": { "type": "function_call", "call_id": "call_1", "name": "read_a" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done",
                "item": { "type": "function_call", "call_id": "call_2", "name": "read_b" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    let calls = parallel.message["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "call_1");
    assert_eq!(calls[0]["function"]["arguments"], "{\"a\":1}");
    assert_eq!(calls[1]["id"], "call_2");
    assert_eq!(calls[1]["function"]["arguments"], "{\"b\":2}");

    // Duplicate call_id across distinct output_index (even without id) fails closed.
    let dup_out = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "call_id": "call_dup",
                    "name": "read_a", "arguments": "{}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 1,
                "item": { "type": "function_call", "call_id": "call_dup",
                    "name": "read_a", "arguments": "{}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(dup_out.code(), "duplicate_tool_call_id");

    // Duplicate call_id with distinct item ids sharing output_index: 0 fails closed.
    let dup_item = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_dup",
                    "name": "read_a", "arguments": "{}" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_b", "call_id": "call_dup",
                    "name": "read_a", "arguments": "{}" } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap_failure();
    assert_eq!(dup_item.code(), "duplicate_tool_call_id");

    // Anonymous delta when two calls are open rejects ambiguously instead of guessing.
    let ambiguous = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_1", "call_id": "c1", "name": "a" } }),
        ),
        event(
            None,
            json!({ "type": "response.output_item.added", "output_index": 1,
                "item": { "type": "function_call", "id": "fc_2", "call_id": "c2", "name": "b" } }),
        ),
        event(
            None,
            json!({ "type": "response.function_call_arguments.delta", "delta": "{}" }),
        ),
    ])
    .unwrap_failure();
    assert_eq!(ambiguous.code(), "ambiguous_function_call");

    // Terminal item missing call_id must not steal a streamed call_id via item_id.
    let stolen = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_1", "call_id": "c1",
                    "name": "a", "arguments": "{}" } }),
        ),
        completed(
            json!([{ "type": "function_call", "id": "fc_1", "name": "a", "arguments": "{}" }]),
            usage(),
        ),
    ])
    .unwrap_failure();
    assert_eq!(stolen.code(), "missing_tool_call_id");

    // Whitespace-only arguments match "{ }" and normalize to "{}" in emitted tool_calls.
    assert!(arguments_match("{ }", ""));
    assert!(arguments_match("{}", "   "));
    let ws = collect(vec![
        event(
            None,
            json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_ws", "call_id": "c_ws",
                    "name": "ping", "arguments": "   " } }),
        ),
        completed(json!([]), usage()),
    ])
    .unwrap();
    assert_eq!(ws.message["tool_calls"][0]["function"]["arguments"], "{}");
}
