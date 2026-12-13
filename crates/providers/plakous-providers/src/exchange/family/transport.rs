use std::future::{Future, poll_fn};
use std::task::Poll;

use crate::exchange::time::{FamilyInstant as Instant, Instant as ModelInstant};
use crate::transport::{
    Bytes, CancellationToken as HttpCancellationToken, ErrorKind, Failure, Request,
};
use plakous_model::CancellationToken;

use crate::exchange::{Cancellable, cancellable};

use super::host::wait_deadline;
use super::{Client, Generation, Response, ResponseBody};
use crate::transport::ExchangeControl;

/// One physical HTTP dispatch and its joined cancellation token.
pub struct GenerationTransport {
    deadline: Instant,
    control: ExchangeControl,
    cancellation: HttpCancellationToken,
    parking: Option<plakous_model::ModelDispatchParking>,
}

impl GenerationTransport {
    /// Prepares transport controls without consuming or sending the request.
    #[must_use]
    pub fn new(generation: &Generation, body_deadline: Option<Instant>) -> Self {
        let cancellation = HttpCancellationToken::new();
        #[cfg(not(target_arch = "wasm32"))]
        let head_deadline = generation.deadline.into_std();
        #[cfg(target_arch = "wasm32")]
        let head_deadline = generation.deadline;
        #[cfg(not(target_arch = "wasm32"))]
        let body_deadline = body_deadline.map(Instant::into_std);
        Self {
            deadline: generation.deadline,
            control: ExchangeControl::streaming(head_deadline, cancellation.clone())
                .with_body_deadline(body_deadline)
                .with_fresh_connection(generation.fresh_connection),
            cancellation,
            parking: None,
        }
    }

    pub(crate) fn for_round(
        mut self,
        ordinary_round: bool,
        relay_deadline: Option<ModelInstant>,
        fence: Option<&plakous_model::ModelDispatchFence>,
        parking: Option<&plakous_model::ModelDispatchParking>,
    ) -> Self {
        #[cfg(feature = "gateway-client")]
        if ordinary_round {
            self.control = self
                .control
                .with_resumable_relay()
                .with_relay_deadline(relay_deadline)
                .with_dispatch_fence(fence.cloned());
        }
        #[cfg(feature = "gateway-client")]
        if let Some(parking) = parking {
            self.control = self.control.with_dispatch_parking(Some(parking.clone()));
            self.parking = Some(parking.clone());
        }
        #[cfg(not(feature = "gateway-client"))]
        let _ = (&mut self, ordinary_round, relay_deadline, fence, parking);
        self
    }

    /// Returns a token shared by the HTTP head, body and cleanup.
    #[must_use]
    pub const fn cancellation(&self) -> &HttpCancellationToken {
        &self.cancellation
    }

    /// Dispatches when transport proof may settle even a cancelled exchange.
    pub(super) async fn send(
        self,
        client: &Client,
        request: Request,
        cancellation: &CancellationToken,
    ) -> Cancellable<Result<Response, Failure>> {
        cancellable(
            client.execute(request, self.control),
            cancellation,
            &self.cancellation,
        )
        .await
    }

    /// Dispatches immediately after synchronous final authorization. The
    /// first poll must happen before cancellation or expiry can win: the
    /// credential lease may already be irrevocably spent at that point.
    pub async fn send_authorized(
        self,
        client: &Client,
        request: Request,
        cancellation: &CancellationToken,
    ) -> AuthorizedHead {
        let exchange = client.execute(request, self.control);
        tokio::pin!(exchange);
        let first_poll = poll_fn(|context| Poll::Ready(exchange.as_mut().poll(context))).await;
        match first_poll {
            Poll::Ready(response) => Pull::Ready(response),
            Poll::Pending => {
                // Time parked before anything was sent moves the head
                // deadline later; without a meter it is fixed.
                let deadline = self.deadline;
                let expiry = async {
                    match &self.parking {
                        Some(parking) => {
                            parking
                                .expiry(|parked| {
                                    wait_deadline(Some(
                                        deadline.checked_add(parked).unwrap_or(deadline),
                                    ))
                                })
                                .await;
                        }
                        None => wait_deadline(Some(deadline)).await,
                    }
                };
                join_on_abort(exchange, cancellation, expiry, &self.cancellation).await
            }
        }
    }
}

/// A response-head result after an irrevocable authorization fence.
/// Cancellation or expiry leaves transmission ambiguous.
pub type AuthorizedHead = Pull<Result<Response, Failure>>;

async fn join_on_abort<F: Future>(
    future: F,
    cancellation: &CancellationToken,
    expiry: impl Future<Output = ()>,
    http_cancellation: &HttpCancellationToken,
) -> Pull<F::Output> {
    tokio::pin!(future);
    let aborted = tokio::select! {
        biased;
        () = cancellation.cancelled() => Pull::Cancelled,
        () = expiry => Pull::Deadline,
        result = &mut future => return Pull::Ready(result),
    };
    http_cancellation.cancel();
    let _ = future.await;
    aborted
}

/// A bounded exchange read; aborts join transport cleanup before returning.
pub enum Pull<T> {
    /// The read completed without a cancellation race.
    Ready(T),
    /// The logical caller cancelled.
    Cancelled,
    /// The read's hard or semantic deadline expired.
    Deadline,
}

/// One physical body pull, EOF, or a joined cancellation/deadline.
pub type BodyPull = Pull<Option<Result<Bytes, Failure>>>;

/// Reads one body chunk under a family-specific semantic/hard deadline.
pub async fn pull_body(
    body: &mut ResponseBody,
    cancellation: &CancellationToken,
    deadline: Option<Instant>,
    http_cancellation: &HttpCancellationToken,
) -> BodyPull {
    join_on_abort(
        body.next_chunk(),
        cancellation,
        wait_deadline(deadline),
        http_cancellation,
    )
    .await
}

/// Reads the complete error body under the client's transport limits. A
/// partial body cannot supply proof of a provider refusal.
///
/// # Errors
///
/// An internal read or close failure must prevent a retry based on this head.
pub async fn read_complete_error_body(
    mut body: ResponseBody,
    cancellation: &CancellationToken,
    deadline: Instant,
    http_cancellation: &HttpCancellationToken,
) -> Result<Option<Vec<u8>>, Failure> {
    let mut bytes = Vec::new();
    let read = loop {
        match pull_body(&mut body, cancellation, Some(deadline), http_cancellation).await {
            Pull::Ready(Some(Ok(chunk))) => bytes.extend_from_slice(&chunk),
            Pull::Ready(Some(Err(source))) if source.kind() == ErrorKind::Internal => {
                break Err(source);
            }
            Pull::Ready(None) => break Ok(Some(bytes)),
            _ => break Ok(None),
        }
    };
    let closed = body.close().await;
    read.and_then(|value| match closed {
        Err(source) if source.kind() == ErrorKind::Internal => Err(source),
        _ => Ok(value),
    })
}
