pub use pa_plugin_protocol::sse::{Decoder, SseError, SseEvent};

#[cfg(test)]
#[path = "../../tests/unit/providers/sse.rs"]
mod tests;
