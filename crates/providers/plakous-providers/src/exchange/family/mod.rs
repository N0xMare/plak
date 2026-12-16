//! One admitted attempt and HTTP/SSE host; wire grammars remain family-owned.

use std::fmt::Debug;
use std::sync::Arc;

use attempt::LedgerPolicy;
use plakous_model::{Clock, IdGenerator, ModelEvent, ModelProviderRequestId, ModelResponse};

pub mod attempt;
mod host;
mod http;
#[cfg(target_arch = "wasm32")]
mod local_http;
mod retry;
mod stream;
mod transport;
#[cfg(not(target_arch = "wasm32"))]
pub use crate::transport::{Client, Response, ResponseBody};
#[cfg(feature = "responses")]
pub(crate) use http::{HttpGeneration, HttpService, PreflightFailure, preflight};
#[cfg(target_arch = "wasm32")]
pub use local_http::{Client, Response, ResponseBody};
pub(crate) use stream::{StreamFailure, StreamSink, drive_stream};

#[cfg(test)]
mod test_wire;

pub use attempt::{
    FamilyAttempt, FamilyAttemptBinding, FamilyAttemptError, FamilyAttemptEventReceiver,
    FamilyAttemptEventSink, FamilyAttemptProtocolError, FamilyAttemptResponse,
    FamilyOperationBinding, FamilyPhysicalRequestBinding, call_family_operation,
};
pub use host::{
    FamilyExchange, FamilyExchangeHooks, Generation, GenerationEnd, Reauthorization, RetryDelivery,
};
pub use http::{
    FamilyCredentialRejectedFn, FamilyHttpAttemptService, FamilyHttpErrorHead, FamilyHttpHooks,
    FamilyHttpResponseHead, FamilyHttpSafety, FamilyRedispatchFn, PreparedFamilyHttpOperation,
};
pub use retry::{RetryFailure, TransportRejection, transport_fault};
pub use transport::{
    AuthorizedHead, BodyPull, GenerationTransport, pull_body, read_complete_error_body,
};

/// A transient server error the provider named inside an accepted stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InBandServerError {
    /// The provider's own overload refusal; it replays like any overload.
    Overloaded,
    /// A server error raised before any answer output in this request.
    BeforeAnswer,
}

/// A wire can project directly to model events or retain native observations
/// until the complete aggregate has been bound to a physical request.
pub trait WireFormat: Sized {
    /// Live observation, never terminal authority.
    type Event: Send;
    /// Context needed to interpret the admitted stream.
    type Context;
    /// Source of canonical identities or the exact physical request digest.
    type Identity;
}

impl WireFormat for ModelResponse {
    type Event = ModelEvent;
    type Context = Arc<dyn Clock>;
    type Identity = Arc<dyn IdGenerator>;
}

/// Grammar and projection facts, never credentials or provider policy.
pub trait FamilyWire<F: WireFormat = ModelResponse>:
    Clone + Copy + Debug + Eq + Send + Sync + 'static
{
    /// Human protocol-family label used in existing safe diagnostics.
    const NAME: &'static str;
    /// The ledger's real family semantics.
    const LEDGER_POLICY: LedgerPolicy;
    /// Whether the family admits provider-hosted effects.
    const HOSTED_EFFECTS: bool;
    /// Whether the grammar emits a terminal observation before EOF sealing.
    const PROJECTOR_TERMINAL: bool;
    /// Whether an in-band provider deadline has a one-replay cap.
    const PROVIDER_DEADLINE_REPLAY_ONCE: bool;
    /// Whether request construction itself revalidates every retried grant.
    const BUILD_REVALIDATES_RETRY: bool;
    /// Whether retry-disabled status advice emits a declined retry observation.
    const STATUS_RETRY_DECLINE_NOTICE: bool = true;
    /// Exact stream authority.
    type StreamBinding: Clone + Debug + Send + Sync;
    /// Family-owned stream machine.
    type Projector: Send;
    /// Grammar failure classified by the dialect.
    type StreamError: Send;
    /// Sealed family projection.
    type Projection: Send;
    /// Typed stop/finish facts.
    type Stop: Debug + PartialEq + Send + Sync;

    /// Creates the real family projector with exact attribution.
    fn projector(
        binding: Self::StreamBinding,
        request_id: Option<ModelProviderRequestId>,
        context: F::Context,
        identity: F::Identity,
    ) -> Result<Self::Projector, Self::StreamError>;
    /// Feeds one bounded transport fragment to the grammar.
    fn push(
        projector: &mut Self::Projector,
        bytes: &[u8],
    ) -> Result<Vec<F::Event>, Self::StreamError>;
    /// Finishes the grammar through EOF, retaining its final observations.
    fn finish(projector: &mut Self::Projector) -> Result<Vec<F::Event>, Self::StreamError>;
    /// Whether a typed event closes the body before physical EOF.
    fn at_boundary(_projector: &Self::Projector) -> bool {
        false
    }
    /// Takes the completed family projection.
    fn projection(projector: Self::Projector) -> Result<Self::Projection, Self::StreamError>;
    /// Exact in-band or HTTP attribution after completion.
    fn request_id(projector: &Self::Projector) -> Option<ModelProviderRequestId>;
    /// Family accounting that includes opaque items; otherwise retain event accounting.
    fn completed_items(_projector: &Self::Projector) -> Option<u64> {
        None
    }
    /// Whether the grammar failure reports exhausted quota.
    fn usage_limit(_error: &Self::StreamError) -> bool {
        false
    }
    /// The provider's transient in-band server error this grammar failure
    /// names, if any.
    fn in_band_server_error(_error: &Self::StreamError) -> Option<InBandServerError> {
        None
    }
    /// Removes the family wrapper without changing the response or stop facts.
    fn into_parts(projection: Self::Projection) -> (F, Self::Stop);
}
