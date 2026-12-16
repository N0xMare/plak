//! An [`HttpTransport`] that relays each request through a credential
//! gateway, which fills `authorization` from one account it holds. The
//! transport never holds or sees the credential: it sends the account's
//! custodied placeholder, and the gateway pins the upstream it may reach.

use std::sync::Arc;

use futures_util::stream;
use plakous_model::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind as Kind,
};
use plakous_providers::auth::custody::{
    CredentialCustodian as _, CredentialField, CustodySlot, CustodyStatus,
};
use plakous_providers::transport::relay::RelayClient;
use plakous_providers::transport::{
    Bytes, HeaderMap, HeaderName, HeaderValue, Limits, Method, Origin, Request,
    sensitive_header_value,
};

use super::GatewayCustody;

/// Relays requests to one origin with one gateway account's credential in
/// `authorization`. It refuses a request that carries its own credential or
/// names another origin, and a gateway that holds no ready credential for
/// the account, before anything is relayed.
pub struct GatewayHttpTransport {
    custody: GatewayCustody,
    slot: CustodySlot,
    origin: Arc<str>,
    parsed: Origin,
    /// The gateway's binding of the one exact URL it pins for the account,
    /// when it pins one, as its facts report it.
    binding: Option<Arc<str>>,
    /// How the operator readies the account, named when it is not ready.
    remedy: Arc<str>,
    limits: Limits,
    #[cfg(not(target_arch = "wasm32"))]
    client: plakous_providers::transport::Client,
}

impl std::fmt::Debug for GatewayHttpTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GatewayHttpTransport")
            .field("account", &self.slot.as_str())
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl GatewayHttpTransport {
    /// Relays to `origin` with the credential the gateway behind `custody`
    /// holds for `account`, each request within `max_request_bytes` and
    /// `max_response_bytes`. Construction sends nothing.
    ///
    /// # Errors
    /// Refuses a malformed account or origin, or a relay client that cannot
    /// be configured.
    pub fn new(
        custody: &GatewayCustody,
        account: &str,
        origin: &str,
        max_request_bytes: usize,
        max_response_bytes: usize,
    ) -> Result<Self, HttpTransportError> {
        let slot =
            CustodySlot::new(account).map_err(|_| refused("the gateway account is malformed"))?;
        let parsed = relay_origin(origin)?;
        let limits = Limits {
            max_request_body_bytes: max_request_bytes,
            max_response_body_bytes: max_response_bytes,
            ..Limits::default()
        };
        Ok(Self {
            #[cfg(not(target_arch = "wasm32"))]
            client: custody.transport().client(
                plakous_providers::transport::Client::new(limits.clone())
                    .map_err(|_| refused("the relay client could not be configured"))?,
            ),
            custody: custody.clone(),
            slot,
            origin: origin.into(),
            parsed,
            binding: None,
            remedy: format!("set one on the gateway host with `plak-gateway key set {account}`")
                .into(),
            limits,
        })
    }

    /// Names how the operator readies the account when it is not ready.
    #[must_use]
    pub fn with_remedy(mut self, remedy: &str) -> Self {
        self.remedy = remedy.into();
        self
    }

    /// Requires the gateway to pin exactly `binding` for the account, so a
    /// gateway configured for another URL is refused before any request.
    #[must_use]
    pub fn pinned_to(mut self, binding: &str) -> Self {
        self.binding = Some(binding.into());
        self
    }

    /// The relay request for `request`, with the custodied placeholder in
    /// `authorization` at the account's current fence.
    async fn prepare(&self, request: &HttpRequest) -> Result<Request, HttpTransportError> {
        if request
            .headers()
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            return Err(refused(
                "a relayed request may not carry its own credential",
            ));
        }
        let path = request
            .url()
            .strip_prefix(&*self.origin)
            .filter(|path| path.starts_with('/'))
            .ok_or_else(|| {
                refused(format!(
                    "the credential gateway relays this account only to {}",
                    self.origin
                ))
            })?;
        let account = self.slot.as_str();
        let facts = self
            .custody
            .custodian()
            .facts(&self.slot)
            .await
            .map_err(|error| {
                refused(format!(
                    "the credential gateway could not report the `{account}` account: {error}"
                ))
            })?;
        if let Some(binding) = &self.binding
            && facts
                .wire_identity
                .get(super::CONFIGURED_POST_BINDING)
                .map(String::as_str)
                != Some(binding)
        {
            return Err(refused(format!(
                "the credential gateway does not pin this URL for the `{account}` account"
            )));
        }
        let fence = facts
            .expected_fence()
            .filter(|_| facts.status == CustodyStatus::Ready)
            .ok_or_else(|| {
                refused(format!(
                    "the credential gateway holds no ready `{account}` credential; {}",
                    self.remedy
                ))
            })?;
        let mut headers = HeaderMap::new();
        for (name, value) in request.headers() {
            headers.append(
                HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| refused("invalid header name"))?,
                HeaderValue::from_bytes(value).map_err(|_| refused("invalid header value"))?,
            );
        }
        headers.insert(
            HeaderName::from_static("authorization"),
            sensitive_header_value(
                CredentialField::custodied(&self.slot, &fence).into_header_bytes(),
            )
            .map_err(|_| refused("invalid custodied field"))?,
        );
        Request::new(
            self.parsed.clone(),
            Method::from_bytes(request.method().as_bytes())
                .map_err(|_| refused("invalid method"))?,
            path,
            headers,
            Bytes::copy_from_slice(request.body_bytes()),
            &self.limits,
        )
        .map_err(|_| refused("the request exceeds the relay bounds"))
    }

    fn handle(&self) -> Self {
        Self {
            custody: self.custody.clone(),
            slot: self.slot.clone(),
            origin: Arc::clone(&self.origin),
            parsed: self.parsed.clone(),
            binding: self.binding.clone(),
            remedy: Arc::clone(&self.remedy),
            limits: self.limits.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            client: self.client.clone(),
        }
    }
}

/// `origin` as the relay names it: `https://`, or `http://` to exactly
/// `127.0.0.1` or `[::1]`.
fn relay_origin(origin: &str) -> Result<Origin, HttpTransportError> {
    let malformed = || refused("the relayed origin is malformed");
    let Some(authority) = origin.strip_prefix("http://") else {
        return Origin::parse(origin).map_err(|_| malformed());
    };
    let address: std::net::SocketAddr = authority.parse().map_err(|_| malformed())?;
    Origin::loopback_http(address.ip(), address.port()).map_err(|_| malformed())
}

fn refused(message: impl Into<String>) -> HttpTransportError {
    HttpTransportError::new(Kind::InvalidRequest, message)
}

/// The relay failure as a transport error: one proven unsent is a refusal.
fn relay_failure(failure: &plakous_providers::transport::Failure) -> HttpTransportError {
    let kind = if failure.transmission().peer_cannot_have_acted() {
        Kind::InvalidRequest
    } else {
        Kind::Exchange
    };
    HttpTransportError::new(kind, format!("credential gateway relay failed: {failure}"))
}

fn head(
    status: u16,
    headers: impl Iterator<Item = (String, Vec<u8>)>,
) -> (u16, Vec<(String, Vec<u8>)>) {
    (status, headers.collect())
}

impl HttpTransport for GatewayHttpTransport {
    #[cfg(target_arch = "wasm32")]
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        use plakous_providers::transport::relay::RelayBodyFrame;
        let this = self.handle();
        Box::pin(async move {
            let prepared = this.prepare(&request).await?;
            let relay = Arc::clone(this.custody.custodian().relay());
            let response = relay
                .execute(&this.limits, prepared, RelayClient::call_control())
                .await
                .map_err(|failure| relay_failure(&failure))?;
            let (status, headers) = head(
                response.status().as_u16(),
                response
                    .headers()
                    .iter()
                    .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec())),
            );
            let body = stream::unfold(Some(response), |response| async move {
                let mut response = response?;
                loop {
                    match response.next_frame().await? {
                        Ok(RelayBodyFrame::Data(bytes)) => {
                            return Some((Ok(bytes.to_vec()), Some(response)));
                        }
                        Ok(RelayBodyFrame::Trailers(_)) => {}
                        Err(failure) => {
                            return Some((
                                Err(HttpTransportError::new(
                                    Kind::Body,
                                    format!("credential gateway relay body failed: {failure}"),
                                )),
                                None,
                            ));
                        }
                    }
                }
            });
            Ok(HttpResponse::new(status, headers, Box::pin(body)))
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let this = self.handle();
        Box::pin(async move {
            let prepared = this.prepare(&request).await?;
            let response = this
                .client
                .execute(prepared, RelayClient::call_control())
                .await
                .map_err(|failure| relay_failure(&failure))?;
            let (status, headers) = head(
                response.status().as_u16(),
                response
                    .headers()
                    .iter()
                    .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec())),
            );
            let body = stream::unfold(Some(response.into_body()), |body| async move {
                let mut body = body?;
                match body.next_chunk().await? {
                    Ok(bytes) => Some((Ok(bytes.to_vec()), Some(body))),
                    Err(failure) => Some((
                        Err(HttpTransportError::new(
                            Kind::Body,
                            format!("credential gateway relay body failed: {failure}"),
                        )),
                        None,
                    )),
                }
            });
            Ok(HttpResponse::new(status, headers, Box::pin(body)))
        })
    }
}

/// The gateway account that custodies MCP server `server`'s bearer: an
/// account kind admits no `_`, which a server id may hold and its account
/// spells `-`; a server id holds no `-`, so no two ids share an account.
#[must_use]
pub fn mcp_account(server: &str) -> String {
    format!("{MCP_ACCOUNT_PREFIX}{}", server.replace('_', "-"))
}

/// The prefix of every MCP server's gateway account.
pub const MCP_ACCOUNT_PREFIX: &str = "mcp-";

/// The binding a gateway reports for the one MCP URL it pins.
#[must_use]
pub fn mcp_pin_binding(url: &str) -> String {
    plakous_model::sha256_hex(&[b"plakous.mcp.exact-post.v1\0", url.as_bytes()])
}
