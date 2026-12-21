//! Provider-blind SSE **framing** (byte stream → complete event messages).
//!
//! This module owns HTML5 Server-Sent Events field grammar only: line endings,
//! comments, `event`/`data` fields, multi-line data join, and size limits.
//! It does **not** interpret JSON, `[DONE]`, sequences, or provider event types.
//!

use thiserror::Error;

/// Hard limits for incremental SSE framing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SseLimits {
    /// Maximum bytes retained for one physical SSE line.
    pub max_line_bytes: usize,
    /// Maximum joined data bytes retained for one SSE event.
    pub max_event_bytes: usize,
}

impl Default for SseLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: 1024 * 1024,
            max_event_bytes: 4 * 1024 * 1024,
        }
    }
}

/// One completely framed SSE message.
#[derive(Clone, Eq, PartialEq)]
pub struct SseMessage {
    event: Option<String>,
    data: String,
}

impl std::fmt::Debug for SseMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SseMessage")
            .field("event_bytes", &self.event.as_ref().map(String::len))
            .field("data", &"<redacted>")
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

impl SseMessage {
    /// Returns the optional `event` field.
    #[must_use]
    pub fn event(&self) -> Option<&str> {
        self.event.as_deref()
    }

    /// Returns data lines joined with a single newline.
    #[must_use]
    pub fn data(&self) -> &str {
        &self.data
    }
}

/// Framing errors for [`SseDecoder`].
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum SseError {
    /// An SSE line was not valid UTF-8.
    #[error("SSE data is not valid UTF-8")]
    InvalidUtf8,
    /// An SSE line or joined event exceeded configured limits.
    #[error("SSE resource limit exceeded: {0}")]
    ResourceLimit(&'static str),
    /// Further bytes after a terminal framing error.
    #[error("SSE decoder already failed")]
    AlreadyFailed,
}

/// A fragmentation-independent, UTF-8 validating SSE frame decoder.
#[derive(Clone)]
pub struct SseDecoder {
    limits: SseLimits,
    line: Vec<u8>,
    event: Option<String>,
    data: Option<String>,
    /// When true, a CR was just consumed as a line ending; a following LF is ignored (CRLF).
    pending_lf: bool,
    failed: bool,
}

impl std::fmt::Debug for SseDecoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SseDecoder")
            .field("limits", &self.limits)
            .field("line_bytes", &self.line.len())
            .field("event_bytes", &self.event.as_ref().map(String::len))
            .field("data", &"<redacted>")
            .field("data_bytes", &self.data.as_ref().map_or(0, String::len))
            .field("pending_lf", &self.pending_lf)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl SseDecoder {
    /// Creates a decoder with explicit resource limits.
    #[must_use]
    pub fn new(limits: SseLimits) -> Self {
        Self {
            limits,
            line: Vec::new(),
            event: None,
            data: None,
            pending_lf: false,
            failed: false,
        }
    }

    /// Feeds an arbitrary byte fragment and returns every complete message.
    ///
    /// Line endings follow the HTML5 SSE grammar: CR, LF, or CRLF.
    ///
    /// # Errors
    ///
    /// Returns a terminal error for invalid UTF-8 or configured size limits.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseMessage>, SseError> {
        let mut messages = Vec::new();
        self.push_until(bytes, |message| {
            messages.push(message);
            false
        })?;
        Ok(messages)
    }

    /// Feeds a fragment, delivering complete events in order before any
    /// later framing error. Returning true stops at that event boundary.
    ///
    /// # Errors
    ///
    /// Returns a terminal error for invalid UTF-8 or configured size limits.
    pub fn push_until(
        &mut self,
        bytes: &[u8],
        mut event: impl FnMut(SseMessage) -> bool,
    ) -> Result<(), SseError> {
        if self.failed {
            return Err(SseError::AlreadyFailed);
        }
        for &byte in bytes {
            if self.pending_lf {
                self.pending_lf = false;
                if byte == b'\n' {
                    // CRLF: line already finished on CR.
                    continue;
                }
                // Lone CR was the ending; this byte begins the next line.
            }
            match byte {
                b'\n' | b'\r' => {
                    self.pending_lf = byte == b'\r';
                    match self.finish_line() {
                        Ok(Some(message)) => {
                            if event(message) {
                                return Ok(());
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            self.failed = true;
                            return Err(error);
                        }
                    }
                }
                _ => {
                    if self.line.len() == self.limits.max_line_bytes {
                        self.failed = true;
                        return Err(SseError::ResourceLimit("SSE line bytes"));
                    }
                    self.line.push(byte);
                }
            }
        }
        Ok(())
    }

    /// Returns whether the decoder holds no unfinished line or undelivered fields.
    ///
    /// Dialects that require blank-line frame termination (for example xAI and
    /// `OpenRouter` Responses) use this instead of auto-dispatching residual data
    /// at EOF.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.line.is_empty() && self.data.is_none() && self.event.is_none()
    }

    #[cfg(feature = "dispatch")]
    pub(crate) fn finish_framed(
        &mut self,
        strict: bool,
    ) -> Result<Option<Vec<SseMessage>>, SseError> {
        let incomplete = strict && !self.is_idle();
        let frames = self.finish()?;
        Ok((!incomplete).then_some(frames))
    }

    /// Returns the buffer capacity retained between fragments.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.line.capacity()
            + self.event.as_ref().map_or(0, String::capacity)
            + self.data.as_ref().map_or(0, String::capacity)
    }

    /// Finishes the byte stream and dispatches a final unterminated event.
    ///
    /// # Errors
    ///
    /// Returns a terminal framing error for invalid residual data.
    pub fn finish(&mut self) -> Result<Vec<SseMessage>, SseError> {
        if self.failed {
            return Err(SseError::AlreadyFailed);
        }
        let mut messages = Vec::new();
        let line_result = if self.line.is_empty() {
            Ok(None)
        } else {
            self.finish_line()
        };
        match line_result {
            Ok(message) => messages.extend(message),
            Err(error) => {
                self.failed = true;
                return Err(error);
            }
        }
        messages.extend(self.dispatch());
        Ok(messages)
    }

    fn finish_line(&mut self) -> Result<Option<SseMessage>, SseError> {
        let line_bytes = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&line_bytes).map_err(|_| SseError::InvalidUtf8)?;
        if line.is_empty() {
            return Ok(self.dispatch());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, mut value) = line.split_once(':').unwrap_or((line, ""));
        if let Some(stripped) = value.strip_prefix(' ') {
            value = stripped;
        }
        match field {
            "event" => {
                // Empty event names are treated as absent (HTML5 ignores empty names).
                self.event = (!value.is_empty()).then(|| value.to_owned());
            }
            "data" => {
                let len = self
                    .data
                    .as_ref()
                    .map_or(0, |data| data.len().saturating_add(1));
                if len.saturating_add(value.len()) > self.limits.max_event_bytes {
                    return Err(SseError::ResourceLimit("SSE event bytes"));
                }
                match &mut self.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(value);
                    }
                    None => self.data = Some(value.to_owned()),
                }
            }
            // `id`, `retry`, and unknown extension fields are ignored by framing.
            _ => {}
        }
        Ok(None)
    }

    fn dispatch(&mut self) -> Option<SseMessage> {
        let event = self.event.take();
        self.data.take().map(|data| SseMessage { event, data })
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests {
    use super::*;

    #[test]
    fn completed_events_precede_errors_regardless_of_fragmentation() {
        let bytes =
            b": ignored\r\nid: synthetic\rdata: caf\xc3\xa9\r\ndata: two\r\n\r\ndata: \xff\r\n\r\n";
        for first in 0..=bytes.len() {
            for second in first..=bytes.len() {
                let mut decoder = SseDecoder::new(SseLimits::default());
                let mut events = Vec::new();
                let result = [&bytes[..first], &bytes[first..second], &bytes[second..]]
                    .into_iter()
                    .try_for_each(|part| {
                        decoder.push_until(part, |event| {
                            events.push(event.data().to_owned());
                            false
                        })
                    });
                assert_eq!(result, Err(SseError::InvalidUtf8));
                assert_eq!(events, ["café\ntwo"]);
                assert!(decoder.retained_bytes() < 128);
            }
        }
    }

    #[test]
    fn framing_is_fragmentation_independent_and_joins_data_lines() {
        let frames = b"event: x\ndata: one\ndata: \xF0\x9F\x8C\x8D\n\ndata: two\n\n";
        let mut baseline = SseDecoder::new(SseLimits::default());
        let expected = baseline.push(frames).expect("frame");
        assert_eq!(expected.len(), 2);
        assert_eq!(expected[0].event(), Some("x"));
        assert_eq!(expected[0].data(), "one\n🌍");
        assert_eq!(expected[1].data(), "two");
        for split in 0..=frames.len() {
            let mut decoder = SseDecoder::new(SseLimits::default());
            let mut got = decoder.push(&frames[..split]).expect("prefix");
            got.extend(decoder.push(&frames[split..]).expect("suffix"));
            got.extend(decoder.finish().expect("finish"));
            assert_eq!(got, expected);
        }
        let mut invalid = SseDecoder::new(SseLimits::default());
        assert!(matches!(
            invalid.push(b"data: \xFF\n\n"),
            Err(SseError::InvalidUtf8)
        ));
        assert!(matches!(
            invalid.push(b"data: more\n\n"),
            Err(SseError::AlreadyFailed)
        ));
        let mut invalid_at_finish = SseDecoder::new(SseLimits::default());
        assert_eq!(
            invalid_at_finish.push(b"data: ok\n").unwrap(),
            [] as [SseMessage; 0]
        );
        assert!(matches!(
            invalid_at_finish.finish(),
            Ok(messages) if messages.len() == 1 && messages[0].data() == "ok"
        ));
    }

    #[test]
    fn cr_lf_and_crlf_line_endings_are_equivalent() {
        let lf = b"data: a\n\ndata: b\n\n";
        let cr = b"data: a\r\rdata: b\r\r";
        let crlf = b"data: a\r\n\r\ndata: b\r\n\r\n";
        let mut lf_decoder = SseDecoder::new(SseLimits::default());
        let expected = lf_decoder.push(lf).expect("lf");
        assert_eq!(expected.len(), 2);
        for frames in [cr.as_slice(), crlf.as_slice()] {
            let mut decoder = SseDecoder::new(SseLimits::default());
            assert_eq!(decoder.push(frames).expect("push"), expected);
        }
    }

    #[test]
    fn comments_and_empty_dispatch_without_data_are_dropped() {
        let mut decoder = SseDecoder::new(SseLimits::default());
        let messages = decoder
            .push(b": keep-alive\nevent: only\n\ndata: real\n\n")
            .expect("push");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].data(), "real");
    }

    #[test]
    fn event_names_are_not_diagnostics() {
        let mut decoder = SseDecoder::new(SseLimits::default());
        decoder.push(b"event: private-marker\ndata: x\n").unwrap();
        assert!(!format!("{decoder:?}").contains("private-marker"));
        let frames = decoder.push(b"\n").unwrap();
        assert!(!format!("{frames:?}").contains("private-marker"));
    }

    #[test]
    fn line_byte_limit_is_enforced() {
        let mut decoder = SseDecoder::new(SseLimits {
            max_line_bytes: 8,
            max_event_bytes: 1024,
        });
        assert!(matches!(
            decoder.push(b"data: 123456789\n"),
            Err(SseError::ResourceLimit("SSE line bytes"))
        ));
    }
}
