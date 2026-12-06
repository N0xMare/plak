//! [`HttpTransport`] over the bounded Plakous HTTP client.

use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
pub use plakous_providers::transport::RouteTransport;
use plakous_providers::transport::{
    Client, ExchangeControl, HeaderMap, HeaderName, HeaderValue, Limits, Method,
};

use super::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind,
};

/// [`HttpTransport`] over one bounded [`Client`], for absolute `https` URLs
/// and plain `http` to a loopback literal.
/// Each exchange is bounded by `deadline` up to its response head, and then
/// by the client's per-chunk idle timeout.
#[derive(Clone, Debug)]
pub struct NativeHttpTransport {
    client: Client,
    deadline: Duration,
}

impl NativeHttpTransport {
    /// Creates a transport with the library's bounded, pooled streaming HTTP client.
    ///
    /// `deadline` bounds each exchange up to the response head.
    ///
    /// # Errors
    ///
    /// Refuses an invalid deadline or unusable native HTTP configuration.
    pub fn new(deadline: Duration) -> Result<Self, HttpTransportError> {
        if deadline.is_zero() || Instant::now().checked_add(deadline).is_none() {
            return Err(invalid("invalid response-head deadline"));
        }
        let client = Client::new(Limits::for_streaming_inference())
            .map_err(|_| invalid("invalid native HTTP client configuration"))?
            .pooled();
        Ok(Self { client, deadline })
    }
}

fn invalid(message: &str) -> HttpTransportError {
    HttpTransportError::new(HttpTransportErrorKind::InvalidRequest, message)
}

fn wire_request(
    client: &Client,
    request: &HttpRequest,
) -> Result<plakous_providers::transport::Request, HttpTransportError> {
    let url = request.url();
    let (rest, plain) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (rest, false),
        (None, Some(rest)) => (rest, true),
        (None, None) => return Err(invalid("request URL is not an absolute http(s) URL")),
    };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    let origin = if plain {
        loopback_origin(authority)
    } else {
        plakous_providers::transport::Origin::parse(&format!("https://{authority}/")).ok()
    }
    .ok_or_else(|| invalid("request URL has an invalid origin"))?;
    let path = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    let method = Method::from_bytes(request.method().as_bytes())
        .map_err(|_| invalid("request method is invalid"))?;
    let mut headers = HeaderMap::new();
    for (name, value) in request.headers() {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid("request header name is invalid"))?;
        let value = HeaderValue::from_bytes(value)
            .map_err(|_| invalid("request header value is invalid"))?;
        headers.append(name, value);
    }
    plakous_providers::transport::Request::new(
        origin,
        method,
        &path,
        headers,
        plakous_providers::transport::Bytes::copy_from_slice(request.body_bytes()),
        client.limits(),
    )
    .map_err(|_| invalid("request was refused by the transport limits"))
}

/// Plain HTTP only to a loopback literal: `127.0.0.1` or `[::1]`.
fn loopback_origin(authority: &str) -> Option<plakous_providers::transport::Origin> {
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (host, rest) = bracketed.split_once(']')?;
            (host, rest.strip_prefix(':'))
        }
        None => match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    let port = port.map_or(Some(80), |port| port.parse().ok())?;
    plakous_providers::transport::Origin::loopback_http(host.parse().ok()?, port).ok()
}

impl HttpTransport for NativeHttpTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let client = self.client.clone();
        let deadline = self.deadline;
        Box::pin(async move {
            let wire = wire_request(&client, &request)?;
            let deadline = Instant::now()
                .checked_add(deadline)
                .ok_or_else(|| invalid("invalid response-head deadline"))?;
            let control = ExchangeControl::streaming(
                deadline,
                plakous_providers::transport::CancellationToken::new(),
            );
            let response = client.execute(wire, control).await.map_err(|failure| {
                HttpTransportError::new(HttpTransportErrorKind::Exchange, failure.to_string())
            })?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
                .collect();
            let body =
                futures_util::stream::unfold(Some(response.into_body()), |body| async move {
                    let mut body = body?;
                    let chunk = body.next_chunk().await?;
                    Some(match chunk {
                        Ok(bytes) => (Ok(bytes.to_vec()), Some(body)),
                        Err(failure) => (
                            Err(HttpTransportError::new(
                                HttpTransportErrorKind::Body,
                                failure.to_string(),
                            )),
                            None,
                        ),
                    })
                })
                .boxed();
            Ok(HttpResponse::new(status, headers, body))
        })
    }
}
