//! Explicit effort changes at fresh user boundaries without rewriting the root.
use super::*;

pub(super) const CONTRACT: &str = "open_ai_responses/reasoning-v6";
pub(super) const DYNAMIC_CONTRACT: &str = "open_ai_responses/reasoning-v7";

pub(super) fn has_anchor(contract: Option<&str>) -> bool {
    matches!(contract, Some(CONTRACT | DYNAMIC_CONTRACT))
}

fn effort(value: &Value) -> Result<&str, ProviderError> {
    value
        .as_str()
        .filter(|value| valid_effort(value))
        .ok_or_else(|| fail("protocol", "continuation_configuration_effort"))
}

pub(super) fn item_effort(item: &Value) -> Result<&str, ProviderError> {
    let item = object(item)?;
    keys(item, &["type", "reasoning"])?;
    if item.get("type").and_then(Value::as_str) != Some("configuration_update") {
        return Err(fail("protocol", "continuation_configuration_item"));
    }
    let reasoning = object(
        item.get("reasoning")
            .ok_or_else(|| fail("protocol", "continuation_configuration_item"))?,
    )?;
    keys(reasoning, &["effort"])?;
    effort(
        reasoning
            .get("effort")
            .ok_or_else(|| fail("protocol", "continuation_configuration_effort"))?,
    )
}

fn root_effort(body: &Value) -> Result<&str, ProviderError> {
    let reasoning = object(&body["reasoning"])?;
    keys(reasoning, &["effort"])?;
    effort(
        reasoning
            .get("effort")
            .ok_or_else(|| fail("protocol", "continuation_configuration_effort"))?,
    )
}

fn input(body: &Value) -> Result<&[Value], ProviderError> {
    body["input"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| fail("protocol", "continuation_binding"))
}

fn boundary(input: &[Value]) -> usize {
    input
        .iter()
        .rposition(|item| {
            (item["type"] == "message" && item["role"] == "assistant")
                || matches!(item["type"].as_str(), Some("reasoning" | "function_call"))
        })
        .map_or(0, |index| index + 1)
}

fn before_user(input: &[Value], index: usize) -> bool {
    input
        .get(index + 1)
        .is_some_and(|item| item["type"] == "message" && item["role"] == "user")
}

fn effective(body: &Value) -> Result<&str, ProviderError> {
    input(body)?
        .iter()
        .rev()
        .find(|item| item["type"] == "configuration_update")
        .map_or_else(|| root_effort(body), item_effort)
}

fn selection(body: &Value) -> Result<Option<Value>, ProviderError> {
    let input = input(body)?;
    let mut found = None;
    for (index, item) in input.iter().enumerate().skip(boundary(input)) {
        if item["type"] == "configuration_update" {
            if found.is_some() || !before_user(input, index) {
                return Err(fail("protocol", "continuation_configuration_position"));
            }
            item_effort(item)?;
            found = Some(json!({"index":index,"item":item}));
        }
    }
    Ok(found)
}

pub(super) fn insertion(carrier: &Map<String, Value>) -> Result<(usize, &Value), ProviderError> {
    let selected = object(
        carrier
            .get("configuration_update")
            .ok_or_else(|| fail("protocol", "continuation_configuration_missing"))?,
    )?;
    keys(selected, &["index", "item"])?;
    let index = selected
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| fail("protocol", "continuation_configuration_position"))?;
    let after = (index as u64)
        .checked_add(1)
        .ok_or_else(|| fail("protocol", "continuation_configuration_position"))?;
    if carrier["input_count"]
        .as_u64()
        .is_none_or(|count| after >= count)
    {
        return Err(fail("protocol", "continuation_configuration_position"));
    }
    let item = selected
        .get("item")
        .ok_or_else(|| fail("protocol", "continuation_configuration_missing"))?;
    if item_effort(item)? != effort(&carrier["reasoning_effort"])? {
        return Err(fail("protocol", "continuation_configuration_effort"));
    }
    Ok((index, item))
}

pub(super) fn validate_carrier(carrier: &Map<String, Value>) -> Result<(), ProviderError> {
    effort(
        carrier
            .get("request_reasoning_effort")
            .ok_or_else(|| fail("protocol", "continuation_configuration_missing"))?,
    )?;
    if carrier.contains_key("configuration_update") {
        insertion(carrier)?;
    }
    Ok(())
}

pub(super) fn base_config(
    messages: &[Value],
    config: &ProviderConfig,
) -> Result<ProviderConfig, ProviderError> {
    let mut original = config.clone();
    if config.responses_configuration_updates {
        if !enabled(config) {
            return Err(fail(
                "unsupported",
                "responses_configuration_updates_requires_effort",
            ));
        }
        for message in messages {
            if message["role"] == "assistant" && has_anchor(message[FIELD]["contract"].as_str()) {
                validate_config(message, config)?;
                original.reasoning_effort =
                    Some(effort(&message[FIELD]["request_reasoning_effort"])?.to_owned());
                break;
            }
        }
    }
    Ok(original)
}

pub(super) fn validate_body(config: &ProviderConfig, body: &Value) -> Result<(), ProviderError> {
    root_effort(body)?;
    let items = input(body)?;
    for (index, item) in items.iter().enumerate() {
        if item["type"] == "configuration_update" {
            item_effort(item)?;
            if !before_user(items, index) {
                return Err(fail("protocol", "continuation_configuration_position"));
            }
        }
    }
    selection(body)?;
    if Some(effective(body)?) != config.reasoning_effort.as_deref() {
        return Err(fail("protocol", "continuation_configuration_source"));
    }
    Ok(())
}

pub(super) fn append(config: &ProviderConfig, body: &mut Value) -> Result<(), ProviderError> {
    let selected = config
        .reasoning_effort
        .as_deref()
        .filter(|value| valid_effort(value))
        .ok_or_else(|| {
            fail(
                "unsupported",
                "responses_configuration_updates_requires_effort",
            )
        })?;
    if effective(body)? != selected {
        let current = input(body)?;
        let index = current
            .iter()
            .enumerate()
            .skip(boundary(current))
            .find(|(_, item)| item["type"] == "message" && item["role"] == "user")
            .map(|(index, _)| index)
            .ok_or_else(|| {
                fail(
                    "unsupported",
                    "continuation_configuration_requires_user_boundary",
                )
            })?;
        body["input"].as_array_mut().unwrap().insert(
            index,
            json!({"type":"configuration_update","reasoning":{"effort":selected}}),
        );
    }
    validate_body(config, body)
}

pub(super) fn initialize(
    carrier: &mut Value,
    config: &ProviderConfig,
    body: &Value,
) -> Result<(), ProviderError> {
    validate_body(config, body)?;
    carrier["contract"] = json!(if config.responses_dynamic_tools {
        DYNAMIC_CONTRACT
    } else {
        CONTRACT
    });
    carrier["request_reasoning_effort"] = json!(root_effort(body)?);
    if let Some(selected) = selection(body)? {
        carrier["configuration_update"] = selected;
    }
    Ok(())
}

pub(super) fn validate_prefix(message: &Value, body: &Value) -> Result<(), ProviderError> {
    let carrier = &message[FIELD];
    if carrier["request_reasoning_effort"] != root_effort(body)?
        || carrier["reasoning_effort"] != effective(body)?
        || carrier.get("configuration_update") != selection(body)?.as_ref()
    {
        return Err(fail("protocol", "continuation_configuration_source"));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn validate_source(
    message: &Value,
    config: &ProviderConfig,
    body: &Value,
) -> Result<(), ProviderError> {
    validate_message(message)?;
    if !has_anchor(message[FIELD]["contract"].as_str()) {
        if input(body)?
            .iter()
            .any(|item| item["type"] == "configuration_update")
        {
            return Err(fail("protocol", "continuation_configuration_source"));
        }
        return Ok(());
    }
    validate_request(message, body)?;
    validate_prefix(message, body)?;
    validate_body(config, body)
}
