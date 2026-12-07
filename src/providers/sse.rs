//! Streaming Server-Sent Events (SSE) framing.
//!
//! This module is deliberately protocol-only: it turns a byte stream into
//! [`SseEvent`] values and leaves all JSON / sentinel interpretation to the
//! caller. It has no dependency on the HTTP client and allocates nothing that
//! is not bounded by the configured `max_event_bytes`.
//!
//! The decoder accepts arbitrary chunk boundaries. Line endings may be LF,
//! CRLF (including a CR at the end of one chunk and its LF at the start of the
//! next), or a bare CR. UTF-8 sequences may also be split across chunks.

use std::error::Error;
use std::fmt;

/// A single dispatched SSE event.
///
/// `data` never includes the line separators that framed it: multiple `data:`
/// lines are joined with a single `\n`, and no trailing newline is added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The last `event:` value in the block, or `None` when absent/empty.
    pub event: Option<String>,
    /// The joined value of all `data:` lines in the block.
    pub data: String,
}

/// Error produced by [`Decoder`].
///
/// Once a decoder reports any error it becomes poisoned and every later call
/// returns [`SseError::Poisoned`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseError {
    /// A non-comment line was not valid UTF-8. Invalid sequences are also
    /// detected before the line terminator when the byte cannot possibly begin
    /// or continue a valid sequence.
    InvalidUtf8,
    /// A pending line, the accumulated data, or the event name exceeded
    /// `max_event_bytes`.
    TooLarge,
    /// The stream ended while a non-empty line was still pending, or while a
    /// data/event block had not been closed by a blank line.
    UnterminatedEvent,
    /// The decoder already failed earlier and cannot be reused.
    Poisoned,
}

impl fmt::Display for SseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidUtf8 => "invalid UTF-8 in SSE stream",
            Self::TooLarge => "SSE event exceeds max_event_bytes",
            Self::UnterminatedEvent => "unterminated SSE event at end of stream",
            Self::Poisoned => "SSE decoder is poisoned",
        };
        formatter.write_str(message)
    }
}

impl Error for SseError {}

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Incremental, bounded SSE frame decoder.
///
/// The decoder accepts a UTF-8 BOM only at the very start of a stream. A BOM is
/// never returned as event data.
#[derive(Debug)]
pub struct Decoder {
    max_event_bytes: usize,
    line: Vec<u8>,
    pending_cr: bool,
    data: String,
    has_data: bool,
    event: Option<String>,
    poisoned: bool,
    bom_checked: bool,
    bom_prefix: [u8; 3],
    bom_len: usize,
    utf8_need: u8,
    utf8_lower: u8,
    utf8_upper: u8,
}

impl Decoder {
    /// Creates a decoder whose pending line, accumulated data, and event name
    /// are each limited to `max_event_bytes`.
    ///
    /// # Panics
    /// Panics when `max_event_bytes` is zero.
    pub fn new(max_event_bytes: usize) -> Self {
        assert!(
            max_event_bytes > 0,
            "max_event_bytes must be greater than zero"
        );
        Self {
            max_event_bytes,
            line: Vec::new(),
            pending_cr: false,
            data: String::new(),
            has_data: false,
            event: None,
            poisoned: false,
            bom_checked: false,
            bom_prefix: [0; 3],
            bom_len: 0,
            utf8_need: 0,
            utf8_lower: 0x80,
            utf8_upper: 0xBF,
        }
    }

    /// Feeds one transport chunk and returns every event completed by it.
    ///
    /// A trailing CR is remembered across chunks so that a CRLF pair split
    /// between two chunks is handled as one line ending.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        if self.poisoned {
            return Err(SseError::Poisoned);
        }
        let mut events = Vec::new();
        match self.consume(chunk, &mut events) {
            Ok(()) => Ok(events),
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }

    /// Signals the end of the stream and returns any event completed by the
    /// final line ending.
    ///
    /// A stream must not end in a non-empty line without a terminator, nor in a
    /// data/event block that has no terminating blank line. A complete comment
    /// line without payload, including a final bare CR, is accepted.
    ///
    /// On success all buffered state is cleared, so the decoder may be fed the
    /// next stream. On error the decoder is poisoned.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseError> {
        if self.poisoned {
            return Err(SseError::Poisoned);
        }
        let mut events = Vec::new();
        match self.finish_inner(&mut events) {
            Ok(()) => {
                self.reset();
                Ok(events)
            }
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }

    fn consume(&mut self, chunk: &[u8], events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let mut index = 0;
        if !self.bom_checked {
            while index < chunk.len() && !self.bom_checked {
                let byte = chunk[index];
                index += 1;
                match self.bom_len {
                    0 => {
                        if byte == BOM[0] {
                            self.bom_prefix[0] = byte;
                            self.bom_len = 1;
                        } else {
                            self.bom_checked = true;
                            self.feed_byte(byte, events)?;
                        }
                    }
                    1 => {
                        if byte == BOM[1] {
                            self.bom_prefix[1] = byte;
                            self.bom_len = 2;
                        } else {
                            let first = self.bom_prefix[0];
                            self.bom_len = 0;
                            self.bom_checked = true;
                            self.feed_byte(first, events)?;
                            self.feed_byte(byte, events)?;
                        }
                    }
                    _ => {
                        let first = self.bom_prefix[0];
                        let second = self.bom_prefix[1];
                        self.bom_len = 0;
                        self.bom_checked = true;
                        if byte != BOM[2] {
                            self.feed_byte(first, events)?;
                            self.feed_byte(second, events)?;
                            self.feed_byte(byte, events)?;
                        }
                    }
                }
            }
        }
        for &byte in &chunk[index..] {
            self.feed_byte(byte, events)?;
        }
        Ok(())
    }

    fn feed_byte(&mut self, byte: u8, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.pending_cr {
            self.pending_cr = false;
            self.end_line(events)?;
            if byte == b'\n' {
                return Ok(());
            }
        }
        match byte {
            b'\r' => {
                self.pending_cr = true;
                Ok(())
            }
            b'\n' => self.end_line(events),
            _ => self.push_content(byte),
        }
    }

    fn push_content(&mut self, byte: u8) -> Result<(), SseError> {
        if self.line.len() >= self.max_event_bytes {
            return Err(SseError::TooLarge);
        }
        // Comment payload is discarded at the line boundary, not decoded.
        if self.line.first() != Some(&b':') {
            self.validate_utf8_byte(byte)?;
        }
        self.line.push(byte);
        Ok(())
    }

    fn validate_utf8_byte(&mut self, byte: u8) -> Result<(), SseError> {
        if self.utf8_need == 0 {
            match byte {
                0x00..=0x7F => {}
                0xC2..=0xDF => {
                    self.utf8_need = 1;
                    self.utf8_lower = 0x80;
                    self.utf8_upper = 0xBF;
                }
                0xE0 => {
                    self.utf8_need = 2;
                    self.utf8_lower = 0xA0;
                    self.utf8_upper = 0xBF;
                }
                0xE1..=0xEC | 0xEE..=0xEF => {
                    self.utf8_need = 2;
                    self.utf8_lower = 0x80;
                    self.utf8_upper = 0xBF;
                }
                0xED => {
                    self.utf8_need = 2;
                    self.utf8_lower = 0x80;
                    self.utf8_upper = 0x9F;
                }
                0xF0 => {
                    self.utf8_need = 3;
                    self.utf8_lower = 0x90;
                    self.utf8_upper = 0xBF;
                }
                0xF1..=0xF3 => {
                    self.utf8_need = 3;
                    self.utf8_lower = 0x80;
                    self.utf8_upper = 0xBF;
                }
                0xF4 => {
                    self.utf8_need = 3;
                    self.utf8_lower = 0x80;
                    self.utf8_upper = 0x8F;
                }
                _ => return Err(SseError::InvalidUtf8),
            }
            Ok(())
        } else {
            if byte < self.utf8_lower || byte > self.utf8_upper {
                return Err(SseError::InvalidUtf8);
            }
            self.utf8_need -= 1;
            self.utf8_lower = 0x80;
            self.utf8_upper = 0xBF;
            Ok(())
        }
    }

    fn end_line(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let line = std::mem::take(&mut self.line);
        self.utf8_need = 0;
        self.utf8_lower = 0x80;
        self.utf8_upper = 0xBF;
        self.process_line(&line, events)
    }

    fn process_line(&mut self, line: &[u8], events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if line.is_empty() {
            return self.dispatch(events);
        }
        if line[0] == b':' {
            return Ok(());
        }
        let text = std::str::from_utf8(line).map_err(|_| SseError::InvalidUtf8)?;
        let (field, raw_value) = match text.find(':') {
            Some(index) => (&text[..index], &text[index + 1..]),
            None => (text, ""),
        };
        // SSE removes at most one space after the colon.
        let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
        match field {
            "data" => self.append_data(value),
            "event" => {
                if value.len() > self.max_event_bytes {
                    return Err(SseError::TooLarge);
                }
                self.event = if value.is_empty() {
                    None
                } else {
                    Some(value.to_owned())
                };
                Ok(())
            }
            // id, retry, and unknown fields carry no payload for this layer.
            _ => Ok(()),
        }
    }

    fn append_data(&mut self, value: &str) -> Result<(), SseError> {
        let separator = usize::from(self.has_data);
        let required = self
            .data
            .len()
            .checked_add(separator)
            .and_then(|length| length.checked_add(value.len()))
            .ok_or(SseError::TooLarge)?;
        if required > self.max_event_bytes {
            return Err(SseError::TooLarge);
        }
        if self.has_data {
            self.data.push('\n');
        }
        self.data.push_str(value);
        self.has_data = true;
        Ok(())
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.has_data {
            events.push(SseEvent {
                event: self.event.take(),
                data: std::mem::take(&mut self.data),
            });
            self.has_data = false;
        } else {
            self.event = None;
        }
        Ok(())
    }

    fn finish_inner(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        self.flush_partial_bom(events)?;
        if self.pending_cr {
            self.pending_cr = false;
            self.end_line(events)?;
        }
        if !self.line.is_empty() {
            return Err(SseError::UnterminatedEvent);
        }
        if self.has_data || self.event.is_some() {
            return Err(SseError::UnterminatedEvent);
        }
        Ok(())
    }

    fn flush_partial_bom(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if !self.bom_checked {
            let length = self.bom_len;
            self.bom_len = 0;
            self.bom_checked = true;
            for index in 0..length {
                let byte = self.bom_prefix[index];
                self.feed_byte(byte, events)?;
            }
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.line.clear();
        self.pending_cr = false;
        self.data.clear();
        self.has_data = false;
        self.event = None;
        self.bom_checked = false;
        self.bom_len = 0;
        self.utf8_need = 0;
        self.utf8_lower = 0x80;
        self.utf8_upper = 0xBF;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/providers/sse.rs"]
mod tests;
