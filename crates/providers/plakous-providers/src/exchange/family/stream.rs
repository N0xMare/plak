//! Keep decoding independent of observation delivery and error classification.

use super::{BodyPull, FamilyWire, ResponseBody, WireFormat, pull_body};
use crate::exchange::{cancellable, time::FamilyInstant};
use crate::transport::{CancellationToken as HttpCancellationToken, Failure};
use plakous_model::CancellationToken;

pub(crate) enum StreamFailure<E, D> {
    Cancelled,
    Deadline,
    Transport(Failure),
    Decode(E),
    Finish(E),
    Delivery(D),
}

pub(crate) trait StreamSink<E> {
    type Error;
    const CANCEL_FIRST: bool;
    fn cancellation(&self) -> &CancellationToken;
    fn deadline(&self) -> Option<FamilyInstant> {
        None
    }
    fn observe_bytes(&mut self, _bytes: &[u8]) {}
    fn deliver(
        &mut self,
        events: Vec<E>,
        completed_items: Option<u64>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

pub(crate) async fn drive_stream<F: WireFormat, W: FamilyWire<F>, S: StreamSink<F::Event>>(
    body: &mut ResponseBody,
    cancellation: &HttpCancellationToken,
    projector: &mut W::Projector,
    sink: &mut S,
) -> Result<(), StreamFailure<W::StreamError, S::Error>> {
    use StreamFailure as Break;
    let caller = sink.cancellation().clone();
    while !W::at_boundary(projector) {
        // A semantic deadline must win even if a keepalive is already buffered.
        let pull = if S::CANCEL_FIRST {
            pull_body(body, &caller, sink.deadline(), cancellation).await
        } else {
            let read = cancellable(body.next_chunk(), &caller, cancellation).await;
            if read.cancelled {
                return Err(Break::Cancelled);
            }
            BodyPull::Ready(read.value)
        };
        let bytes = match pull {
            BodyPull::Ready(Some(Ok(bytes))) => bytes,
            BodyPull::Ready(Some(Err(failure))) => return Err(Break::Transport(failure)),
            BodyPull::Ready(None) => break,
            BodyPull::Cancelled => return Err(Break::Cancelled),
            BodyPull::Deadline => return Err(Break::Deadline),
        };
        sink.observe_bytes(&bytes);
        let events = W::push(projector, &bytes).map_err(Break::Decode)?;
        sink.deliver(events, W::completed_items(projector))
            .await
            .map_err(Break::Delivery)?;
    }
    let residual = W::finish(projector).map_err(Break::Finish)?;
    sink.deliver(residual, None).await.map_err(Break::Delivery)
}
