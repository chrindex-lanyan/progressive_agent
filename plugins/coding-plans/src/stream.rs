use pa_plugin_protocol::inference_error::{StreamError, stream_error};
use pa_plugin_protocol::provider::{
    MAX_EVENT_BYTES,
    v2::{Block, Event},
};
use pa_plugin_protocol::sse::{Decoder, SseError, SseEvent};
use serde_json::{Value, json};

const INVALID: &str = "invalid_messages_stream";

struct Tool {
    id: String,
    name: String,
    initial: Value,
    arguments: String,
}

impl Tool {
    fn into_block(self) -> Result<Block, &'static str> {
        // Empty input_json_delta frames add no bytes to the start object.
        let arguments = if self.arguments.is_empty() {
            if !self.initial.is_object() {
                return Err("tool_arguments_must_be_object");
            }
            self.initial.to_string()
        } else {
            let parsed: Value =
                serde_json::from_str(&self.arguments).map_err(|_| "invalid_tool_arguments")?;
            if !parsed.is_object() || !(self.initial.is_object() || self.initial.is_null()) {
                return Err("tool_arguments_must_be_object");
            }
            if self.initial.as_object().is_some_and(|o| !o.is_empty()) && self.initial != parsed {
                return Err("conflicting_tool_arguments");
            }
            self.arguments
        };
        Ok(Block::ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        })
    }
}

enum Part {
    Text,
    Thinking {
        signature: Option<String>,
        has_text: bool,
    },
    Redacted(String),
    Tool(Tool),
}

#[derive(Default)]
struct Stream {
    open: Option<(u64, Part)>,
    tool_error: Option<&'static str>,
    usage: serde_json::Map<String, Value>,
    stop: Option<String>,
}

fn error(code: SseError) -> &'static str {
    match code {
        SseError::TooLarge => "sse_event_too_large",
        SseError::UnterminatedEvent => "unterminated_sse_event",
        SseError::InvalidUtf8 => "invalid_sse_utf8",
        SseError::Poisoned => "sse_decoder_poisoned",
    }
}

pub(super) async fn read(
    mut response: reqwest::Response,
    mut emit: impl FnMut(Event),
) -> Result<(), &'static str> {
    let mut decoder = Decoder::new(MAX_EVENT_BYTES);
    let mut stream = Stream::default();
    let mut remaining = 32 * 1024 * 1024usize;
    loop {
        let chunk = response.chunk().await.map_err(|_| "transport")?;
        let frames = match &chunk {
            Some(data) => {
                remaining = remaining
                    .checked_sub(data.len())
                    .ok_or("response_too_large")?;
                decoder.push(data)
            }
            None => decoder.finish(),
        }
        .map_err(error)?;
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

fn string(value: &Value) -> Result<String, &'static str> {
    value.as_str().ok_or(INVALID).map(str::to_owned)
}

impl Stream {
    fn usage(&self) -> Value {
        let field = |key: &str| self.usage.get(key).and_then(Value::as_u64);
        let cached = field("cache_read_input_tokens");
        let input = field("input_tokens").map(|n| {
            n.saturating_add(cached.unwrap_or(0))
                .saturating_add(field("cache_creation_input_tokens").unwrap_or(0))
        });
        let output = field("output_tokens");
        let mut usage = json!({});
        if let Some(n) = input {
            usage["prompt_tokens"] = n.into();
        }
        if let Some(n) = output {
            usage["completion_tokens"] = n.into();
        }
        if let (Some(i), Some(o)) = (input, output) {
            usage["total_tokens"] = i.saturating_add(o).into();
        }
        if let Some(n) = cached {
            usage["prompt_tokens_details"] = json!({"cached_tokens":n});
        }
        usage
    }

    fn consume(
        &mut self,
        frame: SseEvent,
        emit: &mut impl FnMut(Event),
    ) -> Result<bool, &'static str> {
        let v: Value = serde_json::from_str(&frame.data).map_err(|_| "invalid_json")?;
        let kind = v["type"]
            .as_str()
            .or(frame.event.as_deref())
            .ok_or(INVALID)?;
        let idx = || v["index"].as_u64().ok_or(INVALID);
        let mut block = |block| emit(Event::Block { block });
        match kind {
            "message_start" | "message_delta" => {
                let data = if kind == "message_start" {
                    &v["message"]
                } else {
                    &v
                };
                if let Some(usage) = data["usage"].as_object() {
                    for (k, n) in usage.iter().filter(|(_, n)| n.is_u64()) {
                        self.usage.insert(k.clone(), n.clone());
                    }
                    // Core replaces the previous snapshot. A failed stream may
                    // never reach message_stop, even after reporting usage.
                    if !self.usage.is_empty() {
                        emit(Event::Usage {
                            usage: self.usage(),
                        });
                    }
                }
                if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                    self.stop = Some(reason.to_owned());
                }
                emit(Event::Progress);
            }
            "content_block_start" => {
                if self.open.is_some() {
                    return Err(INVALID);
                }
                let item = &v["content_block"];
                let part = match item["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = item["text"].as_str().filter(|s| !s.is_empty()) {
                            block(Block::Text { text: text.into() });
                        }
                        Part::Text
                    }
                    Some("thinking") => {
                        let text = item["thinking"].as_str().filter(|s| !s.is_empty());
                        if let Some(text) = text {
                            block(Block::Reasoning { text: text.into() });
                        }
                        Part::Thinking {
                            signature: item["signature"].as_str().map(str::to_owned),
                            has_text: text.is_some(),
                        }
                    }
                    Some("redacted_thinking") => {
                        Part::Redacted(item["data"].as_str().unwrap_or_default().to_owned())
                    }
                    Some("tool_use") => Part::Tool(Tool {
                        id: string(&item["id"])?,
                        name: string(&item["name"])?,
                        initial: item["input"].clone(),
                        arguments: String::new(),
                    }),
                    _ => return Err(INVALID),
                };
                self.open = Some((idx()?, part));
                emit(Event::Progress);
            }
            "content_block_delta" => {
                let (i, part) = self.open.as_mut().ok_or(INVALID)?;
                if *i != idx()? {
                    return Err(INVALID);
                }
                let d = &v["delta"];
                match (part, d["type"].as_str()) {
                    (Part::Text, Some("text_delta")) => block(Block::Text {
                        text: string(&d["text"])?,
                    }),
                    (Part::Thinking { has_text, .. }, Some("thinking_delta")) => {
                        let text = string(&d["thinking"])?;
                        if !text.is_empty() {
                            *has_text = true;
                            block(Block::Reasoning { text });
                        }
                    }
                    (Part::Thinking { signature, .. }, Some("signature_delta")) => {
                        signature
                            .get_or_insert_default()
                            .push_str(d["signature"].as_str().ok_or(INVALID)?);
                        emit(Event::Progress);
                    }
                    (Part::Redacted(data), Some("data_delta")) => {
                        data.push_str(d["data"].as_str().ok_or(INVALID)?);
                        emit(Event::Progress);
                    }
                    (Part::Tool(t), Some("input_json_delta")) => {
                        t.arguments
                            .push_str(d["partial_json"].as_str().ok_or(INVALID)?);
                        emit(Event::Progress);
                    }
                    _ => return Err(INVALID),
                }
            }
            "content_block_stop" => {
                let (i, part) = self.open.take().ok_or(INVALID)?;
                if i != idx()? {
                    return Err(INVALID);
                }
                match part {
                    Part::Tool(t) => match t.into_block() {
                        Ok(call) => block(call),
                        // A later stop_reason can explain a truncated tool input.
                        Err(code) => {
                            self.tool_error.get_or_insert(code);
                        }
                    },
                    Part::Thinking {
                        signature,
                        has_text: true,
                    } => block(Block::Continuation {
                        data: json!({"type":"thinking","signature":signature}),
                    }),
                    Part::Thinking {
                        signature: Some(signature),
                        has_text: false,
                    } if !signature.is_empty() => block(Block::Continuation {
                        data: json!({"type":"thinking","thinking":"","signature":signature}),
                    }),
                    Part::Redacted(data) if data.is_empty() => return Err(INVALID),
                    Part::Redacted(data) => block(Block::Continuation {
                        data: json!({"type":"redacted_thinking","data":data}),
                    }),
                    _ => (),
                }
            }
            "message_stop" => {
                if self.open.is_some() {
                    return Err("missing_done");
                }
                let finish = |reason: &str| Event::Finish {
                    reason: reason.into(),
                };
                emit(match self.stop.as_deref() {
                    Some("model_context_window_exceeded") => Event::Error {
                        kind: StreamError::Context,
                    },
                    Some("max_tokens") => finish("length"),
                    Some("refusal") => finish("refusal"),
                    _ if let Some(code) = self.tool_error => return Err(code),
                    Some("end_turn" | "stop_sequence") => finish("stop"),
                    Some("tool_use") => finish("tool_calls"),
                    _ => return Err("invalid_finish_reason"),
                });
                return Ok(true);
            }
            "error" => {
                emit(Event::Error {
                    kind: stream_error(&v),
                });
                return Ok(true);
            }
            _ => emit(Event::Progress),
        }
        Ok(false)
    }
}
