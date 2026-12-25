//! DeepSeek Chat Completions projection for the negotiated inference interface.

use pa_plugin_protocol::inference_error::stream_error;
use pa_plugin_protocol::provider::{Event, InferenceRequest, MAX_EVENT_BYTES};
use pa_plugin_protocol::sse::{Decoder, SseError, SseEvent};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::AsyncWrite;

use super::{PluginError, emit};

pub fn encode_request(params: &Map<String, Value>) -> Result<Vec<u8>, PluginError> {
    let request = params
        .get("request")
        .ok_or_else(|| PluginError::code("invalid_request"))?;
    let request =
        InferenceRequest::deserialize(request).map_err(|_| PluginError::code("invalid_request"))?;
    let mut body = json!({
        "model": request.model,
        "stream": true,
        "n": 1,
        "stream_options": {"include_usage": true},
        "max_tokens": request.max_output_tokens,
    });
    body["messages"] = request.messages.into();
    if !request.tools.is_empty() {
        body["tools"] = request.tools.into();
        body["tool_choice"] = "auto".into();
    }
    if let Some(enabled) = request.thinking {
        body["thinking"] = json!({"type": if enabled { "enabled" } else { "disabled" }});
    }
    if let Some(effort) = request.reasoning_effort {
        body["reasoning_effort"] = effort.into();
    }
    serde_json::to_vec(&body).map_err(|_| PluginError::code("invalid_request"))
}

fn sse_error(error: SseError) -> PluginError {
    PluginError::code(match error {
        SseError::UnterminatedEvent => "unterminated_sse_event",
        SseError::InvalidUtf8 => "invalid_sse_utf8",
        SseError::TooLarge => "sse_event_too_large",
        SseError::Poisoned => "sse_decoder_poisoned",
    })
}

pub struct Stream {
    request_id: i64,
    decoder: Decoder,
    done: bool,
}

impl Stream {
    pub fn new(request_id: i64) -> Self {
        Self {
            request_id,
            decoder: Decoder::new(MAX_EVENT_BYTES),
            done: false,
        }
    }

    pub async fn push<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        bytes: &[u8],
    ) -> Result<bool, PluginError> {
        let events = self.decoder.push(bytes).map_err(sse_error)?;
        if events.is_empty() {
            // Keep Core's idle timer aligned with upstream heartbeats and split frames.
            self.send(writer, Event::Progress).await?;
        }
        for event in events {
            self.consume(writer, event).await?;
        }
        Ok(self.done)
    }

    pub async fn finish<W: AsyncWrite + Unpin>(
        mut self,
        writer: &mut W,
    ) -> Result<(), PluginError> {
        // Validate the already received tail without waiting for the peer to close.
        for event in self.decoder.finish().map_err(sse_error)? {
            self.consume(writer, event).await?;
        }
        if !self.done {
            return Err(PluginError::code("missing_done"));
        }
        Ok(())
    }

    pub(super) async fn send<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        event: Event,
    ) -> Result<(), PluginError> {
        emit(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": "provider.event",
                "params": {"request_id": self.request_id, "event": event}
            }),
        )
        .await
    }

    async fn consume<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        event: SseEvent,
    ) -> Result<(), PluginError> {
        let is_error = event.event.as_deref() == Some("error");
        if !matches!(event.event.as_deref(), None | Some("message" | "error")) {
            return Err(PluginError::code("sse_event_type"));
        }
        if self.done {
            return Err(PluginError::code(if is_error {
                "provider_error_event"
            } else {
                "data_after_done"
            }));
        }
        if !is_error && event.data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let root: Value = match serde_json::from_str(&event.data) {
            Ok(root) => root,
            Err(_) if is_error => Value::Null,
            Err(_) => return Err(PluginError::code("invalid_json")),
        };
        if is_error || root.get("error").is_some() {
            let kind = stream_error(&root);
            self.send(writer, Event::Error { kind }).await?;
            return Err(PluginError::code("provider_error_event"));
        }
        let Value::Object(mut response) = root else {
            return Err(PluginError::code("expected_object"));
        };
        if response.is_empty() {
            return self.send(writer, Event::Progress).await;
        }
        let choices = response.remove("choices");
        let usage = response.remove("usage");
        let has_metadata = !response.is_empty() || usage.is_some();
        if !response.is_empty() {
            self.send(writer, Event::Metadata { response }).await?;
        }
        if let Some(usage) = usage {
            self.send(writer, Event::Usage { usage }).await?;
        }
        let Some(Value::Array(mut choices)) = choices else {
            return Err(PluginError::code("missing_choices"));
        };
        if choices.len() > 1 {
            return Err(PluginError::code("multiple_choices"));
        }
        let Some(choice) = choices.pop() else {
            if !has_metadata {
                self.send(writer, Event::Progress).await?;
            }
            return Ok(());
        };
        let Value::Object(mut choice_metadata) = choice else {
            return Err(PluginError::code("expected_object"));
        };
        match choice_metadata.remove("index").and_then(|v| v.as_u64()) {
            Some(0) => {}
            Some(_) => return Err(PluginError::code("choice_index")),
            None => return Err(PluginError::code("missing_choice_index")),
        }
        let delta = choice_metadata
            .remove("delta")
            .ok_or_else(|| PluginError::code("missing_delta"))?;
        let Value::Object(delta) = delta else {
            return Err(PluginError::code("expected_object"));
        };
        let finish = choice_metadata.remove("finish_reason");
        self.send(
            writer,
            Event::Delta {
                delta,
                choice_metadata,
            },
        )
        .await?;
        if let Some(value) = finish.filter(|v| !v.is_null()) {
            let Value::String(reason) = value else {
                return Err(PluginError::code("invalid_finish_reason"));
            };
            self.send(writer, Event::Finish { reason }).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validates_the_tail_in_the_same_transport_chunk() {
        let mut writer = tokio::io::sink();
        let mut stream = Stream::new(2);
        let result = stream
            .push(&mut writer, b"data: [DONE]\n\ndata: {}\n\n")
            .await;
        assert_eq!(result, Err(PluginError::code("data_after_done")));

        let mut stream = Stream::new(2);
        assert!(
            stream
                .push(&mut writer, b"data: [DONE]\n\ndata: {")
                .await
                .unwrap()
        );
        assert_eq!(
            stream.finish(&mut writer).await,
            Err(PluginError::code("unterminated_sse_event"))
        );
    }

    #[tokio::test]
    async fn heartbeats_and_split_events_report_progress() {
        let mut writer = Vec::new();
        let mut stream = Stream::new(2);
        for piece in [": keep-alive\n\n", "data: [DO"] {
            assert!(!stream.push(&mut writer, piece.as_bytes()).await.unwrap());
            let frame: Value = serde_json::from_slice(&writer).unwrap();
            assert_eq!(frame["params"]["event"]["type"], "progress");
            writer.clear();
        }
        assert!(stream.push(&mut writer, b"NE]\n\n").await.unwrap());
        stream.finish(&mut writer).await.unwrap();
    }
}
