//! Explicit image projection shared by the three image-capable adapters.
use base64::Engine;
use serde_json::{Map, Value, json};

use super::chat::{Profile, ProviderConfig, ProviderError, fail};
use crate::images::{
    InlineImage, MAX_IMAGE_BYTES, MAX_IMAGES, MAX_TOTAL_IMAGE_BYTES, MESSAGE_FIELD,
};

#[derive(Default)]
pub(super) struct ImageBudget {
    count: usize,
    bytes: usize,
}

impl ImageBudget {
    fn add(&mut self, bytes: usize) -> Result<(), ProviderError> {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.count > MAX_IMAGES || self.bytes > MAX_TOTAL_IMAGE_BYTES {
            return Err(fail("unsupported", "image_input_total_limit"));
        }
        Ok(())
    }
}

fn enabled(config: &ProviderConfig) -> Result<(), ProviderError> {
    if !config.vision_enabled || config.profile == Profile::DeepSeek {
        return Err(fail("unsupported", "image_input_not_enabled"));
    }
    Ok(())
}

pub(super) fn project(
    config: &ProviderConfig,
    message: &Map<String, Value>,
    budget: &mut ImageBudget,
) -> Result<Vec<InlineImage>, ProviderError> {
    let Some(value) = message.get(MESSAGE_FIELD) else {
        return Ok(Vec::new());
    };
    enabled(config)?;
    let role = message.get("role").and_then(Value::as_str);
    if !matches!(role, Some("user" | "tool"))
        || !message.get("content").is_some_and(Value::is_string)
    {
        return Err(fail("unsupported", "image_input_message_role"));
    }
    let array = value
        .as_array()
        .filter(|rows| !rows.is_empty() && rows.len() <= MAX_IMAGES)
        .ok_or_else(|| fail("unsupported", "image_input_count"))?;
    let mut result = Vec::new();
    for value in array {
        if value["data_base64"]
            .as_str()
            .is_none_or(|text| text.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4)
        {
            return Err(fail("unsupported", "image_input_bytes"));
        }
        let image: InlineImage = serde_json::from_value(value.clone())
            .map_err(|_| fail("unsupported", "image_input_fields"))?;
        image.validate().map_err(|code| fail("unsupported", code))?;
        budget.add(image.asset.bytes as usize)?;
        result.push(image);
    }
    Ok(result)
}

pub(super) fn chat_block(image: &InlineImage) -> Value {
    json!({"type":"image_url","image_url":{"url":image.data_url()}})
}
pub(super) fn responses_block(image: &InlineImage) -> Value {
    json!({"type":"input_image","image_url":image.data_url(),"detail":"auto"})
}
pub(super) fn anthropic_block(image: &InlineImage) -> Value {
    json!({"type":"image","source":{"type":"base64","media_type":image.media_type,"data":image.data_base64}})
}

pub(super) enum WireImage {
    Chat,
    Responses,
    Anthropic,
}

fn fields(value: &Value, expected: &[&str]) -> Result<(), ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| fail("unsupported", "image_input_fields"))?;
    if object.len() != expected.len() || expected.iter().any(|key| !object.contains_key(*key)) {
        return Err(fail("unsupported", "image_input_fields"));
    }
    Ok(())
}

pub(super) fn validate_wire(
    config: &ProviderConfig,
    block: &Value,
    kind: WireImage,
    budget: &mut ImageBudget,
) -> Result<(), ProviderError> {
    enabled(config)?;
    let (media_type, data) = match kind {
        WireImage::Chat | WireImage::Responses => {
            let url = if matches!(kind, WireImage::Chat) {
                fields(block, &["type", "image_url"])?;
                fields(&block["image_url"], &["url"])?;
                if block["type"] != "image_url" || config.profile != Profile::OpenAi {
                    return Err(fail("unsupported", "image_input_fields"));
                }
                block["image_url"]["url"].as_str()
            } else {
                fields(block, &["type", "image_url", "detail"])?;
                if block["type"] != "input_image"
                    || block["detail"] != "auto"
                    || config.profile != Profile::OpenAiResponses
                {
                    return Err(fail("unsupported", "image_input_fields"));
                }
                block["image_url"].as_str()
            }
            .ok_or_else(|| fail("unsupported", "image_input_data_url"))?;
            if let Some(data) = url.strip_prefix("data:image/png;base64,") {
                ("image/png", data)
            } else if let Some(data) = url.strip_prefix("data:image/jpeg;base64,") {
                ("image/jpeg", data)
            } else {
                return Err(fail("unsupported", "image_input_data_url"));
            }
        }
        WireImage::Anthropic => {
            fields(block, &["type", "source"])?;
            fields(&block["source"], &["type", "media_type", "data"])?;
            if block["type"] != "image"
                || block["source"]["type"] != "base64"
                || config.profile != Profile::AnthropicMessages
            {
                return Err(fail("unsupported", "image_input_fields"));
            }
            (
                block["source"]["media_type"]
                    .as_str()
                    .ok_or_else(|| fail("unsupported", "image_input_fields"))?,
                block["source"]["data"]
                    .as_str()
                    .ok_or_else(|| fail("unsupported", "image_input_fields"))?,
            )
        }
    };
    if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(fail("unsupported", "image_input_bytes"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| fail("unsupported", "image_input_base64"))?;
    let info = crate::images::inspect(&bytes).map_err(|code| fail("unsupported", code))?;
    if info.media_type != media_type {
        return Err(fail("unsupported", "image_input_media_type"));
    }
    budget.add(bytes.len())
}

#[cfg(test)]
mod tool_image_projection_tests {
    use super::super::chat::{Profile, ProviderConfig, build_request};
    use crate::images::{InlineImage, MESSAGE_FIELD, inspect, reference};
    use base64::Engine as _;
    use serde_json::json;

    fn sample_inline_image() -> InlineImage {
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[0, 128, 255, 255]).unwrap();
        }
        let info = inspect(&bytes).unwrap();
        InlineImage {
            asset: reference(&bytes),
            media_type: info.media_type.to_owned(),
            width: info.width,
            height: info.height,
            data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        }
    }

    fn base_messages() -> Vec<serde_json::Value> {
        let img = sample_inline_image();
        vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "take a screenshot"}),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "mcp__browser__screenshot", "arguments": "{}"}
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "call_1",
                "content": "{\"status\":\"completed\",\"result\":{\"content\":\"[image attached #1]\"}}",
                MESSAGE_FIELD: [img],
            }),
        ]
    }

    #[test]
    fn tool_images_project_across_anthropic_responses_and_chat_and_respect_vision_gate() {
        let msgs = base_messages();

        // 1. Anthropic Messages puts image directly inside tool_result.content and passes validate_body.
        let anthropic_cfg = ProviderConfig {
            profile: Profile::AnthropicMessages,
            vision_enabled: true,
            ..ProviderConfig::default()
        };
        let anthropic_body = build_request(&anthropic_cfg, &msgs, &[]).unwrap();
        crate::providers::anthropic::validate_body(&anthropic_cfg, &anthropic_body).unwrap();
        let last_user = anthropic_body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let tool_result = &last_user["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        assert_eq!(tool_result["content"][0]["type"], "text");
        assert_eq!(tool_result["content"][1]["type"], "image");
        assert_eq!(
            tool_result["content"][1]["source"]["media_type"],
            "image/png"
        );

        // Empty tool text + image omits empty text block and still validates cleanly on Anthropic.
        let mut empty_text_msgs = msgs.clone();
        empty_text_msgs[3]["content"] = json!("");
        let empty_body = build_request(&anthropic_cfg, &empty_text_msgs, &[]).unwrap();
        crate::providers::anthropic::validate_body(&anthropic_cfg, &empty_body).unwrap();
        let empty_tool_result =
            &empty_body["messages"].as_array().unwrap().last().unwrap()["content"][0];
        assert_eq!(empty_tool_result["content"].as_array().unwrap().len(), 1);
        assert_eq!(empty_tool_result["content"][0]["type"], "image");

        // 2. OpenAI Responses puts input_image directly inside function_call_output.output and passes validate_body.
        let resp_cfg = ProviderConfig {
            profile: Profile::OpenAiResponses,
            vision_enabled: true,
            ..ProviderConfig::default()
        };
        let resp_body = build_request(&resp_cfg, &msgs, &[]).unwrap();
        crate::providers::responses::validate_body(&resp_cfg, &resp_body).unwrap();
        let fn_out = resp_body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(fn_out["output"][0]["type"], "input_text");
        assert_eq!(fn_out["output"][1]["type"], "input_image");

        // 3. OpenAI Chat Completions keeps tool.content as string and emits one follow-up user carrier
        // only after the entire contiguous tool batch completes (even when followed by another user turn).
        let mut chat_cfg = ProviderConfig {
            profile: Profile::OpenAi,
            vision_enabled: true,
            ..ProviderConfig::default()
        };
        let chat_body = build_request(&chat_cfg, &msgs, &[]).unwrap();
        let wire_msgs = chat_body["messages"].as_array().unwrap();
        let tool_msg = wire_msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(tool_msg["content"].is_string());
        let carrier = wire_msgs.last().unwrap();
        assert_eq!(carrier["role"], "user");
        assert_eq!(carrier["content"][1]["type"], "image_url");

        let img = sample_inline_image();
        let batch_msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "take two screenshots"}),
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "mcp__b__shot", "arguments": "{}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "mcp__b__shot", "arguments": "{}"}}
                ]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "call_a",
                "content": "{\"status\":\"completed\"}",
                MESSAGE_FIELD: [img.clone()]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "call_b",
                "content": "{\"status\":\"completed\"}",
                MESSAGE_FIELD: [img]
            }),
            json!({"role": "user", "content": "now compare them"}),
        ];
        let batch_body = build_request(&chat_cfg, &batch_msgs, &[]).unwrap();
        let batch_wire = batch_body["messages"].as_array().unwrap();
        assert_eq!(batch_wire[3]["role"], "tool");
        assert_eq!(batch_wire[4]["role"], "tool");
        assert_eq!(batch_wire[5]["role"], "user");
        assert_eq!(batch_wire[5]["content"].as_array().unwrap().len(), 3); // 1 intro text + 2 images
        assert_eq!(batch_wire[6]["role"], "user");
        assert_eq!(batch_wire[6]["content"], "now compare them");

        // 4. Non-vision config rejects inline tool images cleanly.
        chat_cfg.vision_enabled = false;
        assert!(build_request(&chat_cfg, &msgs, &[]).is_err());
    }
}

#[cfg(test)]
#[path = "../../tests/unit/providers/images.rs"]
mod tests;
