use super::INVALID;
use pa_plugin_protocol::provider::v2::{Block, InferenceRequest};
use serde_json::{Value, json};

// Consecutive tool replies belong to a single user turn, before any new user text.
pub(super) fn payload(plan: &str, request: &InferenceRequest) -> Result<Value, &'static str> {
    let mut system = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for message in &request.messages {
        let mut parts: Vec<Value> = Vec::new();
        for block in &message.blocks {
            let part = match (message.role.as_str(), block) {
                ("system" | "developer", Block::Text { text }) if messages.is_empty() => {
                    system.push(text.as_str());
                    continue;
                }
                (_, Block::Text { text }) if text.is_empty() => continue,
                ("system" | "developer" | "user" | "assistant", Block::Text { text }) => {
                    json!({"type":"text","text":text})
                }
                (
                    "user" | "tool",
                    Block::Image {
                        media_type,
                        data_base64,
                    },
                ) => json!({"type":"image","source":{
                    "type":"base64","media_type":media_type,"data":data_base64}}),
                ("assistant", Block::Reasoning { text }) => {
                    json!({"type":"thinking","thinking":text})
                }
                ("assistant", Block::Continuation { data })
                    if data["type"] == "thinking" && data["thinking"] == "" =>
                {
                    json!({"type":"thinking","thinking":"","signature":data["signature"].as_str().ok_or(INVALID)?})
                }
                ("assistant", Block::Continuation { data }) if data["type"] == "thinking" => {
                    let prev = parts
                        .last_mut()
                        .filter(|p| p["type"] == "thinking")
                        .ok_or(INVALID)?;
                    if let Some(signature) = data["signature"].as_str() {
                        prev["signature"] = signature.into();
                    }
                    continue;
                }
                ("assistant", Block::Continuation { data })
                    if data["type"] == "redacted_thinking" =>
                {
                    json!({"type":"redacted_thinking","data":data["data"].as_str().ok_or(INVALID)?})
                }
                (
                    "assistant",
                    Block::ToolCall {
                        id,
                        name,
                        arguments,
                    },
                ) => {
                    // Old streams could commit broken JSON. Preserve the raw
                    // input and its paired result in the wire history only.
                    let input = serde_json::from_str::<Value>(arguments)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({"_pa_invalid_arguments":arguments}));
                    json!({"type":"tool_use","id":id,"name":name,"input":input})
                }
                ("tool", Block::ToolResult { id, content }) => {
                    json!({"type":"tool_result","tool_use_id":id,"content":content})
                }
                _ => return Err(INVALID),
            };
            if message.role == "tool" && part["type"] == "image" {
                let result = parts
                    .last_mut()
                    .filter(|p| p["type"] == "tool_result")
                    .ok_or(INVALID)?;
                let content = &mut result["content"];
                if content.is_string() {
                    *content = json!([{"type":"text","text":content.take()}]);
                }
                content.as_array_mut().ok_or(INVALID)?.push(part);
            } else {
                parts.push(part);
            }
        }
        if parts.is_empty() {
            continue;
        }
        let role = if message.role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        if messages.is_empty() && role == "assistant" {
            messages.push(json!({"role":"user","content":[{"type":"text","text":"(empty)"}]}));
        }
        if let Some(previous) = messages.last_mut().filter(|m| m["role"] == role) {
            previous["content"]
                .as_array_mut()
                .ok_or(INVALID)?
                .extend(parts);
        } else {
            messages.push(json!({"role":role,"content":parts}));
        }
    }
    let mut body = json!({"model":request.model,"messages":messages,"stream":true,
        "max_tokens":request.max_output_tokens});
    if !system.is_empty() {
        body["system"] = system.join("\n\n").into();
    }
    if !request.tools.is_empty() {
        body["tools"]=request.tools.iter().map(|t|json!({
            "name":t.name,"description":t.description.as_deref().unwrap_or_default(),"input_schema":t.parameters
        })).collect();
    }
    if let Some(effort) = request.reasoning_effort.as_deref() {
        if effort == "none" {
            body["thinking"] = json!({"type":"disabled"});
        } else {
            let mode = match plan {
                "qianwen-token-plan" | "kimi-code" | "glm-coding-plan" => "enabled",
                _ => "adaptive",
            };
            body["thinking"] = json!({"type":mode});
            body["output_config"] = json!({"effort":effort});
        }
    }
    Ok(body)
}
