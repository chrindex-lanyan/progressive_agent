//! Anthropic Messages API v1 adapter.
//!
//! This module owns the Messages request projection and its bounded SSE
//! collector. It is independent from the Chat Completions and OpenAI Responses
//! adapters: a frozen ProviderConfig with the anthropic_messages profile never
//! falls back to Chat, and Chat/Responses request bytes are unchanged.
//!
//! Text, function tools and tool results use an explicit top-level system and
//! max_tokens. Explicit thinking preserves complete content with a fixed
//! request prefix and a strict signature policy unless explicitly opted out.
//! The original text-only mode remains unchanged. Vision, beta
//! headers, cache_control and mid-conversation system changes are unsupported.
//!
//! Authentication is adapter-owned: every inference and probe request sends
//! x-api-key plus the single anthropic-version constant and never the OpenAI
//! Bearer header.
//!
//! Downgrade behavior: an older Core does not know the anthropic_messages
//! profile, so its catalog deserialization fails closed instead of silently
//! routing the provider through another protocol.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::ACCEPT;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::Sender;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::chat::{
    ChatClient, Completion, CompletionMode, Profile, ProviderConfig, ProviderError,
    classify_provider_error, classify_untyped_gateway_error, fail, function_name,
    inference_http_error, nonempty_string, object, project_tools, provider_error_code, sse_error,
    tool_call_protocol_error, transport_error,
};
use super::sse::{Decoder, SseEvent};
use crate::compaction::{L2_SUMMARY_PREFIX, L2_SYNTHETIC_REASONING};

pub(crate) mod continuation;

/// The single adapter-owned protocol version sent with every request.
pub(super) const VERSION: &str = "2023-06-01";
/// Header name carrying the credential; never the OpenAI Bearer header.
pub(super) const API_KEY_HEADER: &str = "x-api-key";
/// Header name carrying VERSION.
pub(super) const VERSION_HEADER: &str = "anthropic-version";

/// A single frame may carry a complete content block, so one event is allowed
/// to exceed a Chat delta. The total stream is bounded below as well.
const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_CALLS: usize = 1024;
const MAX_CONTENT_BLOCKS: usize = 4096;
const MAX_MESSAGES: usize = 65_536;
// Anthropic requires a leading user turn. This non-whitespace placeholder has
// no instructions or historical claims and preserves the following assistant
// summary/history at its original authority instead of changing its role.
const LEADING_USER_PLACEHOLDER: &str = "(empty)";

const REQUEST_KEYS: [&str; 8] = [
    "model",
    "max_tokens",
    "stream",
    "system",
    "messages",
    "tools",
    "thinking",
    "output_config",
];

// ---------------------------------------------------------------------------
// Deterministic request projection
// ---------------------------------------------------------------------------

/// Pure, credential-free projection of normalized OpenAI-shaped internal
/// history into an Anthropic Messages request body. The same frozen input
/// always produces the same body; no environment or transport value is read.
#[cfg(test)]
pub(super) fn build_request(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
) -> Result<Value, ProviderError> {
    build_request_with_fallback(config, messages, tools, false, Default::default())
}

pub(super) fn build_request_with_fallback(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
    allow_canonical_fallback: bool,
    options: super::responses::ProjectionOptions,
) -> Result<Value, ProviderError> {
    config.validate()?;
    let tools = messages_tools(tools)?;
    let (system, messages) =
        project_messages(messages, config, &tools, allow_canonical_fallback, options)?;
    let body = request_body(config, &system, messages, &tools);
    if continuation::enabled(config) {
        validate_body(config, &body)?;
    }
    Ok(body)
}

fn request_body(
    config: &ProviderConfig,
    system: &str,
    messages: Vec<Value>,
    tools: &[Value],
) -> Value {
    let mut body = json!({
        "model": config.model,
        "max_tokens": config.max_output_tokens,
        "stream": true,
        "system": system,
        "messages": messages,
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if let Some(thinking) = &config.anthropic_thinking {
        body["thinking"] = json!(thinking);
        if let Some(effort) = &config.reasoning_effort {
            body["output_config"] = json!({"effort": effort});
        }
    }
    body
}

/// Maps the existing Chat-shaped function definitions to Anthropic tool
/// definitions. Chat's own validation is reused so wire names, order,
/// descriptions and parameter schemas keep exactly the existing rules.
pub(super) fn messages_tools(tools: &[Value]) -> Result<Vec<Value>, ProviderError> {
    let validated = project_tools(tools)?;
    let mut projected = Vec::with_capacity(validated.len());
    for tool in validated {
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| fail("protocol", "missing_function"))?;
        let mut item = Map::new();
        item.insert(
            "name".into(),
            function
                .get("name")
                .cloned()
                .ok_or_else(|| fail("protocol", "missing_function_name"))?,
        );
        if let Some(description) = function.get("description") {
            item.insert("description".into(), description.clone());
        }
        item.insert(
            "input_schema".into(),
            function
                .get("parameters")
                .cloned()
                .ok_or_else(|| fail("protocol", "missing_function_parameters"))?,
        );
        projected.push(Value::Object(item));
    }
    Ok(projected)
}

/// Projects the frozen internal history into one top-level system string and
/// strictly alternating user/assistant messages.
///
/// Tool results become user content tool_result blocks immediately after the
/// assistant tool_use blocks, before any ordinary user text. Consecutive
/// same-role content is merged without changing meaning.
fn project_messages(
    messages: &[Value],
    config: &ProviderConfig,
    tools: &[Value],
    allow_canonical_fallback: bool,
    options: super::responses::ProjectionOptions,
) -> Result<(String, Vec<Value>), ProviderError> {
    let Some((first, rest)) = messages.split_first() else {
        return Err(fail("configuration", "empty_messages"));
    };
    let first = object(first)?;
    if first.contains_key(crate::images::MESSAGE_FIELD) {
        return Err(fail("unsupported", "image_input_message_role"));
    }
    if first.get("role").and_then(Value::as_str) != Some("system") {
        return Err(fail("protocol", "missing_system_message"));
    }
    only_keys(first, &["role", "content"], "unknown_message_field")?;
    let system = first
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| message_content_error(first.get("content")))?
        .to_owned();

    let omitted = options.rejections.omissions(rest);
    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut image_budget = super::images::ImageBudget::default();

    for (index, message) in rest.iter().enumerate() {
        let message = object(message)?;
        let images = super::images::project(config, message, &mut image_budget)?;
        let role = nonempty_string(message.get("role"), "missing_message_role")?;
        if role == "system" {
            // Anthropic has no mid-conversation system role.
            return Err(fail("protocol", "duplicate_system_message"));
        }
        if !matches!(role, "user" | "assistant" | "tool") {
            return Err(fail("unsupported", "message_role"));
        }
        if !pending.is_empty() && role != "tool" {
            return Err(fail("protocol", "unresolved_tool_results"));
        }
        match role {
            "user" => {
                only_keys(
                    message,
                    &["role", "content", crate::images::MESSAGE_FIELD],
                    "unknown_message_field",
                )?;
                let text = message
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| message_content_error(message.get("content")))?;
                if text.is_empty() {
                    return Err(fail("protocol", "empty_text_block"));
                }
                let mut blocks = vec![json!({"type":"text","text":text})];
                blocks.extend(images.iter().map(super::images::anthropic_block));
                push_blocks(&mut turns, "user", blocks)?;
            }
            "tool" => {
                only_keys(
                    message,
                    &[
                        "role",
                        "content",
                        "tool_call_id",
                        crate::images::MESSAGE_FIELD,
                    ],
                    "unknown_message_field",
                )?;
                let id = nonempty_string(message.get("tool_call_id"), "missing_tool_result_id")?;
                let Some(position) = pending.iter().position(|pending| pending == id) else {
                    return Err(fail("protocol", "orphan_or_duplicate_tool_result"));
                };
                pending.remove(position);
                let content = message
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| message_content_error(message.get("content")))?;
                if omitted.contains(&index) {
                    continue;
                }
                let tool_content = if images.is_empty() {
                    json!(content)
                } else {
                    let mut parts =
                        Vec::with_capacity(images.len() + usize::from(!content.is_empty()));
                    if !content.is_empty() {
                        parts.push(json!({"type":"text","text":content}));
                    }
                    parts.extend(images.iter().map(super::images::anthropic_block));
                    Value::Array(parts)
                };
                push_blocks(
                    &mut turns,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": tool_content,
                    })],
                )?;
            }
            "assistant" => {
                if message.contains_key(continuation::FIELD) {
                    let mut prefix: Vec<Value> = Vec::with_capacity(turns.len() + 1);
                    if turns.first().is_some_and(|(role, _)| *role != "user") {
                        prefix.push(json!({
                            "role": "user",
                            "content": [{"type":"text","text":LEADING_USER_PLACEHOLDER}],
                        }));
                    }
                    prefix.extend(
                        turns
                            .iter()
                            .map(|(role, content)| json!({"role":role,"content":content})),
                    );
                    let mut body = request_body(config, &system, prefix, tools);
                    let original = Value::Object(message.clone());
                    let projected = if index < options.checkpoint_history {
                        // Signatures belong to the original content blocks. Only
                        // the request prefix was replaced by the checkpoint.
                        continuation::validate_config(&original, config).map(|()| {
                            original[continuation::FIELD]["content"]
                                .as_array()
                                .unwrap()
                                .clone()
                        })
                    } else {
                        continuation::project(&original, config, &mut body)
                    };
                    match projected {
                        Ok(blocks) => {
                            turns = body["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|turn| {
                                    (
                                        if turn["role"] == "user" {
                                            "user"
                                        } else {
                                            "assistant"
                                        },
                                        turn["content"].as_array().unwrap().clone(),
                                    )
                                })
                                .collect();
                            for block in blocks.iter().filter(|block| block["type"] == "tool_use") {
                                let id = block["id"].as_str().unwrap().to_owned();
                                if !seen_calls.insert(id.clone()) {
                                    return Err(fail("protocol", "duplicate_tool_call_id"));
                                }
                                pending.push(id);
                            }
                            push_blocks(&mut turns, "assistant", blocks)?;
                            continue;
                        }
                        Err(error)
                            if allow_canonical_fallback
                                && super::continuation::is_resettable_error(&error) => {}
                        Err(error) => return Err(error),
                    }
                }
                if allow_canonical_fallback {
                    only_keys(
                        message,
                        &[
                            "role",
                            "content",
                            "tool_calls",
                            continuation::FIELD,
                            "reasoning_content",
                        ],
                        "unknown_message_field",
                    )?;
                } else if is_l2_summary(message) {
                    // Only the exact Harness v4 marker is discarded. This is
                    // static metadata, never arbitrary provider reasoning.
                    only_keys(
                        message,
                        &["role", "content", "reasoning_content"],
                        "unknown_message_field",
                    )?;
                } else {
                    if message.contains_key("reasoning_content") {
                        return Err(fail(
                            "unsupported",
                            "incompatible_history_reasoning_content",
                        ));
                    }
                    only_keys(
                        message,
                        &["role", "content", "tool_calls"],
                        "unknown_message_field",
                    )?;
                }
                let content = message.get("content");
                if content.is_some_and(|value| !value.is_null() && !value.is_string()) {
                    return Err(fail("unsupported", "message_content_type"));
                }
                let calls = match message.get("tool_calls").filter(|value| !value.is_null()) {
                    None => &[][..],
                    Some(Value::Array(calls)) => calls.as_slice(),
                    Some(_) => return Err(fail("unsupported", "tool_calls_type")),
                };
                if message
                    .get("tool_calls")
                    .is_some_and(|value| !value.is_null())
                    && calls.is_empty()
                {
                    return Err(fail("protocol", "invalid_tool_call_count"));
                }
                if calls.len() > MAX_TOOL_CALLS {
                    return Err(fail("protocol", "invalid_tool_call_count"));
                }
                let mut blocks = Vec::with_capacity(calls.len() + 1);
                if let Some(text) = content
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                let mut ids = Vec::with_capacity(calls.len());
                for call in calls {
                    let call = object(call)?;
                    only_keys(
                        call,
                        &["id", "type", "function"],
                        "unknown_function_call_field",
                    )?;
                    if call.get("type").and_then(Value::as_str) != Some("function") {
                        return Err(fail("unsupported", "tool_type"));
                    }
                    let id = nonempty_string(call.get("id"), "missing_tool_call_id")?;
                    if !seen_calls.insert(id.to_owned()) {
                        return Err(fail("protocol", "duplicate_tool_call_id"));
                    }
                    let function = object(
                        call.get("function")
                            .ok_or_else(|| fail("protocol", "missing_function"))?,
                    )?;
                    only_keys(
                        function,
                        &["name", "arguments"],
                        "unknown_function_call_field",
                    )?;
                    let name = nonempty_string(function.get("name"), "missing_function_name")?;
                    if !function_name(name) {
                        return Err(fail("protocol", "invalid_function_name"));
                    }
                    let arguments = function
                        .get("arguments")
                        .and_then(Value::as_str)
                        .ok_or_else(|| fail("protocol", "arguments_must_be_string"))?;
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": parse_tool_input(arguments)?,
                    }));
                    ids.push(id.to_owned());
                }
                if blocks.is_empty() {
                    return Err(fail("protocol", "empty_assistant_content"));
                }
                if !omitted.contains(&index) {
                    push_blocks(&mut turns, "assistant", blocks)?;
                }
                pending.extend(ids);
            }
            _ => unreachable!("role checked above"),
        }
    }
    if !pending.is_empty() {
        return Err(fail("protocol", "unresolved_tool_results"));
    }
    let Some((first_role, _)) = turns.first() else {
        return Err(fail("protocol", "missing_user_message"));
    };
    let needs_leading_user = *first_role != "user";
    if needs_leading_user {
        if turns.len() >= MAX_MESSAGES {
            return Err(fail("protocol", "too_many_messages"));
        }
        turns.insert(
            0,
            (
                "user",
                vec![json!({ "type": "text", "text": LEADING_USER_PLACEHOLDER })],
            ),
        );
    }
    for (index, (role, blocks)) in turns.iter().enumerate() {
        if blocks.is_empty() {
            return Err(fail("protocol", "empty_message_content"));
        }
        if index > 0 && turns[index - 1].0 == *role {
            return Err(fail("protocol", "invalid_message_sequence"));
        }
    }
    let messages = turns
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();
    Ok((system, messages))
}

fn push_blocks(
    turns: &mut Vec<(&'static str, Vec<Value>)>,
    role: &'static str,
    blocks: Vec<Value>,
) -> Result<(), ProviderError> {
    if blocks.is_empty() {
        return Ok(());
    }
    match turns.last_mut() {
        Some((last_role, content)) if *last_role == role => {
            if content.len().saturating_add(blocks.len()) > MAX_CONTENT_BLOCKS {
                return Err(fail("protocol", "too_many_content_blocks"));
            }
            content.extend(blocks);
        }
        _ => {
            if blocks.len() > MAX_CONTENT_BLOCKS {
                return Err(fail("protocol", "too_many_content_blocks"));
            }
            if turns.len() >= MAX_MESSAGES {
                return Err(fail("protocol", "too_many_messages"));
            }
            turns.push((role, blocks));
        }
    }
    Ok(())
}

/// Internal tool arguments are a JSON string in the OpenAI-shaped history.
/// Anthropic's input must be an object; malformed or non-object arguments
/// fail closed instead of silently changing the requested tool intent.
fn parse_tool_input(arguments: &str) -> Result<Value, ProviderError> {
    let value: Value =
        serde_json::from_str(arguments).map_err(|_| fail("protocol", "invalid_tool_arguments"))?;
    if !value.is_object() {
        return Err(fail("protocol", "tool_arguments_must_be_object"));
    }
    Ok(value)
}

fn is_l2_summary(message: &Map<String, Value>) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
        && !message.contains_key("tool_calls")
        && message.get("reasoning_content").and_then(Value::as_str) == Some(L2_SYNTHETIC_REASONING)
        && message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.starts_with(L2_SUMMARY_PREFIX))
}

fn message_content_error(content: Option<&Value>) -> ProviderError {
    match content {
        None | Some(Value::Null) => fail("protocol", "missing_message_content"),
        Some(_) => fail("unsupported", "message_content_type"),
    }
}

fn only_keys(
    value: &Map<String, Value>,
    allowed: &[&str],
    code: &'static str,
) -> Result<(), ProviderError> {
    if value.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(fail("unsupported", code));
    }
    Ok(())
}

/// Accepts known fields and null-valued vendor extensions, rejecting any other
/// unknown non-null field.
fn only_or_null_keys(value: &Map<String, Value>, allowed: &[&str]) -> Result<(), ProviderError> {
    if value
        .iter()
        .any(|(key, field)| !allowed.contains(&key.as_str()) && !field.is_null())
    {
        return Err(fail("unsupported", "unknown_content_block_field"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Frozen-body validation
// ---------------------------------------------------------------------------

/// Closed-world validation for a body produced by build_request. The message
/// schema, alternation and tool_use/tool_result pairing are checked directly;
/// this never reverse-matches a Chat request.
pub(super) fn validate_body(config: &ProviderConfig, body: &Value) -> Result<(), ProviderError> {
    config.validate()?;
    let object = body
        .as_object()
        .ok_or_else(|| fail("configuration", "invalid_request_body"))?;
    if object
        .keys()
        .any(|key| !REQUEST_KEYS.contains(&key.as_str()))
    {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    if object.get("model").and_then(Value::as_str) != Some(config.model.as_str())
        || object.get("max_tokens").and_then(Value::as_u64)
            != Some(u64::from(config.max_output_tokens))
        || object.get("stream") != Some(&Value::Bool(true))
        || !object.get("system").is_some_and(Value::is_string)
    {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
        .ok_or_else(|| fail("configuration", "invalid_request_messages"))?;
    if messages.len() > MAX_MESSAGES {
        return Err(fail("protocol", "too_many_messages"));
    }
    if let Some(thinking) = &config.anthropic_thinking {
        if body.get("thinking") != Some(&json!(thinking))
            || body.get("output_config")
                != config
                    .reasoning_effort
                    .as_ref()
                    .map(|effort| json!({"effort":effort}))
                    .as_ref()
        {
            return Err(fail("unsupported", "noncanonical_request_body"));
        }
        if messages.last().unwrap()["role"] != "user" {
            return Err(fail("unsupported", "continuation_requires_user_boundary"));
        }
    } else if body.get("thinking").is_some() || body.get("output_config").is_some() {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    validate_messages(config, messages, continuation::Contract::for_config(config))?;
    match object.get("tools") {
        None => {}
        Some(Value::Array(tools)) => {
            if tools.is_empty() || tools.len() > MAX_TOOL_CALLS {
                return Err(fail("configuration", "invalid_request_tools"));
            }
            validate_tools(tools)?;
        }
        Some(_) => return Err(fail("configuration", "invalid_request_tools")),
    }
    Ok(())
}

fn validate_messages(
    config: &ProviderConfig,
    messages: &[Value],
    contract: Option<continuation::Contract>,
) -> Result<(), ProviderError> {
    let thinking = contract.is_some();
    let mut pending: HashSet<String> = HashSet::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut expected = "user";
    let mut image_budget = super::images::ImageBudget::default();
    for message in messages {
        let message = object(message)?;
        only_keys(message, &["role", "content"], "unknown_message_field")?;
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("protocol", "missing_message_role"))?;
        if role != expected || !matches!(role, "user" | "assistant") {
            return Err(fail("protocol", "invalid_message_sequence"));
        }
        if role == "assistant" && !pending.is_empty() {
            return Err(fail("protocol", "unresolved_tool_results"));
        }
        expected = if role == "user" { "assistant" } else { "user" };
        let blocks = message
            .get("content")
            .and_then(Value::as_array)
            .filter(|blocks| !blocks.is_empty())
            .ok_or_else(|| fail("protocol", "missing_message_content"))?;
        if blocks.len() > MAX_CONTENT_BLOCKS {
            return Err(fail("protocol", "too_many_content_blocks"));
        }
        if let Some(contract) = contract.filter(|_| role == "assistant") {
            continuation::normalized(blocks, contract)?;
        }
        let mut text_seen = false;
        let mut tool_use_seen = false;
        for block in blocks {
            if block["type"] == "image" {
                if role != "user" {
                    return Err(fail("unsupported", "image_input_message_role"));
                }
                if !pending.is_empty() {
                    return Err(fail("protocol", "unresolved_tool_results"));
                }
                super::images::validate_wire(
                    config,
                    block,
                    super::images::WireImage::Anthropic,
                    &mut image_budget,
                )?;
                text_seen = true;
                continue;
            }
            let block = object(block)?;
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    only_keys(block, &["type", "text"], "unknown_content_block_field")?;
                    if block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(|text| text.is_empty() && !(thinking && role == "assistant"))
                    {
                        return Err(fail("protocol", "empty_text_block"));
                    }
                    if role == "user" && !pending.is_empty() {
                        // Tool results must come before ordinary user text.
                        return Err(fail("protocol", "unresolved_tool_results"));
                    }
                    if role == "assistant" && tool_use_seen && !thinking {
                        // Canonical assistant content keeps text before tool_use.
                        return Err(fail("protocol", "invalid_message_sequence"));
                    }
                    text_seen = true;
                }
                Some("tool_use") => {
                    if role != "assistant" {
                        return Err(fail("unsupported", "content_block_type"));
                    }
                    only_keys(
                        block,
                        &["type", "id", "name", "input"],
                        "unknown_content_block_field",
                    )?;
                    let id = nonempty_string(block.get("id"), "missing_tool_call_id")?;
                    if !seen_calls.insert(id.to_owned()) || !pending.insert(id.to_owned()) {
                        return Err(fail("protocol", "duplicate_tool_call_id"));
                    }
                    let name = nonempty_string(block.get("name"), "missing_function_name")?;
                    if !function_name(name) {
                        return Err(fail("protocol", "invalid_function_name"));
                    }
                    if !block.get("input").is_some_and(Value::is_object) {
                        return Err(fail("protocol", "tool_arguments_must_be_object"));
                    }
                    tool_use_seen = true;
                }
                // Already checked by normalized above, including the selected signature policy.
                Some("thinking" | "redacted_thinking") if thinking && role == "assistant" => {}
                Some("tool_result") => {
                    if role != "user" {
                        return Err(fail("unsupported", "content_block_type"));
                    }
                    only_keys(
                        block,
                        &["type", "tool_use_id", "content"],
                        "unknown_content_block_field",
                    )?;
                    let id = nonempty_string(block.get("tool_use_id"), "missing_tool_result_id")?;
                    if !pending.remove(id) {
                        return Err(fail("protocol", "orphan_or_duplicate_tool_result"));
                    }
                    if text_seen {
                        return Err(fail("protocol", "tool_result_after_text"));
                    }
                    match block.get("content") {
                        Some(Value::String(_)) => {}
                        Some(Value::Array(parts))
                            if !parts.is_empty()
                                && parts.len() <= crate::images::MAX_IMAGES + 1 =>
                        {
                            let mut image_parts = parts.as_slice();
                            if parts[0].get("type").and_then(Value::as_str) == Some("text") {
                                let first = object(&parts[0])?;
                                only_keys(first, &["type", "text"], "unknown_content_block_field")?;
                                if first
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .is_none_or(str::is_empty)
                                {
                                    return Err(fail("unsupported", "message_content_type"));
                                }
                                image_parts = &parts[1..];
                            }
                            if image_parts.is_empty() {
                                return Err(fail("unsupported", "message_content_type"));
                            }
                            for part in image_parts {
                                super::images::validate_wire(
                                    config,
                                    part,
                                    super::images::WireImage::Anthropic,
                                    &mut image_budget,
                                )?;
                            }
                        }
                        _ => return Err(fail("unsupported", "message_content_type")),
                    }
                }
                _ => return Err(fail("unsupported", "content_block_type")),
            }
        }
        if role == "user" && !pending.is_empty() {
            return Err(fail("protocol", "unresolved_tool_results"));
        }
    }
    if !pending.is_empty() {
        return Err(fail("protocol", "unresolved_tool_results"));
    }
    Ok(())
}

fn validate_tools(tools: &[Value]) -> Result<(), ProviderError> {
    let mut names = HashSet::new();
    for tool in tools {
        let tool = object(tool)?;
        if tool
            .keys()
            .any(|key| !["name", "description", "input_schema"].contains(&key.as_str()))
        {
            return Err(fail("unsupported", "unknown_tool_definition_field"));
        }
        let name = nonempty_string(tool.get("name"), "invalid_function_name")?;
        if !function_name(name) || !names.insert(name.to_owned()) {
            return Err(fail("configuration", "invalid_or_duplicate_function_name"));
        }
        if !tool.get("input_schema").is_some_and(Value::is_object) {
            return Err(fail("configuration", "function_schema_must_be_object"));
        }
        if tool
            .get("description")
            .is_some_and(|value| !value.is_string())
        {
            return Err(fail("configuration", "invalid_function_description"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded streaming collector
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Usage {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_creation: Option<u64>,
    any_numeric: bool,
}

#[derive(Default)]
struct ToolBlock {
    id: Option<String>,
    name: Option<String>,
    start_input: Value,
    partial_json: String,
    deltas_seen: bool,
}

impl ToolBlock {
    /// Deltas win over the start envelope; a non-empty start input must agree
    /// with the accumulated deltas instead of silently changing intent.
    fn arguments(&self) -> Result<String, ProviderError> {
        if self.deltas_seen {
            let parsed: Value = serde_json::from_str(&self.partial_json)
                .map_err(|_| tool_call_protocol_error("invalid_tool_arguments"))?;
            if !parsed.is_object() {
                return Err(tool_call_protocol_error("tool_arguments_must_be_object"));
            }
            if self
                .start_input
                .as_object()
                .is_some_and(|input| !input.is_empty())
                && parsed != self.start_input
            {
                return Err(tool_call_protocol_error("conflicting_tool_arguments"));
            }
            Ok(self.partial_json.clone())
        } else {
            serde_json::to_string(&self.start_input)
                .map_err(|_| tool_call_protocol_error("tool_arguments_must_be_object"))
        }
    }

    fn partial_arguments(&self) -> String {
        if self.deltas_seen {
            self.partial_json.clone()
        } else {
            self.arguments().unwrap_or_else(|_| "{}".to_owned())
        }
    }

    fn message(&self) -> Value {
        let mut call = json!({ "type": "function", "function": {
            "name": self.name.clone().unwrap_or_default(),
            "arguments": self.partial_arguments(),
        } });
        if let Some(id) = &self.id {
            call["id"] = id.clone().into();
        }
        call
    }
}

enum OpenBlock {
    Text,
    Tool(ToolBlock),
    Thinking {
        text: String,
        signature: Option<String>,
        final_signature_seen: bool,
    },
    Redacted(Value),
}

struct Collector {
    mode: CompletionMode,
    started: bool,
    terminal: bool,
    blocks: usize,
    open: BTreeMap<u64, OpenBlock>,
    text: BTreeMap<u64, String>,
    calls: BTreeMap<u64, ToolBlock>,
    call_ids: HashSet<String>,
    stop_reason: Option<String>,
    usage: Usage,
    metadata: Value,
    data_bytes: usize,
    continuation: Option<(continuation::Contract, Value)>,
    output: BTreeMap<u64, Value>,
    message_delta_seen: bool,
}

const THINKING_DISPLAY_BYTES: usize = crate::runtime::TRANSCRIPT_DISPLAY_BYTES;
const OPERATOR_THINKING_PREVIEW: &str = "anthropic_operator_thinking";

/// Strip the internal projection marker at the ingress boundary. A public
/// plugin observing a normal model preview does not gain Anthropic thought.
pub(crate) fn scope_preview_event(event: &mut Value, operator: bool) {
    if event["method"] != "model.preview" {
        return;
    }
    if let Some(preview) = event
        .pointer_mut("/params/preview")
        .and_then(Value::as_object_mut)
        && preview.remove(OPERATOR_THINKING_PREVIEW).is_some()
        && !operator
        && let Some(message) = preview.get_mut("message").and_then(Value::as_object_mut)
    {
        message.remove("reasoning_content");
    }
}

fn display_thinking_block(block: &Value) -> Option<&str> {
    if block["type"] == "thinking" {
        block["thinking"].as_str()
    } else {
        None
    }
}

fn bounded_display_thinking<'a>(
    parts: impl DoubleEndedIterator<Item = &'a str>,
    max_bytes: usize,
) -> (Option<String>, bool) {
    // This is the suffix of exactly the same byte stream served by preview:
    // retain partial separators and whitespace inside nonblank source blocks.
    let mut remaining = max_bytes;
    let mut tail = Vec::new();
    let mut truncated = false;
    for full in parts.rev().filter(|text| !text.trim().is_empty()) {
        if !tail.is_empty() {
            let separator = &"\n\n"[2 - remaining.min(2)..];
            tail.push(separator);
            if remaining <= 2 {
                truncated = true;
                break;
            }
            remaining -= 2;
        }
        let mut start = full.len().saturating_sub(remaining);
        while !full.is_char_boundary(start) {
            start += 1;
        }
        tail.push(&full[start..]);
        remaining -= full.len() - start;
        if start > 0 {
            truncated = true;
            break;
        }
    }
    if tail.is_empty() {
        return (None, truncated);
    }
    tail.reverse();
    (Some(tail.concat()), truncated)
}

/// Display-only text from an already verified response asset. Never use
/// this projection to reconstruct or validate a provider request.
pub(crate) fn presentation_thinking(message: &Value) -> (Option<String>, bool) {
    if !continuation::has_carrier(message) {
        return (None, false);
    }
    let Some(blocks) = message[super::continuation::FIELD]["content"].as_array() else {
        return (None, false);
    };
    bounded_display_thinking(
        blocks.iter().filter_map(display_thinking_block),
        THINKING_DISPLAY_BYTES,
    )
}

/// Stable, text-only preview projection over the verified message. Keep whole
/// nonblank blocks in order, with the same separator as the mini view.
pub(crate) fn preview_thinking_parts(message: &Value) -> impl Iterator<Item = &str> + Clone {
    message[super::continuation::FIELD]["content"]
        .as_array()
        .filter(|_| continuation::has_carrier(message))
        .into_iter()
        .flatten()
        .filter_map(display_thinking_block)
        .filter(|text| !text.trim().is_empty())
        .flat_map(|text| ["\n\n", text])
        .skip(1)
}

#[cfg(test)]
#[test]
fn preview_thinking_parts_only_selects_visible_text() {
    let message = json!({(super::continuation::FIELD): {"contract": continuation::CONTRACT, "content": [
        {"type":"thinking", "thinking":"  first 界", "signature":"SECRET"},
        {"type":"redacted_thinking", "data":"SECRET"},
        {"type":"thinking", "thinking":"   ", "signature":"SECRET"},
        {"type":"text", "text":"not thinking"},
        {"type":"thinking", "thinking":"second🦀 \n", "signature":"SECRET"}
    ]}});
    assert_eq!(
        preview_thinking_parts(&message).collect::<Vec<_>>(),
        ["  first 界", "\n\n", "second🦀 \n"]
    );
}

#[test]
fn thinking_display_is_exact_utf8_suffix_of_preview() {
    let blocks = ["first🦀 ", " ", "last🦀   "];
    let projected = "first🦀 \n\nlast🦀   ";
    for budget in 1..=projected.len() + 1 {
        let (text, truncated) = bounded_display_thinking(blocks.into_iter(), budget);
        let mut start = projected.len().saturating_sub(budget);
        while !projected.is_char_boundary(start) {
            start += 1;
        }
        assert_eq!(text.as_deref().unwrap_or_default(), &projected[start..]);
        assert_eq!(truncated, start != 0);
    }
}

impl Collector {
    fn new() -> Self {
        Self {
            mode: CompletionMode::Conversation,
            started: false,
            terminal: false,
            blocks: 0,
            open: BTreeMap::new(),
            text: BTreeMap::new(),
            calls: BTreeMap::new(),
            call_ids: HashSet::new(),
            stop_reason: None,
            usage: Usage::default(),
            metadata: json!({
                "profile": Profile::AnthropicMessages,
                "profile_version": 1,
                "usage_state": "missing",
                "message": {},
            }),
            data_bytes: 0,
            continuation: None,
            output: BTreeMap::new(),
            message_delta_seen: false,
        }
    }

    fn for_request(config: &ProviderConfig, body: &Value) -> Result<Self, ProviderError> {
        validate_body(config, body)?;
        let mut collector = Self::new();
        if let Some(contract) = continuation::Contract::for_config(config) {
            collector.continuation =
                Some((contract, continuation::carrier(contract, config, body)?));
            collector.metadata["profile_version"] = json!(contract.profile_version());
        }
        Ok(collector)
    }

    fn allows_empty_signature(&self) -> bool {
        self.continuation
            .as_ref()
            .is_some_and(|(contract, _)| contract.allows_empty_signature())
    }

    fn text_content(&self) -> Value {
        let text: String = self.text.values().map(String::as_str).collect();
        if text.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        }
    }

    fn message(&self) -> Value {
        let content = self.text_content();
        let mut message = json!({ "role": "assistant", "content": content });
        let calls: BTreeMap<_, _> = self
            .calls
            .iter()
            .chain(self.open.iter().filter_map(|(index, block)| match block {
                OpenBlock::Tool(tool) => Some((index, tool)),
                _ => None,
            }))
            .map(|(index, tool)| (index, tool.message()))
            .collect();
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls.into_values().collect());
        }
        message
    }

    fn preview_message(&self) -> Value {
        let mut message = self.message();
        if self.continuation.is_some() {
            // Closed and still-streaming blocks occupy disjoint indices; the
            // gateway can interleave their deltas. Preserve provider order.
            let mut blocks: Vec<_> = self
                .output
                .iter()
                .filter_map(|(index, block)| {
                    display_thinking_block(block).map(|text| (index, text))
                })
                .chain(self.open.iter().filter_map(|(index, block)| match block {
                    OpenBlock::Thinking { text, .. } => Some((index, text.as_str())),
                    _ => None,
                }))
                .collect();
            blocks.sort_unstable_by_key(|(index, _)| **index);
            let (thinking, _) = bounded_display_thinking(
                blocks.into_iter().map(|(_, text)| text),
                THINKING_DISPLAY_BYTES,
            );
            if let Some(thinking) = thinking {
                message["reasoning_content"] = thinking.into();
            }
        }
        message
    }

    fn normalized_usage(&self) -> Option<Value> {
        if !self.usage.any_numeric {
            return None;
        }
        // Anthropic's input_tokens excludes cache traffic, so the OpenAI-shaped
        // prompt counter is the full prompt when at least one input/cache value
        // is known. Partial usage must not fabricate zero-valued missing fields.
        let prompt = if self.usage.input.is_some()
            || self.usage.cache_read.is_some()
            || self.usage.cache_creation.is_some()
        {
            Some(
                self.usage
                    .input
                    .unwrap_or(0)
                    .saturating_add(self.usage.cache_read.unwrap_or(0))
                    .saturating_add(self.usage.cache_creation.unwrap_or(0)),
            )
        } else {
            None
        };
        let completion = self.usage.output;
        let mut usage = Map::new();
        if let Some(prompt) = prompt {
            usage.insert("prompt_tokens".into(), json!(prompt));
        }
        if let Some(completion) = completion {
            usage.insert("completion_tokens".into(), json!(completion));
        }
        if let (Some(prompt), Some(completion)) = (prompt, completion) {
            usage.insert(
                "total_tokens".into(),
                json!(prompt.saturating_add(completion)),
            );
        }
        // Only the DeepSeek-compatible hit alias is emitted: never an additive
        // prompt_tokens_details alias that could double-count the same cache read.
        if let Some(cache_read) = self.usage.cache_read {
            usage.insert("prompt_cache_hit_tokens".into(), json!(cache_read));
        }
        Some(Value::Object(usage))
    }

    fn finish_reason(&self) -> Option<&'static str> {
        match self.stop_reason.as_deref() {
            Some("tool_use") => Some("tool_calls"),
            Some("end_turn" | "stop_sequence") => Some("stop"),
            _ => None,
        }
    }

    fn attach(&self, error: ProviderError) -> ProviderError {
        error.with_attached_partial(json!({
            "message": self.message(),
            "usage": self.normalized_usage(),
            "finish_reason": self.finish_reason(),
            "metadata": self.metadata,
            "audit_only": true,
        }))
    }

    fn merge_usage(&mut self, usage: Option<&Value>) -> Result<(), ProviderError> {
        let Some(usage) = usage else {
            return Ok(());
        };
        let usage = match usage {
            Value::Null => return Ok(()),
            Value::Object(usage) => usage,
            _ => return Err(fail("protocol", "invalid_usage")),
        };
        let mut observed = false;
        observed |= merge_usage_field(usage, "input_tokens", &mut self.usage.input)?;
        observed |= merge_usage_field(usage, "output_tokens", &mut self.usage.output)?;
        observed |=
            merge_usage_field(usage, "cache_read_input_tokens", &mut self.usage.cache_read)?;
        observed |= merge_usage_field(
            usage,
            "cache_creation_input_tokens",
            &mut self.usage.cache_creation,
        )?;
        if observed {
            self.usage.any_numeric = true;
            self.metadata["usage_state"] = json!("value");
        }
        Ok(())
    }

    fn event(&mut self, event: &SseEvent) -> Result<(), ProviderError> {
        if self.terminal {
            return Ok(());
        }
        let result = self.event_inner(event);
        result.map_err(|error| self.attach(error))
    }

    fn event_inner(&mut self, event: &SseEvent) -> Result<(), ProviderError> {
        if event.data.len() > MAX_EVENT_BYTES {
            return Err(fail("protocol", "sse_event_too_large"));
        }
        self.data_bytes = self
            .data_bytes
            .checked_add(event.data.len())
            .ok_or_else(|| fail("protocol", "response_too_large"))?;
        if self.data_bytes > MAX_RESPONSE_BYTES {
            return Err(fail("protocol", "response_too_large"));
        }
        let data = event.data.trim();
        // [DONE] is not an Anthropic terminal marker; tolerate it as an empty
        // extension frame and keep requiring message_stop.
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        if event.event.as_deref() == Some("error") {
            return Err(provider_error_event(data));
        }
        let value: Value = serde_json::from_str(data).map_err(|error| {
            let failure = fail("protocol", "invalid_json");
            if error.is_eof() {
                failure.retry_once()
            } else {
                failure
            }
        })?;
        let root = object(&value)?;
        let data_type = root.get("type").and_then(Value::as_str);
        let kind = match (event.event.as_deref(), data_type) {
            (Some(name), Some(data_type)) if name != data_type => {
                return Err(fail("protocol", "event_type_mismatch"));
            }
            (Some(name), _) => name,
            (None, Some(kind)) => kind,
            // Empty JSON keepalives from compatible gateways carry no event
            // semantics. An untyped error or flat gateway code object is still
            // classified through the shared provider-error whitelist instead of
            // being mislabeled as a missing event type.
            (None, None) if root.is_empty() => return Ok(()),
            (None, None) => {
                if let Some(error) = classify_untyped_gateway_error(root) {
                    return Err(error);
                }
                return Err(fail("protocol", "missing_event_type"));
            }
        };
        if self.continuation.is_some() {
            match kind {
                "message_start" => {
                    only_keys(root, &["type", "message"], "continuation_event_field")?
                }
                "message_delta" => only_keys(
                    root,
                    &["type", "delta", "usage"],
                    "continuation_event_field",
                )?,
                "content_block_start" => only_keys(
                    root,
                    &["type", "index", "content_block"],
                    "continuation_event_field",
                )?,
                "content_block_delta" => only_keys(
                    root,
                    &["type", "index", "delta"],
                    "continuation_event_field",
                )?,
                "content_block_stop" => {
                    only_keys(root, &["type", "index"], "continuation_event_field")?
                }
                "message_stop" => only_keys(root, &["type"], "continuation_event_field")?,
                _ if kind.starts_with("message_")
                    || kind.starts_with("content_block_")
                    || kind.contains("thinking") =>
                {
                    return Err(fail("unsupported", "continuation_event"));
                }
                _ => {}
            }
        }
        match kind {
            "message_start" => self.message_start(root),
            "content_block_start" => self.content_block_start(root),
            "content_block_delta" => self.content_block_delta(root),
            "content_block_stop" => self.content_block_stop(root),
            "message_delta" => self.message_delta(root),
            "message_stop" => self.message_stop(),
            "ping" => Ok(()),
            "error" => Err(provider_error_map(root)),
            // Unknown extension events are ignored inside the strict size and
            // type bounds above; a missing message_stop still fails closed.
            _ => Ok(()),
        }
    }

    fn message_start(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        if self.started {
            return Err(fail("protocol", "duplicate_message_start"));
        }
        let message = object(
            root.get("message")
                .ok_or_else(|| fail("protocol", "missing_message"))?,
        )?;
        if self.continuation.is_some() {
            only_or_null_keys(
                message,
                &[
                    "id",
                    "type",
                    "role",
                    "content",
                    "model",
                    "stop_reason",
                    "stop_sequence",
                    "usage",
                    "input_transformations",
                ],
            )?;
            if message.get("input_transformations").is_some_and(|value| {
                !value.is_null() && value.as_array().is_none_or(|values| !values.is_empty())
            }) {
                return Err(fail("unsupported", "continuation_input_transformed"));
            }
        }
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return Err(fail("protocol", "invalid_message_role"));
        }
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("protocol", "missing_message_content"))?;
        if !content.is_empty() {
            // Streaming content arrives in content_block_* events only; a full
            // message here would otherwise risk double-counting the answer.
            return Err(fail("unsupported", "nonempty_message_start"));
        }
        for key in ["id", "model"] {
            if let Some(value) = message
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| value.len() <= 512)
            {
                self.metadata["message"][key] = value.into();
            }
        }
        self.merge_usage(message.get("usage"))?;
        self.started = true;
        Ok(())
    }

    fn content_block_start(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        if !self.started {
            return Err(fail("protocol", "event_before_message_start"));
        }
        if self.message_delta_seen {
            return Err(fail("protocol", "content_block_after_message_delta"));
        }
        let index = root
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| fail("protocol", "missing_block_index"))?;
        if index != self.blocks as u64 {
            return Err(fail("protocol", "unexpected_block_index"));
        }
        if self.blocks >= MAX_CONTENT_BLOCKS {
            return Err(fail("protocol", "too_many_content_blocks"));
        }
        let block = object(
            root.get("content_block")
                .ok_or_else(|| fail("protocol", "missing_content_block"))?,
        )?;
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                // No citation data is carried by these upstream text-start placeholders.
                let empty_citations = block.get("citations").is_some_and(|value| {
                    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
                });
                let allowed: &[&str] = if empty_citations {
                    &["type", "text", "citations"]
                } else {
                    &["type", "text"]
                };
                if self.continuation.is_some() {
                    only_keys(block, allowed, "continuation_unknown_field")?;
                    if block.get("text") != Some(&json!("")) {
                        return Err(fail("protocol", "continuation_text_start"));
                    }
                } else {
                    only_or_null_keys(block, allowed)?;
                }
                let text = match block.get("text") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(text)) => text.clone(),
                    Some(_) => return Err(fail("protocol", "invalid_text_start")),
                };
                self.text.insert(index, text);
                self.open.insert(index, OpenBlock::Text);
            }
            Some("tool_use") => {
                // The direct caller marker describes the existing tool path.
                // Do not discard execution context from any other caller.
                let direct_caller =
                    block
                        .get("caller")
                        .and_then(Value::as_object)
                        .is_some_and(|caller| {
                            caller.len() == 1
                                && caller.get("type").is_some_and(|kind| kind == "direct")
                        });
                let allowed: &[&str] = if direct_caller {
                    &["type", "id", "name", "input", "caller"]
                } else {
                    &["type", "id", "name", "input"]
                };
                if self.continuation.is_some() {
                    only_keys(block, allowed, "continuation_unknown_field")?;
                    if !block.get("input").is_some_and(Value::is_object) {
                        return Err(tool_call_protocol_error("tool_arguments_must_be_object"));
                    }
                } else {
                    only_or_null_keys(block, allowed)?;
                }
                let id = nonempty_string(block.get("id"), "missing_tool_use_id")
                    .map_err(|_| tool_call_protocol_error("missing_tool_use_id"))?;
                if !self.call_ids.insert(id.to_owned()) {
                    return Err(tool_call_protocol_error("duplicate_tool_use_id"));
                }
                let name = nonempty_string(block.get("name"), "missing_tool_use_name")
                    .map_err(|_| tool_call_protocol_error("missing_tool_use_name"))?;
                if !function_name(name) {
                    return Err(tool_call_protocol_error("invalid_function_name"));
                }
                let input = match block.get("input") {
                    None | Some(Value::Null) => Value::Object(Map::new()),
                    Some(Value::Object(input)) => Value::Object(input.clone()),
                    Some(_) => {
                        return Err(tool_call_protocol_error("tool_arguments_must_be_object"));
                    }
                };
                if self.call_ids.len() > MAX_TOOL_CALLS {
                    return Err(fail("protocol", "too_many_tool_calls"));
                }
                self.open.insert(
                    index,
                    OpenBlock::Tool(ToolBlock {
                        id: Some(id.to_owned()),
                        name: Some(name.to_owned()),
                        start_input: input,
                        ..ToolBlock::default()
                    }),
                );
            }
            Some("thinking") => {
                let text = if self.continuation.is_some() {
                    only_keys(
                        block,
                        &["type", "thinking", "signature"],
                        "continuation_unknown_field",
                    )?;
                    block.get("thinking").and_then(Value::as_str)
                } else {
                    // Compatible endpoints sometimes emit thinking even if
                    // the request did not opt in to signed continuation.
                    only_or_null_keys(block, &["type", "thinking", "signature"])?;
                    match block.get("thinking") {
                        None | Some(Value::Null) => Some(""),
                        Some(value) => value.as_str(),
                    }
                }
                .ok_or_else(|| fail("protocol", "continuation_thinking_text"))?
                .to_owned();
                let signature = match block.get("signature") {
                    // Preserve the legacy null placeholder, but do not let a
                    // wrong-typed value qualify for the compatibility contract.
                    None => None,
                    Some(Value::Null) if !self.allows_empty_signature() => None,
                    Some(Value::String(value)) if value.is_empty() => None,
                    Some(Value::String(value)) => Some(value.clone()),
                    _ => return Err(fail("protocol", "continuation_thinking_signature_start")),
                };
                // Some gateways supply the signature in the opening block.
                // Only a signature_delta ends the stream of thinking text.
                self.open.insert(
                    index,
                    OpenBlock::Thinking {
                        text,
                        signature,
                        final_signature_seen: false,
                    },
                );
            }
            Some("redacted_thinking") => {
                let value = Value::Object(block.clone());
                continuation::validate_block(&value, continuation::Contract::Strict)?;
                self.open.insert(index, OpenBlock::Redacted(value));
            }
            Some(_) => return Err(fail("unsupported", "content_block_type")),
            None => return Err(fail("protocol", "missing_content_block_type")),
        }
        self.blocks += 1;
        Ok(())
    }

    fn content_block_delta(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        let index = root
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| fail("protocol", "missing_block_index"))?;
        let delta = object(
            root.get("delta")
                .ok_or_else(|| fail("protocol", "missing_delta"))?,
        )?;
        let Some(block) = self.open.get_mut(&index) else {
            return Err(fail(
                "protocol",
                if self.open.is_empty() {
                    "delta_without_content_block"
                } else {
                    "unexpected_block_index"
                },
            ));
        };
        match (block, delta.get("type").and_then(Value::as_str)) {
            (OpenBlock::Text, Some("text_delta")) => {
                if self.continuation.is_some() {
                    only_keys(delta, &["type", "text"], "continuation_unknown_field")?;
                }
                let text = delta
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fail("protocol", "missing_text_delta"))?;
                self.text
                    .get_mut(&index)
                    .expect("active text block")
                    .push_str(text);
                Ok(())
            }
            (OpenBlock::Tool(tool), Some("input_json_delta")) => {
                if self.continuation.is_some() {
                    only_keys(
                        delta,
                        &["type", "partial_json"],
                        "continuation_unknown_field",
                    )?;
                }
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fail("protocol", "missing_input_json_delta"))?;
                if !partial.is_empty() {
                    tool.partial_json.push_str(partial);
                    tool.deltas_seen = true;
                }
                Ok(())
            }
            (
                OpenBlock::Thinking {
                    text,
                    final_signature_seen,
                    ..
                },
                Some("thinking_delta"),
            ) => {
                only_keys(delta, &["type", "thinking"], "continuation_unknown_field")?;
                if *final_signature_seen {
                    return Err(fail("protocol", "continuation_thinking_after_signature"));
                }
                text.push_str(
                    delta
                        .get("thinking")
                        .and_then(Value::as_str)
                        .ok_or_else(|| fail("protocol", "continuation_thinking_text"))?,
                );
                Ok(())
            }
            (
                OpenBlock::Thinking {
                    signature,
                    final_signature_seen,
                    ..
                },
                Some("signature_delta"),
            ) => {
                only_keys(delta, &["type", "signature"], "continuation_unknown_field")?;
                let value = nonempty_string(
                    delta.get("signature"),
                    "continuation_thinking_signature_delta",
                )?;
                if *final_signature_seen || signature.as_deref().is_some_and(|start| start != value)
                {
                    return Err(fail("protocol", "continuation_duplicate_signature"));
                }
                *signature = Some(value.to_owned());
                *final_signature_seen = true;
                Ok(())
            }
            (_, Some(_)) => Err(fail("unsupported", "delta_type")),
            (_, None) => Err(fail("protocol", "missing_delta_type")),
        }
    }

    fn content_block_stop(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        let index = root
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| fail("protocol", "missing_block_index"))?;
        let Some(block) = self.open.remove(&index) else {
            return Err(fail(
                "protocol",
                if self.open.is_empty() {
                    "stop_without_content_block"
                } else {
                    "unexpected_block_index"
                },
            ));
        };
        let output = match block {
            OpenBlock::Text => json!({"type":"text", "text": self.text[&index]}),
            OpenBlock::Tool(tool) => {
                let input = parse_tool_input(&tool.arguments()?)?;
                let output = json!({"type":"tool_use","id":tool.id,"name":tool.name,"input":input});
                self.calls.insert(index, tool);
                output
            }
            // In text mode, unsolicited reasoning is neither user-visible
            // answer text nor trusted state to send back on the next turn.
            OpenBlock::Thinking { .. } | OpenBlock::Redacted(_) if self.continuation.is_none() => {
                return Ok(());
            }
            OpenBlock::Thinking {
                text, signature, ..
            } => {
                let signature = match signature {
                    Some(signature) => signature,
                    // Only missing/empty starts without a signature delta reach
                    // this branch; malformed or repeated deltas fail earlier.
                    None if self.allows_empty_signature() => String::new(),
                    None => {
                        return Err(fail("protocol", "continuation_thinking_signature_missing"));
                    }
                };
                json!({"type":"thinking","thinking":text,"signature":signature})
            }
            OpenBlock::Redacted(value) => value,
        };
        if let Some((contract, _)) = &self.continuation {
            continuation::validate_block(&output, *contract)?;
            self.output.insert(index, output);
        }
        Ok(())
    }

    fn message_delta(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        if !self.started {
            return Err(fail("protocol", "event_before_message_start"));
        }
        self.merge_usage(root.get("usage"))?;
        // A cumulative usage update carries no block or termination semantics.
        // In particular it must not mask a subsequent provider error.
        if !root.contains_key("delta") && root.get("usage").is_some_and(Value::is_object) {
            return Ok(());
        }
        self.message_delta_seen = true;
        let delta = object(
            root.get("delta")
                .ok_or_else(|| fail("protocol", "missing_delta"))?,
        )?;
        if self.continuation.is_some() {
            only_or_null_keys(delta, &["stop_reason", "stop_sequence"])?;
        }
        if let Some(stop_reason) = delta.get("stop_reason").filter(|value| !value.is_null()) {
            let stop_reason = stop_reason
                .as_str()
                .ok_or_else(|| fail("protocol", "invalid_stop_reason"))?;
            match self.stop_reason.as_deref() {
                Some(previous) if previous != stop_reason => {
                    return Err(fail("protocol", "conflicting_stop_reason"));
                }
                Some(_) => {}
                None => self.stop_reason = Some(stop_reason.to_owned()),
            }
        }
        if !self.open.is_empty() {
            // A missing block stop must not turn an explicit refusal or
            // exhausted output budget into a transient stream failure.
            return Err(match self.stop_reason.as_deref() {
                None | Some("end_turn" | "stop_sequence" | "tool_use") => {
                    fail("protocol", "message_delta_with_open_block").retry_once()
                }
                Some(reason) => Self::stop_error(reason),
            });
        }
        Ok(())
    }

    fn stop_error(reason: &str) -> ProviderError {
        match reason {
            "max_tokens" => fail("incomplete", "output_length"),
            "refusal" => fail("incomplete", "restricted_output"),
            "model_context_window_exceeded" => fail("incomplete", "context_window_exceeded"),
            _ => fail("unsupported", "stop_reason"),
        }
    }

    fn message_stop(&mut self) -> Result<(), ProviderError> {
        if !self.started {
            return Err(fail("protocol", "event_before_message_start"));
        }
        if !self.open.is_empty() {
            return Err(fail("protocol", "unclosed_content_block").retry_once());
        }
        let reason = self
            .stop_reason
            .clone()
            .ok_or_else(|| fail("incomplete", "missing_stop_reason"))?;
        match reason.as_str() {
            "end_turn" | "stop_sequence" => {
                if !self.calls.is_empty() {
                    return Err(fail("protocol", "stop_with_tool_calls"));
                }
            }
            "tool_use" => {
                if self.calls.is_empty() {
                    return Err(fail("protocol", "missing_tool_calls").retry_once());
                }
            }
            _ => return Err(Self::stop_error(&reason)),
        }
        self.terminal = true;
        Ok(())
    }

    fn complete(self) -> Result<Completion, ProviderError> {
        if !self.terminal {
            return Err(self.attach(fail("incomplete", "missing_terminal")));
        }
        let finish_reason = match self.finish_reason() {
            Some(reason) => reason.to_owned(),
            None => return Err(self.attach(fail("incomplete", "missing_stop_reason"))),
        };
        let mut ids = HashSet::new();
        let mut calls = Vec::with_capacity(self.calls.len());
        for call in self.calls.values() {
            let id = call
                .id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| self.attach(tool_call_protocol_error("missing_tool_use_id")))?;
            let name = call
                .name
                .as_deref()
                .ok_or_else(|| self.attach(tool_call_protocol_error("missing_tool_use_name")))?;
            if !function_name(name) {
                return Err(self.attach(tool_call_protocol_error("invalid_function_name")));
            }
            if !ids.insert(id.to_owned()) {
                return Err(self.attach(tool_call_protocol_error("duplicate_tool_use_id")));
            }
            let arguments = match call.arguments() {
                Ok(arguments) => arguments,
                Err(error) => return Err(self.attach(error)),
            };
            calls.push(json!({
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": arguments },
            }));
        }
        if calls.is_empty() && finish_reason != "stop"
            || !calls.is_empty() && finish_reason != "tool_calls"
        {
            return Err(self.attach(fail("protocol", "inconsistent_finish_reason")));
        }
        let content = self.text_content();
        // A terminal Messages response can contain only thinking, blank text,
        // or no blocks. Classify it here, before constructing replay history.
        // Persisted continuation validation remains strict.
        if self.mode == CompletionMode::Conversation
            && calls.is_empty()
            && content.as_str().is_none_or(|text| text.trim().is_empty())
        {
            return Err(self.attach(fail("incomplete", "continuation_missing_visible_output")));
        }
        let mut message = json!({ "role": "assistant", "content": content });
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls);
        }
        if let Some((_, carrier)) = &self.continuation {
            message =
                continuation::finish(carrier.clone(), self.output.values().cloned().collect())
                    .map_err(|error| self.attach(error))?;
        }
        let usage = self.normalized_usage();
        let mut metadata = self.metadata;
        if let Some(warning) = continuation::compat_warning(&message) {
            metadata[continuation::COMPAT_WARNING_FIELD] = json!(warning);
        }
        Ok(Completion {
            message,
            usage,
            finish_reason,
            metadata,
        })
    }
}

fn merge_usage_field(
    usage: &Map<String, Value>,
    key: &str,
    slot: &mut Option<u64>,
) -> Result<bool, ProviderError> {
    match usage.get(key) {
        // A null merge never erases a value reported by an earlier event.
        None | Some(Value::Null) => Ok(false),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) => {
                *slot = Some(value);
                Ok(true)
            }
            None => Err(fail("protocol", "invalid_usage")),
        },
        Some(_) => Err(fail("protocol", "invalid_usage")),
    }
}

/// Static, non-secret error categorization. Provider message text, request
/// bodies and credentials are never inspected or echoed.
fn provider_error_event(data: &str) -> ProviderError {
    match serde_json::from_str::<Value>(data) {
        Ok(Value::Object(root)) => provider_error_map(&root),
        _ => fail("protocol", "provider_error"),
    }
}

fn provider_error_map(root: &Map<String, Value>) -> ProviderError {
    let code = root
        .get("error")
        .and_then(provider_error_code)
        .or_else(|| root.get("code").and_then(Value::as_str))
        .or_else(|| root.get("type").and_then(Value::as_str));
    classify_provider_error(code, "provider_error")
}

// ---------------------------------------------------------------------------
// One HTTP attempt
// ---------------------------------------------------------------------------

/// Performs exactly one Anthropic Messages HTTP attempt. The body must be the
/// canonical output of build_request; dropping this future drops the response
/// stream and no background reader is spawned.
pub(super) async fn complete(
    client: &ChatClient,
    mode: CompletionMode,
    body: Value,
    cancel: CancellationToken,
    deltas: Option<Sender<Value>>,
    admission: super::chat::Admission<'_>,
) -> Result<Completion, ProviderError> {
    let config = &client.config;
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(config.total_timeout_ms))
        .ok_or_else(|| fail("configuration", "invalid_timeout"))?;
    validate_body(config, &body)?;
    let api_key = client
        .anthropic_key()
        .cloned()
        .ok_or_else(|| fail("configuration", "invalid_api_key_header"))?;
    let request = client
        .http()?
        .post(client.endpoint.clone())
        .header(API_KEY_HEADER, api_key)
        .header(VERSION_HEADER, VERSION)
        .header(ACCEPT, "text/event-stream")
        .json(&body);
    super::chat::admit(admission)?;
    let idle = Duration::from_millis(config.idle_timeout_ms);
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(fail("cancelled", "cancelled")),
        _ = tokio::time::sleep_until(deadline) => return Err(fail("timeout", "total_deadline")),
        result = tokio::time::timeout(idle, request.send()) => {
            result.map_err(|_| fail("timeout", "response_headers_idle"))?.map_err(transport_error)?
        }
    };
    if !response.status().is_success() {
        return Err(inference_http_error(response, &cancel, deadline, idle).await);
    }
    let mut stream = response.bytes_stream();
    let mut collector = Collector::for_request(config, &body)?;
    collector.mode = mode;
    let mut decoder = Decoder::new(MAX_EVENT_BYTES);
    let mut total = 0usize;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(collector.attach(fail("cancelled", "cancelled"))),
            _ = tokio::time::sleep_until(deadline) => return Err(collector.attach(fail("timeout", "total_deadline"))),
            result = tokio::time::timeout(idle, stream.next()) => {
                match result {
                    Err(_) => return Err(collector.attach(fail("timeout", "stream_idle"))),
                    Ok(Some(Err(error))) => return Err(collector.attach(transport_error(error))),
                    Ok(chunk) => chunk,
                }
            }
        };
        match chunk {
            Some(Ok(bytes)) => {
                total = total
                    .checked_add(bytes.len())
                    .ok_or_else(|| collector.attach(fail("protocol", "response_too_large")))?;
                if total > MAX_RESPONSE_BYTES {
                    return Err(collector.attach(fail("protocol", "response_too_large")));
                }
                let events = decoder
                    .push(&bytes)
                    .map_err(|error| collector.attach(sse_error(error)))?;
                consume_events(&mut collector, events, deltas.as_ref())?;
                if collector.terminal {
                    // message_stop is terminal without [DONE] or EOF; any tail is
                    // ignored and no reader is kept alive waiting for TCP close.
                    break;
                }
            }
            None => {
                let tail = decoder
                    .finish()
                    .map_err(|error| collector.attach(sse_error(error)))?;
                consume_events(&mut collector, tail, deltas.as_ref())?;
                break;
            }
            Some(Err(_)) => unreachable!("transport errors handled in select"),
        }
    }
    if cancel.is_cancelled() {
        return Err(collector.attach(fail("cancelled", "cancelled")));
    }
    if Instant::now() >= deadline {
        return Err(collector.attach(fail("timeout", "total_deadline")));
    }
    collector.complete()
}

fn consume_events(
    collector: &mut Collector,
    events: Vec<SseEvent>,
    deltas: Option<&Sender<Value>>,
) -> Result<(), ProviderError> {
    for event in events {
        if collector.terminal {
            break;
        }
        collector.event(&event)?;
        if collector.terminal {
            break;
        }
        if let Some(sender) = deltas {
            // A bounded channel is deliberately lossy; a preview is never
            // durable truth and is never awaited.
            if sender.capacity() > 0 && !sender.is_closed() {
                let message = collector.preview_message();
                let mut preview = json!({"type":"preview","message":message});
                if preview["message"]["reasoning_content"].is_string() {
                    preview[OPERATOR_THINKING_PREVIEW] = json!(true);
                }
                let _ = sender.try_send(preview);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/providers/anthropic.rs"]
mod tests;
