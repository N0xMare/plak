use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Response as WireResponse, Version};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;

use crate::transport::ExchangeTerminal;
use crate::transport::observation::Observation;
use crate::transport::response_fields::{content_length, validate_response_headers};
use crate::transport::{
    Bytes as PublicBytes, ConnectionUse, ErrorKind, ExchangeControl, Failure, Headers, LimitKind,
    Phase, RequestError, StatusCode, TransmissionFact, WireProtocol,
};

use super::{
    BodySource, ConnectionTask, Limits, RequestProgress, Response, ResponseBody,
    body_pull_deadline, fixed_phase_deadline,
};

impl Response {
    /// Returns the wire status without interpreting it.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// Returns the negotiated response HTTP version.
    #[must_use]
    pub const fn version(&self) -> Version {
        self.version
    }

    /// Returns bounded, redaction-marked response headers.
    #[must_use]
    pub const fn headers(&self) -> &Headers {
        &self.headers
    }

    /// Connection metadata, absent for responses injected without a connection.
    #[must_use]
    pub const fn connection_use(&self) -> Option<ConnectionUse> {
        self.connection
    }

    /// Consumes the response and returns its pull-driven body.
    #[must_use]
    pub fn into_body(self) -> ResponseBody {
        self.body
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Response")
            .field("status", &self.status)
            .field("version", &self.version)
            .field("headers", &self.headers)
            .field("connection", &self.connection)
            .field("body", &self.body)
            .finish()
    }
}

impl ResponseBody {
    /// Pulls one bounded data chunk.
    ///
    /// Trailers are validated and consumed internally. `None` is returned only
    /// after a clean end of body. A failure is returned at most once.
    pub async fn next_chunk(&mut self) -> Option<Result<PublicBytes, Failure>> {
        if self.terminal {
            return None;
        }
        let result = self.next_chunk_inner().await;
        match &result {
            Some(Ok(bytes)) => {
                if !self.observation.chunk(bytes) {
                    let failure = self.fail(ErrorKind::Internal).await;
                    self.observation.finish(ExchangeTerminal::Failed(failure));
                    return Some(Err(failure));
                }
            }
            Some(Err(failure)) => {
                if !self.observation.finish(ExchangeTerminal::Failed(*failure)) {
                    return Some(Err(Failure::new(
                        failure.phase(),
                        failure.transmission(),
                        ErrorKind::Internal,
                    )
                    .with_connection_use(self.connection_use)));
                }
            }
            None => {
                if !self.observation.finish(ExchangeTerminal::Complete) {
                    return Some(Err(self.fail(ErrorKind::Internal).await));
                }
            }
        }
        result
    }

    async fn next_chunk_inner(&mut self) -> Option<Result<PublicBytes, Failure>> {
        if self.terminal {
            return None;
        }
        if self.control.cancellation().is_cancelled() {
            return Some(Err(self.fail(ErrorKind::Cancelled).await));
        }
        if self
            .control
            .body_deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Some(Err(self.fail(ErrorKind::DeadlineExceeded).await));
        }
        if let Some(mut pending) = self.pending.take() {
            if pending.len() > self.limits.max_response_chunk_bytes {
                let remainder = pending.split_off(self.limits.max_response_chunk_bytes);
                self.pending = Some(remainder);
            }
            return Some(Ok(pending));
        }
        loop {
            let deadline = body_pull_deadline(&self.control, self.limits.response_body_timeout);
            let cancellation = self.control.cancellation().clone();
            let frame = tokio::select! {
                () = cancellation.cancelled() => {
                    return Some(Err(self.fail(ErrorKind::Cancelled).await));
                }
                () = tokio::time::sleep_until(deadline) => {
                    return Some(Err(self.fail(ErrorKind::DeadlineExceeded).await));
                }
                frame = self.incoming.frame() => frame,
            };
            match frame {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => {
                        let Some(total) = self.bytes_seen.checked_add(data.len()) else {
                            return Some(Err(self
                                .fail(ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes))
                                .await));
                        };
                        self.bytes_seen = total;
                        if self.bytes_seen > self.limits.max_response_body_bytes {
                            return Some(Err(self
                                .fail(ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes))
                                .await));
                        }
                        let mut data = data;
                        if data.len() > self.limits.max_response_chunk_bytes {
                            let remainder = data.split_off(self.limits.max_response_chunk_bytes);
                            self.pending = Some(remainder);
                        }
                        return Some(Ok(data));
                    }
                    Err(frame) => match frame.into_trailers() {
                        Ok(trailers) => {
                            if let Err(kind) = validate_response_headers(&trailers, &self.limits) {
                                return Some(Err(self.fail(kind).await));
                            }
                        }
                        Err(_) => return Some(Err(self.fail(ErrorKind::Protocol).await)),
                    },
                },
                Some(Err(SourceError::Wire(error))) => {
                    let failure = self
                        .fail(ErrorKind::Protocol)
                        .await
                        .with_protocol_cause(&error);
                    return Some(Err(self.diagnose_failure(failure)));
                }
                Some(Err(SourceError::Hooked(kind))) => {
                    return Some(Err(self.fail(kind).await));
                }
                None => {
                    self.terminal = true;
                    return self
                        .connection
                        .abort_and_join()
                        .await
                        .err()
                        .map(|failure| Err(failure.with_connection_use(self.connection_use)));
                }
            }
        }
    }

    /// Stops and joins the owned connection task without consuming more bytes.
    ///
    /// # Errors
    ///
    /// Returns a cleanup [`Failure`] if an owned task panicked.
    pub async fn close(self) -> Result<(), Failure> {
        self.close_with_terminal(ExchangeTerminal::ClosedEarly)
            .await
    }

    /// Closes after the consumer has validated its protocol terminal.
    /// This only enriches observation; it grants no retry or task-success authority.
    ///
    /// # Errors
    /// Returns a cleanup or required-observation failure, just like [`Self::close`].
    pub async fn close_after_protocol_terminal(self) -> Result<(), Failure> {
        self.close_with_terminal(ExchangeTerminal::ProtocolComplete)
            .await
    }

    async fn close_with_terminal(mut self, terminal: ExchangeTerminal) -> Result<(), Failure> {
        if let BodySource::Hooked(source) = &mut self.incoming {
            if self.control.cancellation().is_cancelled() {
                source.cancel().await;
            } else if terminal == ExchangeTerminal::ProtocolComplete && source.requires_end() {
                while let Some(next) = self.next_chunk().await {
                    next?;
                }
            }
        }
        self.terminal = true;
        let result = self
            .connection
            .abort_and_join()
            .await
            .map_err(|failure| failure.with_connection_use(self.connection_use));
        let captured = self.observation.finish(match result {
            Ok(()) => terminal,
            Err(failure) => ExchangeTerminal::Failed(failure),
        });
        if result.is_ok() && !captured {
            return Err(Failure::new(
                Phase::Cleanup,
                TransmissionFact::MayHaveTransmitted,
                ErrorKind::Internal,
            )
            .with_connection_use(self.connection_use));
        }
        result
    }

    async fn fail(&mut self, kind: ErrorKind) -> Failure {
        self.terminal = true;
        if let BodySource::Hooked(source) = &mut self.incoming {
            if self.control.cancellation().is_cancelled() {
                source.cancel().await;
            }
            self.incoming = BodySource::Closed;
        }
        let _ = self.connection.abort_and_join().await;
        self.diagnose_failure(
            Failure::new(
                Phase::ResponseBody,
                TransmissionFact::MayHaveTransmitted,
                kind,
            )
            .with_wire_protocol(self.protocol)
            .with_connection_use(self.connection_use),
        )
    }

    fn diagnose_failure(&self, failure: Failure) -> Failure {
        self.request_progress
            .as_ref()
            .map_or(failure, |progress| progress.diagnose_failure(failure))
    }
}

impl fmt::Debug for ResponseBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponseBody")
            .field("bytes_seen", &self.bytes_seen)
            .field("terminal", &self.terminal)
            .finish_non_exhaustive()
    }
}

pub(super) fn response_wait_deadline(
    last_write_progress: Instant,
    completed: Option<Instant>,
    http2: bool,
    absolute: Instant,
    write_idle: Duration,
    response_head_timeout: Duration,
) -> (tokio::time::Instant, Phase) {
    let write_deadline = fixed_phase_deadline(absolute, last_write_progress, write_idle);
    let timely_completion = completed.filter(|completed| *completed <= write_deadline.into_std());
    match timely_completion {
        Some(completed) => (
            fixed_phase_deadline(absolute, completed, response_head_timeout),
            if http2 {
                Phase::RequestWriteOrResponseHead
            } else {
                Phase::ResponseHead
            },
        ),
        None => (
            write_deadline,
            if http2 {
                Phase::RequestWriteOrResponseHead
            } else {
                Phase::RequestWrite
            },
        ),
    }
}

pub(super) async fn wait_response<F>(
    response: F,
    mut connection: ConnectionTask,
    progress: Arc<RequestProgress>,
    control: &ExchangeControl,
    limits: &Limits,
) -> Result<(WireResponse<Incoming>, ConnectionTask), Failure>
where
    F: Future<Output = Result<WireResponse<Incoming>, hyper::Error>>,
{
    tokio::pin!(response);
    progress.start_write_clock(limits.request_write_idle_timeout);
    loop {
        // Register before reading completion so its notification cannot be lost.
        let completed = progress.completed.notified();
        tokio::pin!(completed);
        let complete = progress.is_complete();
        let (deadline, deadline_phase) = progress.response_deadline(control.deadline(), limits);
        let cancellation = control.cancellation().clone();
        tokio::select! {
            () = cancellation.cancelled() => {
                connection.abort_and_join().await?;
                return Err(Failure::new(
                    Phase::RequestWriteOrResponseHead,
                    TransmissionFact::MayHaveTransmitted,
                    ErrorKind::Cancelled,
                ));
            }
            () = tokio::time::sleep_until(deadline) => {
                // Progress or a timely flush may race the old idle timer.
                // Recorded times, not select ordering, own the deadline.
                // Progress after an expired idle budget cannot revive it.
                if progress.response_deadline(control.deadline(), limits) != (deadline, deadline_phase) {
                    continue;
                }
                connection.abort_and_join().await?;
                return Err(Failure::new(
                    deadline_phase,
                    TransmissionFact::MayHaveTransmitted,
                    ErrorKind::DeadlineExceeded,
                ));
            }
            () = &mut completed, if !complete => {}
            result = &mut response => {
                // A response becoming ready cannot revive an expired phase.
                // Re-read the flush timestamp: the old write timer may have
                // raced either a timely flush or this response's publication.
                let (deadline, phase) = progress.response_deadline(control.deadline(), limits);
                if tokio::time::Instant::now() >= deadline {
                    connection.abort_and_join().await?;
                    return Err(Failure::new(
                        phase,
                        TransmissionFact::MayHaveTransmitted,
                        ErrorKind::DeadlineExceeded,
                    ));
                }
                return match result {
                    Ok(response) => Ok((response, connection)),
                    Err(error) => {
                        connection.abort_and_join().await?;
                        let phase = if error.is_parse() {
                            Phase::ResponseHead
                        } else {
                            Phase::RequestWriteOrResponseHead
                        };
                        let transmission = if progress.consumed.load(Ordering::Acquire) {
                            TransmissionFact::MayHaveTransmitted
                        } else {
                            TransmissionFact::RequestIncomplete
                        };
                        Err(Failure::new(phase, transmission, ErrorKind::Protocol)
                            .with_protocol_cause(&error))
                    }
                }
            }
        }
    }
}

pub(super) async fn response_from_wire(
    response: WireResponse<Incoming>,
    mut connection: ConnectionTask,
    control: ExchangeControl,
    protocol: WireProtocol,
    connection_use: Option<ConnectionUse>,
    limits: &Limits,
) -> Result<Response, Failure> {
    let (parts, incoming) = response.into_parts();
    let head_failure = validate_response_version(parts.version)
        .err()
        .or_else(|| {
            validate_response_headers(&parts.headers, limits)
                .err()
                .map(|kind| {
                    Failure::new(
                        Phase::ResponseHead,
                        TransmissionFact::MayHaveTransmitted,
                        kind,
                    )
                })
        })
        .or_else(|| {
            (parts.status == StatusCode::SWITCHING_PROTOCOLS).then(|| {
                Failure::new(
                    Phase::ResponseHead,
                    TransmissionFact::MayHaveTransmitted,
                    ErrorKind::InvalidResponse,
                )
            })
        })
        .or_else(|| {
            content_length(&parts.headers)
                .filter(|length| {
                    *length > u64::try_from(limits.max_response_body_bytes).unwrap_or(u64::MAX)
                })
                .map(|_| {
                    Failure::new(
                        Phase::ResponseHead,
                        TransmissionFact::MayHaveTransmitted,
                        ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes),
                    )
                })
        });
    if let Some(failure) = head_failure {
        connection.abort_and_join().await?;
        return Err(failure);
    }
    let connection = connection.into_supervised(control.clone());
    Ok(Response {
        status: parts.status,
        version: parts.version,
        headers: Headers::new(parts.headers),
        connection: connection_use,
        body: ResponseBody::fresh(
            BodySource::Wire(incoming),
            connection,
            control,
            protocol,
            connection_use,
            limits,
        ),
    })
}

impl ResponseBody {
    /// An unread body from `incoming`.
    pub(super) fn fresh(
        incoming: BodySource,
        connection: ConnectionTask,
        control: ExchangeControl,
        protocol: WireProtocol,
        connection_use: Option<ConnectionUse>,
        limits: &Limits,
    ) -> Self {
        Self {
            observation: Observation::default(),
            incoming,
            connection,
            control,
            protocol,
            connection_use,
            request_progress: None,
            limits: limits.clone(),
            bytes_seen: 0,
            pending: None,
            terminal: false,
        }
    }
}

fn validate_response_version(version: Version) -> Result<(), Failure> {
    if matches!(
        version,
        Version::HTTP_10 | Version::HTTP_11 | Version::HTTP_2
    ) {
        Ok(())
    } else {
        Err(Failure::new(
            Phase::ResponseHead,
            TransmissionFact::MayHaveTransmitted,
            ErrorKind::InvalidResponse,
        ))
    }
}

pub(super) fn request_error_kind(error: &RequestError) -> ErrorKind {
    match error {
        RequestError::LimitExceeded(kind) => ErrorKind::LimitExceeded(*kind),
        _ => ErrorKind::Internal,
    }
}

/// Why a body source failed.
pub(super) enum SourceError {
    /// The HTTP connection failed.
    Wire(hyper::Error),
    /// A hooked source failed with this classification.
    Hooked(ErrorKind),
}

impl BodySource {
    /// The next body frame. Cancel-safe: nothing is consumed unless returned.
    pub(super) async fn frame(&mut self) -> Option<Result<http_body::Frame<Bytes>, SourceError>> {
        match self {
            Self::Wire(incoming) => incoming
                .frame()
                .await
                .map(|frame| frame.map_err(SourceError::Wire)),
            Self::Hooked(source) => source
                .frame()
                .await
                .map(|frame| frame.map_err(SourceError::Hooked)),
            Self::Closed => None,
        }
    }
}
