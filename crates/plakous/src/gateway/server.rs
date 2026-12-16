//! The relay server core over local custody: the provider-blind
//! `plakous_providers::transport` server with each kind's custodian and pin table.
//!
//! [`LocalCustody`] checks one relay request's exact upstream pin, its
//! custodied header names against the pin row and the credential's fence,
//! then lowers the custodian's fields; it answers the facts, refresh and
//! operator-refresh calls. [`InProcessGateway`] serves it to the process's
//! own host as the local administrator; a product gateway wraps
//! [`LocalCustody`] in its own [`GatewayService`] with callers, flags and
//! audit.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use plakous_providers::auth::CredentialGeneration;
use plakous_providers::auth::custody::gateway::{gateway_refusal, wire_facts};
use plakous_providers::auth::custody::{
    CredentialCustodian, CustodySlot, ExpectedFence, IdentityDigest, RefreshRequest, UpstreamPin,
    pinned,
};
use plakous_providers::gateway::protocol::admin::{AdminRequest, AdminResponse};
use plakous_providers::gateway::protocol::envelope::{self, RelayEnvelope};
use plakous_providers::gateway::protocol::facts::{
    self, FactsReply, FactsRequest, RefreshMode, RefreshReply,
};
use plakous_providers::gateway::protocol::refusal::GatewayRefusal;
use plakous_providers::gateway::protocol::{Endpoint, GatewayAccount, UuidText, call};
pub use plakous_providers::transport::CancellationToken;
use plakous_providers::transport::SensitiveBytes;
pub use plakous_providers::transport::relay_server::{
    DEFAULT_MAX_REQUEST_BODY_BYTES, DeliveryEvent, GatewayService, Injection, Peer, RelayOutcome,
    RelayRecord, RelayServer, ServeError, ServiceFuture, new_instance,
};

use super::{GatewayEndpoint, InMemoryGateway};

/// The wire-identity entry for the operator binding of an exact POST pin.
pub const CONFIGURED_POST_BINDING: &str = super::CONFIGURED_POST_BINDING;

struct Kind {
    name: String,
    custodian: Arc<dyn CredentialCustodian>,
    pins: &'static [UpstreamPin],
    configured: Option<ConfiguredPin>,
}

struct ConfiguredPin {
    url: String,
    binding: String,
    headers: &'static [&'static str],
    /// The methods the URL takes: `POST`, and for an MCP endpoint also
    /// `DELETE`, which closes its session.
    methods: &'static [&'static str],
}

/// Each custodied kind's local custodian and exact upstream pin table.
pub struct LocalCustody {
    kinds: Vec<Kind>,
    instance: UuidText,
}

impl std::fmt::Debug for LocalCustody {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalCustody")
            .field(
                "kinds",
                &self
                    .kinds
                    .iter()
                    .map(|kind| kind.name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl LocalCustody {
    /// No kinds yet, for gateway process `instance` ([`new_instance`]).
    #[must_use]
    pub const fn new(instance: UuidText) -> Self {
        Self {
            kinds: Vec::new(),
            instance,
        }
    }

    /// Custodies `kind` (an account reference's kind segment) with
    /// `custodian`, relaying only to `pins`.
    #[must_use]
    pub fn with_kind(
        mut self,
        kind: impl Into<String>,
        custodian: Arc<dyn CredentialCustodian>,
        pins: &'static [UpstreamPin],
    ) -> Self {
        self.kinds.push(Kind {
            name: kind.into(),
            custodian,
            pins,
            configured: None,
        });
        self
    }

    /// Custodies only the unnamed account for this kind, on one exact POST URL.
    /// Its non-secret operator binding is also reported in the account facts.
    /// A relay always names `headers` as its custodied entries; when the
    /// custodian answers the fenced slot with no fields, the endpoint takes
    /// no credential and the request is sent without those entries.
    #[must_use]
    pub fn with_exact_post(
        self,
        kind: impl Into<String>,
        custodian: Arc<dyn CredentialCustodian>,
        url: String,
        binding: String,
        headers: &'static [&'static str],
    ) -> Self {
        self.with_configured(kind, custodian, url, binding, headers, &["POST"])
    }

    /// [`Self::with_exact_post`] for an MCP endpoint, whose URL also takes
    /// the `DELETE` that closes an MCP session.
    #[must_use]
    pub fn with_exact_mcp(
        self,
        kind: impl Into<String>,
        custodian: Arc<dyn CredentialCustodian>,
        url: String,
        binding: String,
        headers: &'static [&'static str],
    ) -> Self {
        self.with_configured(kind, custodian, url, binding, headers, &["POST", "DELETE"])
    }

    fn with_configured(
        mut self,
        kind: impl Into<String>,
        custodian: Arc<dyn CredentialCustodian>,
        url: String,
        binding: String,
        headers: &'static [&'static str],
        methods: &'static [&'static str],
    ) -> Self {
        self.kinds.push(Kind {
            name: kind.into(),
            custodian,
            pins: &[],
            configured: Some(ConfiguredPin {
                url,
                binding,
                headers,
                methods,
            }),
        });
        self
    }

    /// The gateway process instance its facts name.
    #[must_use]
    pub const fn instance(&self) -> &UuidText {
        &self.instance
    }

    fn kind(&self, account: &GatewayAccount) -> Result<(&Kind, CustodySlot), GatewayRefusal> {
        let kind = self
            .kinds
            .iter()
            .find(|kind| {
                kind.name == account.kind()
                    && (kind.configured.is_none() || kind.name == account.as_str())
            })
            .ok_or(GatewayRefusal::AccountUnknown {})?;
        let slot =
            CustodySlot::new(account.as_str()).map_err(|_| GatewayRefusal::AccountUnknown {})?;
        Ok((kind, slot))
    }

    fn refusal(&self, error: &plakous_providers::auth::custody::CustodyError) -> GatewayRefusal {
        gateway_refusal(error, &self.instance)
    }

    /// Checks one relay request and supplies the exact values of its
    /// custodied entries, in order: the upstream must match a pin row
    /// exactly, the custodied names must equal that row's credential
    /// headers, and the credential must still hold the request's fence.
    ///
    /// # Errors
    /// The refusal the first failed check names.
    pub async fn inject(
        &self,
        _version: u16,
        envelope: &RelayEnvelope,
    ) -> Result<Injection, GatewayRefusal> {
        let (kind, slot) = self.kind(&envelope.account)?;
        let (origin, path_and_query) = envelope::split_upstream_url(&envelope.url)
            .map_err(|_| GatewayRefusal::EnvelopeInvalid {})?;
        let (credential_headers, pool_inference) = match &kind.configured {
            Some(pin)
                if pin.methods.contains(&envelope.method.as_str()) && envelope.url == pin.url =>
            {
                (pin.headers, false)
            }
            Some(_) => return Err(GatewayRefusal::UpstreamNotPinned {}),
            None => {
                let pin = pinned(kind.pins, &envelope.method, origin, path_and_query)
                    .ok_or(GatewayRefusal::UpstreamNotPinned {})?;
                (pin.credential_headers, pin.pool_inference)
            }
        };
        let names: Vec<&str> = envelope.custodied_names().collect();
        if names != credential_headers {
            return Err(GatewayRefusal::CustodiedHeadersMismatch {});
        }
        let expected = ExpectedFence {
            account_binding: IdentityDigest::from_hex(envelope.expected.account_binding.as_str())
                .ok_or(GatewayRefusal::EnvelopeInvalid {})?,
            generation: CredentialGeneration::new(envelope.expected.generation)
                .map_err(|_| GatewayRefusal::EnvelopeInvalid {})?,
        };
        let mut fields = kind
            .custodian
            .fields(&slot, &expected)
            .await
            .map_err(|error| self.refusal(&error))?;
        // A configured endpoint whose custodian holds no credential for the
        // fenced slot takes none: its custodied entries are dropped.
        let injection = if kind.configured.is_some() && fields.is_empty() {
            Injection::without_credentials()
        } else {
            let values = names
                .iter()
                .map(|name| {
                    fields
                        .take(name)
                        .map(|field| SensitiveBytes::new(field.into_header_bytes()))
                        .ok_or(GatewayRefusal::CustodiedHeadersMismatch {})
                })
                .collect::<Result<Vec<_>, _>>()?;
            Injection::new(values)
        };
        let injection = if pool_inference {
            injection.reuse_upstream()
        } else if kind.configured.is_some() {
            injection.resumable()
        } else {
            injection
        };
        Ok(match fields.take_hold() {
            Some(hold) => injection.holding(hold.into_inner()),
            None => injection,
        })
    }

    /// Current facts for each requested account, in order.
    ///
    /// # Errors
    /// The first account's custody refusal.
    pub async fn facts(
        &self,
        _version: u16,
        request: &FactsRequest,
    ) -> Result<FactsReply, GatewayRefusal> {
        if request.accounts.len() > call::MAX_FACTS_ACCOUNTS {
            return Err(GatewayRefusal::LimitExceeded {});
        }
        let mut facts = Vec::with_capacity(request.accounts.len());
        for account in &request.accounts {
            let (kind, slot) = self.kind(account)?;
            let mut current = kind
                .custodian
                .facts(&slot)
                .await
                .map_err(|error| self.refusal(&error))?;
            if let Some(pin) = &kind.configured {
                current
                    .wire_identity
                    .insert(CONFIGURED_POST_BINDING.to_owned(), pin.binding.clone());
            }
            facts.push(
                wire_facts(&current, &self.instance, now_unix_ms())
                    .map_err(|error| self.refusal(&error))?,
            );
        }
        Ok(FactsReply { facts })
    }

    /// One single-writer refresh under the request's condition.
    ///
    /// # Errors
    /// The custody refusal.
    pub async fn refresh(
        &self,
        _version: u16,
        request: &facts::RefreshRequest,
    ) -> Result<RefreshReply, GatewayRefusal> {
        let fence = |fence: &envelope::ExpectedFence| {
            Ok::<_, GatewayRefusal>(ExpectedFence {
                account_binding: IdentityDigest::from_hex(fence.account_binding.as_str())
                    .ok_or(GatewayRefusal::EnvelopeInvalid {})?,
                generation: CredentialGeneration::new(fence.generation)
                    .map_err(|_| GatewayRefusal::EnvelopeInvalid {})?,
            })
        };
        let refresh = match &request.mode {
            RefreshMode::IfDue { expected } => RefreshRequest::IfDue {
                expected: fence(expected)?,
            },
            RefreshMode::AfterRejection {
                rejected,
                selection_epoch_digest,
            } => RefreshRequest::AfterRejection {
                rejected: fence(rejected)?,
                selection_epoch_digest: selection_epoch_digest
                    .as_ref()
                    .map(|digest| {
                        IdentityDigest::from_hex(digest.as_str())
                            .ok_or(GatewayRefusal::EnvelopeInvalid {})
                    })
                    .transpose()?,
            },
        };
        let facts = self.refresh_with(&request.account, refresh).await?;
        Ok(RefreshReply { facts })
    }

    /// The operator's forced refresh of `account`.
    ///
    /// # Errors
    /// The custody refusal.
    pub async fn operator_refresh(
        &self,
        _version: u16,
        account: &GatewayAccount,
    ) -> Result<facts::AccountFacts, GatewayRefusal> {
        self.refresh_with(account, RefreshRequest::Operator).await
    }

    async fn refresh_with(
        &self,
        account: &GatewayAccount,
        request: RefreshRequest,
    ) -> Result<facts::AccountFacts, GatewayRefusal> {
        let (kind, slot) = self.kind(account)?;
        let current = kind
            .custodian
            .refresh(&slot, request)
            .await
            .map_err(|error| self.refusal(&error))?;
        wire_facts(&current, &self.instance, now_unix_ms()).map_err(|error| self.refusal(&error))
    }

    /// Answers one JSON call: facts, refresh, or the admin operator refresh.
    /// Other admin calls are the product gateway's and are refused
    /// `scope_denied` here.
    ///
    /// # Errors
    /// A malformed body is `envelope_invalid`; otherwise the call's refusal.
    pub async fn call(
        &self,
        version: u16,
        endpoint: Endpoint,
        body: &[u8],
    ) -> Result<Vec<u8>, GatewayRefusal> {
        let invalid = |_| GatewayRefusal::EnvelopeInvalid {};
        let encoded = match endpoint {
            Endpoint::Facts => call::encode(
                &self
                    .facts(version, &call::decode(body).map_err(invalid)?)
                    .await?,
            ),
            Endpoint::Refresh => call::encode(
                &self
                    .refresh(version, &call::decode(body).map_err(invalid)?)
                    .await?,
            ),
            Endpoint::Admin => match call::decode::<AdminRequest>(body).map_err(invalid)? {
                AdminRequest::Refresh { account } => call::encode(&AdminResponse::Refreshed {
                    facts: Box::new(self.operator_refresh(version, &account).await?),
                }),
                _ => return Err(GatewayRefusal::ScopeDenied {}),
            },
            _ => return Err(GatewayRefusal::EnvelopeInvalid {}),
        };
        encoded.map_err(|_| GatewayRefusal::Internal {})
    }
}

/// The HTTP/1.1 client a product gateway uses for its upstream hop.
///
/// The client has streaming-inference limits. The relay server owns its
/// upstream connection pool and only uses it for eligible requests. Each relay
/// narrows them to the caller's own, so a bound here only ever shortens a
/// caller's: the default 30-second head and idle bounds would cut every
/// model stream that a caller allows to stay silent longer. A product
/// gateway passes it to [`RelayServer::new`]; plakd does not name the HTTP
/// crate.
///
/// # Errors
///
/// Returns the transport configuration error.
pub fn http1_upstream()
-> Result<plakous_providers::transport::Client, plakous_providers::transport::ConfigError> {
    plakous_providers::transport::Client::new_http1(
        plakous_providers::transport::Limits::for_streaming_inference(),
    )
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The in-process gateway: [`LocalCustody`] served to this process's own
/// host, and to a same-user Unix socket peer, as the local administrator.
/// Every other peer is refused.
#[derive(Debug)]
pub struct InProcessGateway {
    custody: LocalCustody,
}

impl InProcessGateway {
    /// Serves `custody`.
    #[must_use]
    pub const fn new(custody: LocalCustody) -> Self {
        Self { custody }
    }

    /// The in-memory endpoint of a gateway serving `custody`, whose upstream
    /// exchanges use `upstream` (its fault plan applies to that hop).
    #[must_use]
    pub fn endpoint(
        custody: LocalCustody,
        upstream: plakous_providers::transport::Client,
    ) -> GatewayEndpoint {
        Self::endpoint_for(&Self::server(custody, upstream))
    }

    /// The relay server core over `custody`.
    #[must_use]
    pub fn server(
        custody: LocalCustody,
        upstream: plakous_providers::transport::Client,
    ) -> RelayServer<Self> {
        let instance = custody.instance().clone();
        RelayServer::new(Arc::new(Self::new(custody)), upstream, instance)
    }

    /// An in-memory endpoint serving each connection with `server`.
    #[must_use]
    pub fn endpoint_for(server: &RelayServer<Self>) -> GatewayEndpoint {
        let server = server.clone();
        GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
            let server = server.clone();
            tokio::spawn(async move {
                let _ = server.serve(io, Peer::InProcess).await;
            });
        }))
    }
}

impl GatewayService for InProcessGateway {
    type Principal = ();

    fn authenticate(&self, peer: &Peer, _key: Option<&[u8]>) -> Result<(), GatewayRefusal> {
        match peer {
            Peer::InProcess | Peer::Unix { same_user: true } => Ok(()),
            Peer::Unix { same_user: false } | Peer::Tcp(_) => {
                Err(GatewayRefusal::Unauthenticated {})
            }
        }
    }

    fn relay_caller(&self, (): &(), account: &GatewayAccount) -> Result<String, GatewayRefusal> {
        self.custody.kind(account)?;
        Ok(String::new())
    }

    fn inject<'a>(
        &'a self,
        (): &'a (),
        version: u16,
        envelope: &'a RelayEnvelope,
    ) -> ServiceFuture<'a, Injection> {
        Box::pin(self.custody.inject(version, envelope))
    }

    fn call<'a>(
        &'a self,
        (): &'a (),
        version: u16,
        endpoint: Endpoint,
        body: &'a [u8],
    ) -> ServiceFuture<'a, Vec<u8>> {
        Box::pin(self.custody.call(version, endpoint, body))
    }
}

#[cfg(all(test, any(feature = "openai", feature = "codex")))]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;
