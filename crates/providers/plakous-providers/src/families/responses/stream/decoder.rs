//! One failed-state latch and one event budget cover fragments and residual EOF.

use crate::families::responses::dialect::{
    DoneMarkerDecision, FinishPolicy, SequencePolicy, SequenceState, TerminalPolicy,
    decide_done_marker, terminal_finish_ok, validate_next_sequence,
};
use crate::families::responses::json_fields::optional_u64_fields;
use crate::transport::{SseDecoder, SseMessage};
use serde_json::Value;

use super::{
    ResponsesFamilyStreamError as Error, ResponsesFamilyStreamEvent as Event, ResponsesJsonPolicy,
    ResponsesLifecycle, ResponsesStreamDialectData, ResponsesStreamLimits, bom::BomLead,
    framing::is_comment_only_unfinished, parse_unique_json_value,
};

/// Incremental Responses SSE decoder, including native item correlation.
#[cfg_attr(test, derive(Clone))]
pub struct ResponsesFamilySseDecoder {
    pub(super) data: ResponsesStreamDialectData,
    pub(super) lifecycle: ResponsesLifecycle,
    sse: SseDecoder,
    sequence: SequenceState,
    typed_terminal_seen: bool,
    done_marker_seen: bool,
    failed: bool,
    total_bytes: usize,
    event_count: usize,
    limits: ResponsesStreamLimits,
    bom_lead: BomLead,
}

impl std::fmt::Debug for ResponsesFamilySseDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesFamilySseDecoder")
            .field("profile", &self.data.profile)
            .field("typed_terminal_seen", &self.typed_terminal_seen)
            .field("done_marker_seen", &self.done_marker_seen)
            .field("failed", &self.failed)
            .field("total_bytes", &self.total_bytes)
            .field("event_count", &self.event_count)
            .finish_non_exhaustive()
    }
}

impl ResponsesFamilySseDecoder {
    /// Creates a decoder from immutable admitted family/dialect data.
    #[must_use]
    pub fn new(data: ResponsesStreamDialectData, limits: ResponsesStreamLimits) -> Self {
        Self {
            lifecycle: ResponsesLifecycle::new(data.lifecycle),
            bom_lead: BomLead::for_policy(data.profile.bom()),
            data,
            sse: SseDecoder::new(limits.sse_limits()),
            sequence: SequenceState::new(),
            typed_terminal_seen: false,
            done_marker_seen: false,
            failed: false,
            total_bytes: 0,
            event_count: 0,
            limits,
        }
    }

    /// Returns all completed events or permanently fails on invalid input.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>, Error> {
        self.decode(Some(bytes))
    }

    /// Dispatches residual frames when admitted and enforces the terminal policy.
    pub fn finish(&mut self) -> Result<Vec<Event>, Error> {
        self.decode(None)
    }

    fn decode(&mut self, bytes: Option<&[u8]>) -> Result<Vec<Event>, Error> {
        if self.failed {
            return Err(Error::DecoderFailed);
        }
        let mut events = Vec::new();
        if self.data.typed_terminal_cutoff && self.typed_terminal_seen {
            return Ok(events);
        }
        self.failed = true;
        match bytes {
            // Stop framing at the physical line containing the typed terminal.
            // Even malformed or over-budget trailers must not affect that result.
            Some(bytes) if self.data.typed_terminal_cutoff => {
                for line in bytes.split_inclusive(|byte| matches!(byte, b'\r' | b'\n')) {
                    self.feed(line, &mut events)?;
                    if self.typed_terminal_seen {
                        break;
                    }
                }
            }
            Some(bytes) => self.feed(bytes, &mut events)?,
            None => self.eof(&mut events)?,
        }
        self.failed = false;
        Ok(events)
    }

    fn feed(&mut self, bytes: &[u8], events: &mut Vec<Event>) -> Result<(), Error> {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if self.total_bytes > self.limits.max_total_bytes() {
            return Err(Error::ResourceLimit("total stream bytes"));
        }
        let Some(feed) = self.bom_lead.take_bytes_after_bom(bytes) else {
            return Ok(());
        };
        let messages = self.sse.push(&feed)?;
        let closed = match self.data.profile.terminal() {
            TerminalPolicy::Only => self.typed_terminal_seen,
            TerminalPolicy::ThenDone => self.done_marker_seen,
            TerminalPolicy::OptionalDone => false,
        };
        if closed && (!messages.is_empty() || self.unfinished()) {
            return Err(Error::EventAfterTerminal);
        }
        self.dispatch(&messages, events)
    }

    fn unfinished(&self) -> bool {
        self.sse.has_undelivered_event() || !is_comment_only_unfinished(self.sse.unfinished_line())
    }

    fn eof(&mut self, events: &mut Vec<Event>) -> Result<(), Error> {
        if self.bom_lead.has_pending_bytes() {
            return Err(Error::Truncated);
        }
        match self.data.profile.finish() {
            FinishPolicy::BlankLineClosed if self.unfinished() => return Err(Error::Truncated),
            FinishPolicy::BlankLineClosed => (),
            FinishPolicy::AutoDispatchResidual => {
                let residual = self.sse.finish()?;
                self.dispatch(&residual, events)?;
            }
        }
        if !self.typed_terminal_seen {
            return Err(Error::MissingTerminal);
        }
        if !terminal_finish_ok(
            self.data.profile.terminal(),
            self.typed_terminal_seen,
            self.done_marker_seen,
        ) {
            return Err(Error::DonePolicy);
        }
        Ok(())
    }

    fn dispatch(&mut self, messages: &[SseMessage], events: &mut Vec<Event>) -> Result<(), Error> {
        for message in messages {
            let data = message.data();
            if data.is_empty() && message.event().is_none() {
                continue;
            }
            if data == "[DONE]" {
                if decide_done_marker(
                    self.data.profile.terminal(),
                    self.typed_terminal_seen,
                    self.done_marker_seen,
                ) != DoneMarkerDecision::Accept
                {
                    return Err(Error::DonePolicy);
                }
                self.done_marker_seen = true;
                continue;
            }
            if self.typed_terminal_seen {
                return Err(Error::EventAfterTerminal);
            }
            let value: Value = serde_json::from_str(data).map_err(|_| Error::InvalidJson)?;
            if let Some(object) = value.as_object() {
                let policy = self.data.profile.sequence();
                let sequence = match policy {
                    SequencePolicy::RequiredStrict => {
                        object.get("sequence_number").and_then(Value::as_u64)
                    }
                    SequencePolicy::OptionalMonotonic { fields } => {
                        optional_u64_fields(object, fields)?
                    }
                };
                validate_next_sequence(policy, &mut self.sequence, sequence)
                    .map_err(|_| Error::InvalidSequence)?;
            }
            // Preserve sequence-error precedence for duplicate-member input.
            let value = match self.data.json_policy {
                ResponsesJsonPolicy::UniqueMembers => {
                    parse_unique_json_value(data).map_err(|_| Error::InvalidJson)?
                }
                ResponsesJsonPolicy::Standard => value,
            };
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidField("type"))?;
            if message
                .event()
                .is_some_and(|name| !name.is_empty() && name != kind)
            {
                return Err(Error::EventNameMismatch);
            }
            let event = self.parse_event(&value)?;
            self.event_count = self.event_count.saturating_add(1);
            if self.event_count > self.limits.max_events() {
                return Err(Error::ResourceLimit("SSE events"));
            }
            self.typed_terminal_seen = event.is_terminal();
            events.push(event);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "literal stream fixtures")]
mod tests;
