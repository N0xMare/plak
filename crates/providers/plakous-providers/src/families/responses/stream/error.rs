use crate::families::responses::{ResponsesFieldError, ResponsesLifecycleError};
use crate::transport::SseError;

use crate::families::responses::response::{
    ResponsesHostDecodeError, ResponsesProviderError, ResponsesResponse,
};

use super::ResponsesStreamEventKind;

/// Concrete Responses stream host failure (redaction-safe and provider-neutral).
#[derive(Clone, Copy, Debug, Eq, thiserror::Error, PartialEq)]
#[non_exhaustive]
pub enum ResponsesFamilyStreamError {
    /// Invalid UTF-8 in SSE framing.
    #[error("invalid UTF-8 in Responses stream")]
    InvalidUtf8,
    /// Malformed JSON payload.
    #[error("malformed Responses JSON event")]
    InvalidJson,
    /// A required or documented field was invalid.
    #[error("invalid Responses event field: {0}")]
    InvalidField(&'static str),
    /// Event name and JSON type differed.
    #[error("Responses SSE event name does not match JSON type")]
    EventNameMismatch,
    /// Sequence policy failed.
    #[error("Responses sequence policy failed")]
    InvalidSequence,
    /// Shared item/content/tool lifecycle failed.
    #[error("Responses lifecycle failed")]
    InvalidLifecycle,
    /// Shared lifecycle failed with one static redaction-safe reason.
    #[error("Responses lifecycle failed: {0}")]
    Lifecycle(&'static str),
    /// The response stopped at its output bound with an item still open, so
    /// the item never became output.
    #[error("Responses stream stopped at the output bound with an unfinished item")]
    OutputBoundReached,
    /// Event arrived after a typed terminal.
    #[error("Responses event arrived after terminal")]
    EventAfterTerminal,
    /// EOF arrived inside an unfinished frame.
    #[error("truncated Responses SSE frame")]
    Truncated,
    /// Required typed terminal was absent.
    #[error("Responses stream omitted a typed terminal")]
    MissingTerminal,
    /// Required trailing DONE marker was absent or invalid.
    #[error("Responses DONE marker policy failed")]
    DonePolicy,
    /// A declared event surface was not admitted.
    #[error("Responses event surface is not admitted: {0}")]
    Unsupported(&'static str),
    /// A configured resource bound was exceeded.
    #[error("Responses stream resource limit exceeded: {0}")]
    ResourceLimit(&'static str),
    /// Decoder is already terminally failed.
    #[error("Responses decoder already failed")]
    DecoderFailed,
}

impl From<ResponsesFieldError> for ResponsesFamilyStreamError {
    fn from(error: ResponsesFieldError) -> Self {
        match error {
            ResponsesFieldError::Missing { field } | ResponsesFieldError::Invalid { field } => {
                Self::InvalidField(field)
            }
        }
    }
}

impl From<ResponsesHostDecodeError> for ResponsesFamilyStreamError {
    fn from(error: ResponsesHostDecodeError) -> Self {
        match error {
            ResponsesHostDecodeError::MissingField(field)
            | ResponsesHostDecodeError::InvalidField(field) => Self::InvalidField(field),
            ResponsesHostDecodeError::ResourceLimit(resource) => Self::ResourceLimit(resource),
            ResponsesHostDecodeError::InvalidUsageAccounting => {
                Self::InvalidField("usage accounting")
            }
        }
    }
}

/// Concrete typed event emitted by [`ResponsesFamilySseDecoder`](super::ResponsesFamilySseDecoder).
pub type ResponsesFamilyStreamEvent =
    ResponsesStreamEventKind<ResponsesResponse, ResponsesProviderError>;

impl From<ResponsesLifecycleError> for ResponsesFamilyStreamError {
    fn from(error: ResponsesLifecycleError) -> Self {
        match error {
            ResponsesLifecycleError::InvalidLifecycle { reason } => {
                ResponsesFamilyStreamError::Lifecycle(reason)
            }
            ResponsesLifecycleError::BindingMismatch => {
                ResponsesFamilyStreamError::Lifecycle("response lifecycle binding mismatch")
            }
            ResponsesLifecycleError::OutputBoundReached => {
                ResponsesFamilyStreamError::OutputBoundReached
            }
            ResponsesLifecycleError::MissingField { field }
            | ResponsesLifecycleError::InvalidField { field } => {
                ResponsesFamilyStreamError::InvalidField(field)
            }
        }
    }
}

impl From<SseError> for ResponsesFamilyStreamError {
    fn from(error: SseError) -> Self {
        match error {
            SseError::InvalidUtf8 => Self::InvalidUtf8,
            SseError::ResourceLimit("SSE line bytes" | "SSE event bytes") => {
                Self::ResourceLimit("SSE frame bytes")
            }
            SseError::ResourceLimit(resource) => Self::ResourceLimit(resource),
            SseError::AlreadyFailed => Self::DecoderFailed,
        }
    }
}
