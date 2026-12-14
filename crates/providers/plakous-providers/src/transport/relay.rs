//! The credential gateway relay client (spec 01 §7.5, §13.1).
//!
//! A relay client sends each exchange to a
//! credential gateway as one relay request instead of to the provider. The
//! request's custodied credential fields go out as `[name, null]` at their
//! own position, the gateway fills them and makes the upstream exchange, and
//! its frames come back as an ordinary provider response, so every protocol
//! kernel parses relayed bytes with its usual code. How far each hop got is
//! composed into one transmission fact (§13.1): the gateway reads the whole
//! request before it dials upstream, so a relay request that was not sent
//! whole was never sent upstream either.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gateway::protocol::envelope::{ExpectedFence, RelayEnvelope, RelayLimits};
use crate::gateway::protocol::frame::{Frame, FrameDecoder, MAX_DATA_BYTES, RelayEnd};
use crate::gateway::protocol::header::{RequestHeader, WireHeader};
use crate::gateway::protocol::refusal::{GatewayRefusal, RefusalBody};
use crate::gateway::protocol::{
    Endpoint, GatewayAccount, HexDigest, SUPPORTED_VERSIONS, VersionsReply, call, envelope,
};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use tokio::sync::OnceCell;

use crate::gateway::protocol::frame::{WireFailureKind, WirePhase, WireTransmission};
use crate::transport::{
    ConfigError, ErrorKind, ExchangeControl, Failure, Headers, LimitKind, Limits, Origin, Phase,
    Request, SensitiveBytes, StatusCode, TransmissionFact,
};

mod facts_cache;
mod frames;
mod resume;

pub(crate) use facts_cache::FactsCache;
pub use facts_cache::{FACTS_EXPIRY_MARGIN, FACTS_TTL};
use frames::RelayFrames;
pub use frames::{RelayBodyFrame, RelayResponse};

/// How many times one relay request is prepared again after the gateway
/// proves it unsent because the credential's generation moved.
pub const MAX_FENCE_REPREPARATIONS: u32 = 2;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::{GatewayEndpoint, InMemoryGateway};

use super::control::Instant;
use super::host_http;
use super::response_fields::{content_length, validate_response_headers};
use plakous_model::HttpTransport;

#[derive(Clone)]
enum Carrier {
    #[cfg(not(target_arch = "wasm32"))]
    Native(super::Client),
    Http {
        port: Arc<dyn HttpTransport + Send + Sync>,
        limits: Limits,
    },
}

impl Carrier {
    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::unnecessary_wraps,
            reason = "only the native client can refuse limits"
        )
    )]
    fn with_limits(&self, limits: Limits) -> Result<Self, ConfigError> {
        Ok(match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(client) => Self::Native(client.with_limits(limits)?),
            Self::Http { port, .. } => Self::Http {
                port: port.clone(),
                limits,
            },
        })
    }

    fn limits(&self) -> &Limits {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(client) => client.limits(),
            Self::Http { limits, .. } => limits,
        }
    }

    async fn execute(
        &self,
        request: Request,
        control: ExchangeControl,
    ) -> Result<HopResponse, Failure> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(client) => client
                .execute(request, control)
                .await
                .map(HopResponse::from_native),
            Self::Http { port, limits } => {
                // Each gateway request is a new HTTP exchange; the bound
                // port does not expose socket checkout or reuse.
                let control = control.with_fresh_connection(false);
                let response = host_http::execute(port, limits, request, control).await?;
                let status = response.status();
                let marked = refusal_code(response.headers()).is_some();
                let valid_head = if status == StatusCode::OK {
                    !marked
                } else {
                    marked && (status.is_client_error() || status.is_server_error())
                };
                // A connector's error page cannot prove that a POST was
                // refused before the gateway acted on it.
                if !valid_head {
                    let _ = response.into_body().close().await;
                    return Err(lost(ErrorKind::InvalidResponse).with_cause("gateway_unmarked"));
                }
                Ok(HopResponse {
                    status,
                    headers: response.headers().clone(),
                    body: HopBody::Http(response.into_body()),
                })
            }
        }
    }
}

struct HopResponse {
    status: StatusCode,
    headers: Headers,
    body: HopBody,
}

enum HopBody {
    #[cfg(not(target_arch = "wasm32"))]
    Native(Box<super::ResponseBody>),
    Http(host_http::ResponseBody),
}

impl HopBody {
    async fn next_chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(body) => body.next_chunk().await,
            Self::Http(body) => body.next_chunk().await,
        }
    }

    async fn close(self) {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(body) => {
                let _ = body.close().await;
            }
            Self::Http(body) => {
                let _ = body.close().await;
            }
        }
    }
}

/// The placeholder bytes for `account` at the fence (`account_binding` as
/// 64 lowercase hex digits, `generation`). Pass them to
/// [`crate::transport::sensitive_header_value`] at the credential's header position.
#[must_use]
pub fn custodied_placeholder(account: &str, account_binding: &str, generation: u64) -> Vec<u8> {
    let mut value = crate::transport::custodied::PREFIX.to_vec();
    value.extend_from_slice(account.as_bytes());
    value.push(b' ');
    value.extend_from_slice(account_binding.as_bytes());
    value.push(b' ');
    value.extend_from_slice(generation.to_string().as_bytes());
    value
}

/// The account and fence one placeholder names.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Placeholder {
    account: String,
    account_binding: String,
    generation: u64,
}

impl Placeholder {
    fn parse(value: &[u8]) -> Option<Self> {
        let rest =
            std::str::from_utf8(value.strip_prefix(crate::transport::custodied::PREFIX)?).ok()?;
        let mut parts = rest.split(' ');
        let account = parts.next()?.to_owned();
        let account_binding = parts.next()?.to_owned();
        let generation = parts.next()?.parse().ok()?;
        if parts.next().is_some() || account.is_empty() || account_binding.len() != 64 {
            return None;
        }
        Some(Self {
            account,
            account_binding,
            generation,
        })
    }
}

/// Why a facts, refresh, admin or versions call failed.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RelayCallError {
    /// The gateway refused the call.
    #[error("credential gateway refused the call: {}", .0.code())]
    Refused(GatewayRefusal),
    /// The gateway speaks no version this client speaks.
    #[error("credential gateway protocol version mismatch")]
    VersionMismatch {
        /// The versions the gateway serves.
        supported: Vec<u16>,
    },
    /// The gateway could not be reached or the call broke.
    #[error("credential gateway call failed: {0}")]
    Transport(Failure),
    /// The gateway's answer was malformed.
    #[error("credential gateway answered malformed bytes")]
    InvalidReply,
}

/// A client of one credential gateway: its endpoint, the caller key, the
/// negotiated protocol version and the facts its custodians keep briefly.
pub struct RelayClient {
    hop: Carrier,
    key: Option<HeaderValue>,
    version: OnceCell<u16>,
    facts: FactsCache,
}

impl std::fmt::Debug for RelayClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RelayClient")
            .field("keyed", &self.key.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, feature = "gateway-server", feature = "fault-injection"))]
mod test_support {
    use super::{OnceCell, RelayClient};

    impl RelayClient {
        pub(in crate::transport) fn with_test_version(mut self, version: u16) -> Self {
            self.version = OnceCell::new_with(Some(version));
            self
        }
    }
}

impl RelayClient {
    #[cfg(any(
        feature = "openai",
        all(
            not(target_arch = "wasm32"),
            any(feature = "xai", feature = "anthropic", feature = "openrouter")
        )
    ))]
    pub(crate) fn journal_protocol(&self) -> bool {
        // Arm first-dispatch admission even before discovery. Only a
        // successfully negotiated v3 exchange can supply a locator.
        self.version
            .get()
            .is_none_or(|version| *version == crate::gateway::protocol::PROTOCOL_VERSION)
    }

    #[cfg(any(
        feature = "openai",
        all(
            not(target_arch = "wasm32"),
            any(feature = "xai", feature = "anthropic", feature = "openrouter")
        )
    ))]
    pub(crate) async fn recover_transmission(
        &self,
        locator: &plakous_model::ModelJournalLocator,
        limits: &Limits,
    ) -> Result<RelayResponse, plakous_model::ModelJournalRecovery> {
        use crate::gateway::protocol::resume::{Cancelled, RelayTransmission};
        use plakous_model::ModelJournalRecovery;

        let transmission: RelayTransmission =
            serde_json::from_str(&locator.reference).map_err(|_| ModelJournalRecovery::Unknown)?;
        if transmission.deadline_unix_ms != locator.deadline_unix_ms {
            return Err(ModelJournalRecovery::Unknown);
        }
        let control = ExchangeControl::new(Instant::now() + Duration::from_secs(20 * 60));
        match self
            .attach_transmission(&transmission, limits, control.clone())
            .await
        {
            Ok(response) => Ok(response),
            Err(error) if error.cause() == Some("gateway_attach_refused") => {
                match self
                    .cancel_transmission(&transmission, limits, control)
                    .await
                {
                    Some(Cancelled::NotStarted) => Err(ModelJournalRecovery::Unclaimed),
                    _ => Err(ModelJournalRecovery::Unknown),
                }
            }
            Err(_) => Err(ModelJournalRecovery::Unknown),
        }
    }

    pub(crate) const fn is_bound_http(&self) -> bool {
        matches!(self.hop, Carrier::Http { .. })
    }

    /// Binds a caller key to a host HTTP port dedicated to the gateway.
    ///
    /// The port receives only protocol requests at `http://gateway.invalid`.
    /// It must route that origin to the selected gateway binding, without
    /// redirects, retries, DNS fallback or caching. On wasm32 calls must be
    /// polled in the host's local runtime scope.
    ///
    /// # Errors
    /// Returns [`ConfigError::InvalidCallerKey`] for an invalid header value.
    pub fn with_http_transport(
        port: Arc<dyn HttpTransport + Send + Sync>,
        caller_key: SensitiveBytes,
    ) -> Result<Self, ConfigError> {
        Self::for_carrier(
            Carrier::Http {
                port,
                limits: hop_limits(&Limits::default()),
            },
            Some(caller_key),
        )
    }

    fn for_carrier(hop: Carrier, key: Option<SensitiveBytes>) -> Result<Self, ConfigError> {
        let key = key
            .map(|key| {
                let mut value = HeaderValue::from_maybe_shared(key.into_bytes())
                    .map_err(|_| ConfigError::InvalidCallerKey)?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        Ok(Self {
            hop,
            key,
            version: OnceCell::new(),
            facts: FactsCache::default(),
        })
    }

    /// The account facts the custodians over this client keep briefly: only
    /// over a bound HTTP carrier, the hosted hop whose round trips they
    /// save. A native socket custody reads facts per call, so its
    /// preparation wait sees a gateway between holders.
    #[cfg(feature = "auth-gateway")]
    pub(crate) fn facts_cache(&self) -> Option<&FactsCache> {
        self.is_bound_http().then_some(&self.facts)
    }

    /// The protocol version both ends speak, negotiated once per client.
    ///
    /// # Errors
    /// Returns the `GET /versions` failure or [`RelayCallError::VersionMismatch`].
    pub async fn version(&self, control: &ExchangeControl) -> Result<u16, RelayCallError> {
        self.version
            .get_or_try_init(|| self.discover_version(control))
            .await
            .copied()
    }

    async fn discover_version(&self, control: &ExchangeControl) -> Result<u16, RelayCallError> {
        let reply: VersionsReply = call::decode(
            &self
                .send(
                    Method::GET,
                    crate::gateway::protocol::VERSIONS_PATH,
                    None,
                    Vec::new(),
                    control,
                )
                .await?,
        )
        .map_err(|_| RelayCallError::InvalidReply)?;
        let minimum = if self.is_bound_http() {
            crate::gateway::protocol::PROTOCOL_VERSION
        } else {
            crate::gateway::protocol::PREVIOUS_VERSION
        };
        let Some(selected) =
            crate::gateway::protocol::negotiate(SUPPORTED_VERSIONS, &reply.versions)
                .filter(|selected| *selected >= minimum)
        else {
            return Err(RelayCallError::VersionMismatch {
                supported: reply.versions,
            });
        };
        Ok(selected)
    }

    /// One JSON call (`facts`, `refresh` or `admin`) at the negotiated version.
    ///
    /// # Errors
    /// Returns the gateway's refusal, a transport failure or a malformed reply.
    pub async fn call(
        &self,
        endpoint: Endpoint,
        body: Vec<u8>,
        control: &ExchangeControl,
    ) -> Result<Vec<u8>, RelayCallError> {
        let version = self.version(control).await?;
        self.send(
            Method::POST,
            &endpoint.path(version),
            Some("application/json"),
            body,
            control,
        )
        .await
    }

    /// A control for one call with the default call timeout.
    #[must_use]
    pub fn call_control() -> ExchangeControl {
        #[cfg(not(target_arch = "wasm32"))]
        let now = tokio::time::Instant::now().into_std();
        #[cfg(target_arch = "wasm32")]
        let now = Instant::now();
        ExchangeControl::new(now + CALL_TIMEOUT)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        content_type: Option<&'static str>,
        body: Vec<u8>,
        control: &ExchangeControl,
    ) -> Result<Vec<u8>, RelayCallError> {
        let request = Request::new(
            Origin::gateway(),
            method,
            path,
            self.headers(content_type),
            Bytes::from(body),
            self.hop.limits(),
        )
        .map_err(|_| RelayCallError::InvalidReply)?;
        let response = self
            .hop
            .execute(request, control.clone())
            .await
            .map_err(RelayCallError::Transport)?;
        let status = response.status;
        let refused = refusal_code(&response.headers);
        if refused.as_deref() == Some("busy") && status == StatusCode::REQUEST_TIMEOUT {
            response.body.close().await;
            return Err(RelayCallError::Transport(request_body_timeout()));
        }
        let body = read_all(response.body, call::MAX_CALL_BYTES)
            .await
            .map_err(RelayCallError::Transport)?;
        if let Some(code) = refused {
            return Err(RelayCallError::Refused(decode_refusal(
                &code,
                &body.unwrap_or_default(),
            )));
        }
        if status != StatusCode::OK {
            return Err(RelayCallError::InvalidReply);
        }
        body.ok_or(RelayCallError::InvalidReply)
    }

    fn headers(&self, content_type: Option<&'static str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static(content_type),
            );
        }
        if let Some(key) = &self.key {
            headers.insert(
                HeaderName::from_static(crate::gateway::protocol::KEY_HEADER),
                key.clone(),
            );
        }
        headers
    }

    #[cfg(target_arch = "wasm32")]
    /// Relays a prepared request through this gateway, with no direct fallback.
    ///
    /// # Errors
    /// Returns the gateway refusal or measured transport failure.
    pub async fn execute(
        &self,
        limits: &Limits,
        request: Request,
        control: ExchangeControl,
    ) -> Result<RelayResponse, Failure> {
        request.validate(limits).map_err(|error| {
            let kind = match error {
                super::RequestError::LimitExceeded(kind) => ErrorKind::LimitExceeded(kind),
                _ => ErrorKind::Protocol,
            };
            unsent(kind, "relay_request")
        })?;
        self.relay(limits, request, control, BoundExchange).await
    }

    async fn relay<E: RelayExchange>(
        &self,
        limits: &Limits,
        request: Request,
        control: ExchangeControl,
        exchange: E,
    ) -> Result<E::Response, Failure> {
        let (origin, method, path_and_query, headers, body) = request.into_parts();
        let prepared = Prepared::new(&headers)?;
        let scheme = if origin.is_plain_http() {
            "http"
        } else {
            "https"
        };
        let url = format!(
            "{scheme}://{}{}",
            origin.binding_authority(),
            path_and_query
        );
        let operation = crate::transport::gateway_wire::random_uuid()
            .ok_or_else(|| unsent(ErrorKind::Internal, "relay_random"))?;
        let version = self
            .version(&control)
            .await
            .map_err(|error| call_failure(&error))?;
        let hop = self
            .hop
            .with_limits(hop_limits(limits))
            .map_err(|_| unsent(ErrorKind::Internal, "relay_limits"))?;
        let mut control = control;
        let mut expected = prepared.expected.clone();
        let mut attempt = 0;
        let mut reprepared = 0;
        loop {
            let asked = Instant::now();
            let envelope = RelayEnvelope {
                operation: operation.clone(),
                attempt,
                account: prepared.account.clone(),
                expected: expected.clone(),
                method: method.as_str().to_owned(),
                url: url.clone(),
                headers: prepared.headers.clone(),
                body_len: u64::try_from(body.len()).unwrap_or(u64::MAX),
                limits: relay_limits(limits),
                deadline_unix_ms: deadline_unix_ms(control.deadline()),
            };
            let encoded = envelope::encode_request(&envelope, &body)
                .map_err(|_| unsent(ErrorKind::Internal, "relay_envelope"))?;
            let mut headers =
                self.headers(Some(crate::gateway::protocol::RELAY_REQUEST_CONTENT_TYPE));
            let (resume, locator) =
                if version == crate::gateway::protocol::PROTOCOL_VERSION && control.resumable() {
                    let (resume, locator) = self.reserve(&hop, &envelope, &control).await?;
                    resume.mark(&mut headers)?;
                    (Some(resume), Some(locator))
                } else {
                    (None, None)
                };
            let hop_request = Request::new(
                Origin::gateway(),
                Method::POST,
                &Endpoint::Relay.path(version),
                headers,
                SensitiveBytes::new(encoded).into_bytes(),
                hop.limits(),
            )
            .map_err(|_| {
                unsent(
                    ErrorKind::LimitExceeded(LimitKind::RequestBodyBytes),
                    "relay_request",
                )
            })?;
            if let Some(fence) = control.dispatch_fence() {
                let locator = locator
                    .map(|locator| {
                        serde_json::to_string(&locator).map(|reference| {
                            plakous_model::ModelJournalLocator {
                                deadline_unix_ms: locator.deadline_unix_ms,
                                reference,
                                decoder: String::new(),
                            }
                        })
                    })
                    .transpose()
                    .map_err(|_| unsent(ErrorKind::Internal, "gateway_reservation"))?;
                if !fence.acknowledge(locator).await || control.cancellation().is_cancelled() {
                    return Err(lost(ErrorKind::Cancelled).with_cause("gateway_dispatch_fence"));
                }
            }
            let exchange_attempt = RelayAttempt {
                hop: &hop,
                request: hop_request,
                limits,
                control: &control,
                resume,
                #[cfg(not(target_arch = "wasm32"))]
                upstream_host: origin.host(),
                #[cfg(not(target_arch = "wasm32"))]
                upstream_path: path_and_query.as_str(),
            };
            let answer = exchange.send(exchange_attempt).await?;
            // The fence the account's kept facts name may be stale: drop
            // them before anything asks again.
            if match &answer {
                Answer::Relayed(response) => E::status(response) == StatusCode::UNAUTHORIZED,
                Answer::Refused(refusal) => !matches!(refusal, GatewayRefusal::Busy { .. }),
            } {
                self.facts.invalidate(prepared.account.as_str());
            }
            match answer {
                Answer::Relayed(response) => return Ok(response),
                Answer::Refused(GatewayRefusal::Busy { retry_after_ms })
                    if control.dispatch_parking().is_some() =>
                {
                    // Nothing was sent: the whole ask and the pause before
                    // the next one are parked time.
                    let parking = control.dispatch_parking().cloned();
                    let pause = busy_pause(retry_after_ms, asked.elapsed());
                    let parked = asked.elapsed().saturating_add(pause);
                    if let Some(parking) = parking {
                        parking.park(parked);
                    }
                    control = control.parked_by(parked);
                    if !pause_unless_cancelled(pause, control.cancellation()).await {
                        return Err(Failure::new(
                            Phase::Connect,
                            TransmissionFact::NotStarted,
                            ErrorKind::Cancelled,
                        )
                        .with_cause("gateway_busy"));
                    }
                    attempt += 1;
                    if let Some(fence) = control.dispatch_fence() {
                        fence.permit_retry(plakous_model::ModelDispatchRetry::ProvenUnsent);
                    }
                }
                Answer::Refused(GatewayRefusal::FenceMoved { facts })
                    if !control.exact_fence()
                        && reprepared < MAX_FENCE_REPREPARATIONS
                        && facts.account == prepared.account =>
                {
                    let Some(moved) = facts.expected_fence().filter(|moved| {
                        moved.account_binding == expected.account_binding
                            && moved.generation > expected.generation
                    }) else {
                        return Err(refusal_failure(&GatewayRefusal::FenceMoved { facts }));
                    };
                    expected = moved;
                    attempt += 1;
                    reprepared += 1;
                    if let Some(fence) = control.dispatch_fence() {
                        fence.permit_retry(plakous_model::ModelDispatchRetry::ProvenUnsent);
                    }
                }
                Answer::Refused(refusal) => return Err(refusal_failure(&refusal)),
            }
        }
    }
}

struct RelayAttempt<'a> {
    hop: &'a Carrier,
    request: Request,
    limits: &'a Limits,
    control: &'a ExchangeControl,
    resume: Option<resume::Live>,
    #[cfg(not(target_arch = "wasm32"))]
    upstream_host: &'a str,
    #[cfg(not(target_arch = "wasm32"))]
    upstream_path: &'a str,
}

trait RelayExchange {
    type Response;

    /// The upstream status of a relayed response.
    fn status(response: &Self::Response) -> StatusCode;

    fn send(
        &self,
        attempt: RelayAttempt<'_>,
    ) -> impl Future<Output = Result<Answer<Self::Response>, Failure>> + Send;
}

#[cfg(target_arch = "wasm32")]
struct BoundExchange;

#[cfg(target_arch = "wasm32")]
impl RelayExchange for BoundExchange {
    type Response = RelayResponse;

    fn status(response: &Self::Response) -> StatusCode {
        response.status()
    }

    async fn send(&self, attempt: RelayAttempt<'_>) -> Result<Answer<Self::Response>, Failure> {
        let response = attempt
            .hop
            .execute(attempt.request, attempt.control.clone())
            .await
            .map_err(hop_failure);
        answer(
            response,
            attempt.limits,
            attempt.control,
            false,
            attempt.resume,
        )
        .await
    }
}

/// The relay form of one prepared request's headers and its custody.
struct Prepared {
    account: GatewayAccount,
    expected: ExpectedFence,
    headers: Vec<RequestHeader>,
}

impl Prepared {
    fn new(headers: &Headers) -> Result<Self, Failure> {
        let invalid = || unsent(ErrorKind::Internal, "relay_custody");
        let mut custody: Option<Placeholder> = None;
        let mut entries = Vec::with_capacity(headers.len());
        for (name, value) in headers.iter() {
            if crate::transport::custodied::is_placeholder(value.as_bytes()) {
                let placeholder = Placeholder::parse(value.as_bytes()).ok_or_else(invalid)?;
                if custody.as_ref().is_some_and(|known| *known != placeholder) {
                    return Err(invalid());
                }
                custody = Some(placeholder);
                entries.push(RequestHeader::custodied(name.as_str()).map_err(|_| invalid())?);
            } else {
                // The provider API-key upstream pins' *_CREDENTIAL_HEADERS tables
                // name these two fields. Never serialize either as a raw value on wasm.
                #[cfg(target_arch = "wasm32")]
                if matches!(name.as_str(), "authorization" | "x-api-key") {
                    return Err(invalid());
                }
                entries.push(RequestHeader::Value(
                    WireHeader::new(name.as_str(), value.as_bytes().to_vec())
                        .map_err(|_| invalid())?,
                ));
            }
        }
        let custody =
            custody.ok_or_else(|| unsent(ErrorKind::Internal, "relay_without_custody"))?;
        Ok(Self {
            account: GatewayAccount::new(custody.account).map_err(|_| invalid())?,
            expected: ExpectedFence {
                account_binding: HexDigest::new(custody.account_binding).map_err(|_| invalid())?,
                generation: custody.generation,
            },
            headers: entries,
        })
    }
}

enum Answer<T> {
    Relayed(T),
    Refused(GatewayRefusal),
}

/// Reads the gateway's answer to one relay request: frames up to the
/// upstream head, or its refusal. `cut_after_head` drops the hop right after
/// the head (a gateway-hop fault).
async fn answer(
    response: Result<HopResponse, Failure>,
    limits: &Limits,
    control: &ExchangeControl,
    cut_after_head: bool,
    mut resume: Option<resume::Live>,
) -> Result<Answer<RelayResponse>, Failure> {
    let mut submission_failure = None;
    let response = match response {
        Ok(response) => response,
        Err(failure) => {
            if control.cancellation().is_cancelled()
                && let Some(live) = resume.take()
            {
                return Err(live.cancel_head(failure).await);
            }
            if let Some(live) = &mut resume {
                if !failure.transmission().peer_cannot_have_acted()
                    && let Some(response) = live.attach(0, false).await
                {
                    submission_failure = Some(failure);
                    response
                } else {
                    if control.cancellation().is_cancelled()
                        && let Some(live) = resume.take()
                    {
                        return Err(live.cancel_head(failure).await);
                    }
                    return Err(failure);
                }
            } else {
                return Err(failure);
            }
        }
    };
    if let Some(code) = refusal_code(&response.headers) {
        if code == "scope_denied" && resume.is_some() {
            response.body.close().await;
            return Err(lost(ErrorKind::InvalidResponse).with_cause("gateway_scope_denied"));
        }
        if code == "busy" && response.status == StatusCode::REQUEST_TIMEOUT {
            response.body.close().await;
            return Err(request_body_timeout());
        }
        let body = read_all(response.body, call::MAX_CALL_BYTES)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        return Ok(Answer::Refused(decode_refusal(&code, &body)));
    }
    if !framed_response(&response) {
        response.body.close().await;
        return Err(lost(ErrorKind::InvalidResponse).with_cause("gateway_unmarked"));
    }
    let mut frames = RelayFrames::new(
        response.body,
        FrameDecoder::new(u64::try_from(limits.max_response_body_bytes).unwrap_or(u64::MAX)),
        resume,
    );
    let head_deadline = (Instant::now() + limits.response_head_timeout).min(control.deadline());
    let first = timeout_at(head_deadline, frames.first())
        .await
        .unwrap_or_else(|| Err(lost(ErrorKind::DeadlineExceeded)));
    let first = match first {
        Ok(first) => first,
        Err(failure) if control.cancellation().is_cancelled() => {
            return Err(frames.cancel_head(failure).await);
        }
        Err(failure) => return Err(submission_failure.unwrap_or(failure)),
    };
    match first {
        Frame::Head(head) => {
            if cut_after_head {
                frames.cut();
            }
            let status =
                StatusCode::from_u16(head.status).map_err(|_| lost(ErrorKind::InvalidResponse))?;
            let headers =
                header_map(&head.headers).ok_or_else(|| lost(ErrorKind::InvalidResponse))?;
            validate_response_headers(&headers, limits).map_err(lost)?;
            if status == StatusCode::SWITCHING_PROTOCOLS {
                return Err(lost(ErrorKind::InvalidResponse));
            }
            if content_length(&headers).is_some_and(|length| {
                length > u64::try_from(limits.max_response_body_bytes).unwrap_or(u64::MAX)
            }) {
                return Err(lost(ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes)));
            }
            Ok(Answer::Relayed(RelayResponse {
                status,
                headers,
                frames,
                control: control.clone(),
                limits: limits.clone(),
                data_bytes: 0,
            }))
        }
        Frame::End(RelayEnd::UpstreamFailed {
            phase,
            transmission,
            kind,
            timeout,
        }) => Err(Failure::new(
            phase_from_wire(phase),
            transmission_from_wire(transmission),
            if timeout {
                ErrorKind::DeadlineExceeded
            } else {
                kind_from_wire(kind)
            },
        )
        .with_cause("gateway_upstream")),
        Frame::End(_) | Frame::Data(_) | Frame::Trailers(_) => {
            Err(lost(ErrorKind::Protocol).with_cause("gateway_ended"))
        }
    }
}

fn framed_response(response: &HopResponse) -> bool {
    response.status == StatusCode::OK
        && refusal_code(&response.headers).is_none()
        && response
            .headers
            .get(&http::header::CONTENT_TYPE)
            .is_some_and(|value| {
                value.as_bytes() == crate::gateway::protocol::RELAY_FRAMES_CONTENT_TYPE.as_bytes()
            })
}

fn refusal_code(headers: &Headers) -> Option<String> {
    headers
        .get(&HeaderName::from_static(
            crate::gateway::protocol::ERROR_HEADER,
        ))
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// The refusal a marked answer's body names, or the closest one its code
/// names when the body is unreadable.
fn decode_refusal(code: &str, body: &[u8]) -> GatewayRefusal {
    if let Ok(decoded) = call::decode::<RefusalBody>(body)
        && decoded.gateway_error.code() == code
    {
        return decoded.gateway_error;
    }
    match code {
        "already_claimed" => GatewayRefusal::AlreadyClaimed {},
        "busy" => GatewayRefusal::Busy { retry_after_ms: 0 },
        "unauthenticated" => GatewayRefusal::Unauthenticated {},
        _ => GatewayRefusal::Internal {},
    }
}

/// Reads a whole bounded body; `None` when it is longer than `limit`.
async fn read_all(mut body: HopBody, limit: usize) -> Result<Option<Vec<u8>>, Failure> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next_chunk().await {
        let chunk = chunk?;
        if bytes.len() + chunk.len() > limit {
            body.close().await;
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

/// The bounds of a gateway hop that carries one exchange under `limits`:
/// room for the envelope and frame overhead, and a body wait that covers
/// the upstream head wait as well, since relay silence is upstream silence.
fn hop_limits(limits: &Limits) -> Limits {
    let overhead = 2 * 1024 * 1024;
    Limits {
        max_request_headers: 8,
        max_request_header_bytes: 16 * 1024,
        max_request_body_bytes: limits
            .max_request_body_bytes
            .saturating_add(4 + envelope::MAX_ENVELOPE_BYTES),
        max_response_headers: 32,
        max_response_header_bytes: 64 * 1024,
        max_response_chunk_bytes: MAX_DATA_BYTES + overhead,
        max_response_body_bytes: limits
            .max_response_body_bytes
            .saturating_add(limits.max_response_body_bytes / 8)
            .saturating_add(overhead),
        response_body_timeout: limits
            .response_body_timeout
            .max(limits.response_head_timeout)
            .saturating_add(Duration::from_secs(1)),
        ..limits.clone()
    }
}

fn relay_limits(limits: &Limits) -> RelayLimits {
    let millis = |duration: Duration| {
        u64::try_from(duration.as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    };
    RelayLimits {
        head_timeout_ms: millis(limits.response_head_timeout),
        body_idle_timeout_ms: millis(limits.response_body_timeout),
        max_response_bytes: u64::try_from(limits.max_response_body_bytes).unwrap_or(u64::MAX),
        max_chunk_bytes: u32::try_from(limits.max_response_chunk_bytes.min(MAX_DATA_BYTES))
            .unwrap_or(1)
            .max(1),
    }
}

/// The least time between two asks of a busy gateway, however fast it
/// refuses, so a waiting request never spins against it.
pub const BUSY_ASK_SPACING: Duration = Duration::from_secs(1);

/// The longest pause a gateway's `retry_after_ms` can ask for.
const MAX_BUSY_PAUSE: Duration = Duration::from_secs(10);

/// The pause before asking a busy gateway again: its advice, capped, and at
/// least what keeps successive asks [`BUSY_ASK_SPACING`] apart.
fn busy_pause(retry_after_ms: u64, ask_took: Duration) -> Duration {
    Duration::from_millis(retry_after_ms)
        .min(MAX_BUSY_PAUSE)
        .max(BUSY_ASK_SPACING.saturating_sub(ask_took))
}

/// Sleeps for `pause`; `false` when `cancellation` ends it first.
async fn pause_unless_cancelled(
    pause: Duration,
    cancellation: &crate::transport::CancellationToken,
) -> bool {
    if cancellation.is_cancelled() {
        return false;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let sleep = tokio::time::sleep(pause);
    #[cfg(target_arch = "wasm32")]
    let sleep = plakous_model::local_runtime::sleep(pause);
    tokio::select! {
        biased;
        () = cancellation.cancelled() => false,
        () = sleep => true,
    }
}

async fn timeout_at<F: Future>(deadline: Instant, future: F) -> Option<F::Output> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        tokio::time::timeout_at(deadline.into(), future).await.ok()
    }
    #[cfg(target_arch = "wasm32")]
    {
        plakous_model::local_runtime::timeout(
            deadline.saturating_duration_since(Instant::now()),
            future,
        )
        .await
        .ok()
    }
}

#[cfg(target_arch = "wasm32")]
fn deadline_unix_ms(deadline: Instant) -> Option<u64> {
    let now = plakous_model::local_runtime::wall_now()?;
    let elapsed = Duration::new(now.seconds(), now.nanoseconds());
    u64::try_from(
        elapsed
            .checked_add(deadline.saturating_duration_since(Instant::now()))?
            .as_millis(),
    )
    .ok()
}

#[cfg(not(target_arch = "wasm32"))]
fn deadline_unix_ms(deadline: Instant) -> Option<u64> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let at = SystemTime::now().checked_add(remaining)?;
    u64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

fn unsent(kind: ErrorKind, cause: &'static str) -> Failure {
    Failure::new(Phase::RequestWrite, TransmissionFact::NotStarted, kind).with_cause(cause)
}

fn request_body_timeout() -> Failure {
    // Upstream connection establishment has not started. This is safe to
    // replay even for calls that cannot retry after a possible dispatch.
    Failure::new(
        Phase::Connect,
        TransmissionFact::NotStarted,
        ErrorKind::DeadlineExceeded,
    )
    .with_cause("gateway_request_body_timeout")
}

fn lost(kind: ErrorKind) -> Failure {
    Failure::new(
        Phase::ResponseHead,
        TransmissionFact::MayHaveTransmitted,
        kind,
    )
}

/// A gateway hop failure as the upstream fact. The gateway dials upstream
/// only after reading the whole relay request, so a hop request the gateway
/// cannot hold whole was not sent upstream.
fn hop_failure(failure: Failure) -> Failure {
    if !failure.transmission().peer_cannot_have_acted() {
        return failure;
    }
    let unsent = Failure::new(
        failure.phase(),
        TransmissionFact::NotStarted,
        failure.kind(),
    );
    match failure.cause() {
        Some(cause) => unsent.with_cause(cause),
        None => unsent,
    }
}

/// A call failure before any relay request was sent.
fn call_failure(error: &RelayCallError) -> Failure {
    match error {
        RelayCallError::Refused(refusal) => refusal_failure(refusal),
        RelayCallError::VersionMismatch { .. } => {
            unsent(ErrorKind::InvalidResponse, "gateway_version_mismatch")
        }
        RelayCallError::Transport(failure) => Failure::new(
            failure.phase(),
            TransmissionFact::NotStarted,
            failure.kind(),
        )
        .with_cause("gateway_versions"),
        RelayCallError::InvalidReply => unsent(ErrorKind::InvalidResponse, "gateway_versions"),
    }
}

/// A gateway refusal as an unsent failure. `busy` is an unreachable
/// upstream for the retry budget; every other refusal keeps its own class
/// and is not a transport fault a turn replays.
fn refusal_failure(refusal: &GatewayRefusal) -> Failure {
    if matches!(refusal, GatewayRefusal::AlreadyClaimed {}) {
        return lost(ErrorKind::InvalidResponse).with_cause("gateway_already_claimed");
    }
    if let GatewayRefusal::Busy { .. } = refusal {
        return Failure::new(Phase::Connect, TransmissionFact::NotStarted, ErrorKind::Io)
            .with_cause("gateway_busy");
    }
    unsent(ErrorKind::InvalidResponse, refusal_cause(refusal))
}

const fn refusal_cause(refusal: &GatewayRefusal) -> &'static str {
    match refusal {
        GatewayRefusal::Unauthenticated {} => "gateway_unauthenticated",
        GatewayRefusal::ScopeDenied {} => "gateway_scope_denied",
        GatewayRefusal::AlreadyClaimed {} => "gateway_already_claimed",
        GatewayRefusal::VersionUnsupported { .. } => "gateway_version_unsupported",
        GatewayRefusal::GatewayDisabled {} => "gateway_disabled",
        GatewayRefusal::AccountDisabled {} => "gateway_account_disabled",
        GatewayRefusal::AccountUnknown {} => "gateway_account_unknown",
        GatewayRefusal::CredentialNotReady { .. } => "gateway_credential_not_ready",
        GatewayRefusal::FenceMoved { .. } => "gateway_fence_moved",
        GatewayRefusal::AccountChanged {} => "gateway_account_changed",
        GatewayRefusal::UpstreamNotPinned {} => "gateway_upstream_not_pinned",
        GatewayRefusal::ReservedHeader {} => "gateway_reserved_header",
        GatewayRefusal::CustodiedHeadersMismatch {} => "gateway_custodied_headers_mismatch",
        GatewayRefusal::EnvelopeInvalid {} => "gateway_envelope_invalid",
        GatewayRefusal::LimitExceeded {} => "gateway_limit_exceeded",
        GatewayRefusal::Busy { .. } => "gateway_busy",
        GatewayRefusal::Internal {} => "gateway_internal",
    }
}

pub(in crate::transport) const fn phase_from_wire(phase: WirePhase) -> Phase {
    match phase {
        WirePhase::Resolution => Phase::Resolution,
        WirePhase::Connect => Phase::Connect,
        WirePhase::Tls => Phase::Tls,
        WirePhase::RequestWrite => Phase::RequestWrite,
        WirePhase::RequestWriteOrResponseHead => Phase::RequestWriteOrResponseHead,
        WirePhase::ResponseHead => Phase::ResponseHead,
        WirePhase::ResponseBody => Phase::ResponseBody,
        WirePhase::Cleanup => Phase::Cleanup,
    }
}

pub(in crate::transport) const fn transmission_from_wire(
    transmission: WireTransmission,
) -> TransmissionFact {
    match transmission {
        WireTransmission::NotStarted => TransmissionFact::NotStarted,
        WireTransmission::RequestIncomplete => TransmissionFact::RequestIncomplete,
        WireTransmission::MayHaveTransmitted => TransmissionFact::MayHaveTransmitted,
    }
}

pub(in crate::transport) const fn kind_from_wire(kind: WireFailureKind) -> ErrorKind {
    match kind {
        WireFailureKind::Cancelled => ErrorKind::Cancelled,
        WireFailureKind::DeadlineExceeded => ErrorKind::DeadlineExceeded,
        WireFailureKind::LimitExceeded => ErrorKind::LimitExceeded(LimitKind::ResponseBodyBytes),
        WireFailureKind::Resolution => ErrorKind::Resolution,
        WireFailureKind::AddressRefused => ErrorKind::AddressRefused,
        WireFailureKind::Io => ErrorKind::Io,
        WireFailureKind::Tls => ErrorKind::Tls,
        WireFailureKind::Protocol => ErrorKind::Protocol,
        WireFailureKind::InvalidResponse => ErrorKind::InvalidResponse,
        WireFailureKind::Internal => ErrorKind::Internal,
    }
}

/// A wire header list as a header map, in order. `None` when a name or
/// value is not a valid HTTP field.
fn header_map(headers: &[WireHeader]) -> Option<HeaderMap> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for header in headers {
        let name = HeaderName::from_bytes(header.name().as_bytes()).ok()?;
        let value = HeaderValue::from_bytes(header.value()).ok()?;
        #[cfg(target_arch = "wasm32")]
        let value = {
            let mut value = value;
            value.set_sensitive(true);
            value
        };
        map.append(name, value);
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_round_trip_and_are_recognized() {
        let binding = "ab".repeat(32);
        let value = custodied_placeholder("codex/work", &binding, 7);
        assert!(crate::transport::custodied::is_placeholder(&value));
        assert!(HeaderValue::from_bytes(&value).is_ok());
        assert_eq!(
            Placeholder::parse(&value),
            Some(Placeholder {
                account: "codex/work".into(),
                account_binding: binding,
                generation: 7,
            })
        );
        assert!(!crate::transport::custodied::is_placeholder(
            b"Bearer token"
        ));
        assert_eq!(Placeholder::parse(b"\xffplak-custodied a b"), None);
    }
}
