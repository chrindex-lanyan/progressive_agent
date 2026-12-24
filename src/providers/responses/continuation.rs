//! Versioned, opaque Responses output. No preview or error contains this state.
//! The full preceding request is bound by digest; history edits are never an
//! implicit permission to discard or regenerate encrypted reasoning.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

mod configuration_updates;
mod dynamic_tools;
mod instructions;

pub(crate) const FIELD: &str = "provider_continuation";
const CONTRACT: &str = "open_ai_responses/reasoning-v1";
const PROGRESS_CONTRACT: &str = "open_ai_responses/reasoning-v2";
const FAILURE_CONTRACT: &str = "open_ai_responses/reasoning-v3";
const COMPAT_FIELD: &str = "allow_unencrypted_reasoning";
pub(in crate::providers) const COMPAT_WARNING_FIELD: &str = "responses_reasoning_compat";
const MAX_PROGRESS_BYTES: usize = 128 * 1024;
const MAX_FAILURE_BYTES: usize = 8 * 1024;
const MAX_ITEMS: usize = 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn enabled(config: &ProviderConfig) -> bool {
    config.profile == Profile::OpenAiResponses && config.reasoning_effort.is_some()
}

// Freeze the model's replay authorization even at explicit effort=none.
// Missing ciphertext is allowed only for output produced with reasoning on.
pub(super) fn unencrypted_replay_authorized(config: &ProviderConfig) -> bool {
    enabled(config) && config.responses_unencrypted_reasoning_replay
}

pub(super) fn accepts_unencrypted_at_effort(authorized: bool, effort: Option<&str>) -> bool {
    authorized && effort.is_some_and(|effort| effort != "none")
}

fn carrier_authorizes_unencrypted(carrier: &Value) -> bool {
    carrier.get(COMPAT_FIELD) == Some(&Value::Bool(true))
}

fn carrier_accepts_unencrypted_output(carrier: &Value) -> bool {
    accepts_unencrypted_at_effort(
        carrier_authorizes_unencrypted(carrier),
        carrier["reasoning_effort"].as_str(),
    )
}

pub(crate) fn valid_effort(effort: &str) -> bool {
    crate::providers::capabilities::RESPONSES_EFFORTS.contains(&effort)
}

pub(super) fn profile_version(config: &ProviderConfig) -> u64 {
    match (
        config.responses_configuration_updates,
        config.responses_dynamic_tools,
    ) {
        (true, true) => 6,
        (true, false) => 5,
        (false, true) => 4,
        (false, false) => 3,
    }
}

fn current_contract(config: &ProviderConfig) -> &'static str {
    match (
        config.responses_configuration_updates,
        config.responses_dynamic_tools,
    ) {
        (true, true) => configuration_updates::DYNAMIC_CONTRACT,
        (true, false) => configuration_updates::CONTRACT,
        (false, true) => dynamic_tools::CONTRACT,
        (false, false) => instructions::CONTRACT,
    }
}

fn digest(value: &Value) -> Result<String, ProviderError> {
    let bytes = serde_json::to_vec(value).map_err(|_| fail("protocol", "continuation_encoding"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn endpoint_digest(config: &ProviderConfig) -> Result<String, ProviderError> {
    Ok(format!(
        "{:x}",
        Sha256::digest(config.endpoint()?.as_str().as_bytes())
    ))
}

fn keys(value: &Map<String, Value>, allowed: &[&str]) -> Result<(), ProviderError> {
    if value.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(fail("unsupported", "continuation_unknown_field"));
    }
    Ok(())
}

fn identity<'a>(value: &'a Map<String, Value>, name: &str) -> Result<&'a str, ProviderError> {
    let id = nonempty_string(value.get(name), "continuation_item_identity")?;
    if id.len() > 256 || id.chars().any(char::is_control) {
        return Err(fail("protocol", "continuation_item_identity"));
    }
    Ok(id)
}

// Only the function output envelope's id is optional. The call_id and the
// identities of other items and their content events are independent.
fn output_item_id<'a>(
    item: &'a Map<String, Value>,
    kind: &str,
) -> Result<Option<&'a str>, ProviderError> {
    if kind == "function_call" && item.get("id").is_none_or(Value::is_null) {
        Ok(None)
    } else {
        identity(item, "id").map(Some)
    }
}

fn completed_status(item: &Map<String, Value>) -> Result<(), ProviderError> {
    if item.get("status").is_some_and(|v| v != "completed") {
        return Err(fail("incomplete", "continuation_item_incomplete"));
    }
    Ok(())
}

/// Validate complete output items, retaining every supported field verbatim.
pub(super) fn validate_item(item: &Value, accept_unencrypted: bool) -> Result<(), ProviderError> {
    validate_item_shape(item, !accept_unencrypted)
}

fn validate_message_parts(parts: &[Value]) -> Result<(), ProviderError> {
    for part in parts {
        let part = object(part)?;
        match part.get("type").and_then(Value::as_str) {
            Some("output_text") => {
                keys(part, &["type", "text", "annotations", "logprobs"])?;
                if !part.get("text").is_some_and(Value::is_string)
                    || ["annotations", "logprobs"]
                        .iter()
                        .any(|field| part.get(*field).is_some_and(|v| !v.is_array()))
                {
                    return Err(fail("unsupported", "continuation_content_part"));
                }
            }
            Some("refusal") => {
                keys(part, &["type", "refusal"])?;
                if !part.get("refusal").is_some_and(Value::is_string) {
                    return Err(fail("unsupported", "continuation_content_part"));
                }
            }
            _ => return Err(fail("unsupported", "continuation_content_part")),
        }
    }
    Ok(())
}

fn validate_item_shape(item: &Value, require_encryption: bool) -> Result<(), ProviderError> {
    let item = object(item)?;
    let kind = supported_output_kind(item, true)?;
    output_item_id(item, kind)?;
    completed_status(item)?;
    match kind {
        "reasoning" => {
            keys(
                item,
                &[
                    "type",
                    "id",
                    "summary",
                    "content",
                    "encrypted_content",
                    "status",
                ],
            )?;
            if require_encryption
                || item
                    .get("encrypted_content")
                    .is_some_and(|value| !value.is_null())
            {
                nonempty_string(
                    item.get("encrypted_content"),
                    "continuation_encrypted_content_missing",
                )?;
            }
            for (field, kind, required) in [
                ("summary", "summary_text", true),
                ("content", "reasoning_text", false),
            ] {
                let parts = match item.get(field) {
                    None if !required => continue,
                    Some(Value::Array(parts)) if parts.len() <= MAX_ITEMS => parts,
                    _ => return Err(fail("protocol", "continuation_reasoning_parts")),
                };
                for part in parts {
                    let part = object(part)?;
                    keys(part, &["type", "text"])?;
                    if part.get("type").and_then(Value::as_str) != Some(kind)
                        || !part.get("text").is_some_and(Value::is_string)
                    {
                        return Err(fail("protocol", "continuation_reasoning_parts"));
                    }
                }
            }
        }
        "message" => {
            keys(item, &["type", "id", "role", "content", "status", "phase"])?;
            if item.get("role").and_then(Value::as_str) != Some("assistant") {
                return Err(fail("protocol", "continuation_message_role"));
            }
            if item.get("phase").is_some_and(|p| {
                !p.is_null() && !matches!(p.as_str(), Some("commentary" | "final_answer"))
            }) {
                return Err(fail("unsupported", "continuation_message_phase"));
            }
            let parts = item
                .get("content")
                .and_then(Value::as_array)
                .filter(|p| !p.is_empty() && p.len() <= MAX_ITEMS)
                .ok_or_else(|| fail("protocol", "continuation_message_content"))?;
            validate_message_parts(parts)?;
        }
        "function_call" => {
            keys(
                item,
                &["type", "id", "call_id", "name", "arguments", "status"],
            )?;
            if identity(item, "call_id").is_err() {
                return Err(tool_call_protocol_error("continuation_item_identity"));
            }
            let name = match identity(item, "name") {
                Ok(name) => name,
                Err(_) => return Err(tool_call_protocol_error("continuation_item_identity")),
            };
            if !function_name(name) || !item.get("arguments").is_some_and(Value::is_string) {
                return Err(tool_call_protocol_error("continuation_function_call"));
            }
        }
        _ => unreachable!("validated output kind"),
    }
    Ok(())
}

fn validate_output_limit(output: &[Value]) -> Result<(), ProviderError> {
    if output.is_empty()
        || output.len() > MAX_ITEMS
        || serde_json::to_vec(output)
            .map_err(|_| fail("protocol", "continuation_encoding"))?
            .len()
            > MAX_BYTES
    {
        return Err(fail("protocol", "continuation_limit"));
    }
    Ok(())
}

fn normalized(output: &[Value], accept_unencrypted: bool) -> Result<Value, ProviderError> {
    validate_output_limit(output)?;
    project_output(output, accept_unencrypted)
}

fn project_output(output: &[Value], accept_unencrypted: bool) -> Result<Value, ProviderError> {
    let mut ids = HashSet::new();
    let mut call_ids = HashSet::new();
    let mut text = String::new();
    let mut calls = Vec::new();
    for item in output {
        validate_item(item, accept_unencrypted)?;
        if let Some(id) = item["id"].as_str()
            && !ids.insert(id)
        {
            return Err(fail("protocol", "duplicate_output_item").retry_once());
        }
        match item["type"].as_str().unwrap() {
            "message" if append_message_text(&mut text, item.as_object().unwrap())? => {
                return Err(fail("incomplete", "restricted_output"));
            }
            "function_call" => {
                if !call_ids.insert(item["call_id"].as_str().unwrap()) {
                    return Err(tool_call_protocol_error("duplicate_tool_call_id"));
                }
                let arguments = item["arguments"].as_str().unwrap();
                calls.push(json!({"id":item["call_id"],"type":"function", "function":{
                    "name":item["name"],"arguments":if arguments.is_empty() {"{}"} else {arguments}}}));
            }
            _ => {}
        }
    }
    if text.is_empty() && calls.is_empty() {
        return Err(fail("protocol", "continuation_missing_visible_output"));
    }
    let mut message =
        json!({"role":"assistant","content":if text.is_empty() {Value::Null} else {json!(text)}});
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
    }
    Ok(message)
}

/// Also used for final responses that never enter a subsequent request.
pub(crate) fn validate_message(message: &Value) -> Result<(), ProviderError> {
    let Some(value) = message.get(FIELD) else {
        return Ok(());
    };
    let carrier = object(value)?;
    keys(
        carrier,
        &[
            "contract",
            COMPAT_FIELD,
            "endpoint_sha256",
            "model",
            "reasoning_effort",
            "request_sha256",
            "input_count",
            "output",
            "progress",
            "failure_reminder",
            "request_instructions",
            "instruction_update",
            "request_tools",
            "request_tool_choice",
            "additional_tools",
            "request_reasoning_effort",
            "configuration_update",
        ],
    )?;
    if carrier.get(COMPAT_FIELD).is_some_and(|value| value != true)
        || (carrier.contains_key(COMPAT_FIELD)
            && !instructions::has_anchor(carrier["contract"].as_str()))
    {
        return Err(fail("unsupported", "continuation_contract"));
    }
    if !instructions::has_anchor(carrier.get("contract").and_then(Value::as_str))
        && (carrier.contains_key("request_instructions")
            || carrier.contains_key("instruction_update"))
    {
        return Err(fail("unsupported", "continuation_contract"));
    }
    if !dynamic_tools::has_anchor(carrier.get("contract").and_then(Value::as_str))
        && ["request_tools", "request_tool_choice", "additional_tools"]
            .iter()
            .any(|field| carrier.contains_key(*field))
    {
        return Err(fail("unsupported", "continuation_contract"));
    }
    if !configuration_updates::has_anchor(carrier.get("contract").and_then(Value::as_str))
        && ["request_reasoning_effort", "configuration_update"]
            .iter()
            .any(|field| carrier.contains_key(*field))
    {
        return Err(fail("unsupported", "continuation_contract"));
    }
    match carrier.get("contract").and_then(Value::as_str) {
        Some(CONTRACT)
            if !carrier.contains_key("progress") && !carrier.contains_key("failure_reminder") => {}
        Some(PROGRESS_CONTRACT) if !carrier.contains_key("failure_reminder") => {
            progress_insertion(carrier)?;
        }
        Some(FAILURE_CONTRACT) => {
            let (failure_index, _) =
                injected_input(carrier, "failure_reminder", MAX_FAILURE_BYTES)?;
            if carrier.contains_key("progress") && progress_insertion(carrier)?.0 == failure_index {
                return Err(fail("protocol", "continuation_input_position"));
            }
        }
        Some(instructions::CONTRACT) => instructions::validate_carrier(carrier)?,
        Some(dynamic_tools::CONTRACT) => {
            instructions::validate_carrier(carrier)?;
            dynamic_tools::validate_carrier(carrier)?;
        }
        Some(configuration_updates::CONTRACT) => {
            instructions::validate_carrier(carrier)?;
            configuration_updates::validate_carrier(carrier)?;
        }
        Some(configuration_updates::DYNAMIC_CONTRACT) => {
            instructions::validate_carrier(carrier)?;
            dynamic_tools::validate_carrier(carrier)?;
            configuration_updates::validate_carrier(carrier)?;
        }
        _ => return Err(fail("unsupported", "continuation_contract")),
    }
    let positions = insertions(carrier)?;
    let mut seen = HashSet::new();
    if positions.iter().any(|(index, _)| !seen.insert(*index)) {
        return Err(fail("protocol", "continuation_input_position"));
    }
    if !carrier
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(valid_effort)
        || carrier
            .get("input_count")
            .and_then(Value::as_u64)
            .is_none_or(|n| n == 0)
    {
        return Err(fail("unsupported", "continuation_contract"));
    }
    identity(carrier, "model")?;
    for field in ["endpoint_sha256", "request_sha256"] {
        if carrier.get(field).and_then(Value::as_str).is_none_or(|s| {
            s.len() != 64
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            return Err(fail("protocol", "continuation_binding"));
        }
    }
    let output = carrier
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("protocol", "continuation_output"))?;
    let expected = normalized(output, carrier_accepts_unencrypted_output(value))?;
    let mut actual = message.clone();
    actual
        .as_object_mut()
        .ok_or_else(|| fail("protocol", "continuation_message"))?
        .remove(FIELD);
    if expected != actual {
        return Err(fail("protocol", "continuation_message_mismatch"));
    }
    Ok(())
}

pub(crate) fn validate_config(
    message: &Value,
    config: &ProviderConfig,
) -> Result<(), ProviderError> {
    validate_message(message)?;
    let Some(carrier) = message.get(FIELD) else {
        return Ok(());
    };
    if !enabled(config)
        || carrier_authorizes_unencrypted(carrier) != unencrypted_replay_authorized(config)
        || (dynamic_tools::has_anchor(carrier["contract"].as_str())
            && !config.responses_dynamic_tools)
        || (configuration_updates::has_anchor(carrier["contract"].as_str())
            && !config.responses_configuration_updates)
        || carrier["endpoint_sha256"] != endpoint_digest(config)?
        || carrier["model"] != config.model
        || (!configuration_updates::has_anchor(carrier["contract"].as_str())
            && carrier["reasoning_effort"] != json!(config.reasoning_effort))
    {
        return Err(fail("unsupported", "continuation_configuration_changed"));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn project(
    message: &Value,
    config: &ProviderConfig,
    prefix_body: &mut Value,
) -> Result<Vec<Value>, ProviderError> {
    project_with_parallel(message, config, prefix_body, false)
}

pub(super) fn project_with_parallel(
    message: &Value,
    config: &ProviderConfig,
    prefix_body: &mut Value,
    parallel_tool_calls: bool,
) -> Result<Vec<Value>, ProviderError> {
    validate_config(message, config)?;
    let carrier = message
        .get(FIELD)
        .ok_or_else(|| fail("unsupported", "continuation_missing"))?;
    if instructions::has_anchor(carrier["contract"].as_str())
        && carrier["request_instructions"] != prefix_body["instructions"]
    {
        return Err(fail("unsupported", "continuation_prefix_changed"));
    }
    if dynamic_tools::has_anchor(carrier["contract"].as_str()) {
        dynamic_tools::prepare_prefix(carrier, prefix_body, parallel_tool_calls)?;
    }
    let insertions = insertions(carrier.as_object().unwrap())?;
    if !insertions.is_empty() {
        if carrier["request_sha256"] != digest(prefix_body)? {
            let input = prefix_body["input"]
                .as_array_mut()
                .ok_or_else(|| fail("protocol", "continuation_binding"))?;
            for (index, item) in &insertions {
                if *index > input.len() {
                    return Err(fail("protocol", "continuation_input_position"));
                }
                input.insert(*index, (*item).clone());
            }
        }
        for (index, item) in insertions {
            if prefix_body["input"]
                .as_array()
                .and_then(|input| input.get(index))
                != Some(item)
            {
                return Err(fail("protocol", "continuation_input_position"));
            }
        }
    }
    if dynamic_tools::has_anchor(carrier["contract"].as_str()) {
        dynamic_tools::validate_body(prefix_body, parallel_tool_calls)?;
    }
    if configuration_updates::has_anchor(carrier["contract"].as_str()) {
        configuration_updates::validate_prefix(message, prefix_body)?;
    }
    validate_request(message, prefix_body)?;
    Ok(carrier["output"].as_array().unwrap().clone())
}

fn insertions(carrier: &Map<String, Value>) -> Result<Vec<(usize, &Value)>, ProviderError> {
    let mut result = Vec::new();
    for (field, limit) in [
        ("progress", MAX_PROGRESS_BYTES),
        ("failure_reminder", MAX_FAILURE_BYTES),
        ("instruction_update", instructions::MAX_ITEM_BYTES),
    ] {
        if carrier.contains_key(field) {
            result.push(injected_input(carrier, field, limit)?);
        }
    }
    if carrier.contains_key("additional_tools") {
        result.push(dynamic_tools::insertion(carrier)?);
    }
    if carrier.contains_key("configuration_update") {
        result.push(configuration_updates::insertion(carrier)?);
    }
    result.sort_by_key(|(index, _)| *index);
    Ok(result)
}

pub(super) fn base_tools(
    messages: &[Value],
    config: &ProviderConfig,
    current: &[Value],
) -> Result<Vec<Value>, ProviderError> {
    dynamic_tools::base(messages, config, current)
}

pub(super) fn base_config(
    messages: &[Value],
    config: &ProviderConfig,
) -> Result<ProviderConfig, ProviderError> {
    configuration_updates::base_config(messages, config)
}

pub(super) fn append_configuration(
    config: &ProviderConfig,
    body: &mut Value,
) -> Result<(), ProviderError> {
    configuration_updates::append(config, body)
}

pub(super) fn configuration_item_effort(item: &Value) -> Result<&str, ProviderError> {
    configuration_updates::item_effort(item)
}

pub(super) fn validate_configuration_body(
    config: &ProviderConfig,
    body: &Value,
) -> Result<(), ProviderError> {
    configuration_updates::validate_body(config, body)
}

#[cfg(test)]
pub(crate) fn validate_configuration_source(
    message: &Value,
    config: &ProviderConfig,
    body: &Value,
) -> Result<(), ProviderError> {
    configuration_updates::validate_source(message, config, body)
}

pub(super) fn append_tools(
    body: &mut Value,
    current: &[Value],
    parallel_tool_calls: bool,
) -> Result<(), ProviderError> {
    dynamic_tools::append(body, current, parallel_tool_calls)
}

pub(super) fn validate_additional_tools_item(item: &Value) -> Result<(), ProviderError> {
    dynamic_tools::item_tools(item).map(|_| ())
}

pub(super) fn validate_dynamic_tools_body(body: &Value) -> Result<(), ProviderError> {
    dynamic_tools::validate_body(body, false)
}

#[cfg(test)]
pub(crate) fn validate_tools_source(
    message: &Value,
    body: &Value,
    tools: &[Value],
) -> Result<(), ProviderError> {
    dynamic_tools::validate_source(message, body, &flat_tools(tools)?)
}

pub(super) fn base_instructions(
    messages: &[Value],
    config: &ProviderConfig,
    current: &str,
) -> Result<String, ProviderError> {
    instructions::base(messages, config, current)
}

pub(super) fn append_instructions(
    base: &str,
    current: &str,
    input: &mut Vec<Value>,
) -> Result<(), ProviderError> {
    instructions::append(base, current, input)
}

pub(super) fn validate_instruction_item(item: &Value) -> Result<(), ProviderError> {
    instructions::content(item).map(|_| ())
}

#[cfg(test)]
pub(crate) fn validate_instruction_source(
    message: &Value,
    body: &Value,
    current: &str,
) -> Result<(), ProviderError> {
    instructions::validate_source(message, body, current)
}

// Only a complete, accepted output can trigger a durable user-facing warning.
// Never include reasoning text, provider identifiers, or upstream error data.
pub(super) fn compat_warning(message: &Value) -> Option<&'static str> {
    let carrier = message.get(FIELD)?;
    (carrier_accepts_unencrypted_output(carrier)
        && carrier["output"]
            .as_array()?
            .iter()
            .any(|item| item["type"] == "reasoning" && item["encrypted_content"].is_null()))
    .then_some("missing_encrypted_content")
}

pub(crate) fn validate_metadata(message: &Value, metadata: &Value) -> Result<(), ProviderError> {
    match (compat_warning(message), metadata.get(COMPAT_WARNING_FIELD)) {
        (None, None) => {}
        (Some(expected), Some(actual)) if actual.as_str() == Some(expected) => {}
        _ => return Err(fail("protocol", "continuation_metadata_compat_warning")),
    }
    if metadata["profile"] == "open_ai_responses" {
        match metadata["profile_version"].as_u64() {
            Some(6) if message[FIELD]["contract"] == configuration_updates::DYNAMIC_CONTRACT => {}
            Some(5) if message[FIELD]["contract"] == configuration_updates::CONTRACT => {}
            Some(4) if message[FIELD]["contract"] == dynamic_tools::CONTRACT => {}
            Some(3) if message[FIELD]["contract"] == instructions::CONTRACT => {}
            Some(2)
                if message.get(FIELD).is_some()
                    && !instructions::has_anchor(message[FIELD]["contract"].as_str()) => {}
            Some(2..=6) => return Err(fail("protocol", "continuation_metadata_contract")),
            _ => {}
        }
    }
    Ok(())
}

fn validate_request(message: &Value, body: &Value) -> Result<(), ProviderError> {
    let carrier = &message[FIELD];
    let input = body["input"]
        .as_array()
        .ok_or_else(|| fail("protocol", "continuation_binding"))?;
    if carrier["input_count"].as_u64() != Some(input.len() as u64)
        || carrier["request_sha256"] != digest(body)?
    {
        return Err(fail("unsupported", "continuation_prefix_changed"));
    }
    Ok(())
}

fn progress_insertion(carrier: &Map<String, Value>) -> Result<(usize, &Value), ProviderError> {
    injected_input(carrier, "progress", MAX_PROGRESS_BYTES)
}

fn injected_input<'a>(
    carrier: &'a Map<String, Value>,
    field: &str,
    limit: usize,
) -> Result<(usize, &'a Value), ProviderError> {
    let progress = object(
        carrier
            .get(field)
            .ok_or_else(|| fail("protocol", "continuation_input_missing"))?,
    )?;
    keys(progress, &["index", "item"])?;
    let index = progress
        .get("index")
        .and_then(Value::as_u64)
        .filter(|n| {
            carrier["input_count"]
                .as_u64()
                .is_some_and(|count| *n < count)
        })
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| fail("protocol", "continuation_progress_position"))?;
    let item = progress
        .get("item")
        .ok_or_else(|| fail("protocol", "continuation_progress_missing"))?;
    let wire = object(item)?;
    keys(wire, &["type", "role", "content"])?;
    let parts = wire
        .get("content")
        .and_then(Value::as_array)
        .filter(|parts| parts.len() == 1)
        .ok_or_else(|| fail("protocol", "continuation_progress_item"))?;
    let part = object(&parts[0])?;
    keys(part, &["type", "text"])?;
    if wire.get("type").and_then(Value::as_str) != Some("message")
        || wire.get("role").and_then(Value::as_str)
            != Some(if field == "instruction_update" {
                "developer"
            } else {
                "user"
            })
        || part.get("type").and_then(Value::as_str) != Some("input_text")
        || part
            .get("text")
            .and_then(Value::as_str)
            .is_none_or(|text| text.is_empty())
        || serde_json::to_vec(item)
            .map_err(|_| fail("protocol", "continuation_encoding"))?
            .len()
            > limit
    {
        return Err(fail("protocol", "continuation_progress_item"));
    }
    Ok((index, item))
}

#[cfg(test)]
fn progress_wire(message: &Value) -> Result<Value, ProviderError> {
    let message = object(message)?;
    keys(message, &["role", "content"])?;
    let content = nonempty_string(message.get("content"), "continuation_progress_item")?;
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return Err(fail("protocol", "continuation_progress_item"));
    }
    Ok(json!({"type":"message","role":"user","content":[{"type":"input_text","text":content}]}))
}

/// Test-only helper covering historical replay validation of progress insertions.
#[cfg(test)]
pub(crate) fn bind_progress(
    message: &mut Value,
    config: &ProviderConfig,
    body: &Value,
    progress: &Value,
) -> Result<(), ProviderError> {
    let contract = message[FIELD]["contract"].as_str();
    if !(contract == Some(CONTRACT) || instructions::has_anchor(contract))
        || message[FIELD].get("progress").is_some()
    {
        return Err(fail("protocol", "continuation_progress_already_bound"));
    }
    bind_input(
        message,
        config,
        body,
        progress,
        "progress",
        PROGRESS_CONTRACT,
    )
}

#[cfg(test)]
pub(crate) fn bind_failure_reminder(
    message: &mut Value,
    config: &ProviderConfig,
    body: &Value,
    reminder: &Value,
) -> Result<(), ProviderError> {
    let contract = message[FIELD]["contract"].as_str();
    if !(matches!(contract, Some(CONTRACT | PROGRESS_CONTRACT))
        || instructions::has_anchor(contract))
        || message[FIELD].get("failure_reminder").is_some()
    {
        return Err(fail("protocol", "continuation_reminder_already_bound"));
    }
    bind_input(
        message,
        config,
        body,
        reminder,
        "failure_reminder",
        FAILURE_CONTRACT,
    )
}

#[cfg(test)]
fn bind_input(
    message: &mut Value,
    config: &ProviderConfig,
    body: &Value,
    selected: &Value,
    field: &str,
    contract: &str,
) -> Result<(), ProviderError> {
    validate_config(message, config)?;
    validate_request(message, body)?;
    let item = progress_wire(selected)?;
    let input = body["input"]
        .as_array()
        .ok_or_else(|| fail("protocol", "continuation_binding"))?;
    let matches = input
        .iter()
        .enumerate()
        .filter(|(_, value)| **value == item)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(fail("protocol", "continuation_progress_position"));
    }
    let mut bound = message.clone();
    if !instructions::has_anchor(bound[FIELD]["contract"].as_str()) {
        bound[FIELD]["contract"] = json!(contract);
    }
    bound[FIELD][field] = json!({"index":matches[0],"item":item});
    validate_message(&bound)?;
    *message = bound;
    Ok(())
}

#[cfg(test)]
/// A final response has no later projection to check its insertion. Validate
/// against the original request and independently reconstructed progress source.
pub(crate) fn validate_progress_source(
    message: &Value,
    body: &Value,
    progress: Option<&Value>,
) -> Result<(), ProviderError> {
    validate_input_source(message, body, progress, "progress", MAX_PROGRESS_BYTES)
}

#[cfg(test)]
pub(crate) fn validate_failure_reminder_source(
    message: &Value,
    body: &Value,
    reminder: Option<&Value>,
) -> Result<(), ProviderError> {
    validate_input_source(
        message,
        body,
        reminder,
        "failure_reminder",
        MAX_FAILURE_BYTES,
    )
}

#[cfg(test)]
fn validate_input_source(
    message: &Value,
    body: &Value,
    selected: Option<&Value>,
    field: &str,
    limit: usize,
) -> Result<(), ProviderError> {
    validate_message(message)?;
    let carrier = message
        .get(FIELD)
        .and_then(Value::as_object)
        .ok_or_else(|| fail("protocol", "continuation_missing"))?;
    match (carrier.contains_key(field), selected) {
        (false, None) => Ok(()),
        (true, Some(selected)) => {
            validate_request(message, body)?;
            let (index, item) = injected_input(carrier, field, limit)?;
            if *item != progress_wire(selected)?
                || body["input"].as_array().and_then(|input| input.get(index)) != Some(item)
            {
                return Err(fail("protocol", "continuation_input_source"));
            }
            Ok(())
        }
        _ => Err(fail("protocol", "continuation_input_source")),
    }
}

pub(crate) fn validate_response(
    message: &Value,
    config: &ProviderConfig,
    request_sha256: &str,
) -> Result<(), ProviderError> {
    validate_config(message, config)?;
    if enabled(config) {
        let carrier = message
            .get(FIELD)
            .ok_or_else(|| fail("unsupported", "continuation_missing"))?;
        if (config.responses_dynamic_tools || config.responses_configuration_updates)
            && carrier["contract"] != current_contract(config)
        {
            return Err(fail("protocol", "continuation_metadata_contract"));
        }
        if carrier["reasoning_effort"] != json!(config.reasoning_effort) {
            return Err(fail("protocol", "continuation_configuration_source"));
        }
        if carrier["request_sha256"] != request_sha256 {
            return Err(fail("protocol", "continuation_request_mismatch"));
        }
    } else if message.get(FIELD).is_some() {
        return Err(fail("unsupported", "continuation_configuration_changed"));
    }
    Ok(())
}

// Only these optional placeholders in streamed completed items mean absence.
// Validate stored carriers and raw replay requests without this normalization.
fn normalize_streamed_item(item: &mut Value) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    match item.get("type").and_then(Value::as_str) {
        Some("reasoning") if item.get("content").is_some_and(Value::is_null) => {
            item.remove("content");
            return;
        }
        Some("message") => {}
        _ => return,
    }
    let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for part in parts.iter_mut().filter_map(Value::as_object_mut) {
        if part.get("type").and_then(Value::as_str) == Some("output_text")
            && part.get("logprobs").is_some_and(Value::is_null)
        {
            part.remove("logprobs");
        }
    }
}

// The terminal item controls replay. Some endpoints supply encryption only
// there, and a function item id may be absent from either envelope. No
// other field or mutually present identity can change.
fn same_completed_item(done: &Value, final_item: &Value) -> bool {
    if done == final_item {
        return true;
    }
    let optional_field = match done["type"].as_str() {
        Some("reasoning") if done["encrypted_content"].is_null() => "encrypted_content",
        Some("function_call") if done["id"].is_null() || final_item["id"].is_null() => "id",
        _ => return false,
    };
    let done = done.as_object().unwrap();
    let final_item = final_item.as_object().unwrap();
    let len_without =
        |item: &Map<String, Value>| item.len() - usize::from(item.contains_key(optional_field));
    len_without(done) == len_without(final_item)
        && done
            .iter()
            .all(|(name, value)| name == optional_field || final_item.get(name) == Some(value))
}

fn validate_reasoning_preview_part(
    root: &Map<String, Value>,
    part: &Map<String, Value>,
) -> Result<(), ProviderError> {
    if root
        .get("content_index")
        .and_then(Value::as_u64)
        .is_none_or(|index| index >= MAX_ITEMS as u64)
        || !part.get("text").is_some_and(Value::is_string)
    {
        return Err(fail("protocol", "continuation_content_part"));
    }
    Ok(())
}

struct ItemState {
    id: Option<String>,
    kind: String,
    added: bool,
    done: Option<Value>,
}

pub(super) struct Stream {
    carrier: Value,
    items: BTreeMap<u64, ItemState>,
    ids: HashMap<String, u64>,
    output: Option<Vec<Value>>,
}

impl Stream {
    pub(super) fn new(config: &ProviderConfig, body: &Value) -> Result<Self, ProviderError> {
        let mut carrier = json!({"contract":CONTRACT, "endpoint_sha256":endpoint_digest(config)?,
            "model":config.model,"reasoning_effort":config.reasoning_effort,"request_sha256":digest(body)?,
            "input_count":body["input"].as_array().ok_or_else(|| fail("protocol", "continuation_binding"))?.len()});
        if unencrypted_replay_authorized(config) {
            carrier[COMPAT_FIELD] = Value::Bool(true);
        }
        instructions::initialize(&mut carrier, body)?;
        if config.responses_dynamic_tools {
            dynamic_tools::initialize(&mut carrier, body)?;
        }
        if config.responses_configuration_updates {
            configuration_updates::initialize(&mut carrier, config, body)?;
        }
        Ok(Self {
            carrier,
            items: BTreeMap::new(),
            ids: HashMap::new(),
            output: None,
        })
    }

    fn observe(
        &mut self,
        index: u64,
        id: Option<&str>,
        kind: &str,
    ) -> Result<&mut ItemState, ProviderError> {
        if index >= MAX_ITEMS as u64
            || id
                .and_then(|id| self.ids.get(id))
                .is_some_and(|prior| *prior != index)
        {
            return Err(fail("protocol", "continuation_item_identity"));
        }
        let item = self.items.entry(index).or_insert_with(|| ItemState {
            id: None,
            kind: kind.into(),
            added: false,
            done: None,
        });
        if item.kind != kind || item.id.as_deref().zip(id).is_some_and(|(a, b)| a != b) {
            return Err(fail("protocol", "continuation_item_identity"));
        }
        if let Some(id) = id
            && item.id.is_none()
        {
            self.ids.insert(id.to_owned(), index);
            item.id = Some(id.to_owned());
        }
        Ok(item)
    }

    pub(super) fn item(
        &mut self,
        root: &Map<String, Value>,
        done: bool,
    ) -> Result<(), ProviderError> {
        let value = root
            .get("item")
            .ok_or_else(|| fail("protocol", "missing_output_item"))?;
        let item = object(value)?;
        let kind = supported_output_kind(item, true)?;
        let id = output_item_id(item, kind)?;
        let index = root
            .get("output_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| fail("protocol", "continuation_item_identity"))?;
        let state = self.observe(index, id, kind)?;
        if done {
            let mut item = value.clone();
            normalize_streamed_item(&mut item);
            validate_item_shape(&item, false)?;
            if state.done.is_some() {
                return Err(fail("protocol", "duplicate_output_item").retry_once());
            }
            state.done = Some(item);
        } else {
            if state.added || state.done.is_some() {
                return Err(fail("protocol", "duplicate_output_item").retry_once());
            }
            state.added = true;
        }
        Ok(())
    }

    pub(super) fn reasoning_event(
        &mut self,
        kind: &str,
        root: &Map<String, Value>,
    ) -> Result<(), ProviderError> {
        match kind {
            "response.reasoning_part.added" | "response.reasoning_part.done" => {
                let part = root
                    .get("part")
                    .and_then(Value::as_object)
                    .filter(|part| {
                        part.get("type").and_then(Value::as_str) == Some("reasoning_text")
                    })
                    .ok_or_else(|| fail("unsupported", "continuation_content_part"))?;
                validate_reasoning_preview_part(root, part)?;
            }
            "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done" => {}
            _ => return Err(fail("unsupported", "response_continuation_not_supported")),
        }
        self.observe_preview(root, "reasoning")
    }

    pub(super) fn content_event(
        &mut self,
        kind: &str,
        root: &Map<String, Value>,
    ) -> Result<(), ProviderError> {
        let item_kind = match kind {
            "response.output_text.delta" | "response.output_text.done" => "message",
            "response.content_part.added" | "response.content_part.done" => {
                let part = root
                    .get("part")
                    .and_then(Value::as_object)
                    .ok_or_else(|| fail("unsupported", "continuation_content_part"))?;
                match part.get("type").and_then(Value::as_str) {
                    Some("output_text") => "message",
                    Some("reasoning_text") => {
                        validate_reasoning_preview_part(root, part)?;
                        "reasoning"
                    }
                    // A refusal part is a terminal semantic outcome. The
                    // collector marks it and fails the completion; the stream
                    // validator must not reject the real event before that.
                    Some("refusal") => return Ok(()),
                    _ => return Err(fail("unsupported", "continuation_content_part")),
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                "function_call"
            }
            // Refusal is a terminal semantic outcome handled by the collector,
            // not an unsupported continuation content event.
            kind if kind.starts_with("response.refusal") => return Ok(()),
            kind if kind.starts_with("response.content_part")
                || kind.starts_with("response.output_text")
                || kind.starts_with("response.function_call_arguments") =>
            {
                return Err(fail("unsupported", "continuation_content_event"));
            }
            _ => return Ok(()),
        };
        self.observe_preview(root, item_kind)
    }

    // The complete item, never a streamed preview, is replay authority.
    fn observe_preview(
        &mut self,
        root: &Map<String, Value>,
        item_kind: &str,
    ) -> Result<(), ProviderError> {
        let id = identity(root, "item_id")?;
        let index = root
            .get("output_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| fail("protocol", "continuation_item_identity"))?;
        let state = self.observe(index, Some(id), item_kind)?;
        if state.done.is_some() {
            return Err(fail("protocol", "continuation_event_after_done"));
        }
        Ok(())
    }

    pub(super) fn completed(&mut self, response: &Map<String, Value>) -> Result<(), ProviderError> {
        let output = response
            .get("output")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("incomplete", "continuation_output_missing"))?;
        // Bound the incoming output before discarding optional placeholders.
        validate_output_limit(output)?;
        let mut output = output.clone();
        output.iter_mut().for_each(normalize_streamed_item);
        project_output(&output, carrier_accepts_unencrypted_output(&self.carrier))?;
        for (index, item) in output.iter().enumerate() {
            if let Some(id) = item["id"].as_str()
                && self.ids.get(id).is_some_and(|prior| *prior != index as u64)
            {
                return Err(fail("protocol", "continuation_output_mismatch"));
            }
        }
        for (index, state) in &self.items {
            let final_item = output
                .get(*index as usize)
                .ok_or_else(|| fail("incomplete", "continuation_output_missing"))?;
            if final_item["type"] != state.kind
                || state
                    .id
                    .as_deref()
                    .zip(final_item["id"].as_str())
                    .is_some_and(|(a, b)| a != b)
                || state
                    .done
                    .as_ref()
                    .is_some_and(|done| !same_completed_item(done, final_item))
            {
                return Err(fail("protocol", "continuation_output_mismatch"));
            }
        }
        self.output = Some(output);
        Ok(())
    }

    pub(super) fn attach(&self, message: &mut Value) -> Result<(), ProviderError> {
        let output = self
            .output
            .as_ref()
            .ok_or_else(|| fail("incomplete", "continuation_output_missing"))?;
        if normalized(output, carrier_accepts_unencrypted_output(&self.carrier))? != *message {
            return Err(fail("protocol", "continuation_message_mismatch"));
        }
        let mut carrier = self.carrier.clone();
        carrier["output"] = json!(output);
        message[FIELD] = carrier;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/providers/responses_continuation.rs"]
mod tests;
