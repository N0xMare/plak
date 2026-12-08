//! Amp through a credential gateway: the token stays at the gateway, which
//! fills `authorization` only on the pinned Threads API requests
//! ([`super::pins::AMP_UPSTREAM_PINS`]). Nothing here holds or sees it.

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

use super::ExternalAgentError;
use super::amp::{AMP_DEFAULT_ORIGIN, AmpEndpoint, AmpExternalAgent, MAX_RESPONSE_BYTES};
use crate::gateway::GatewayCustody;

/// An [`HttpTransport`] that relays each Amp request through a credential
/// gateway with the token of its `amp` account. It refuses a request that
/// carries its own `authorization` or names another origin, and reports a
/// gateway that holds no ready token before anything is relayed.
pub struct AmpGatewayTransport {
    custody: GatewayCustody,
    slot: CustodySlot,
    #[cfg(not(target_arch = "wasm32"))]
    client: plakous_providers::transport::Client,
}

impl std::fmt::Debug for AmpGatewayTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AmpGatewayTransport")
            .field("account", &self.slot.as_str())
            .finish_non_exhaustive()
    }
}

fn limits() -> Limits {
    Limits {
        max_request_body_bytes: 2 * 1024 * 1024,
        max_response_body_bytes: MAX_RESPONSE_BYTES,
        ..Limits::default()
    }
}

impl AmpExternalAgent {
    /// Amp at `https://ampcode.com` with the token the gateway behind
    /// `custody` holds for its `amp` account. Construction sends nothing;
    /// each call reads the account's facts first, so a gateway without a
    /// ready token answers that call alone.
    ///
    /// # Errors
    /// [`ExternalAgentError::InvalidRequest`] when the relay client cannot be
    /// configured.
    pub fn through_gateway(custody: &GatewayCustody) -> Result<Self, ExternalAgentError> {
        let slot = CustodySlot::new("amp").map_err(|_| {
            ExternalAgentError::InvalidRequest("the gateway account is malformed".to_owned())
        })?;
        let transport = AmpGatewayTransport {
            custody: custody.clone(),
            slot,
            #[cfg(not(target_arch = "wasm32"))]
            client: custody.transport().client(
                plakous_providers::transport::Client::new(limits()).map_err(|_| {
                    ExternalAgentError::InvalidRequest(
                        "the relay client could not be configured".to_owned(),
                    )
                })?,
            ),
        };
        Ok(Self::with_transport_credential(
            Arc::new(transport),
            AmpEndpoint::default(),
        ))
    }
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

impl AmpGatewayTransport {
    /// The relay request for `request`, with the custodied placeholder in
    /// `authorization` at the account's current fence.
    async fn prepare(&self, request: &HttpRequest) -> Result<Request, HttpTransportError> {
        if request
            .headers()
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            return Err(refused(
                "a relayed amp request may not carry its own credential",
            ));
        }
        let path = request
            .url()
            .strip_prefix(AMP_DEFAULT_ORIGIN)
            .filter(|path| path.starts_with('/'))
            .ok_or_else(|| {
                refused("the credential gateway relays amp only to https://ampcode.com")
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
        let fence = facts
            .expected_fence()
            .filter(|_| facts.status == CustodyStatus::Ready)
            .ok_or_else(|| {
                refused(format!(
                    "the credential gateway holds no ready `{account}` token; set one on the gateway host with `plak-gateway key set {account}`"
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
            Origin::parse(AMP_DEFAULT_ORIGIN).map_err(|_| refused("invalid amp origin"))?,
            Method::from_bytes(request.method().as_bytes())
                .map_err(|_| refused("invalid method"))?,
            path,
            headers,
            Bytes::copy_from_slice(request.body_bytes()),
            &limits(),
        )
        .map_err(|_| refused("the amp request exceeds the relay bounds"))
    }
}

fn head(
    status: u16,
    headers: impl Iterator<Item = (String, Vec<u8>)>,
) -> (u16, Vec<(String, Vec<u8>)>) {
    (status, headers.collect())
}

impl HttpTransport for AmpGatewayTransport {
    #[cfg(target_arch = "wasm32")]
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        use plakous_providers::transport::relay::RelayBodyFrame;
        let this = Self {
            custody: self.custody.clone(),
            slot: self.slot.clone(),
        };
        Box::pin(async move {
            let prepared = this.prepare(&request).await?;
            let relay = Arc::clone(this.custody.custodian().relay());
            let response = relay
                .execute(&limits(), prepared, RelayClient::call_control())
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
        let this = Self {
            custody: self.custody.clone(),
            slot: self.slot.clone(),
            client: self.client.clone(),
        };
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
