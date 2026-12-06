//! Native dial endpoints and exchange hooks for the gateway carrier.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use crate::transport::native::test_hop::{self, BeforeSend};
use crate::transport::{
    Client, ConfigError, ErrorKind, ExchangeControl, Failure, Limits, Phase, Request, Response,
    SensitiveBytes, TransmissionFact,
};

use super::{
    Answer, Carrier, HopBody, HopResponse, RelayAttempt, RelayClient, RelayExchange, answer,
    hop_failure, hop_limits, lost,
};

/// Where a credential gateway listens.
#[derive(Clone)]
pub enum GatewayEndpoint {
    /// A same-user Unix socket.
    Unix(PathBuf),
    /// A TCP address (loopback or tailnet).
    Tcp(SocketAddr),
    /// An in-process gateway over an in-memory duplex.
    InMemory(InMemoryGateway),
}

impl std::fmt::Debug for GatewayEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Unix(_) => "GatewayEndpoint::Unix(<path>)",
            Self::Tcp(_) => "GatewayEndpoint::Tcp(<address>)",
            Self::InMemory(_) => "GatewayEndpoint::InMemory",
        })
    }
}

/// An in-process gateway: each connection is one end of a fresh in-memory
/// duplex, and the gateway is handed the other end to serve.
#[derive(Clone)]
pub struct InMemoryGateway {
    accept: Arc<dyn Fn(tokio::io::DuplexStream) + Send + Sync>,
}

impl InMemoryGateway {
    /// Bytes buffered in each direction of one in-memory connection.
    pub const BUFFER_BYTES: usize = 256 * 1024;

    /// A gateway that serves each new connection with `accept`, which must
    /// not block (spawn the connection's server task).
    #[must_use]
    pub fn new(accept: impl Fn(tokio::io::DuplexStream) + Send + Sync + 'static) -> Self {
        Self {
            accept: Arc::new(accept),
        }
    }
}

/// What a gateway hop's connection dials instead of resolving its origin.
struct Dial(GatewayEndpoint);

impl crate::transport::native::hooks::Dialer for Dial {
    fn dial(
        &self,
    ) -> crate::transport::native::hooks::HookFuture<
        'static,
        Result<Box<dyn crate::transport::native::hooks::DialedIo>, Failure>,
    > {
        let endpoint = self.0.clone();
        Box::pin(async move {
            let failed = |error: std::io::Error| {
                let unreachable = matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                );
                Failure::new(Phase::Connect, TransmissionFact::NotStarted, ErrorKind::Io)
                    .with_io_cause_and_dial_proof(&error, unreachable)
            };
            Ok(match endpoint {
                GatewayEndpoint::Unix(path) => Box::new(
                    tokio::net::UnixStream::connect(path)
                        .await
                        .map_err(failed)?,
                )
                    as Box<dyn crate::transport::native::hooks::DialedIo>,
                GatewayEndpoint::Tcp(address) => {
                    let stream = tokio::net::TcpStream::connect(address)
                        .await
                        .map_err(failed)?;
                    stream.set_nodelay(true).map_err(|error| {
                        Failure::new(Phase::Connect, TransmissionFact::NotStarted, ErrorKind::Io)
                            .with_io_cause(&error)
                    })?;
                    Box::new(stream)
                }
                GatewayEndpoint::InMemory(gateway) => Box::new(gateway.open()),
            })
        })
    }
}

impl Client {
    #[cfg(any(
        feature = "openai",
        feature = "xai",
        feature = "anthropic",
        feature = "openrouter"
    ))]
    pub(crate) fn journals_relay(&self) -> bool {
        self.gateway_relay()
            .is_some_and(RelayClient::journal_protocol)
    }

    #[cfg(any(
        feature = "openai",
        feature = "xai",
        feature = "anthropic",
        feature = "openrouter"
    ))]
    pub(crate) async fn recover_relay(
        &self,
        locator: &plakous_model::ModelJournalLocator,
    ) -> Result<super::RelayResponse, plakous_model::ModelJournalRecovery> {
        use crate::gateway::protocol::resume::{Cancelled, RelayTransmission};
        use plakous_model::ModelJournalRecovery;

        let relay = self.gateway_relay().ok_or(ModelJournalRecovery::Unknown)?;
        let transmission: RelayTransmission =
            serde_json::from_str(&locator.reference).map_err(|_| ModelJournalRecovery::Unknown)?;
        if transmission.deadline_unix_ms != locator.deadline_unix_ms {
            return Err(ModelJournalRecovery::Unknown);
        }
        let control = ExchangeControl::new(
            std::time::Instant::now() + std::time::Duration::from_secs(20 * 60),
        );
        match relay
            .attach_transmission(&transmission, self.limits(), control.clone())
            .await
        {
            Ok(response) => Ok(response),
            Err(error) if error.cause() == Some("gateway_attach_refused") => {
                match relay
                    .cancel_transmission(&transmission, self.limits(), control)
                    .await
                {
                    Some(Cancelled::NotStarted) => Err(ModelJournalRecovery::Unclaimed),
                    _ => Err(ModelJournalRecovery::Unknown),
                }
            }
            Err(_) => Err(ModelJournalRecovery::Unknown),
        }
    }

    /// Returns this client relaying every exchange through a credential
    /// gateway (spec 01 §13.1), keeping its limits, policy, identity and
    /// observer. Custodied credential fields ([`super::custodied_placeholder`]) go
    /// out as `[name, null]` for the gateway to fill; a request without one
    /// is refused unsent.
    #[must_use]
    pub fn with_relay(&self, relay: Arc<RelayClient>) -> Self {
        self.with_relay_hook(relay)
    }
}

impl crate::transport::RouteTransport {
    /// Through the credential gateway `relay` serves.
    #[must_use]
    pub fn relayed(relay: Arc<RelayClient>) -> Self {
        Self(Some(relay))
    }
}

impl crate::transport::native::hooks::Relay for RelayClient {
    #[cfg(any(
        feature = "openai",
        feature = "xai",
        feature = "anthropic",
        feature = "openrouter"
    ))]
    fn gateway(&self) -> Option<&Self> {
        Some(self)
    }

    fn execute<'a>(
        &'a self,
        limits: &'a Limits,
        request: Request,
        control: ExchangeControl,
        faults: test_hop::HopFaults,
    ) -> crate::transport::native::hooks::HookFuture<'a, Result<Response, Failure>> {
        Box::pin(self.relay(limits, request, control, faults))
    }
}

impl RelayExchange for test_hop::HopFaults {
    type Response = Response;

    async fn send(&self, attempt: RelayAttempt<'_>) -> Result<Answer<Response>, Failure> {
        let fault = test_hop::select(
            self,
            attempt.upstream_host,
            attempt.upstream_path,
            attempt.control,
            attempt.hop.limits(),
        )
        .await?;
        exchange_hop(
            attempt.hop,
            attempt.request,
            attempt.limits,
            attempt.control,
            fault,
            attempt.resume,
        )
        .await
    }
}

impl InMemoryGateway {
    /// Opens one in-memory connection and hands the gateway its far end.
    pub(in crate::transport) fn open(&self) -> tokio::io::DuplexStream {
        let (ours, theirs) = tokio::io::duplex(Self::BUFFER_BYTES);
        (self.accept)(theirs);
        ours
    }
}

impl HopResponse {
    pub(super) fn from_native(response: Response) -> Self {
        Self {
            status: response.status(),
            headers: response.headers().clone(),
            body: HopBody::Native(Box::new(response.into_body())),
        }
    }
}

impl RelayClient {
    /// A client of the gateway at `endpoint`, presenting `key` (a caller key,
    /// `plakgw1.<id>.<secret>`) when one is given. A same-user Unix socket
    /// peer without a key is the gateway's local administrator.
    ///
    /// # Errors
    /// Returns [`ConfigError`] when the key is not a header value.
    pub fn new(
        endpoint: GatewayEndpoint,
        key: Option<SensitiveBytes>,
    ) -> Result<Self, ConfigError> {
        let hop = Client::new_http1(hop_limits(&Limits::default()))?;
        // Only the negotiated version is carried across exchanges.
        Self::for_carrier(
            Carrier::Native(hop.with_dialer(Arc::new(Dial(endpoint)))),
            key,
        )
    }
}

/// Sends one relay request on `hop` and reads the gateway's answer, with
/// the gateway-hop fault `fault` in place of, or on top of, the real event.
async fn exchange_hop(
    hop: &Carrier,
    request: Request,
    limits: &Limits,
    control: &ExchangeControl,
    mut fault: test_hop::Selection,
    resume: Option<super::resume::Live>,
) -> Result<Answer<Response>, Failure> {
    let response = match test_hop::before_send(&mut fault) {
        BeforeSend::Fail(failure) => Err(hop_failure(failure)),
        BeforeSend::Answer(answer) => Ok(HopResponse::from_native(*answer)),
        BeforeSend::Send => hop
            .execute(request, control.clone())
            .await
            .map_err(hop_failure),
    };
    let response = match response {
        Ok(response) if test_hop::lost_before_head(&fault) => {
            response.body.close().await;
            Err(lost(ErrorKind::Io).with_cause("gateway_lost"))
        }
        other => other,
    };
    Ok(
        match answer(
            response,
            limits,
            control,
            test_hop::cut_after_head(&fault),
            resume,
        )
        .await?
        {
            Answer::Relayed(response) => {
                let response = crate::transport::native::hooks::hooked_response(
                    response.status,
                    response.headers,
                    Box::new(response.frames),
                    control.clone(),
                    limits,
                )?;
                Answer::Relayed(test_hop::relayed(fault, response))
            }
            Answer::Refused(refusal) => Answer::Refused(refusal),
        },
    )
}
