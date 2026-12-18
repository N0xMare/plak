//! Stream / complete-response resource limits shared by Responses-family dialects.

use std::time::Duration;

/// Hard limits for one Responses-family SSE decode operation.
///
/// Frame limits are applied to both physical SSE lines and joined event data
/// (same policy as current commercial dialect decoders).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesStreamLimits {
    /// Maximum bytes in one SSE line or joined event frame.
    pub max_frame_bytes: usize,
    /// Maximum total bytes accepted for one stream operation.
    pub max_total_bytes: usize,
    /// Maximum decoded JSON events (excludes `[DONE]` and empty frames).
    pub max_events: usize,
}

impl ResponsesStreamLimits {
    /// Creates limits with the given positive values.
    ///
    /// # Errors
    ///
    /// Returns [`ResponsesStreamLimitError::Invalid`] when any limit is zero or
    /// `max_frame_bytes` exceeds `max_total_bytes`.
    pub const fn new(
        max_frame_bytes: usize,
        max_total_bytes: usize,
        max_events: usize,
    ) -> Result<Self, ResponsesStreamLimitError> {
        if max_frame_bytes == 0
            || max_total_bytes == 0
            || max_events == 0
            || max_frame_bytes > max_total_bytes
        {
            return Err(ResponsesStreamLimitError::Invalid);
        }
        Ok(Self {
            max_frame_bytes,
            max_total_bytes,
            max_events,
        })
    }

    /// Returns the maximum frame (line / event) byte budget.
    #[must_use]
    pub const fn max_frame_bytes(self) -> usize {
        self.max_frame_bytes
    }

    /// Returns the maximum total stream byte budget.
    #[must_use]
    pub const fn max_total_bytes(self) -> usize {
        self.max_total_bytes
    }

    /// Returns the maximum decoded JSON event count.
    #[must_use]
    pub const fn max_events(self) -> usize {
        self.max_events
    }

    /// Converts these limits into shared SSE framing limits.
    #[must_use]
    pub(crate) const fn sse_limits(self) -> crate::transport::SseLimits {
        crate::transport::SseLimits {
            max_line_bytes: self.max_frame_bytes,
            max_event_bytes: self.max_frame_bytes,
        }
    }
}

impl Default for ResponsesStreamLimits {
    fn default() -> Self {
        Self {
            max_frame_bytes: 2 * 1024 * 1024,
            max_total_bytes: 16 * 1024 * 1024,
            max_events: 100_000,
        }
    }
}

/// The dispatch bounds of a Responses route that overrides the default: the
/// timeout up to each response head, the live event channel and the stream
/// limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponsesHttpConfig {
    operation_timeout: Duration,
    event_channel_capacity: usize,
    responses_limits: ResponsesStreamLimits,
}

impl Default for ResponsesHttpConfig {
    fn default() -> Self {
        Self {
            operation_timeout: Duration::from_secs(120),
            event_channel_capacity: 64,
            responses_limits: ResponsesStreamLimits::default(),
        }
    }
}

impl ResponsesHttpConfig {
    /// Explicit nonzero bounds.
    ///
    /// # Errors
    /// Returns [`ResponsesStreamLimitError::Invalid`] for a zero timeout or
    /// capacity.
    pub fn new(
        operation_timeout: Duration,
        event_channel_capacity: usize,
        responses_limits: ResponsesStreamLimits,
    ) -> Result<Self, ResponsesStreamLimitError> {
        if operation_timeout.is_zero() || event_channel_capacity == 0 {
            return Err(ResponsesStreamLimitError::Invalid);
        }
        Ok(Self {
            operation_timeout,
            event_channel_capacity,
            responses_limits,
        })
    }

    /// The dispatch timeout: it bounds preflight, retry waits and each
    /// exchange up to its response head, never a streaming body.
    #[must_use]
    pub const fn operation_timeout(self) -> Duration {
        self.operation_timeout
    }

    /// The live event channel capacity.
    #[must_use]
    pub const fn event_channel_capacity(self) -> usize {
        self.event_channel_capacity
    }

    /// The stream bounds.
    #[must_use]
    pub const fn responses_limits(self) -> ResponsesStreamLimits {
        self.responses_limits
    }
}

impl From<ResponsesHttpConfig> for crate::dispatch::DispatchLimits {
    fn from(config: ResponsesHttpConfig) -> Self {
        Self {
            head_timeout: config.operation_timeout,
            channel_capacity: config.event_channel_capacity,
            sse: config.responses_limits.sse_limits(),
            max_bytes: config.responses_limits.max_total_bytes(),
            max_events: config.responses_limits.max_events(),
            ..Self::default()
        }
    }
}

/// Invalid [`ResponsesStreamLimits`] or [`ResponsesHttpConfig`] bounds.
#[derive(Clone, Copy, Debug, Eq, thiserror::Error, PartialEq)]
#[non_exhaustive]
pub enum ResponsesStreamLimitError {
    /// A limit was zero or the frame limit exceeded the total byte limit.
    #[error("Responses stream limits must be positive and frame bytes cannot exceed total bytes")]
    Invalid,
}
