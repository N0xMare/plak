//! A relayed response body: the relay frames after the upstream head.

use crate::gateway::protocol::frame::{Frame, FrameDecoder, FrameError, MAX_DATA_BYTES, RelayEnd};
use bytes::Bytes;

use super::resume::Live;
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

    #[cfg(feature = "exchange")]
    pub(crate) fn redacted_headers(&self) -> crate::transport::Headers {
        crate::transport::Headers::new(self.headers.clone())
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
            if self.control.cancellation().is_cancelled() {
                self.frames.cancel().await;
            }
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

    /// Detaches, sending owner cancellation only if the shared token is cancelled.
    pub async fn close(mut self) {
        if self.control.cancellation().is_cancelled() {
            self.frames.cancel().await;
        }
        self.frames.close().await;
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
    live: Option<Live>,
}

impl RelayFrames {
    pub(super) const fn new(hop: HopBody, decoder: FrameDecoder, live: Option<Live>) -> Self {
        Self {
            hop: Some(hop),
            decoder,
            pending: Bytes::new(),
            cut: false,
            live,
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

    async fn cancel(&mut self) {
        if let Some(live) = self.live.take() {
            let _ = live.cancel().await;
        }
    }

    pub(super) async fn cancel_head(&mut self, failure: Failure) -> Failure {
        match self.live.take() {
            Some(live) => live.cancel_head(failure).await,
            None => failure,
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
            match self.pull(false).await {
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
            self.cut = false;
            if !self.reattach(true).await {
                return Some(Err(ErrorKind::Io));
            }
        }
        if self.decoder.is_ended() {
            return self.finish().await;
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
            if let Err(kind) = self.pull(true).await {
                self.hop = None;
                return Some(Err(kind));
            }
        }
    }

    /// Reads relay bytes into the decoder.
    async fn pull(&mut self, after_head: bool) -> Result<(), ErrorKind> {
        if !self.pending.is_empty() {
            let bytes = self
                .pending
                .split_to(self.pending.len().min(MAX_DATA_BYTES));
            return self.decoder.push(&bytes).map_err(frame_error_kind);
        }
        let mut original_loss = None;
        loop {
            let hop = self.hop.as_mut().ok_or(ErrorKind::Protocol)?;
            let kind = match Box::pin(hop.next_chunk()).await {
                Some(Ok(mut bytes)) => {
                    // Carrier chunk boundaries need not align with frames.
                    let input = bytes.split_to(bytes.len().min(MAX_DATA_BYTES));
                    self.pending = bytes;
                    return self.decoder.push(&input).map_err(frame_error_kind);
                }
                Some(Err(failure)) => failure.kind(),
                None => ErrorKind::Protocol,
            };
            if !matches!(kind, ErrorKind::Io | ErrorKind::Protocol)
                || !self.reattach(after_head).await
            {
                return Err(original_loss.unwrap_or(kind));
            }
            original_loss.get_or_insert(kind);
        }
    }

    async fn reattach(&mut self, after_head: bool) -> bool {
        self.hop = None;
        let Some(live) = &mut self.live else {
            return false;
        };
        self.pending = Bytes::new();
        self.decoder.discard_partial();
        self.hop = live
            .attach(self.decoder.cursor(), after_head)
            .await
            .map(|response| response.body);
        self.hop.is_some()
    }

    /// After `End{complete}`: the relay body must end with nothing after it.
    async fn finish(&mut self) -> Option<Result<RelayBodyFrame, ErrorKind>> {
        if !self.pending.is_empty() {
            self.hop = None;
            return Some(Err(ErrorKind::Protocol));
        }
        loop {
            let hop = self.hop.as_mut()?;
            match Box::pin(hop.next_chunk()).await {
                None => {
                    self.hop = None;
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
                    self.hop = None;
                    return Some(Err(ErrorKind::Protocol));
                }
                Some(Err(failure)) => {
                    let kind = failure.kind();
                    if matches!(kind, ErrorKind::Io | ErrorKind::Protocol)
                        && self.decoder.finish().is_ok()
                        && self.reattach(true).await
                    {
                        continue;
                    }
                    self.hop = None;
                    return Some(Err(kind));
                }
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
    fn requires_end(&self) -> bool {
        self.live.is_some()
    }

    fn cancel(&mut self) -> crate::transport::native::hooks::HookFuture<'_, ()> {
        Box::pin(Self::cancel(self))
    }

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
