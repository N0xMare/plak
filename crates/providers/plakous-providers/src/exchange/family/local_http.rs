//! Bridge the host-local HTTP port to the Send family attempt. Only owned
//! bytes cross the bridge, and the actor reads only on a family pull.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::transport::{
    Bytes, CancellationToken, ErrorKind, Failure, HeaderMap, HeaderName, HeaderValue, Headers,
    LimitKind, Limits, Phase, Request, StatusCode, TransmissionFact,
};
use futures_util::{
    StreamExt,
    future::{AbortHandle, Abortable},
};
use plakous_model::local_runtime::{AbortOnDrop, Instant, current, sleep_until};
use plakous_model::{HttpRequest, HttpTransport, HttpTransportErrorKind};
use tokio::sync::{mpsc, oneshot};

/// A construction-bound HTTP port for a local host.
#[derive(Clone)]
pub struct Client {
    port: Arc<dyn HttpTransport + Send + Sync>,
    limits: Limits,
    identity: BehaviorIdentity,
}

/// Stable identity of the host adapter's transport behavior.
#[derive(Clone, Copy)]
pub struct BehaviorIdentity([u8; 32]);

impl BehaviorIdentity {
    /// Returns identity bytes for the family execution binding.
    pub const fn as_bytes(self) -> [u8; 32] {
        self.0
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHttpClient").finish_non_exhaustive()
    }
}

impl Client {
    /// Binds a host port and a versioned, non-secret identity of its policy.
    pub fn new(port: Arc<dyn HttpTransport + Send + Sync>, identity: [u8; 32]) -> Self {
        Self {
            port,
            limits: Limits::for_streaming_inference(),
            identity: BehaviorIdentity(identity),
        }
    }

    /// The limits used to build route-bound requests.
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Behavior bound by the family to prepared operations.
    pub const fn behavior_identity(&self) -> Option<BehaviorIdentity> {
        Some(self.identity)
    }

    pub(super) async fn execute(
        &self,
        request: Request,
        control: super::transport::LocalControl,
    ) -> Result<Response, Failure> {
        let phase = Phase::RequestWriteOrResponseHead;
        let deadline = control
            .head_deadline
            .min(Instant::now() + self.limits.response_head_timeout);
        if control.cancellation.is_cancelled() || Instant::now() >= deadline {
            let kind = if control.cancellation.is_cancelled() {
                ErrorKind::Cancelled
            } else {
                ErrorKind::DeadlineExceeded
            };
            return Err(Failure::from_host(
                phase,
                TransmissionFact::NotStarted,
                kind,
            ));
        }
        // Fetch does not expose connection-pool authority.
        if control.fresh_connection {
            return Err(Failure::from_host(
                phase,
                TransmissionFact::NotStarted,
                ErrorKind::Protocol,
            ));
        }

        let scheme = if request.origin().is_loopback_http() {
            "http"
        } else {
            "https"
        };
        let url = format!(
            "{scheme}://{}{}",
            request.origin().binding_authority(),
            request.path_and_query()
        );
        let mut wire =
            HttpRequest::new(request.method().as_str(), url).body(request.body().to_vec());
        for (name, value) in request.headers().iter() {
            wire = wire.header(name.as_str(), value.as_bytes());
        }
        drop(request);
        let (head_tx, head_rx) = oneshot::channel();
        let (pull, mut pulls) = mpsc::channel::<oneshot::Sender<Chunk>>(1);
        let (done_tx, done) = oneshot::channel();
        let (abort, registration) = AbortHandle::new_pair();
        let guard = AbortOnDrop(abort);
        let port = self.port.clone();
        let limits = self.limits.clone();
        let cancellation = control.cancellation.clone();
        let runtime = current();
        let clock = runtime.clone();
        let dispatched = Arc::new(AtomicBool::new(false));
        let dispatch_started = dispatched.clone();
        drop(runtime.spawn(Box::pin(async move {
            let task = async move {
                let refused = if cancellation.is_cancelled() {
                    Some(ErrorKind::Cancelled)
                } else if deadline.elapsed_on(clock.as_ref()) {
                    Some(ErrorKind::DeadlineExceeded)
                } else {
                    None
                };
                if let Some(kind) = refused {
                    let _ = head_tx.send(Err(Failure::from_host(
                        phase,
                        TransmissionFact::NotStarted,
                        kind,
                    )));
                    return;
                }
                dispatch_started.store(true, Ordering::Release);
                let response = match port.send(wire).await {
                    Ok(response) => response,
                    Err(error) => {
                        let (sent, kind) = if error.kind() == HttpTransportErrorKind::InvalidRequest
                        {
                            (TransmissionFact::NotStarted, ErrorKind::Protocol)
                        } else {
                            (TransmissionFact::MayHaveTransmitted, ErrorKind::Io)
                        };
                        let _ = head_tx.send(Err(Failure::from_host(phase, sent, kind)));
                        return;
                    }
                };
                let head = response_head(&response, &limits);
                let success = head.is_ok();
                if head_tx.send(head).is_err() || !success {
                    return;
                }
                let mut stream = response.into_body();
                let mut total = 0usize;
                while let Some(reply) = pulls.recv().await {
                    let chunk = match stream.next().await {
                        Some(Ok(bytes)) => {
                            total = total.saturating_add(bytes.len());
                            if bytes.len() > limits.max_response_chunk_bytes {
                                Some(Err(body_failure(ErrorKind::LimitExceeded(
                                    LimitKind::ResponseChunkBytes,
                                ))))
                            } else if total > limits.max_response_body_bytes {
                                Some(Err(body_failure(ErrorKind::LimitExceeded(
                                    LimitKind::ResponseBodyBytes,
                                ))))
                            } else {
                                Some(Ok(Bytes::from(bytes)))
                            }
                        }
                        Some(Err(_)) => Some(Err(body_failure(ErrorKind::Io))),
                        None => None,
                    };
                    let keep_reading = matches!(chunk, Some(Ok(_)));
                    if reply.send(chunk).is_err() || !keep_reading {
                        break;
                    }
                }
            };
            let _ = Abortable::new(task, registration).await;
            let _ = done_tx.send(());
        })));
        let wait = tokio::select! {
            biased;
            () = control.cancellation.host_cancelled() => Err(ErrorKind::Cancelled),
            () = sleep_until(deadline) => Err(ErrorKind::DeadlineExceeded),
            result = head_rx => result.map_err(|_| ErrorKind::Internal),
        };
        let (status, headers) = match wait {
            Ok(Ok(head)) => head,
            Ok(Err(failure)) => return Err(failure),
            Err(kind) => {
                drop(guard);
                let _ = done.await;
                let sent = if dispatched.load(Ordering::Acquire) {
                    TransmissionFact::MayHaveTransmitted
                } else {
                    TransmissionFact::NotStarted
                };
                return Err(Failure::from_host(phase, sent, kind));
            }
        };
        Ok(Response {
            status,
            headers,
            body: ResponseBody {
                pull,
                done,
                guard,
                cancellation: control.cancellation,
                hard_deadline: control.body_deadline,
                idle: self.limits.response_body_timeout,
                ended: false,
            },
        })
    }
}

fn response_head(
    response: &plakous_model::HttpResponse,
    limits: &Limits,
) -> Result<(StatusCode, Headers), Failure> {
    let fail = |kind| {
        Failure::from_host(
            Phase::ResponseHead,
            TransmissionFact::MayHaveTransmitted,
            kind,
        )
    };
    let status =
        StatusCode::from_u16(response.status()).map_err(|_| fail(ErrorKind::InvalidResponse))?;
    let mut map = HeaderMap::new();
    let mut size = 0usize;
    if response.headers().len() > limits.max_response_headers {
        return Err(fail(ErrorKind::LimitExceeded(
            LimitKind::ResponseHeaderCount,
        )));
    }
    for (name, value) in response.headers() {
        size = size
            .saturating_add(name.len())
            .saturating_add(value.len())
            .saturating_add(4);
        if size > limits.max_response_header_bytes {
            return Err(fail(ErrorKind::LimitExceeded(
                LimitKind::ResponseHeaderBytes,
            )));
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| fail(ErrorKind::InvalidResponse))?;
        let mut value =
            HeaderValue::from_bytes(value).map_err(|_| fail(ErrorKind::InvalidResponse))?;
        value.set_sensitive(true);
        map.append(name, value);
    }
    Ok((status, Headers::from_host(map)))
}

fn body_failure(kind: ErrorKind) -> Failure {
    Failure::from_host(
        Phase::ResponseBody,
        TransmissionFact::MayHaveTransmitted,
        kind,
    )
}

/// A validated HTTP head and its owned body.
pub struct Response {
    status: StatusCode,
    headers: Headers,
    body: ResponseBody,
}

impl Response {
    /// Returns the response status.
    pub const fn status(&self) -> StatusCode {
        self.status
    }
    /// Returns redacted HTTP headers.
    pub const fn headers(&self) -> &Headers {
        &self.headers
    }
    /// Consumes the head and returns the body.
    pub fn into_body(self) -> ResponseBody {
        self.body
    }
}

type Chunk = Option<Result<Bytes, Failure>>;

/// Pull-driven body; drop aborts its host-local reader.
pub struct ResponseBody {
    pull: mpsc::Sender<oneshot::Sender<Chunk>>,
    done: oneshot::Receiver<()>,
    guard: AbortOnDrop,
    cancellation: CancellationToken,
    hard_deadline: Option<Instant>,
    idle: std::time::Duration,
    ended: bool,
}

impl ResponseBody {
    /// Pulls one owned chunk under the idle and absolute body limits.
    pub async fn next_chunk(&mut self) -> Chunk {
        if self.ended {
            return None;
        }
        let deadline = Instant::now() + self.idle;
        let deadline = self
            .hard_deadline
            .map_or(deadline, |hard| hard.min(deadline));
        let (tx, rx) = oneshot::channel();
        let read = async {
            self.pull.send(tx).await.map_err(|_| ErrorKind::Internal)?;
            rx.await.map_err(|_| ErrorKind::Internal)
        };
        let chunk = tokio::select! {
            biased;
            () = self.cancellation.host_cancelled() => Err(ErrorKind::Cancelled),
            () = sleep_until(deadline) => Err(ErrorKind::DeadlineExceeded),
            result = read => result,
        }
        .unwrap_or_else(|kind| Some(Err(body_failure(kind))));
        self.ended = !matches!(chunk, Some(Ok(_)));
        if self.ended {
            self.guard.0.abort();
            let _ = (&mut self.done).await;
        }
        chunk
    }

    /// Abandons the body and joins reader cleanup.
    pub async fn close(self) -> Result<(), Failure> {
        drop(self.guard);
        if self.ended {
            return Ok(());
        }
        self.done
            .await
            .map_err(|_| body_failure(ErrorKind::Internal))
    }

    /// Stops after the family accepted a terminal event.
    pub async fn close_after_protocol_terminal(self) -> Result<(), Failure> {
        self.close().await
    }
}
