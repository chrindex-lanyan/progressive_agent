//! OpenAI Responses API v1 adapter.
//!
//! This module owns the Responses request projection and its bounded stream
//! collector. It is deliberately independent from the Chat Completions
//! projection in chat: a frozen ProviderConfig with the Responses profile never
//! falls back to Chat, and Chat request bytes are unchanged.
//!
//! Text v1 retains its frozen projection. Explicit Responses effort activates
//! encrypted continuation with ordered complete output and prefix binding.
//! Vision, compaction, previous_response_id and background remain unsupported.
//! Unsupported state must not disappear from a successful tool completion.
//!
//! Downgrade behavior: an older Core does not know the open_ai_responses
//! profile, so its catalog deserialization fails closed instead of silently
//! routing the provider through Chat Completions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use futures_util::StreamExt;
use pa_plugin_protocol::provider::MAX_RESPONSES_EVENT_BYTES as MAX_EVENT_BYTES;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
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

pub(crate) mod continuation;

const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_CALLS: usize = 1024;

const REQUEST_KEYS: [&str; 11] = [
    "model",
    "instructions",
    "input",
    "max_output_tokens",
    "stream",
    "store",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "include",
];

// ---------------------------------------------------------------------------
// Deterministic request projection
// ---------------------------------------------------------------------------

/// Only offline replay may opt into older wire representations. A rejected
/// preflight still has a frozen request whose bytes must remain reproducible.
#[derive(Clone, Copy, Default)]
pub(crate) struct ProjectionOptions {
    pub(crate) rejections: super::rejections::RejectionHistory,
    pub(crate) parallel_tool_calls: bool,
    pub(crate) preserve_duplicate_ids: bool,
    /// Older, canonical turns may have no carrier. Never discard a present
    /// carrier to make an L1 preview restoration fit.
    pub(crate) require_existing_carriers: bool,
    /// History present when a verified summary replaced the previous prefix.
    /// New replies after this boundary still bind to their exact request.
    pub(crate) checkpoint_history: usize,
}

/// Pure, credential-free projection of internal Chat-shaped history into a
/// Responses request body. The same frozen input always produces the same body.
#[cfg(test)]
pub(super) fn build_request(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
) -> Result<Value, ProviderError> {
    build_request_with_fallback(config, messages, tools, false)
}

#[cfg(test)]
pub(super) fn build_request_with_fallback(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
    allow_canonical_fallback: bool,
) -> Result<Value, ProviderError> {
    build_request_with_options(
        config,
        messages,
        tools,
        allow_canonical_fallback,
        ProjectionOptions::default(),
    )
}

pub(super) fn build_request_with_options(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
    allow_canonical_fallback: bool,
    options: ProjectionOptions,
) -> Result<Value, ProviderError> {
    config.validate()?;
    let history_config = if allow_canonical_fallback {
        config.clone()
    } else {
        continuation::base_config(messages, config)?
    };
    let tools = flat_tools(tools)?;
    let original_tools = if allow_canonical_fallback {
        tools.clone()
    } else {
        continuation::base_tools(messages, &history_config, &tools)?
    };
    let (instructions, input) = project_messages(
        messages,
        &history_config,
        &original_tools,
        allow_canonical_fallback,
        options,
    )?;
    if input.is_empty() {
        return Err(fail("protocol", "empty_input"));
    }
    let mut body = request_body_with_parallel(
        &history_config,
        &instructions,
        input,
        &original_tools,
        options.parallel_tool_calls,
    );
    if config.responses_dynamic_tools {
        continuation::append_tools(&mut body, &tools, options.parallel_tool_calls)?;
    }
    if config.responses_configuration_updates {
        continuation::append_configuration(config, &mut body)?;
    }
    Ok(body)
}

fn request_body_with_parallel(
    config: &ProviderConfig,
    instructions: &str,
    input: Vec<Value>,
    tools: &[Value],
    parallel_tool_calls: bool,
) -> Value {
    let mut body = json!({
        "model": config.model,
        "instructions": instructions,
        "input": input,
        "max_output_tokens": config.max_output_tokens,
        "stream": true,
        "store": false,
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(parallel_tool_calls);
    }
    if continuation::enabled(config) {
        body["reasoning"] = json!({"effort":config.reasoning_effort});
        body["include"] = json!(["reasoning.encrypted_content"]);
    } else if config.thinking == Some(false) {
        body["reasoning"] = reasoning_off();
    }
    body
}

fn reasoning_off() -> Value {
    json!({"effort":"none"})
}

/// Flat Responses tools. Chat's own tool validation is reused so wire names,
/// order, descriptions and parameter schemas keep exactly the existing rules.
fn flat_tools(tools: &[Value]) -> Result<Vec<Value>, ProviderError> {
    let validated = project_tools(tools)?;
    let mut flat = Vec::with_capacity(validated.len());
    for tool in validated {
        let function = tool
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| fail("protocol", "missing_function"))?;
        let mut item = Map::new();
        item.insert("type".into(), json!("function"));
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
            "parameters".into(),
            function
                .get("parameters")
                .cloned()
                .ok_or_else(|| fail("protocol", "missing_function_parameters"))?,
        );
        item.insert("strict".into(), json!(false));
        flat.push(Value::Object(item));
    }
    Ok(flat)
}

fn project_messages(
    messages: &[Value],
    config: &ProviderConfig,
    tools: &[Value],
    allow_canonical_fallback: bool,
    options: ProjectionOptions,
) -> Result<(String, Vec<Value>), ProviderError> {
    let Some((system, rest)) = messages.split_first() else {
        return Err(fail("configuration", "empty_messages"));
    };
    let system = object(system)?;
    if system.contains_key(crate::images::MESSAGE_FIELD) {
        return Err(fail("unsupported", "image_input_message_role"));
    }
    if system.get("role").and_then(Value::as_str) != Some("system") {
        return Err(fail("protocol", "missing_system_instructions"));
    }
    only_message_keys(system, &["role", "content"])?;
    let current_instructions = system
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("protocol", "missing_system_content"))?
        .to_owned();

    let instructions = if continuation::enabled(config) && !allow_canonical_fallback {
        continuation::base_instructions(rest, config, &current_instructions)?
    } else {
        current_instructions.clone()
    };
    let omitted = options.rejections.omissions(rest);
    let mut input = Vec::new();
    let mut pending: HashSet<String> = HashSet::new();
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut output_ids = HashSet::new();
    let mut image_budget = super::images::ImageBudget::default();
    for (index, message) in rest.iter().enumerate() {
        let message = object(message)?;
        let images = super::images::project(config, message, &mut image_budget)?;
        let role = nonempty_string(message.get("role"), "missing_message_role")?;
        if role == "system" {
            return Err(fail("protocol", "duplicate_system_message"));
        }
        if !pending.is_empty() && role != "tool" {
            return Err(fail("protocol", "unresolved_tool_results"));
        }
        match role {
            "user" => {
                only_message_keys(message, &["role", "content", crate::images::MESSAGE_FIELD])?;
                let content = message
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| content_error(message.get("content")))?;
                let mut parts = vec![json!({"type":"input_text","text":content})];
                parts.extend(images.iter().map(super::images::responses_block));
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": parts,
                }));
            }
            "assistant" => {
                if !allow_canonical_fallback && message.contains_key("reasoning_content") {
                    return Err(fail(
                        "unsupported",
                        "incompatible_history_reasoning_content",
                    ));
                }
                if allow_canonical_fallback {
                    only_message_keys(
                        message,
                        &[
                            "role",
                            "content",
                            "tool_calls",
                            continuation::FIELD,
                            "reasoning_content",
                        ],
                    )?;
                } else {
                    only_message_keys(
                        message,
                        &["role", "content", "tool_calls", continuation::FIELD],
                    )?;
                }
                if (!allow_canonical_fallback && continuation::enabled(config))
                    || message.contains_key(continuation::FIELD)
                {
                    let mut prefix = request_body_with_parallel(
                        config,
                        &instructions,
                        input.clone(),
                        tools,
                        options.parallel_tool_calls,
                    );
                    let original = Value::Object(message.clone());
                    let projected = if index < options.checkpoint_history {
                        // The old request digest and any injected positions refer
                        // to the replaced prefix. Keep the verified output intact.
                        continuation::validate_config(&original, config).map(|()| {
                            original[continuation::FIELD]["output"]
                                .as_array()
                                .unwrap()
                                .clone()
                        })
                    } else {
                        continuation::project_with_parallel(
                            &original,
                            config,
                            &mut prefix,
                            options.parallel_tool_calls,
                        )
                    };
                    match projected {
                        Ok(mut output) => {
                            input = prefix["input"].as_array().unwrap().clone();
                            // Pre-v0.2.15 carriers could reuse IDs across responses.
                            // Repair the projected copy before binding the next prefix.
                            if !options.preserve_duplicate_ids {
                                continuation::strip_reused_ids(&mut output, &mut output_ids);
                            }
                            for item in &output {
                                if item["type"] == "function_call" {
                                    let id = item["call_id"].as_str().unwrap();
                                    if !seen_calls.insert(id.to_owned())
                                        || !pending.insert(id.to_owned())
                                    {
                                        return Err(fail("protocol", "duplicate_tool_call_id"));
                                    }
                                }
                            }
                            input.extend(output);
                            continue;
                        }
                        Err(error)
                            if allow_canonical_fallback
                                && !options.require_existing_carriers
                                && super::continuation::is_resettable_error(&error) => {}
                        Err(error) => return Err(error),
                    }
                }
                let content = message.get("content");
                if content.is_some_and(|value| !value.is_null() && !value.is_string()) {
                    return Err(fail("unsupported", "message_content_type"));
                }
                let calls_present = message
                    .get("tool_calls")
                    .is_some_and(|value| !value.is_null());
                let calls = match message.get("tool_calls").filter(|value| !value.is_null()) {
                    None => &[][..],
                    Some(Value::Array(calls)) => calls.as_slice(),
                    Some(_) => return Err(fail("unsupported", "tool_calls_type")),
                };
                if calls_present && calls.is_empty() {
                    return Err(fail("protocol", "invalid_tool_call_count"));
                }
                if calls.len() > MAX_TOOL_CALLS {
                    return Err(fail("protocol", "invalid_tool_call_count"));
                }
                if calls.is_empty() && content.is_none() {
                    return Err(fail("protocol", "missing_message_content"));
                }
                let start = input.len();
                match content.and_then(Value::as_str) {
                    Some(text) => input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    })),
                    None if calls.is_empty() => input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "" }],
                    })),
                    None => {}
                }
                for call in calls {
                    let call = object(call)?;
                    only_call_keys(call)?;
                    if call.get("type").and_then(Value::as_str) != Some("function") {
                        return Err(fail("unsupported", "tool_type"));
                    }
                    let id = nonempty_string(call.get("id"), "missing_tool_call_id")?;
                    if !seen_calls.insert(id.to_owned()) || !pending.insert(id.to_owned()) {
                        return Err(fail("protocol", "duplicate_tool_call_id"));
                    }
                    let function = object(
                        call.get("function")
                            .ok_or_else(|| fail("protocol", "missing_function"))?,
                    )?;
                    only_function_keys(function)?;
                    let name = nonempty_string(function.get("name"), "missing_function_name")?;
                    if !function_name(name) {
                        return Err(fail("protocol", "invalid_function_name"));
                    }
                    let arguments = function
                        .get("arguments")
                        .and_then(Value::as_str)
                        .ok_or_else(|| fail("protocol", "arguments_must_be_string"))?;
                    input.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        "arguments": arguments,
                    }));
                }
                if omitted.contains(&index) {
                    input.truncate(start);
                }
            }
            "tool" => {
                only_message_keys(
                    message,
                    &[
                        "role",
                        "content",
                        "tool_call_id",
                        crate::images::MESSAGE_FIELD,
                    ],
                )?;
                let id = nonempty_string(message.get("tool_call_id"), "missing_tool_result_id")?;
                if !pending.remove(id) {
                    return Err(fail("protocol", "orphan_or_duplicate_tool_result"));
                }
                let content = message
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| content_error(message.get("content")))?;
                if omitted.contains(&index) {
                    continue;
                }
                let output = if images.is_empty() {
                    json!(content)
                } else {
                    let mut parts = vec![json!({"type":"input_text","text":content})];
                    parts.extend(images.iter().map(super::images::responses_block));
                    Value::Array(parts)
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": output,
                }));
            }
            _ => return Err(fail("unsupported", "message_role")),
        }
    }
    if !pending.is_empty() {
        return Err(fail("protocol", "unresolved_tool_results"));
    }
    if continuation::enabled(config) && !allow_canonical_fallback {
        continuation::append_instructions(&instructions, &current_instructions, &mut input)?;
    }
    Ok((instructions, input))
}

fn content_error(content: Option<&Value>) -> ProviderError {
    match content {
        None | Some(Value::Null) => fail("protocol", "missing_message_content"),
        Some(_) => fail("unsupported", "message_content_type"),
    }
}

fn only_message_keys(message: &Map<String, Value>, allowed: &[&str]) -> Result<(), ProviderError> {
    if message.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(fail("unsupported", "unknown_message_field"));
    }
    Ok(())
}

fn only_call_keys(call: &Map<String, Value>) -> Result<(), ProviderError> {
    if call
        .keys()
        .any(|key| !["id", "type", "function"].contains(&key.as_str()))
    {
        return Err(fail("unsupported", "unknown_function_call_field"));
    }
    Ok(())
}

fn only_function_keys(function: &Map<String, Value>) -> Result<(), ProviderError> {
    if function
        .keys()
        .any(|key| !["name", "arguments"].contains(&key.as_str()))
    {
        return Err(fail("unsupported", "unknown_function_call_field"));
    }
    Ok(())
}

fn supported_output_kind(item: &Map<String, Value>) -> Result<&str, ProviderError> {
    match item.get("type").and_then(Value::as_str) {
        Some(kind @ ("message" | "function_call" | "reasoning")) => Ok(kind),
        Some("compaction") => Err(fail("unsupported", "response_continuation_not_supported")),
        Some(_) => Err(fail("unsupported", "output_item_type")),
        None => Err(fail("protocol", "missing_output_item_type")),
    }
}

// ---------------------------------------------------------------------------
// Frozen-body validation
// ---------------------------------------------------------------------------

/// Closed-world validation for a body produced by build_request. This does not
/// reverse-match a message list against a tool list; it validates the projected
/// item schema and function-call/output pairing directly.
pub(super) fn validate_body(config: &ProviderConfig, body: &Value) -> Result<(), ProviderError> {
    let object = body
        .as_object()
        .ok_or_else(|| fail("configuration", "invalid_request_body"))?;
    if object
        .keys()
        .any(|key| !REQUEST_KEYS.contains(&key.as_str()))
    {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    if object.get("model").and_then(Value::as_str) != Some(config.model.as_str()) {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    if !object.get("instructions").is_some_and(Value::is_string) {
        return Err(fail("configuration", "invalid_request_instructions"));
    }
    if object.get("max_output_tokens").and_then(Value::as_u64)
        != Some(u64::from(config.max_output_tokens))
        || object.get("stream") != Some(&Value::Bool(true))
        || object.get("store") != Some(&Value::Bool(false))
    {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    let input = object
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("configuration", "invalid_request_input"))?;
    if input.is_empty() {
        return Err(fail("protocol", "empty_input"));
    }
    if continuation::enabled(config) {
        let effort = if config.responses_configuration_updates {
            body["reasoning"]["effort"].clone()
        } else {
            json!(config.reasoning_effort)
        };
        if object.get("reasoning") != Some(&json!({"effort":effort}))
            || object.get("include") != Some(&json!(["reasoning.encrypted_content"]))
        {
            return Err(fail("unsupported", "noncanonical_request_body"));
        }
    } else {
        let expected = (config.thinking == Some(false)).then(reasoning_off);
        if object.get("reasoning") != expected.as_ref() || object.contains_key("include") {
            return Err(fail("unsupported", "noncanonical_request_body"));
        }
    }
    if config.responses_dynamic_tools && !continuation::enabled(config) {
        return Err(fail(
            "unsupported",
            "responses_dynamic_tools_requires_effort",
        ));
    }
    if config.responses_configuration_updates && !continuation::enabled(config) {
        return Err(fail(
            "unsupported",
            "responses_configuration_updates_requires_effort",
        ));
    }
    validate_input(config, input, body["reasoning"]["effort"].as_str())?;
    if config.responses_configuration_updates {
        continuation::validate_configuration_body(config, body)?;
    }
    if config.responses_dynamic_tools {
        return continuation::validate_dynamic_tools_body(body);
    }
    match object.get("tools") {
        None => {
            if object.contains_key("tool_choice") || object.contains_key("parallel_tool_calls") {
                return Err(fail("unsupported", "noncanonical_request_body"));
            }
        }
        Some(Value::Array(tools)) => {
            if tools.is_empty() || tools.len() > MAX_TOOL_CALLS {
                return Err(fail("configuration", "invalid_request_tools"));
            }
            validate_flat_tools(tools)?;
            if object.get("tool_choice").and_then(Value::as_str) != Some("auto")
                || object.get("parallel_tool_calls") != Some(&Value::Bool(false))
            {
                return Err(fail("unsupported", "noncanonical_request_body"));
            }
        }
        Some(_) => return Err(fail("configuration", "invalid_request_tools")),
    }
    Ok(())
}

fn validate_input<'a>(
    config: &ProviderConfig,
    input: &'a [Value],
    mut effort: Option<&'a str>,
) -> Result<(), ProviderError> {
    let reasoning = continuation::enabled(config);
    let unencrypted_authorized = continuation::unencrypted_replay_authorized(config);
    let mut pending: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut output_ids = HashSet::new();
    let mut image_budget = super::images::ImageBudget::default();
    for (position, value) in input.iter().enumerate() {
        let item = object(value)?;
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("protocol", "missing_input_item_type"))?;
        if reasoning
            && (kind == "reasoning"
                || ((kind == "function_call"
                    || (kind == "message"
                        && item.get("role").and_then(Value::as_str) == Some("assistant")))
                    && (item.contains_key("id") || item.contains_key("status"))))
        {
            // Input items are historical outputs. Apply the effort recorded at
            // each item, not the currently selected effort.
            continuation::validate_item(
                value,
                continuation::accepts_unencrypted_at_effort(unencrypted_authorized, effort),
            )?;
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && !output_ids.insert(id)
            {
                log::warn!(
                    "Responses preflight duplicate_input_item_id kind={kind} input_index={position}"
                );
                return Err(fail("protocol", "duplicate_input_item_id"));
            }
            if kind == "function_call" {
                let id = item["call_id"].as_str().unwrap();
                if !seen.insert(id.to_owned()) {
                    return Err(fail("protocol", "duplicate_tool_call_id"));
                }
                pending.insert(id.to_owned());
            }
            continue;
        }
        match kind {
            "configuration_update" if config.responses_configuration_updates => {
                if !pending.is_empty() {
                    return Err(fail("protocol", "unresolved_tool_results"));
                }
                effort = Some(continuation::configuration_item_effort(value)?);
            }
            "additional_tools" if config.responses_dynamic_tools => {
                if !pending.is_empty() {
                    return Err(fail("protocol", "unresolved_tool_results"));
                }
                continuation::validate_additional_tools_item(&Value::Object(item.clone()))?;
            }
            "message" => {
                if item
                    .keys()
                    .any(|key| !["type", "role", "content"].contains(&key.as_str()))
                {
                    return Err(fail("unsupported", "unknown_input_item_field"));
                }
                let role = item
                    .get("role")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fail("protocol", "invalid_message_role"))?;
                if matches!(role, "user" | "developer") && !pending.is_empty() {
                    return Err(fail("protocol", "unresolved_tool_results"));
                }
                let expected_part = match role {
                    "user" => "input_text",
                    "assistant" => "output_text",
                    "developer" if reasoning => {
                        continuation::validate_instruction_item(&Value::Object(item.clone()))?;
                        "input_text"
                    }
                    _ => return Err(fail("unsupported", "message_role")),
                };
                let parts = item
                    .get("content")
                    .and_then(Value::as_array)
                    .filter(|parts| !parts.is_empty())
                    .ok_or_else(|| fail("protocol", "missing_message_content"))?;
                for part in parts {
                    if role == "user" && part["type"] == "input_image" {
                        super::images::validate_wire(
                            config,
                            part,
                            super::images::WireImage::Responses,
                            &mut image_budget,
                        )?;
                        continue;
                    }
                    let part = object(part)?;
                    if part
                        .keys()
                        .any(|key| !["type", "text"].contains(&key.as_str()))
                    {
                        return Err(fail("unsupported", "unknown_content_part_field"));
                    }
                    if part.get("type").and_then(Value::as_str) != Some(expected_part) {
                        return Err(fail("unsupported", "content_part_type"));
                    }
                    if !part.get("text").is_some_and(Value::is_string) {
                        return Err(fail("unsupported", "content_part_text"));
                    }
                }
            }
            "function_call" => {
                if item
                    .keys()
                    .any(|key| !["type", "call_id", "name", "arguments"].contains(&key.as_str()))
                {
                    return Err(fail("unsupported", "unknown_input_item_field"));
                }
                let id = nonempty_string(item.get("call_id"), "missing_tool_call_id")?;
                if !seen.insert(id.to_owned()) {
                    return Err(fail("protocol", "duplicate_tool_call_id"));
                }
                let name = nonempty_string(item.get("name"), "missing_function_name")?;
                if !function_name(name) {
                    return Err(fail("protocol", "invalid_function_name"));
                }
                if !item.get("arguments").is_some_and(Value::is_string) {
                    return Err(fail("protocol", "arguments_must_be_string"));
                }
                pending.insert(id.to_owned());
            }
            "function_call_output" => {
                if item
                    .keys()
                    .any(|key| !["type", "call_id", "output"].contains(&key.as_str()))
                {
                    return Err(fail("unsupported", "unknown_input_item_field"));
                }
                let id = nonempty_string(item.get("call_id"), "missing_tool_result_id")?;
                if !pending.remove(id) {
                    return Err(fail("protocol", "orphan_or_duplicate_tool_result"));
                }
                match item.get("output") {
                    Some(Value::String(_)) => {}
                    Some(Value::Array(parts))
                        if (2..=crate::images::MAX_IMAGES + 1).contains(&parts.len()) =>
                    {
                        let first = object(&parts[0])?;
                        if first
                            .keys()
                            .any(|k| !["type", "text"].contains(&k.as_str()))
                            || first.get("type").and_then(Value::as_str) != Some("input_text")
                            || !first.get("text").is_some_and(Value::is_string)
                        {
                            return Err(fail("unsupported", "tool_output_type"));
                        }
                        for part in &parts[1..] {
                            super::images::validate_wire(
                                config,
                                part,
                                super::images::WireImage::Responses,
                                &mut image_budget,
                            )?;
                        }
                    }
                    _ => return Err(fail("unsupported", "tool_output_type")),
                }
            }
            _ => return Err(fail("unsupported", "input_item_type")),
        }
    }
    if !pending.is_empty() {
        return Err(fail("protocol", "unresolved_tool_results"));
    }
    Ok(())
}

fn validate_flat_tools(tools: &[Value]) -> Result<(), ProviderError> {
    let mut names = HashSet::new();
    for tool in tools {
        let tool = object(tool)?;
        if tool.keys().any(|key| {
            !["type", "name", "description", "parameters", "strict"].contains(&key.as_str())
        }) {
            return Err(fail("unsupported", "unknown_tool_definition_field"));
        }
        if tool.get("type").and_then(Value::as_str) != Some("function") {
            return Err(fail("unsupported", "tool_type"));
        }
        let name = nonempty_string(tool.get("name"), "invalid_function_name")?;
        if !function_name(name) || !names.insert(name.to_owned()) {
            return Err(fail("configuration", "invalid_or_duplicate_function_name"));
        }
        if !tool.get("parameters").is_some_and(Value::is_object) {
            return Err(fail("configuration", "function_schema_must_be_object"));
        }
        if tool
            .get("description")
            .is_some_and(|value| !value.is_string())
        {
            return Err(fail("configuration", "invalid_function_description"));
        }
        if tool.get("strict") != Some(&Value::Bool(false)) {
            return Err(fail("unsupported", "noncanonical_request_body"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded streaming collector
// ---------------------------------------------------------------------------

/// Compare two serialized tool-call argument strings by JSON semantics so a
/// gateway that re-marshals final arguments (whitespace, key order, escaping)
/// is accepted while genuine argument truncation or conflict still fails closed.
pub(super) fn arguments_match(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let left_trimmed = left.trim();
    let right_trimmed = right.trim();
    if left_trimmed == right_trimmed {
        return true;
    }
    let parse_or_empty = |trimmed: &str| {
        if trimmed.is_empty() {
            Ok(Value::Object(Map::new()))
        } else {
            serde_json::from_str::<Value>(trimmed)
        }
    };
    match (parse_or_empty(left_trimmed), parse_or_empty(right_trimmed)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn is_plain_keepalive(data: &str) -> bool {
    data.eq_ignore_ascii_case("ping")
        || data.eq_ignore_ascii_case("keep-alive")
        || data.eq_ignore_ascii_case("keepalive")
        || data.eq_ignore_ascii_case("heartbeat")
        || data.eq_ignore_ascii_case("ok")
}

fn is_json_keepalive(root: &Map<String, Value>) -> bool {
    root.keys().all(|k| {
        matches!(
            k.as_str(),
            "ping" | "keepalive" | "keep_alive" | "heartbeat"
        )
    })
}

fn extract_arguments_string(item: &Map<String, Value>) -> Result<Option<String>, ProviderError> {
    match item.get("arguments") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(value @ (Value::Object(_) | Value::Array(_))) => serde_json::to_string(value)
            .map(Some)
            .map_err(|_| fail("protocol", "invalid_event_field")),
        Some(_) => Err(fail("protocol", "invalid_event_field")),
    }
}

#[derive(Default)]
struct Call {
    item_id: Option<String>,
    output_index: Option<u64>,
    terminal_order: Option<usize>,
    call_id: Option<String>,
    name: Option<String>,
    deltas: String,
    added_arguments: Option<String>,
    done_arguments: Option<String>,
    arguments_seen: bool,
    done: bool,
}

impl Call {
    /// Prefer the authoritative completed arguments (validated to match any
    /// streamed deltas semantically) so continuation replay matches verbatim.
    fn arguments(&self) -> String {
        let raw = if let Some(done) = self.done_arguments.as_deref() {
            done
        } else if self.arguments_seen {
            self.deltas.as_str()
        } else {
            self.added_arguments.as_deref().unwrap_or("")
        };
        if raw.trim().is_empty() {
            "{}".to_owned()
        } else {
            raw.to_owned()
        }
    }

    fn partial_arguments(&self) -> Option<String> {
        if let Some(done) = &self.done_arguments {
            Some(done.clone())
        } else if self.arguments_seen {
            Some(self.deltas.clone())
        } else {
            self.added_arguments.clone()
        }
    }

    fn push_delta(&mut self, delta: &str) -> Result<(), ProviderError> {
        // Empty deltas carry no content and must not hide a later full done
        // fallback. Non-authoritative `added_arguments` placeholders (e.g. `{}`)
        // never lock subsequent streamed deltas.
        if delta.is_empty() {
            return Ok(());
        }
        self.deltas.push_str(delta);
        self.arguments_seen = true;
        Ok(())
    }

    fn record_done_arguments(&mut self, arguments: &str) -> Result<(), ProviderError> {
        if self.arguments_seen && !arguments_match(self.deltas.as_str(), arguments) {
            return Err(tool_call_protocol_error("conflicting_function_arguments"));
        }
        if self
            .done_arguments
            .as_deref()
            .is_some_and(|previous| !arguments_match(previous, arguments))
        {
            return Err(tool_call_protocol_error("conflicting_function_arguments"));
        }
        self.done_arguments = Some(arguments.to_owned());
        Ok(())
    }
}

type TextDoneKey = (Option<String>, Option<u64>, Option<u64>);

struct Collector {
    mode: CompletionMode,
    completed_reasoning: bool,
    text_delta: String,
    text_done: String,
    text_item: String,
    text_completed: String,
    text_done_events: HashMap<TextDoneKey, String>,
    completed_parts: BTreeMap<(Option<u64>, Option<u64>), String>,
    item_done_messages: HashSet<String>,
    item_done_message_ids: HashMap<String, String>,
    weak_text_events: usize,
    refused: bool,
    calls: Vec<Call>,
    by_item: HashMap<String, usize>,
    by_output: HashMap<u64, usize>,
    usage: Option<Value>,
    metadata: Value,
    terminal: bool,
    data_bytes: usize,
    continuation: Option<continuation::Stream>,
}

impl Collector {
    fn new() -> Self {
        Self {
            mode: CompletionMode::Conversation,
            completed_reasoning: false,
            text_delta: String::new(),
            text_done: String::new(),
            text_item: String::new(),
            text_completed: String::new(),
            text_done_events: HashMap::new(),
            completed_parts: BTreeMap::new(),
            item_done_messages: HashSet::new(),
            item_done_message_ids: HashMap::new(),
            weak_text_events: 0,
            refused: false,
            calls: Vec::new(),
            by_item: HashMap::new(),
            by_output: HashMap::new(),
            usage: None,
            metadata: json!({
                "profile": Profile::OpenAiResponses,
                "profile_version": 1,
                "usage_state": "missing",
                "response": {},
            }),
            terminal: false,
            data_bytes: 0,
            continuation: None,
        }
    }

    fn for_request(config: &ProviderConfig, body: &Value) -> Result<Self, ProviderError> {
        let mut collector = Self::new();
        if continuation::enabled(config) {
            collector.continuation = Some(continuation::Stream::new(config, body)?);
            collector.metadata["profile_version"] = json!(continuation::profile_version(config));
        }
        Ok(collector)
    }

    /// Authoritative completed representations win over streaming preview
    /// buffers so gateways that skip partial deltas or omit `output_text.done`
    /// on multi-item turns never lose text or fail spuriously.
    fn final_text(&self) -> String {
        if !self.text_completed.is_empty() {
            self.text_completed.clone()
        } else if !self.text_item.is_empty() {
            self.text_item.clone()
        } else if !self.text_done.is_empty() {
            self.text_done.clone()
        } else {
            self.text_delta.clone()
        }
    }

    fn message(&self) -> Value {
        let text = self.final_text();
        let mut message = json!({
            "role": "assistant",
            "content": if text.is_empty() { Value::Null } else { Value::String(text) },
        });
        if !self.calls.is_empty() {
            let calls: Vec<Value> = self
                .calls
                .iter()
                .map(|call| {
                    let mut function = Map::new();
                    if let Some(name) = &call.name {
                        function.insert("name".into(), name.clone().into());
                    }
                    if let Some(arguments) = call.partial_arguments() {
                        function.insert("arguments".into(), arguments.into());
                    }
                    let mut value = json!({ "type": "function", "function": function });
                    if let Some(id) = &call.call_id {
                        value["id"] = id.clone().into();
                    }
                    value
                })
                .collect();
            message["tool_calls"] = Value::Array(calls);
        }
        message
    }

    fn attach(&self, error: ProviderError) -> ProviderError {
        error.with_attached_partial(json!({
            "message": self.message(),
            "usage": self.usage,
            "finish_reason": if self.terminal {
                if self.calls.is_empty() { json!("stop") } else { json!("tool_calls") }
            } else {
                Value::Null
            },
            "metadata": self.metadata,
            "audit_only": true,
        }))
    }

    fn event(&mut self, event: &SseEvent) -> Result<(), ProviderError> {
        if self.terminal {
            return Ok(());
        }
        let result = self.event_inner(event);
        result.map_err(|error| self.attach(error))
    }

    fn event_inner(&mut self, event: &SseEvent) -> Result<(), ProviderError> {
        let data = event.data.trim();
        // [DONE] and plain-text keepalive frames are optional and never terminal.
        if data.is_empty() || data == "[DONE]" || is_plain_keepalive(data) {
            return Ok(());
        }
        self.data_bytes = self
            .data_bytes
            .checked_add(data.len())
            .ok_or_else(|| fail("protocol", "response_too_large"))?;
        if self.data_bytes > MAX_RESPONSE_BYTES {
            return Err(fail("protocol", "response_too_large"));
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|_| fail("protocol", "invalid_json").retry_once())?;
        let root = object(&value)?;
        // Accept the event name from event: and/or the JSON data.type. The JSON
        // payload wins when both are present because it carries the envelope.
        let kind = match root.get("type").and_then(Value::as_str) {
            Some(kind) => kind,
            None => match event.event.as_deref() {
                Some(name) => name,
                // Empty and pure-keepalive objects carry no event semantics; an
                // untyped error or flat gateway code object still uses the
                // shared static classifier instead of being mislabeled as a
                // missing event type.
                None if is_json_keepalive(root) => return Ok(()),
                None => {
                    if let Some(error) = classify_untyped_gateway_error(root) {
                        return Err(error);
                    }
                    return Err(fail("protocol", "missing_event_type"));
                }
            },
        };
        self.handle(kind, root)
    }

    fn handle(&mut self, kind: &str, root: &Map<String, Value>) -> Result<(), ProviderError> {
        match kind {
            "response.created" | "response.in_progress" | "response.queued" => {
                // Non-terminal envelopes often carry an explicit null usage;
                // only the terminal response is authoritative for usage, so a
                // missing terminal usage stays missing instead of becoming null.
                if let Some(response) = root.get("response") {
                    self.capture_response(object(response)?);
                }
                Ok(())
            }
            "response.output_item.added" => {
                let output_index = root.get("output_index").and_then(Value::as_u64);
                let item = object(
                    root.get("item")
                        .ok_or_else(|| fail("protocol", "missing_output_item"))?,
                )?;
                let kind = supported_output_kind(item)?;
                if let Some(stream) = &mut self.continuation {
                    stream.item(root, false)?;
                }
                if kind == "function_call" {
                    let call_id = optional_string(item, "call_id")?.filter(|s| !s.is_empty());
                    let item_id = optional_string(item, "id")?.filter(|s| !s.is_empty());
                    let index = self.ensure_call(call_id, item_id, output_index)?;
                    self.fill_call(index, item, false)?;
                }
                Ok(())
            }
            "response.content_part.added" => Ok(()),
            "response.output_text.delta" => {
                if let Some(delta) = optional_string(root, "delta")? {
                    self.text_delta.push_str(delta);
                }
                Ok(())
            }
            "response.content_part.done" => {
                // A gateway may omit output_text.done. Keep the alternative
                // representation separate so it cannot duplicate or invalidate it.
                let Some(part) = root.get("part") else {
                    return Ok(());
                };
                if part["type"] == "refusal" {
                    self.refused = true;
                } else if part["type"] == "output_text"
                    && let Some(text) = part["text"].as_str().filter(|s| !s.is_empty())
                {
                    let key = (
                        root.get("output_index").and_then(Value::as_u64),
                        root.get("content_index").and_then(Value::as_u64),
                    );
                    self.completed_parts.insert(key, text.to_owned());
                }
                Ok(())
            }
            "response.output_text.done" => {
                let identity = (
                    optional_string(root, "item_id")?.map(str::to_owned),
                    root.get("output_index").and_then(Value::as_u64),
                    root.get("content_index").and_then(Value::as_u64),
                );
                let complete_identity =
                    identity.0.is_some() && identity.1.is_some() && identity.2.is_some();
                let text = optional_string(root, "text")?.unwrap_or("");
                // Idempotent duplicate `output_text.done` frames with identical
                // identity and text are ignored instead of failing the turn.
                if complete_identity {
                    if let Some(previous) = self.text_done_events.get(&identity) {
                        if previous == text {
                            return Ok(());
                        }
                        return Err(fail("protocol", "duplicate_text_fallback"));
                    }
                    self.text_done_events.insert(identity, text.to_owned());
                } else {
                    self.weak_text_events += 1;
                }
                if !text.is_empty() {
                    self.text_done.push_str(text);
                }
                Ok(())
            }
            "response.refusal.delta" => {
                // A refusal is a terminal outcome, not an empty answer. Mark it
                // here and turn it into a stable provider error on completion.
                let _ = optional_string(root, "delta")?;
                self.refused = true;
                Ok(())
            }
            "response.refusal.done" => {
                let _ = optional_string(root, "refusal")?;
                self.refused = true;
                Ok(())
            }
            "response.function_call_arguments.delta" => {
                let call_id = optional_string(root, "call_id")?.filter(|s| !s.is_empty());
                let item_id = optional_string(root, "item_id")?.filter(|s| !s.is_empty());
                let output_index = root.get("output_index").and_then(Value::as_u64);
                let index = self.ensure_call(call_id, item_id, output_index)?;
                if let Some(delta) = optional_string(root, "delta")? {
                    self.calls[index].push_delta(delta)?;
                }
                Ok(())
            }
            "response.function_call_arguments.done" => {
                let call_id = optional_string(root, "call_id")?.filter(|s| !s.is_empty());
                let item_id = optional_string(root, "item_id")?.filter(|s| !s.is_empty());
                let output_index = root.get("output_index").and_then(Value::as_u64);
                let index = self.ensure_call(call_id, item_id, output_index)?;
                if let Some(arguments) = extract_arguments_string(root)? {
                    self.calls[index].record_done_arguments(&arguments)?;
                }
                self.calls[index].done = true;
                Ok(())
            }
            "response.output_item.done" => {
                let output_index = root.get("output_index").and_then(Value::as_u64);
                let item = object(
                    root.get("item")
                        .ok_or_else(|| fail("protocol", "missing_output_item"))?,
                )?;
                let item_kind = supported_output_kind(item)?;
                self.completed_reasoning |= item_kind == "reasoning";
                if let Some(stream) = &mut self.continuation {
                    stream.item(root, true)?;
                }
                match item_kind {
                    "function_call" => {
                        let call_id = optional_string(item, "call_id")?.filter(|s| !s.is_empty());
                        let item_id = optional_string(item, "id")?.filter(|s| !s.is_empty());
                        let index = self.ensure_call(call_id, item_id, output_index)?;
                        self.fill_call(index, item, true)?;
                        self.calls[index].done = true;
                        Ok(())
                    }
                    "message" => {
                        let item_id = optional_string(item, "id")?.filter(|s| !s.is_empty());
                        let mut message_text = String::new();
                        if append_message_text(&mut message_text, item)? {
                            self.refused = true;
                        }
                        if item_id.is_none() && output_index.is_none() {
                            self.weak_text_events += 1;
                        }
                        // Ignore idempotent duplicate `output_item.done` frames
                        // carrying the same message id and text.
                        if let Some(id) = item_id {
                            if let Some(prior) = self.item_done_message_ids.get(id)
                                && prior == &message_text
                            {
                                return Ok(());
                            }
                            self.item_done_message_ids
                                .insert(id.to_owned(), message_text.clone());
                        } else {
                            let fingerprint = serde_json::to_string(item).unwrap_or_default();
                            if !fingerprint.is_empty()
                                && !self.item_done_messages.insert(fingerprint)
                            {
                                return Ok(());
                            }
                        }
                        self.text_item.push_str(&message_text);
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            "response.completed" => self.completed(root),
            "response.incomplete" => self.incomplete(root),
            "response.failed" => self.failed(root),
            "error" => Err(error_event(root)),
            kind if kind.starts_with("response.reasoning") => {
                continuation::Stream::reasoning_event(kind)
            }
            // Unknown response.* events and vendor extensions are ignored
            // inside the global byte bound; a missing terminal still fails.
            _ => Ok(()),
        }
    }

    fn ensure_call(
        &mut self,
        call_id: Option<&str>,
        item_id: Option<&str>,
        output_index: Option<u64>,
    ) -> Result<usize, ProviderError> {
        let call_match = call_id.and_then(|cid| {
            self.calls
                .iter()
                .position(|call| call.call_id.as_deref() == Some(cid))
        });
        let item_match = item_id.and_then(|id| self.by_item.get(id).copied());
        let output_match = output_index.and_then(|index| self.by_output.get(&index).copied());

        if let Some(index) = call_match {
            if let (Some(existing_item), Some(provided_item)) =
                (self.calls[index].item_id.as_deref(), item_id)
                && existing_item != provided_item
            {
                return Err(tool_call_protocol_error("duplicate_tool_call_id"));
            }
            if let (Some(existing_out), Some(provided_out)) =
                (self.calls[index].output_index, output_index)
                && existing_out != provided_out
            {
                return Err(tool_call_protocol_error("duplicate_tool_call_id"));
            }
            if let Some(id) = item_id
                && self.calls[index].item_id.is_none()
            {
                self.calls[index].item_id = Some(id.to_owned());
                self.by_item.insert(id.to_owned(), index);
            }
            if let Some(output) = output_index
                && self.calls[index].output_index.is_none()
            {
                self.calls[index].output_index = Some(output);
                self.by_output.insert(output, index);
            }
            return Ok(index);
        }

        if let (Some(item), Some(output)) = (item_match, output_match)
            && item != output
            && !self.calls[output].done
        {
            return Err(tool_call_protocol_error(
                "conflicting_function_call_identity",
            ));
        }

        if let Some(index) = item_match {
            let distinct_new_call = self.calls[index].done
                && call_id.is_some_and(|cid| {
                    self.calls[index]
                        .call_id
                        .as_deref()
                        .is_some_and(|existing| existing != cid)
                });
            if !distinct_new_call {
                if let Some(cid) = call_id {
                    if self.calls[index]
                        .call_id
                        .as_deref()
                        .is_some_and(|existing| existing != cid)
                    {
                        return Err(tool_call_protocol_error(
                            "conflicting_function_call_identity",
                        ));
                    }
                    if self.calls[index].call_id.is_none() {
                        self.calls[index].call_id = Some(cid.to_owned());
                    }
                }
                if let Some(output) = output_index
                    && self.calls[index].output_index.is_none()
                {
                    self.calls[index].output_index = Some(output);
                    self.by_output.insert(output, index);
                }
                return Ok(index);
            }
        } else if let Some(index) = output_match {
            let distinct_new_call = self.calls[index].done
                && (call_id.is_some_and(|cid| {
                    self.calls[index]
                        .call_id
                        .as_deref()
                        .is_some_and(|existing| existing != cid)
                }) || item_id.is_some_and(|iid| {
                    self.calls[index]
                        .item_id
                        .as_deref()
                        .is_some_and(|existing| existing != iid)
                }));
            if !distinct_new_call {
                if let (Some(existing), Some(provided)) =
                    (self.calls[index].item_id.as_deref(), item_id)
                    && existing != provided
                {
                    return Err(tool_call_protocol_error(
                        "conflicting_function_call_identity",
                    ));
                }
                if let (Some(existing), Some(provided)) =
                    (self.calls[index].call_id.as_deref(), call_id)
                    && existing != provided
                {
                    return Err(tool_call_protocol_error(
                        "conflicting_function_call_identity",
                    ));
                }
                if let Some(cid) = call_id
                    && self.calls[index].call_id.is_none()
                {
                    self.calls[index].call_id = Some(cid.to_owned());
                }
                if let Some(id) = item_id
                    && self.calls[index].item_id.is_none()
                {
                    self.calls[index].item_id = Some(id.to_owned());
                    self.by_item.insert(id.to_owned(), index);
                }
                return Ok(index);
            }
        }

        // A provider may emit the call/item id only on the first delta. Adopt
        // the single anonymous item instead of creating a duplicate call.
        if (call_id.is_some() || item_id.is_some() || output_index.is_some())
            && self.calls.len() == 1
            && self.calls[0].call_id.is_none()
            && self.calls[0].item_id.is_none()
            && self.calls[0].output_index.is_none()
        {
            if let Some(cid) = call_id {
                self.calls[0].call_id = Some(cid.to_owned());
            }
            if let Some(id) = item_id {
                self.calls[0].item_id = Some(id.to_owned());
                self.by_item.insert(id.to_owned(), 0);
            }
            if let Some(output) = output_index {
                self.calls[0].output_index = Some(output);
                self.by_output.insert(output, 0);
            }
            return Ok(0);
        }
        if call_id.is_none() && item_id.is_none() && output_index.is_none() {
            return match self.calls.len() {
                1 => Ok(0),
                _ => {
                    let mut open = self
                        .calls
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, call)| (!call.done).then_some(idx));
                    match (open.next(), open.next()) {
                        (Some(index), None) => Ok(index),
                        _ => Err(fail("protocol", "ambiguous_function_call")),
                    }
                }
            };
        }
        if self.calls.len() >= MAX_TOOL_CALLS {
            return Err(fail("protocol", "too_many_tool_calls"));
        }
        let mut call = Call::default();
        if let Some(cid) = call_id {
            call.call_id = Some(cid.to_owned());
        }
        if let Some(id) = item_id {
            call.item_id = Some(id.to_owned());
        }
        if let Some(output) = output_index {
            call.output_index = Some(output);
        }
        let index = self.calls.len();
        if let Some(id) = item_id {
            self.by_item.insert(id.to_owned(), index);
        }
        if let Some(output) = output_index {
            self.by_output.insert(output, index);
        }
        self.calls.push(call);
        Ok(index)
    }

    fn fill_call(
        &mut self,
        index: usize,
        item: &Map<String, Value>,
        final_item: bool,
    ) -> Result<(), ProviderError> {
        // A completed envelope does not make an explicitly unfinished call executable.
        if final_item
            && matches!(
                item.get("status").and_then(Value::as_str),
                Some("incomplete" | "failed")
            )
        {
            return Err(tool_call_protocol_error("incomplete_tool_call"));
        }
        let item_id = optional_string(item, "id")?.filter(|s| !s.is_empty());
        let call_id = optional_string(item, "call_id")?.filter(|s| !s.is_empty());
        if let Some(id) = item_id {
            if self.calls[index].item_id.is_none() {
                self.calls[index].item_id = Some(id.to_owned());
                self.by_item.insert(id.to_owned(), index);
            } else if self.calls[index].item_id.as_deref() != Some(id) {
                return Err(tool_call_protocol_error(
                    "conflicting_function_call_identity",
                ));
            }
        }
        let name = optional_string(item, "name")?;
        let arguments = extract_arguments_string(item)?;
        let call = &mut self.calls[index];
        set_identity(&mut call.call_id, call_id)?;
        set_identity(&mut call.name, name)?;
        if let Some(arguments) = arguments {
            if final_item {
                call.record_done_arguments(&arguments)?;
            } else if !arguments.is_empty() {
                // `output_item.added` arguments (often `{}`) are non-authoritative
                // placeholders and only serve as fallback if no deltas/done arrive.
                call.added_arguments = Some(arguments);
            }
        }
        Ok(())
    }

    fn capture_response(&mut self, response: &Map<String, Value>) {
        for key in ["id", "model", "status"] {
            if let Some(value) = response
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| value.len() <= 512)
            {
                self.metadata["response"][key] = value.into();
            }
        }
    }

    fn capture_usage(&mut self, usage: Option<&Value>) -> Result<(), ProviderError> {
        let Some(usage) = usage else {
            return Ok(());
        };
        match usage {
            Value::Null => {
                self.usage = Some(Value::Null);
                self.metadata["usage_state"] = json!("null");
            }
            Value::Object(usage) => {
                self.usage = Some(normalize_usage(usage));
                self.metadata["usage_state"] = json!("value");
            }
            _ => return Err(fail("protocol", "invalid_usage")),
        }
        Ok(())
    }

    fn completed(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        let response = object(
            root.get("response")
                .ok_or_else(|| fail("protocol", "missing_response"))?,
        )?;
        self.capture_response(response);
        self.capture_usage(response.get("usage"))?;
        let status = optional_string(response, "status")?.unwrap_or("completed");
        match status {
            "completed" => {}
            "incomplete" => return Err(incomplete_reason(Some(response), root)),
            "failed" => return Err(failed_reason(Some(response), root)),
            _ => return Err(fail("unsupported", "response_status")),
        }
        if response.get("error").is_some_and(|value| !value.is_null()) {
            return Err(failed_reason(Some(response), root));
        }
        // Parts provide text evidence, never a replayable assistant item.
        // Merge only by explicit position when both representations are present.
        if !self.completed_parts.is_empty() {
            let mut parts = std::mem::take(&mut self.completed_parts);
            if self.text_done.is_empty() {
                self.text_done = parts.into_values().collect();
            } else if self.weak_text_events == 0
                && parts
                    .keys()
                    .all(|(out, part)| out.is_some() && part.is_some())
            {
                for ((_, output, content), text) in self.text_done_events.drain() {
                    if !text.is_empty() {
                        parts.insert((output, content), text);
                    }
                }
                self.text_done = parts.into_values().collect();
            }
        }
        if let Some(stream) = &mut self.continuation {
            let text_only = self.calls.is_empty() && !self.refused;
            if let Err(error) = stream.completed(response, &self.calls, text_only) {
                let mut counts = stream.output_counts(response);
                counts["streamed_calls"] = self.calls.len().into();
                let saw_text = [&self.text_delta, &self.text_done, &self.text_item]
                    .iter()
                    .any(|text| !text.trim().is_empty());
                counts["streamed_text"] = saw_text.into();
                self.metadata["responses_output"] = counts;
                if matches!(
                    error.code(),
                    "continuation_missing_visible_output" | "continuation_output_missing"
                ) {
                    if self.refused {
                        return Err(fail("incomplete", "restricted_output"));
                    }
                    if !saw_text && self.calls.is_empty() {
                        // No assistant message can be persisted or replayed.
                        // Retry the frozen request within the empty reply budget.
                        return Err(fail("incomplete", "responses_empty_output"));
                    }
                    // A text fragment cannot reconstruct the assistant item.
                    // Discard the preview and retry once, never dispatch fragments.
                    if self.calls.is_empty() {
                        return Err(error.retry_once());
                    }
                }
                return Err(error);
            }
            if let Some(items) = stream.output().map(|slice| slice.to_vec()) {
                self.absorb_output_slice(&items)?;
            }
        } else {
            self.absorb_output(response.get("output"))?;
        }
        self.terminal = true;
        Ok(())
    }

    fn incomplete(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        let response = root.get("response").and_then(Value::as_object);
        if let Some(response) = response {
            self.capture_response(response);
            self.capture_usage(response.get("usage"))?;
        }
        Err(incomplete_reason(response, root))
    }

    fn failed(&mut self, root: &Map<String, Value>) -> Result<(), ProviderError> {
        let response = root.get("response").and_then(Value::as_object);
        if let Some(response) = response {
            self.capture_response(response);
            self.capture_usage(response.get("usage"))?;
        }
        Err(failed_reason(response, root))
    }

    /// Terminal output is an independent full representation: it closes items
    /// missing from the incremental stream and cross-checks those already seen.
    fn absorb_output(&mut self, output: Option<&Value>) -> Result<(), ProviderError> {
        let Some(output) = output else {
            return Ok(());
        };
        if output.is_null() {
            return Ok(());
        }
        let items = output
            .as_array()
            .ok_or_else(|| fail("protocol", "invalid_output"))?;
        self.absorb_output_slice(items)
    }

    fn absorb_output_slice(&mut self, items: &[Value]) -> Result<(), ProviderError> {
        let continuation_enabled = self.continuation.is_some();
        let mut terminal_call_ids = HashSet::new();
        let mut seen_messages = HashSet::new();
        for (output_index, item) in items.iter().enumerate() {
            let item = object(item)?;
            let item_id = optional_string(item, "id")?.filter(|s| !s.is_empty());
            match supported_output_kind(item)? {
                "reasoning" => self.completed_reasoning = true,
                "message" => {
                    // In continuation mode `items` is already the canonicalized
                    // `stream.output()` and must project 1:1 with `project_output`.
                    if !continuation_enabled {
                        let fingerprint = serde_json::to_string(item)
                            .map_err(|_| fail("protocol", "invalid_output"))?;
                        if !seen_messages.insert(fingerprint) {
                            continue;
                        }
                    }
                    if append_message_text(&mut self.text_completed, item)? {
                        self.refused = true;
                    }
                }
                "function_call" => {
                    let call_id = optional_string(item, "call_id")?.filter(|s| !s.is_empty());
                    if let Some(id) = call_id
                        && !terminal_call_ids.insert(id.to_owned())
                    {
                        return Err(tool_call_protocol_error("duplicate_tool_call_id"));
                    }
                    // Match terminal items by call_id, then by item_id (without
                    // letting a missing call_id steal a streamed call_id, and
                    // without feeding terminal array offsets into stream index
                    // matching where prepended reasoning items shift positions).
                    let existing = call_id
                        .and_then(|id| {
                            self.calls
                                .iter()
                                .position(|call| call.call_id.as_deref() == Some(id))
                        })
                        .or_else(|| {
                            item_id
                                .and_then(|id| self.by_item.get(id).copied())
                                .filter(|&idx| match call_id {
                                    Some(cid) => self.calls[idx]
                                        .call_id
                                        .as_deref()
                                        .is_none_or(|prior| prior == cid),
                                    None => self.calls[idx].call_id.is_none(),
                                })
                        })
                        .or_else(|| {
                            continuation_enabled
                                .then(|| self.by_output.get(&(output_index as u64)).copied())
                                .flatten()
                                .filter(|&idx| {
                                    item_id.is_none_or(|iid| {
                                        self.calls[idx]
                                            .item_id
                                            .as_deref()
                                            .is_none_or(|prior| prior == iid)
                                    })
                                })
                        })
                        .or_else(|| {
                            (self.calls.len() == 1
                                && self.calls[0].call_id.is_none()
                                && self.calls[0].item_id.is_none())
                            .then_some(0)
                        });
                    let index = match existing {
                        Some(index) => index,
                        None => {
                            if self.calls.len() >= MAX_TOOL_CALLS {
                                return Err(fail("protocol", "too_many_tool_calls"));
                            }
                            self.calls.push(Call::default());
                            self.calls.len() - 1
                        }
                    };
                    self.calls[index].terminal_order = Some(output_index);
                    self.fill_call(index, item, true)?;
                    self.calls[index].done = true;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn complete(mut self) -> Result<Completion, ProviderError> {
        if !self.terminal {
            return Err(self.attach(fail("incomplete", "missing_terminal")));
        }
        if self.refused {
            return Err(self.attach(fail("incomplete", "restricted_output")));
        }
        if self.continuation.is_none()
            && self.weak_text_events > 1
            && self.text_completed.is_empty()
            && self.text_item.is_empty()
        {
            // Multiple weakly identified `output_text.done` events without an
            // authoritative item/terminal representation may be duplicates.
            return Err(self.attach(fail("protocol", "ambiguous_text_fallback")));
        }
        // In continuation mode `stream.output()` is the sole projection
        // authority, so non-authoritative preview deltas never leak into
        // tool-call-only turns.
        let text = if self.continuation.is_some() {
            self.text_completed.clone()
        } else {
            self.final_text()
        };
        // A completed but empty conversation response must not become an
        // assistant message. Standalone summaries own their own validation.
        if self.mode == CompletionMode::Conversation
            && self.calls.is_empty()
            && text.trim().is_empty()
        {
            if [&self.text_delta, &self.text_done, &self.text_item]
                .iter()
                .any(|part| !part.trim().is_empty())
            {
                return Err(self
                    .attach(fail("protocol", "continuation_missing_visible_output").retry_once()));
            }
            self.metadata["responses_output"] =
                json!({"completed_reasoning":self.completed_reasoning});
            return Err(self.attach(fail("incomplete", "responses_empty_output")));
        }
        // Some routes emit reasoning even with effort=none. Text turns need
        // only the visible answer. A tool result, however, might require the
        // completed reasoning item on replay. Previews alone have no such state.
        if self.mode == CompletionMode::Conversation
            && self.continuation.is_none()
            && self.completed_reasoning
        {
            if !self.calls.is_empty() {
                return Err(self.attach(fail("unsupported", "response_continuation_not_supported")));
            }
            // A reasoning-only completion doesn't confirm a partial text delta.
            if self.text_completed.is_empty()
                && self.text_item.is_empty()
                && self.text_done.is_empty()
            {
                return Err(self
                    .attach(fail("protocol", "continuation_missing_visible_output").retry_once()));
            }
        }
        let mut ids = HashSet::new();
        let mut calls = Vec::new();
        let mut by_order: Vec<_> = self.calls.iter().enumerate().collect();
        if self.continuation.is_some() {
            by_order.sort_by_key(|(pos, call)| {
                (
                    call.terminal_order.unwrap_or(usize::MAX),
                    call.output_index.unwrap_or(u64::MAX),
                    *pos,
                )
            });
        }
        for (_, call) in by_order {
            let Some(id) = call.call_id.as_deref().filter(|id| !id.is_empty()) else {
                return Err(self.attach(tool_call_protocol_error("missing_tool_call_id")));
            };
            if !ids.insert(id.to_owned()) {
                return Err(self.attach(tool_call_protocol_error("duplicate_tool_call_id")));
            }
            let Some(name) = call.name.as_deref() else {
                return Err(self.attach(tool_call_protocol_error("missing_function_name")));
            };
            if !function_name(name) {
                return Err(self.attach(tool_call_protocol_error("invalid_function_name")));
            }
            if !call.done {
                return Err(self.attach(tool_call_protocol_error("incomplete_tool_call")));
            }
            if call.arguments_seen
                && call
                    .done_arguments
                    .as_deref()
                    .is_some_and(|done| !arguments_match(call.deltas.as_str(), done))
            {
                return Err(self.attach(tool_call_protocol_error("conflicting_function_arguments")));
            }
            calls.push(json!({
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": call.arguments() },
            }));
        }
        let mut message = json!({
            "role": "assistant",
            "content": if text.is_empty() { Value::Null } else { Value::String(text) },
        });
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls);
        }
        if let Some(stream) = &self.continuation
            && let Err(error) = stream.attach(&mut message)
        {
            return Err(self.attach(error));
        }
        let mut metadata = self.metadata.clone();
        if let Some(warning) = continuation::compat_warning(&message) {
            metadata[continuation::COMPAT_WARNING_FIELD] = json!(warning);
        }
        Ok(Completion {
            message,
            usage: self.usage.clone(),
            finish_reason: if self.calls.is_empty() {
                "stop".to_owned()
            } else {
                "tool_calls".to_owned()
            },
            metadata,
        })
    }
}

fn set_identity(slot: &mut Option<String>, value: Option<&str>) -> Result<(), ProviderError> {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        match slot.as_deref() {
            Some(previous) if previous != value => {
                return Err(tool_call_protocol_error(
                    "conflicting_function_call_identity",
                ));
            }
            Some(_) => {}
            None => *slot = Some(value.to_owned()),
        }
    }
    Ok(())
}

fn optional_string<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ProviderError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(fail("protocol", "invalid_event_field")),
    }
}

fn append_message_text(
    target: &mut String,
    item: &Map<String, Value>,
) -> Result<bool, ProviderError> {
    let content = item
        .get("content")
        .ok_or_else(|| fail("protocol", "missing_message_content"))?;
    let parts = content
        .as_array()
        .ok_or_else(|| fail("unsupported", "message_content_type"))?;
    let mut refused = false;
    for part in parts {
        let part = object(part)?;
        match part.get("type").and_then(Value::as_str) {
            Some("output_text" | "text") => {
                if let Some(text) = optional_string(part, "text")? {
                    target.push_str(text);
                }
            }
            Some("refusal") => refused = true,
            // Ignore unknown non-refusal content part extensions safely.
            Some(_) => {}
            None => return Err(fail("unsupported", "content_part_type")),
        }
    }
    Ok(refused)
}

fn normalize_usage(usage: &Map<String, Value>) -> Value {
    let mut normalized = Map::new();
    if let Some(value) = usage.get("input_tokens").and_then(Value::as_u64) {
        normalized.insert("prompt_tokens".into(), json!(value));
    }
    if let Some(value) = usage.get("output_tokens").and_then(Value::as_u64) {
        normalized.insert("completion_tokens".into(), json!(value));
    }
    if let Some(value) = usage.get("total_tokens").and_then(Value::as_u64) {
        normalized.insert("total_tokens".into(), json!(value));
    }
    if let Some(value) = usage
        .get("input_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
    {
        normalized.insert(
            "prompt_tokens_details".into(),
            json!({ "cached_tokens": value }),
        );
    }
    if let Some(value) = usage
        .get("output_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64)
    {
        normalized.insert(
            "completion_tokens_details".into(),
            json!({ "reasoning_tokens": value }),
        );
    }
    Value::Object(normalized)
}

fn incomplete_reason(
    response: Option<&Map<String, Value>>,
    root: &Map<String, Value>,
) -> ProviderError {
    let details = response
        .and_then(|response| response.get("incomplete_details"))
        .or_else(|| root.get("incomplete_details"));
    let reason = details
        .and_then(Value::as_object)
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str);
    match reason {
        Some("max_output_tokens") => fail("incomplete", "output_length"),
        Some("content_filter") => fail("incomplete", "restricted_output"),
        _ => fail("unsupported", "incomplete_reason"),
    }
}

fn failed_reason(
    response: Option<&Map<String, Value>>,
    root: &Map<String, Value>,
) -> ProviderError {
    let code = response
        .and_then(|response| response.get("error"))
        .and_then(provider_error_code)
        .or_else(|| root.get("error").and_then(provider_error_code));
    classify_provider_error(code, "provider_error")
}

fn error_event(root: &Map<String, Value>) -> ProviderError {
    let code = root
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| root.get("error").and_then(provider_error_code));
    classify_provider_error(code, "provider_error")
}

// ---------------------------------------------------------------------------
// One HTTP attempt
// ---------------------------------------------------------------------------

/// Performs exactly one Responses HTTP attempt. The body must be the canonical
/// output of build_request; dropping this future drops the response stream.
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
    let request = client
        .http()?
        .post(client.endpoint.clone())
        .header(AUTHORIZATION, client.authorization.clone())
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
    let is_json_response = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            let media = ct.split(';').next().unwrap_or("").trim();
            media.eq_ignore_ascii_case("application/json")
                || media.to_ascii_lowercase().ends_with("+json")
        });
    let mut stream = response.bytes_stream();
    let mut collector = Collector::for_request(config, &body)?;
    collector.mode = mode;
    if is_json_response {
        let mut raw = Vec::new();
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
                    let next = raw
                        .len()
                        .checked_add(bytes.len())
                        .ok_or_else(|| collector.attach(fail("protocol", "response_too_large")))?;
                    if next > MAX_RESPONSE_BYTES {
                        return Err(collector.attach(fail("protocol", "response_too_large")));
                    }
                    raw.extend_from_slice(&bytes);
                }
                None => break,
                Some(Err(_)) => unreachable!("transport errors handled in select"),
            }
        }
        if cancel.is_cancelled() {
            return Err(collector.attach(fail("cancelled", "cancelled")));
        }
        if Instant::now() >= deadline {
            return Err(collector.attach(fail("timeout", "total_deadline")));
        }
        let value: Value = serde_json::from_slice(&raw)
            .map_err(|_| collector.attach(fail("protocol", "invalid_json").retry_once()))?;
        let root = object(&value).map_err(|e| collector.attach(e))?;
        if let Some(error) = classify_untyped_gateway_error(root) {
            return Err(collector.attach(error));
        }
        let is_response_object = root.get("object").and_then(Value::as_str) == Some("response")
            || root.get("output").is_some()
            || root.get("status").is_some();
        if !is_response_object {
            return Err(collector.attach(fail("protocol", "missing_event_type")));
        }
        let terminal_type = match root.get("status").and_then(Value::as_str) {
            Some("failed") => "response.failed",
            Some("incomplete") => "response.incomplete",
            _ => "response.completed",
        };
        let synthetic = SseEvent {
            event: Some(terminal_type.to_owned()),
            data: json!({ "type": terminal_type, "response": value }).to_string(),
        };
        collector.event(&synthetic)?;
        return collector.complete();
    }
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
                    // A terminal event ends collection immediately: no EOF and
                    // no [DONE] is required, and any tail is ignored.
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
                let _ = sender.try_send(json!({
                    "type": "preview",
                    "message": collector.message(),
                }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/providers/responses.rs"]
mod tests;
