//! Explicit, append-only function definitions. Prior definitions never grant
//! execution authority; the current registry and tool_choice remain decisive.
use super::*;

pub(super) const CONTRACT: &str = "open_ai_responses/reasoning-v5";
pub(super) fn has_anchor(contract: Option<&str>) -> bool {
    matches!(
        contract,
        Some(CONTRACT | configuration_updates::DYNAMIC_CONTRACT)
    )
}
const MAX_TOOL_BYTES: usize = 4 * 1024 * 1024;

fn bounded_tools(value: &Value) -> Result<&[Value], ProviderError> {
    let tools = value
        .as_array()
        .filter(|tools| tools.len() <= MAX_TOOL_CALLS)
        .ok_or_else(|| fail("protocol", "continuation_tools_limit"))?;
    if serde_json::to_vec(tools)
        .map_err(|_| fail("protocol", "continuation_encoding"))?
        .len()
        > MAX_TOOL_BYTES
    {
        return Err(fail("protocol", "continuation_tools_limit"));
    }
    validate_flat_tools(tools)?;
    Ok(tools)
}

pub(super) fn item_tools(item: &Value) -> Result<&[Value], ProviderError> {
    let item = object(item)?;
    keys(item, &["type", "role", "tools"])?;
    if item.get("type").and_then(Value::as_str) != Some("additional_tools")
        || item.get("role").and_then(Value::as_str) != Some("developer")
    {
        return Err(fail("protocol", "continuation_tools_item"));
    }
    let tools = bounded_tools(
        item.get("tools")
            .ok_or_else(|| fail("protocol", "continuation_tools_missing"))?,
    )?;
    if tools.is_empty() {
        return Err(fail("protocol", "continuation_tools_item"));
    }
    Ok(tools)
}

pub(super) fn insertion(carrier: &Map<String, Value>) -> Result<(usize, &Value), ProviderError> {
    let selected = object(
        carrier
            .get("additional_tools")
            .ok_or_else(|| fail("protocol", "continuation_tools_missing"))?,
    )?;
    keys(selected, &["index", "item"])?;
    let index = selected
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| fail("protocol", "continuation_tools_position"))?;
    let tail = if carrier.contains_key("instruction_update") {
        2
    } else {
        1
    };
    if (index as u64).checked_add(tail) != carrier["input_count"].as_u64() {
        return Err(fail("protocol", "continuation_tools_position"));
    }
    let item = selected
        .get("item")
        .ok_or_else(|| fail("protocol", "continuation_tools_missing"))?;
    item_tools(item)?;
    Ok((index, item))
}

fn choice_names(choice: &Value) -> Result<Option<Vec<&str>>, ProviderError> {
    match choice.as_str() {
        Some("auto") => return Ok(None),
        Some("none") => return Ok(Some(Vec::new())),
        _ => {}
    }
    let choice = object(choice)?;
    keys(choice, &["type", "mode", "tools"])?;
    if choice.get("type").and_then(Value::as_str) != Some("allowed_tools")
        || choice.get("mode").and_then(Value::as_str) != Some("auto")
    {
        return Err(fail("protocol", "continuation_tool_choice"));
    }
    let tools = choice
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty() && tools.len() <= MAX_TOOL_CALLS)
        .ok_or_else(|| fail("protocol", "continuation_tool_choice"))?;
    let mut names = Vec::new();
    let mut unique = HashSet::new();
    for tool in tools {
        let tool = object(tool)?;
        keys(tool, &["type", "name"])?;
        let name = identity(tool, "name")?;
        if tool.get("type").and_then(Value::as_str) != Some("function")
            || !function_name(name)
            || !unique.insert(name)
        {
            return Err(fail("protocol", "continuation_tool_choice"));
        }
        names.push(name);
    }
    Ok(Some(names))
}

pub(super) fn validate_carrier(carrier: &Map<String, Value>) -> Result<(), ProviderError> {
    bounded_tools(
        carrier
            .get("request_tools")
            .ok_or_else(|| fail("protocol", "continuation_tools_missing"))?,
    )?;
    choice_names(
        carrier
            .get("request_tool_choice")
            .ok_or_else(|| fail("protocol", "continuation_tool_choice"))?,
    )?;
    if carrier.contains_key("additional_tools") {
        insertion(carrier)?;
    }
    Ok(())
}

pub(super) fn base(
    messages: &[Value],
    config: &ProviderConfig,
    current: &[Value],
) -> Result<Vec<Value>, ProviderError> {
    if config.responses_dynamic_tools {
        if !enabled(config) {
            return Err(fail(
                "unsupported",
                "responses_dynamic_tools_requires_effort",
            ));
        }
        for message in messages {
            if message["role"] == "assistant" && has_anchor(message[FIELD]["contract"].as_str()) {
                validate_config(message, config)?;
                return Ok(message[FIELD]["request_tools"].as_array().unwrap().clone());
            }
        }
    }
    Ok(current.to_vec())
}

fn root_tools(body: &Value) -> Result<&[Value], ProviderError> {
    body.get("tools").map_or(Ok(&[][..]), bounded_tools)
}

fn known(body: &Value) -> Result<BTreeMap<String, Value>, ProviderError> {
    let mut known = BTreeMap::new();
    let mut insert = |tools: &[Value]| -> Result<(), ProviderError> {
        for tool in tools {
            let name = tool["name"].as_str().unwrap().to_owned();
            if known.insert(name, tool.clone()).is_some() || known.len() > MAX_TOOL_CALLS {
                return Err(fail("protocol", "continuation_tools_duplicate_or_limit"));
            }
        }
        Ok(())
    };
    insert(root_tools(body)?)?;
    for item in body["input"]
        .as_array()
        .ok_or_else(|| fail("protocol", "continuation_binding"))?
    {
        if item["type"] == "additional_tools" {
            insert(item_tools(item)?)?;
        }
    }
    if serde_json::to_vec(&known)
        .map_err(|_| fail("protocol", "continuation_encoding"))?
        .len()
        > MAX_TOOL_BYTES
    {
        return Err(fail("protocol", "continuation_tools_limit"));
    }
    Ok(known)
}

fn available(
    body: &Value,
    expected_parallel_tool_calls: bool,
) -> Result<BTreeMap<String, Value>, ProviderError> {
    let mut tools = known(body)?;
    if body["parallel_tool_calls"] != Value::Bool(expected_parallel_tool_calls) {
        return Err(fail("protocol", "continuation_tool_choice"));
    }
    if let Some(names) = choice_names(&body["tool_choice"])? {
        if names.iter().any(|name| !tools.contains_key(*name)) {
            return Err(fail("protocol", "continuation_tool_choice"));
        }
        tools.retain(|name, _| names.contains(&name.as_str()));
    } else if tools.is_empty() {
        return Err(fail("protocol", "continuation_tool_choice"));
    }
    Ok(tools)
}

pub(super) fn validate_body(
    body: &Value,
    expected_parallel_tool_calls: bool,
) -> Result<(), ProviderError> {
    available(body, expected_parallel_tool_calls).map(|_| ())
}

pub(super) fn append(
    body: &mut Value,
    current: &[Value],
    parallel_tool_calls: bool,
) -> Result<(), ProviderError> {
    let mut known = known(body)?;
    let mut additions = Vec::new();
    for tool in current {
        let name = tool["name"].as_str().unwrap();
        if let Some(original) = known.get(name) {
            if original != tool {
                return Err(fail("unsupported", "continuation_tool_definition_changed"));
            }
        } else {
            known.insert(name.to_owned(), tool.clone());
            additions.push(tool.clone());
        }
    }
    if !additions.is_empty() {
        let item = json!({"type":"additional_tools","role":"developer","tools":additions});
        item_tools(&item)?;
        let input = body["input"].as_array_mut().unwrap();
        // Instructions remain the last controlled update at this boundary.
        let before_instructions = input
            .last()
            .is_some_and(|item| item["type"] == "message" && item["role"] == "developer");
        let index = input.len() - usize::from(before_instructions);
        input.insert(index, item);
    }
    body["tool_choice"] = if current.is_empty() {
        json!("none")
    } else if current.len() == known.len() {
        json!("auto")
    } else {
        json!({"type":"allowed_tools","mode":"auto","tools":current.iter().map(|tool| json!({"type":"function","name":tool["name"]})).collect::<Vec<_>>()})
    };
    body["parallel_tool_calls"] = json!(parallel_tool_calls);
    validate_body(body, parallel_tool_calls)
}

fn selection(body: &Value) -> Result<Option<Value>, ProviderError> {
    let input = body["input"]
        .as_array()
        .ok_or_else(|| fail("protocol", "continuation_binding"))?;
    let Some(last) = input.last() else {
        return Ok(None);
    };
    let index = if last["type"] == "additional_tools" {
        Some(input.len() - 1)
    } else if last["type"] == "message"
        && last["role"] == "developer"
        && input.len() > 1
        && input[input.len() - 2]["type"] == "additional_tools"
    {
        Some(input.len() - 2)
    } else {
        None
    };
    index
        .map(|index| {
            item_tools(&input[index])?;
            Ok(json!({"index":index,"item":input[index]}))
        })
        .transpose()
}

pub(super) fn initialize(carrier: &mut Value, body: &Value) -> Result<(), ProviderError> {
    validate_body(body, false)?;
    carrier["contract"] = json!(CONTRACT);
    carrier["request_tools"] = json!(root_tools(body)?);
    carrier["request_tool_choice"] = body["tool_choice"].clone();
    if let Some(selected) = selection(body)? {
        carrier["additional_tools"] = selected;
    }
    Ok(())
}

pub(super) fn prepare_prefix(
    carrier: &Value,
    body: &mut Value,
    parallel_tool_calls: bool,
) -> Result<(), ProviderError> {
    if carrier["request_tools"] != json!(root_tools(body)?) {
        return Err(fail("unsupported", "continuation_prefix_changed"));
    }
    body["tool_choice"] = carrier["request_tool_choice"].clone();
    body["parallel_tool_calls"] = json!(parallel_tool_calls);
    Ok(())
}

#[cfg(test)]
pub(super) fn validate_source(
    message: &Value,
    body: &Value,
    current: &[Value],
) -> Result<(), ProviderError> {
    validate_message(message)?;
    if !has_anchor(message[FIELD]["contract"].as_str()) {
        if body["input"]
            .as_array()
            .is_some_and(|input| input.iter().any(|item| item["type"] == "additional_tools"))
        {
            return Err(fail("protocol", "continuation_tools_source"));
        }
        return Ok(());
    }
    validate_request(message, body)?;
    let carrier = &message[FIELD];
    let selected = current
        .iter()
        .map(|tool| (tool["name"].as_str().unwrap().to_owned(), tool.clone()))
        .collect::<BTreeMap<_, _>>();
    if carrier["request_tools"] != json!(root_tools(body)?)
        || carrier["request_tool_choice"] != body["tool_choice"]
        || carrier.get("additional_tools") != selection(body)?.as_ref()
        || available(body, false)? != selected
    {
        return Err(fail("protocol", "continuation_tools_source"));
    }
    Ok(())
}
