use std::time::Duration;

/// Strict memory and phase-time bounds for physical exchanges.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Maximum number of caller-supplied request header values.
    pub max_request_headers: usize,
    /// Maximum encoded bytes in caller-supplied request headers.
    pub max_request_header_bytes: usize,
    /// Maximum buffered request body bytes.
    pub max_request_body_bytes: usize,
    /// Maximum number of response head or trailer values.
    pub max_response_headers: usize,
    /// Maximum encoded response head or trailer bytes.
    pub max_response_header_bytes: usize,
    /// Maximum bytes yielded by one response data frame.
    pub max_response_chunk_bytes: usize,
    /// Maximum total response body bytes.
    pub max_response_body_bytes: usize,
    /// Maximum DNS resolution time, further capped by the exchange deadline.
    pub resolution_timeout: Duration,
    /// Maximum TCP connection time, further capped by the exchange deadline.
    pub connect_timeout: Duration,
    /// Maximum TLS and HTTP connection negotiation time.
    pub tls_timeout: Duration,
    /// Maximum time without H1 stream-accepted writes or H2 body consumption.
    /// H1 uses TLS, or plain TCP for loopback HTTP origins. The final flush must
    /// finish within the idle bound measured from the last accepted write.
    /// Further capped by the exchange deadline.
    pub request_write_idle_timeout: Duration,
    /// Maximum time from H1 request flush (H2 consumption) to a complete response head.
    pub response_head_timeout: Duration,
    /// Maximum idle time for each caller-driven response-body pull.
    pub response_body_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_request_headers: 64,
            max_request_header_bytes: 32 * 1_024,
            max_request_body_bytes: 8 * 1_024 * 1_024,
            max_response_headers: 128,
            max_response_header_bytes: 64 * 1_024,
            max_response_chunk_bytes: 1024 * 1_024,
            max_response_body_bytes: 32 * 1_024 * 1_024,
            resolution_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(10),
            tls_timeout: Duration::from_secs(10),
            request_write_idle_timeout: Duration::from_secs(30),
            response_head_timeout: Duration::from_secs(30),
            response_body_timeout: Duration::from_secs(30),
        }
    }
}

/// Silence a streaming model exchange may hold before its response head or
/// between response-body frames.
pub const STREAMING_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

impl Limits {
    /// Limits for a streaming model exchange: response-head and per-pull
    /// response-body waits are [`STREAMING_IDLE_TIMEOUT`] rather than the
    /// 30-second REST stall, because reasoning and compaction routinely go
    /// quiet longer than that between SSE frames.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        doc = "Pair it with [`ExchangeControl::streaming`](crate::transport::ExchangeControl::streaming) so the body idle bound restarts on every frame with no absolute cap on a stream that keeps making progress."
    )]
    #[must_use]
    pub fn for_streaming_inference() -> Self {
        Self {
            // Match the prepared wire bound, including e.g. base64 images and
            // the rest of their serialized inference request.
            max_request_body_bytes: 32_000_000,
            response_head_timeout: STREAMING_IDLE_TIMEOUT,
            response_body_timeout: STREAMING_IDLE_TIMEOUT,
            ..Self::default()
        }
    }
}
