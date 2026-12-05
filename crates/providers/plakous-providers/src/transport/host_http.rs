//! Bound a host HTTP exchange; only owned bytes cross the local reader task.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::ExchangeControl;
use super::control::Instant;
use crate::transport::{
    Bytes, CancellationToken, ErrorKind, Failure, HeaderMap, HeaderName, HeaderValue, Headers,
    LimitKind, Limits, Phase, Request, StatusCode, TransmissionFact,
};
use futures_util::{
    StreamExt,
    future::{AbortHandle, Abortable},
};
use plakous_model::{HttpRequest, HttpTransport, HttpTransportErrorKind};
use tokio::sync::{mpsc, oneshot};

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(target_arch = "wasm32")]
use plakous_model::local_runtime::{current, sleep_until};

#[cfg(not(target_arch = "wasm32"))]
async fn sleep_until(deadline: Instant) {
    tokio::time::sleep_until(deadline.into()).await;
}

pub(crate) async fn execute(
    port: &Arc<dyn HttpTransport + Send + Sync>,
    limits: &Limits,
    request: Request,
    control: ExchangeControl,
) -> Result<Response, Failure> {
    let phase = Phase::RequestWriteOrResponseHead;
    let deadline = control
        .deadline()
        .min(Instant::now() + limits.response_head_timeout);
    if control.cancellation().is_cancelled() || Instant::now() >= deadline {
        let kind = if control.cancellation().is_cancelled() {
            ErrorKind::Cancelled
        } else {
            ErrorKind::DeadlineExceeded
        };
        return Err(Failure::new(phase, TransmissionFact::NotStarted, kind));
    }
    // Fetch does not expose connection-pool authority.
    if control.fresh_connection()
        || request
            .headers()
            .iter()
            .any(|(_, value)| super::custodied::is_placeholder(value.as_bytes()))
    {
        return Err(Failure::new(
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
    let mut wire = HttpRequest::new(request.method().as_str(), url).body(request.body().to_vec());
    for (name, value) in request.headers().iter() {
        wire = wire.header(name.as_str(), value.as_bytes());
    }
    drop(request);
    let (head_tx, head_rx) = oneshot::channel();
    let (pull, mut pulls) = mpsc::channel::<oneshot::Sender<Chunk>>(1);
    let (done_tx, done) = oneshot::channel();
    let (abort, registration) = AbortHandle::new_pair();
    let guard = AbortOnDrop(abort);
    let port = port.clone();
    let body_idle = limits.response_body_timeout;
    let limits = limits.clone();
    let cancellation = control.cancellation().clone();
    #[cfg(target_arch = "wasm32")]
    let runtime = current();
    #[cfg(target_arch = "wasm32")]
    let clock = runtime.clone();
    let dispatched = Arc::new(AtomicBool::new(false));
    let dispatch_started = dispatched.clone();
    let reader = async move {
        let task = async move {
            #[cfg(target_arch = "wasm32")]
            let expired = deadline.elapsed_on(clock.as_ref());
            #[cfg(not(target_arch = "wasm32"))]
            let expired = tokio::time::Instant::now().into_std() >= deadline;
            let refused = if cancellation.is_cancelled() {
                Some(ErrorKind::Cancelled)
            } else if expired {
                Some(ErrorKind::DeadlineExceeded)
            } else {
                None
            };
            if let Some(kind) = refused {
                let _ = head_tx.send(Err(Failure::new(phase, TransmissionFact::NotStarted, kind)));
                return;
            }
            dispatch_started.store(true, Ordering::Release);
            let response = match port.send(wire).await {
                Ok(response) => response,
                Err(error) => {
                    let (sent, kind) = if error.kind() == HttpTransportErrorKind::InvalidRequest {
                        (TransmissionFact::NotStarted, ErrorKind::Protocol)
                    } else {
                        (TransmissionFact::MayHaveTransmitted, ErrorKind::Io)
                    };
                    let _ = head_tx.send(Err(Failure::new(phase, sent, kind)));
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
    };
    #[cfg(target_arch = "wasm32")]
    drop(runtime.spawn(Box::pin(reader)));
    #[cfg(not(target_arch = "wasm32"))]
    drop(tokio::spawn(reader));
    let wait = tokio::select! {
        biased;
        () = control.cancellation().cancelled() => Err(ErrorKind::Cancelled),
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
            return Err(Failure::new(phase, sent, kind));
        }
    };
    Ok(Response {
        status,
        headers,
        body: ResponseBody {
            pull,
            done,
            guard,
            cancellation: control.cancellation().clone(),
            hard_deadline: control.body_deadline(),
            idle: body_idle,
            ended: false,
        },
    })
}

fn response_head(
    response: &plakous_model::HttpResponse,
    limits: &Limits,
) -> Result<(StatusCode, Headers), Failure> {
    let fail = |kind| {
        Failure::new(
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
    Ok((status, Headers::new(map)))
}

fn body_failure(kind: ErrorKind) -> Failure {
    Failure::new(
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
            () = self.cancellation.cancelled() => Err(ErrorKind::Cancelled),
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
    #[cfg(all(target_arch = "wasm32", feature = "exchange"))]
    pub async fn close_after_protocol_terminal(self) -> Result<(), Failure> {
        self.close().await
    }
}
