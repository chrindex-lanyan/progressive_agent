use std::collections::{BTreeMap, HashMap, HashSet};

use pa_plugin_protocol::inference_error::{StreamError, stream_error};
use pa_plugin_protocol::provider::MAX_RESPONSES_EVENT_BYTES;
use pa_plugin_protocol::provider::v2::{Block, Event};
use pa_plugin_protocol::sse::{Decoder, SseError, SseEvent};
use reqwest::Response;
use serde_json::{Value, json};

pub(super) fn classify(error: &Value) -> StreamError {
    if error["error"]["type"] == "usage_limit_reached"
        || error["error"]["code"] == "usage_limit_reached"
        || error["code"] == "usage_limit_reached"
    {
        StreamError::Quota
    } else {
        stream_error(error)
    }
}

fn usage(raw: &Value) -> Value {
    let mut normalized = json!({});
    for (from, to) in [
        ("input_tokens", "prompt_tokens"),
        ("output_tokens", "completion_tokens"),
        ("total_tokens", "total_tokens"),
    ] {
        if let Some(n) = raw[from].as_u64() {
            normalized[to] = n.into();
        }
    }
    if let Some(n) = raw["input_tokens_details"]["cached_tokens"].as_u64() {
        normalized["prompt_tokens_details"] = json!({"cached_tokens":n});
    }
    if let Some(n) = raw["output_tokens_details"]["reasoning_tokens"].as_u64() {
        normalized["completion_tokens_details"] = json!({"reasoning_tokens":n});
    }
    normalized
}

fn sse_error(error: SseError) -> &'static str {
    match error {
        SseError::UnterminatedEvent => "unterminated_sse_event",
        SseError::InvalidUtf8 => "invalid_sse_utf8",
        SseError::TooLarge => "sse_event_too_large",
        SseError::Poisoned => "sse_decoder_poisoned",
    }
}

pub(super) async fn read(
    mut response: Response,
    mut emit: impl FnMut(Event),
) -> Result<(), &'static str> {
    let mut decoder = Decoder::new(MAX_RESPONSES_EVENT_BYTES);
    let mut stream = Stream::default();
    loop {
        let chunk = response.chunk().await.map_err(super::network)?;
        let frames = match &chunk {
            Some(bytes) => decoder.push(bytes),
            None => decoder.finish(),
        }
        .map_err(sse_error)?;
        if frames.is_empty() && chunk.is_some() {
            emit(Event::Progress);
        }
        for frame in frames {
            if stream.consume(frame, &mut emit)? {
                return Ok(());
            }
        }
        if chunk.is_none() {
            return Err("missing_done");
        }
    }
}

#[derive(Default)]
struct Stream {
    // Indexes are local to a single response. A part may arrive as deltas,
    // then again in a done item and in the final response snapshot.
    text: HashMap<(u64, u64, bool), String>,
    last_text: Option<u64>,
    continued: HashSet<u64>,
    pending: BTreeMap<u64, Value>,
    calls: HashMap<u64, (String, String, String)>,
    refused: bool,
}

impl Stream {
    fn text(
        &mut self,
        key: (u64, u64, bool),
        value: &str,
        delta: bool,
        emit: &mut impl FnMut(Event),
    ) -> Result<(), &'static str> {
        let previous = self.text.entry(key).or_default();
        let part = if delta {
            value
        } else if previous.starts_with(value) {
            return Ok(());
        } else {
            value
                .strip_prefix(previous.as_str())
                .ok_or("invalid_json")?
        };
        if !part.is_empty() {
            previous.push_str(part);
            self.last_text = (!key.2).then_some(key.0);
            let text = part.to_owned();
            let block = if key.2 {
                Block::Reasoning { text }
            } else {
                Block::Text { text }
            };
            emit(Event::Block { block });
        }
        Ok(())
    }

    fn item(
        &mut self,
        index: u64,
        item: &Value,
        emit: &mut impl FnMut(Event),
    ) -> Result<(), &'static str> {
        match item["type"].as_str() {
            Some("message" | "reasoning") => {
                let summary = item["type"] == "reasoning";
                let field = if summary { "summary" } else { "content" };
                if let Some(parts) = item[field].as_array() {
                    for (part_index, part) in parts.iter().enumerate() {
                        if part["type"] == "refusal" {
                            self.refused = true;
                        } else if let Some(text) = part["text"].as_str() {
                            self.text((index, part_index as u64, summary), text, false, emit)?;
                        }
                    }
                }
                // Keep a progress message distinct from the final answer when
                // replaying a turn, without storing its visible text twice.
                let continuation = if !summary
                    && let Some(phase @ ("commentary" | "final_answer")) = item["phase"].as_str()
                    // A late snapshot may describe text preceding a tool call.
                    // A phase only annotates the immediately preceding text.
                    && self.last_text == Some(index)
                {
                    Some(json!({"type":"message_phase","phase":phase}))
                } else {
                    super::reasoning(item)
                };
                if let Some(data) = continuation
                    && self.continued.insert(index)
                {
                    self.last_text = None;
                    emit(Event::Block {
                        block: Block::Continuation { data },
                    });
                }
            }
            Some("function_call") => {
                self.pending.remove(&index);
                let field = |key: &str| item[key].as_str().ok_or("invalid_json").map(str::to_owned);
                let call = (field("call_id")?, field("name")?, field("arguments")?);
                if let Some(previous) = self.calls.get(&index) {
                    if *previous != call {
                        return Err("duplicate_output_item");
                    }
                    return Ok(());
                }
                let (id, name, arguments) = call.clone();
                self.calls.insert(index, call);
                self.last_text = None;
                emit(Event::Block {
                    block: Block::ToolCall {
                        id,
                        name,
                        arguments,
                    },
                });
            }
            _ => (),
        }
        Ok(())
    }

    fn consume(
        &mut self,
        frame: SseEvent,
        emit: &mut impl FnMut(Event),
    ) -> Result<bool, &'static str> {
        if frame.data == "[DONE]" {
            return Err("missing_done");
        }
        let mut value: Value = serde_json::from_str(&frame.data).map_err(|_| "invalid_json")?;
        let kind = value["type"]
            .as_str()
            .or(frame.event.as_deref())
            .ok_or("invalid_json")?;
        let response = &value["response"];
        if kind == "error"
            || kind == "response.failed"
            || response["status"] == "failed"
            || response["error"].is_object()
        {
            let error = if response["error"].is_object() {
                response
            } else {
                &value
            };
            emit(Event::Error {
                kind: classify(error),
            });
            return Ok(true);
        }
        let index = value["output_index"].as_u64().unwrap_or_default();
        match kind {
            "response.output_text.delta"
            | "response.output_text.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done" => {
                let summary = kind.contains("summary");
                let part = value[if summary {
                    "summary_index"
                } else {
                    "content_index"
                }]
                .as_u64()
                .unwrap_or_default();
                let delta = kind.ends_with(".delta");
                let text = value[if delta { "delta" } else { "text" }]
                    .as_str()
                    .ok_or("invalid_json")?;
                self.text((index, part, summary), text, delta, emit)?;
            }
            "response.output_item.added" if value["item"]["type"] == "function_call" => {
                // The initial item can include partial arguments.
                value["item"]["arguments"].take();
                // An added item is only a draft, even if its arguments parse.
                value["item"]["arguments"] = Value::Null;
                self.pending.insert(index, value["item"].take());
            }
            "response.function_call_arguments.done" => {
                if let Some(item) = self.pending.get_mut(&index) {
                    item["arguments"] = value["arguments"].take();
                }
            }
            "response.output_item.done" => self.item(index, &value["item"], emit)?,
            "response.refusal.delta" | "response.refusal.done" => self.refused = true,
            "response.completed" | "response.incomplete" | "response.cancelled" => {
                if response["usage"].is_object() {
                    emit(Event::Usage {
                        usage: usage(&response["usage"]),
                    });
                }
                let reason = if kind != "response.completed"
                    || response["status"]
                        .as_str()
                        .is_some_and(|status| status != "completed")
                {
                    match response["incomplete_details"]["reason"].as_str() {
                        Some("max_output_tokens") => "length",
                        Some("content_filter") => "content_filter",
                        _ => "aborted",
                    }
                } else {
                    if let Some(items) = response["output"].as_array() {
                        for (index, item) in items.iter().enumerate() {
                            self.item(index as u64, item, emit)?;
                        }
                    }
                    for (index, item) in std::mem::take(&mut self.pending) {
                        // Only a completed arguments snapshot can stand in for
                        // an omitted item. Never run a partial argument delta.
                        if item["arguments"].as_str().is_none_or(str::is_empty) {
                            return Err("missing_done");
                        }
                        self.item(index, &item, emit)?;
                    }
                    if self.refused {
                        "refusal"
                    } else if self.calls.is_empty() {
                        "stop"
                    } else {
                        "tool_calls"
                    }
                };
                emit(Event::Finish {
                    reason: reason.into(),
                });
                return Ok(true);
            }
            _ => emit(Event::Progress),
        }
        Ok(false)
    }
}
