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
    if message.get("role").and_then(Value::as_str) != Some("user")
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
#[path = "../../tests/unit/providers/images.rs"]
mod tests;
