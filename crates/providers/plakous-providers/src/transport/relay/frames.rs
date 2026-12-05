//! A relayed response body: the relay frames after the upstream head.

use crate::gateway::protocol::frame::{Frame, FrameDecoder, FrameError, MAX_DATA_BYTES, RelayEnd};
use bytes::Bytes;

#[cfg(target_arch = "wasm32")]
use super::timeout_at;
use super::{HopBody, header_map, kind_from_wire};
use crate::transport::{
    ErrorKind, Failure, HeaderMap, LimitKind, Phase, StatusCode, TransmissionFact,
};
#[cfg(target_arch = "wasm32")]
use crate::transport::{ExchangeControl, Limits, control::Instant};

/// The provider response head and its decoded relay stream.
pub struct RelayResponse {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) frames: RelayFrames,
    #[cfg(target_arch = "wasm32")]
    pub(super) control: ExchangeControl,
    #[cfg(target_arch = "wasm32")]
    pub(super) limits: Limits,
}

#[cfg(target_arch = "wasm32")]
impl RelayResponse {
    /// The upstream status.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// The upstream response headers.
    #[must_use]
    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Reads one frame. EOF is successful only after a complete End.
    pub async fn next_frame(&mut self) -> Option<Result<RelayBodyFrame, Failure>> {
        if self.frames.is_closed() {
            return None;
        }
        let idle_deadline = Instant::now() + self.limits.response_body_timeout;
        let deadline = self
            .control
            .body_deadline()
            .map_or(idle_deadline, |hard| hard.min(idle_deadline));
        let next = tokio::select! {
            biased;
            () = self.control.cancellation().cancelled() => Some(Err(ErrorKind::Cancelled)),
            read = timeout_at(deadline, self.frames.next()) => {
                read.unwrap_or(Some(Err(ErrorKind::DeadlineExceeded)))
            }
        };
        let result = next?.and_then(|frame| {
            match &frame {
                RelayBodyFrame::Data(bytes)
                    if bytes.len() > self.limits.max_response_chunk_bytes =>
                {
                    return Err(ErrorKind::LimitExceeded(LimitKind::ResponseChunkBytes));
                }
                RelayBodyFrame::Trailers(headers) => {
                    super::validate_response_headers(headers, &self.limits)?
                }
                RelayBodyFrame::Data(_) => {}
            }
            Ok(frame)
        });
        if result.is_err() {
            self.frames.close().await;
        }
        Some(result.map_err(|kind| {
            Failure::new(
                Phase::ResponseBody,
                TransmissionFact::MayHaveTransmitted,
                kind,
            )
        }))
    }
}

/// An upstream body frame decoded from the relay stream.
pub enum RelayBodyFrame {
    /// Response data.
    Data(Bytes),
    /// Response trailers.
    Trailers(HeaderMap),
}

/// The frames of one relay response, decoded as they arrive.
pub(super) struct RelayFrames {
    hop: Option<HopBody>,
    decoder: FrameDecoder,
    pending: Bytes,
    /// The hop drops before the next body frame.
    cut: bool,
}

impl RelayFrames {
    pub(super) const fn new(hop: HopBody, decoder: FrameDecoder) -> Self {
        Self {
            hop: Some(hop),
            decoder,
            pending: Bytes::new(),
            cut: false,
        }
    }

    /// Drops the hop before the next body frame, as a lost connection does.
    pub(super) const fn cut(&mut self) {
        self.cut = true;
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) const fn is_closed(&self) -> bool {
        self.hop.is_none()
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) async fn close(&mut self) {
        if let Some(hop) = self.hop.take() {
            hop.close().await;
        }
    }

    /// The first frame: the upstream head, or an `End` before it. Every break
    /// before the head is a lost response after possible transmission.
    pub(super) async fn first(&mut self) -> Result<Frame, Failure> {
        let lost = |kind| {
            Failure::new(
                Phase::ResponseHead,
                TransmissionFact::MayHaveTransmitted,
                kind,
            )
        };
        loop {
            match self.decoder.next_frame() {
                Ok(Some(frame)) => return Ok(frame),
                Ok(None) => {}
                Err(error) => return Err(lost(frame_error_kind(error))),
            }
            match self.pull().await {
                Ok(()) => {}
                Err(kind) => return Err(lost(kind)),
            }
        }
    }

    /// The next upstream body frame; `None` after `End{complete}` and the
    /// relay body's own clean end. Cancel-safe: a frame is consumed only when
    /// it is returned.
    pub(super) async fn next(&mut self) -> Option<Result<RelayBodyFrame, ErrorKind>> {
        self.hop.as_ref()?;
        if self.cut {
            self.hop = None;
            return Some(Err(ErrorKind::Io));
        }
        loop {
            match self.decoder.next_frame() {
                Ok(Some(Frame::Data(data))) => {
                    return Some(Ok(RelayBodyFrame::Data(Bytes::from(data.bytes))));
                }
                Ok(Some(Frame::Trailers(trailers))) => {
                    return Some(
                        header_map(&trailers.headers)
                            .map(RelayBodyFrame::Trailers)
                            .ok_or(ErrorKind::InvalidResponse),
                    );
                }
                Ok(Some(Frame::End(RelayEnd::Complete {}))) => return self.finish().await,
                Ok(Some(Frame::End(RelayEnd::UpstreamFailed { kind, timeout, .. }))) => {
                    self.hop = None;
                    return Some(Err(if timeout {
                        ErrorKind::DeadlineExceeded
                    } else {
                        kind_from_wire(kind)
                    }));
                }
                Ok(Some(
                    Frame::End(RelayEnd::Cancelled {} | RelayEnd::GatewayFailed {})
                    | Frame::Head(_),
                )) => {
                    self.hop = None;
                    return Some(Err(ErrorKind::Protocol));
                }
                Ok(None) => {}
                Err(error) => {
                    self.hop = None;
                    return Some(Err(frame_error_kind(error)));
                }
            }
            if let Err(kind) = self.pull().await {
                self.hop = None;
                return Some(Err(kind));
            }
        }
    }

    /// Reads relay bytes into the decoder.
    async fn pull(&mut self) -> Result<(), ErrorKind> {
        let hop = self.hop.as_mut().ok_or(ErrorKind::Protocol)?;
        if !self.pending.is_empty() {
            let bytes = self
                .pending
                .split_to(self.pending.len().min(MAX_DATA_BYTES));
            return self.decoder.push(&bytes).map_err(frame_error_kind);
        }
        match Box::pin(hop.next_chunk()).await {
            Some(Ok(mut bytes)) if matches!(hop, HopBody::Http(_)) => {
                // One Fetch chunk can contain several protocol frames.
                let input = bytes.split_to(bytes.len().min(MAX_DATA_BYTES));
                self.pending = bytes;
                self.decoder.push(&input).map_err(frame_error_kind)
            }
            Some(Ok(bytes)) => self.decoder.push(&bytes).map_err(frame_error_kind),
            Some(Err(failure)) => Err(failure.kind()),
            None => Err(ErrorKind::Protocol),
        }
    }

    /// After `End{complete}`: the relay body must end with nothing after it.
    async fn finish(&mut self) -> Option<Result<RelayBodyFrame, ErrorKind>> {
        let mut hop = self.hop.take()?;
        if !self.pending.is_empty() {
            return Some(Err(ErrorKind::Protocol));
        }
        loop {
            match Box::pin(hop.next_chunk()).await {
                None => {
                    return self
                        .decoder
                        .finish()
                        .err()
                        .map(|error| Err(frame_error_kind(error)));
                }
                Some(Ok(bytes)) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    return Some(Err(ErrorKind::Protocol));
                }
                Some(Err(failure)) => return Some(Err(failure.kind())),
            }
        }
    }
}

const fn frame_error_kind(error: FrameError) -> ErrorKind {
    match error {
        FrameError::ResponseTooLarge => ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes),
        _ => ErrorKind::Protocol,
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl crate::transport::native::hooks::FrameSource for RelayFrames {
    fn frame(
        &mut self,
    ) -> crate::transport::native::hooks::HookFuture<
        '_,
        Option<Result<http_body::Frame<Bytes>, ErrorKind>>,
    > {
        Box::pin(async {
            self.next().await.map(|result| {
                result.map(|frame| match frame {
                    RelayBodyFrame::Data(bytes) => http_body::Frame::data(bytes),
                    RelayBodyFrame::Trailers(headers) => http_body::Frame::trailers(headers),
                })
            })
        })
    }
}
