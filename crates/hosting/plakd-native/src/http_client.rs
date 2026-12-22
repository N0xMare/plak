//! Native [`HttpTransport`] ports for `SetupHost` and `plakd_core::gateway`:
//!
//! 1. `web()` (`fetch_url`): strictly SSRF-guarded public-unicast-only client
//!    blocking loopback, RFC 1918, link-local, `100.64.0.0/10` Tailnet, ULA,
//!    metadata, and non-public embedded NAT64/6to4 addresses before connecting.
//! 2. `gateway(label)` / `gateway_read()`: routes nominal `gateway.invalid`
//!    calls to the operator-configured gateway endpoint (`https://` or
//!    loopback/private/Tailnet `http://`), attaching `plak-gateway-label` on
//!    `/relay` requests.
//! 3. `mcp(url)`: operator-configured MCP endpoint over `https://` or
//!    loopback/private `http://`, pinned to its configured origin.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt as _;
use http::header::{
    CONNECTION, CONTENT_LENGTH, HOST, HeaderName, HeaderValue, PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{Method, Request};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use plakous::runtime::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind as Kind,
};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::config::{ConfigError, EndpointOrigin};

/// Default timeout covering DNS, TCP/TLS connect, request write, and response head.
pub const DEFAULT_HTTP_DEADLINE: Duration = Duration::from_secs(30);
const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_HEADERS: usize = 128;

/// Failure constructing an operator HTTP port.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct HttpPortError(#[from] ConfigError);

/// Builder/holder for the three native [`HttpTransport`] ports.
#[derive(Clone, Debug)]
pub struct NativeHttpPorts {
    gateway: Option<EndpointOrigin>,
    mcp_bindings: BTreeMap<String, EndpointOrigin>,
    deadline: Duration,
    tls: Arc<rustls::ClientConfig>,
}

impl NativeHttpPorts {
    /// Creates native HTTP ports with an optional configured gateway origin.
    pub fn new(gateway: Option<EndpointOrigin>) -> Self {
        Self {
            gateway,
            mcp_bindings: BTreeMap::new(),
            deadline: DEFAULT_HTTP_DEADLINE,
            tls: Arc::new(default_tls_config()),
        }
    }

    /// Overrides the per-request connect + response-head deadline.
    #[must_use]
    pub const fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Registers named MCP service bindings (maps `SetupHost::mcp(binding)`).
    #[must_use]
    pub fn with_mcp_bindings(mut self, bindings: BTreeMap<String, EndpointOrigin>) -> Self {
        self.mcp_bindings = bindings;
        self
    }

    /// Returns the strictly SSRF-guarded public-only transport for `fetch_url`.
    pub fn web(&self) -> Arc<dyn HttpTransport + Send + Sync> {
        Arc::new(PublicWebTransport {
            deadline: self.deadline,
            tls: Arc::clone(&self.tls),
        })
    }

    /// Returns the gateway transport attaching `plak-gateway-label` on `/relay`
    /// requests when `label` is non-empty.
    pub fn gateway(&self, label: &str) -> Arc<dyn HttpTransport + Send + Sync> {
        Arc::new(GatewayTransport {
            target: self.gateway.clone(),
            label: (!label.is_empty()).then(|| label.to_owned()),
            deadline: self.deadline,
            tls: Arc::clone(&self.tls),
        })
    }

    /// Returns the gateway transport without a line label (for Home readiness
    /// and account reads via `plakd_core::gateway`).
    pub fn gateway_read(&self) -> Arc<dyn HttpTransport + Send + Sync> {
        self.gateway("")
    }

    /// Returns an operator-configured MCP transport pinned to `url`'s origin
    /// (`https://` or private/loopback `http://`).
    pub fn mcp(&self, url: &str) -> Result<Arc<dyn HttpTransport + Send + Sync>, HttpPortError> {
        let origin = EndpointOrigin::parse(url, true)?;
        Ok(Arc::new(PinnedEndpointTransport {
            origin,
            deadline: self.deadline,
            tls: Arc::clone(&self.tls),
        }))
    }

    /// Resolves a `SetupHost::mcp(binding)` call: named bindings use their
    /// pinned origin; an empty binding uses an operator transport allowing
    /// `https://` or loopback/private literal `http://`.
    pub fn mcp_for_binding(&self, binding: &str) -> Arc<dyn HttpTransport + Send + Sync> {
        if binding.is_empty() {
            return Arc::new(OperatorEndpointTransport {
                deadline: self.deadline,
                tls: Arc::clone(&self.tls),
            });
        }
        match self.mcp_bindings.get(binding) {
            Some(origin) => Arc::new(PinnedEndpointTransport {
                origin: origin.clone(),
                deadline: self.deadline,
                tls: Arc::clone(&self.tls),
            }),
            None => Arc::new(UnconfiguredTransport("mcp binding is not configured")),
        }
    }
}

/// Admits strictly public unicast IP addresses, rejecting loopback, RFC 1918,
/// `100.64.0.0/10` Tailnet, link-local, metadata, documentation, multicast,
/// ULA, and embedded non-public IPv4 inside IPv4-mapped, NAT64, or 6to4.
pub fn is_public_unicast_ip(address: IpAddr) -> bool {
    let ip = match address.to_canonical() {
        IpAddr::V4(ip) => return is_public_v4(ip),
        IpAddr::V6(ip) => ip,
    };
    let octets = ip.octets();
    match ip.segments() {
        [0x64, 0xff9b, 0 | 1, 0, 0, 0, ..] => is_public_v4(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        )),
        [0x2002, ..] => is_public_v4(Ipv4Addr::new(octets[2], octets[3], octets[4], octets[5])),
        [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] => false,
        [first, ..] => (0x2000..=0x3fff).contains(&first),
    }
}

/// Refuses local and cloud metadata hostnames before DNS resolution.
pub fn refuses_public_hostname(host: &str) -> bool {
    let trimmed = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    trimmed.is_empty()
        || trimmed == "localhost"
        || trimmed.ends_with(".localhost")
        || trimmed == "metadata.google.internal"
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !matches!(
            ip.octets(),
            [0 | 224.., ..]
                | [100, 64..=127, ..]
                | [192, 0, 0, _]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
        )
}

fn default_tls_config() -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap_or_else(|_| unreachable!("ring supports TLS 1.2/1.3"))
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
    builder.alpn_protocols = vec![b"http/1.1".to_vec()];
    builder
}

struct PublicWebTransport {
    deadline: Duration,
    tls: Arc<rustls::ClientConfig>,
}

impl HttpTransport for PublicWebTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let deadline = self.deadline;
        let tls = Arc::clone(&self.tls);
        Box::pin(async move {
            let parsed = parse_request_url(request.url())?;
            let host = parsed.resolution_host();
            if refuses_public_hostname(host) {
                return Err(invalid(
                    "target hostname is not allowed for public web fetch",
                ));
            }
            let addrs = resolve_addrs(host, parsed.port, parsed.literal_ip, deadline).await?;
            if addrs.is_empty() || !addrs.iter().all(|addr| is_public_unicast_ip(addr.ip())) {
                return Err(invalid(
                    "target address is not a public unicast IP (SSRF blocked)",
                ));
            }
            execute_http1(
                &addrs,
                parsed.https,
                host,
                &parsed.authority,
                &parsed.path_and_query,
                &request,
                None,
                deadline,
                &tls,
            )
            .await
        })
    }
}

struct GatewayTransport {
    target: Option<EndpointOrigin>,
    label: Option<String>,
    deadline: Duration,
    tls: Arc<rustls::ClientConfig>,
}

impl HttpTransport for GatewayTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let target = self.target.clone();
        let label = self.label.clone();
        let deadline = self.deadline;
        let tls = Arc::clone(&self.tls);
        Box::pin(async move {
            let Some(target) = target else {
                return Err(HttpTransportError::new(
                    Kind::Exchange,
                    "credential gateway is not configured",
                ));
            };
            let parsed = parse_request_url(request.url())?;
            let nominal = !parsed.https
                && parsed.port == 80
                && parsed.authority.eq_ignore_ascii_case("gateway.invalid");
            let exact_target = parsed.https == target.is_https()
                && parsed.authority.eq_ignore_ascii_case(target.authority());
            if !nominal && !exact_target {
                return Err(invalid(
                    "gateway request URL must be http://gateway.invalid or configured gateway",
                ));
            }
            validate_gateway_request(&parsed.path_and_query, &request)?;
            let extra_header = label
                .filter(|_| parsed.path_and_query.ends_with("/relay"))
                .map(|val| (plakous::gateway::protocol::LABEL_HEADER, val));
            let addrs = resolve_addrs(
                target.resolution_host(),
                target.port(),
                target.literal_ip(),
                deadline,
            )
            .await?;
            if addrs.is_empty() {
                return Err(HttpTransportError::new(
                    Kind::Exchange,
                    "could not resolve gateway endpoint",
                ));
            }
            execute_http1(
                &addrs,
                target.is_https(),
                target.resolution_host(),
                target.authority(),
                &parsed.path_and_query,
                &request,
                extra_header,
                deadline,
                &tls,
            )
            .await
        })
    }
}

struct PinnedEndpointTransport {
    origin: EndpointOrigin,
    deadline: Duration,
    tls: Arc<rustls::ClientConfig>,
}

impl HttpTransport for PinnedEndpointTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let origin = self.origin.clone();
        let deadline = self.deadline;
        let tls = Arc::clone(&self.tls);
        Box::pin(async move {
            let parsed = parse_request_url(request.url())?;
            if parsed.https != origin.is_https()
                || parsed.port != origin.port()
                || !parsed
                    .resolution_host()
                    .eq_ignore_ascii_case(origin.resolution_host())
            {
                return Err(invalid("request URL does not match pinned endpoint origin"));
            }
            let addrs = resolve_addrs(
                origin.resolution_host(),
                origin.port(),
                origin.literal_ip(),
                deadline,
            )
            .await?;
            if addrs.is_empty() {
                return Err(HttpTransportError::new(
                    Kind::Exchange,
                    "could not resolve endpoint",
                ));
            }
            execute_http1(
                &addrs,
                origin.is_https(),
                origin.resolution_host(),
                origin.authority(),
                &parsed.path_and_query,
                &request,
                None,
                deadline,
                &tls,
            )
            .await
        })
    }
}

struct OperatorEndpointTransport {
    deadline: Duration,
    tls: Arc<rustls::ClientConfig>,
}

impl HttpTransport for OperatorEndpointTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let deadline = self.deadline;
        let tls = Arc::clone(&self.tls);
        Box::pin(async move {
            let origin = EndpointOrigin::parse(request.url(), true)
                .map_err(|_| invalid("endpoint URL is not https:// or private/loopback http://"))?;
            let parsed = parse_request_url(request.url())?;
            let addrs = resolve_addrs(
                origin.resolution_host(),
                origin.port(),
                origin.literal_ip(),
                deadline,
            )
            .await?;
            if addrs.is_empty() {
                return Err(HttpTransportError::new(
                    Kind::Exchange,
                    "could not resolve endpoint",
                ));
            }
            execute_http1(
                &addrs,
                origin.is_https(),
                origin.resolution_host(),
                origin.authority(),
                &parsed.path_and_query,
                &request,
                None,
                deadline,
                &tls,
            )
            .await
        })
    }
}

struct UnconfiguredTransport(&'static str);

impl HttpTransport for UnconfiguredTransport {
    fn send(&self, _request: HttpRequest) -> HttpResponseFuture {
        let message = self.0;
        Box::pin(async move { Err(HttpTransportError::new(Kind::Exchange, message)) })
    }
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    authority: String,
    path_and_query: String,
    literal_ip: Option<IpAddr>,
}

impl ParsedUrl {
    fn resolution_host(&self) -> &str {
        self.host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&self.host)
    }
}

fn parse_request_url(raw: &str) -> Result<ParsedUrl, HttpTransportError> {
    if raw.is_empty() || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(invalid("request URL is malformed"));
    }
    let url = Url::parse(raw).map_err(|_| invalid("request URL is not a valid absolute URL"))?;
    let https = match url.scheme() {
        "https" => true,
        "http" => false,
        _ => return Err(invalid("request URL must use http:// or https://")),
    };
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(invalid(
            "request URL must not contain credentials or fragment",
        ));
    }
    let host_str = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| invalid("request URL has no host"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| invalid("invalid port"))?;
    if port == 0 {
        return Err(invalid("request URL port must be non-zero"));
    }
    let literal_ip = match url.host() {
        Some(url::Host::Ipv4(v4)) => Some(IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => Some(IpAddr::V6(v6)),
        _ => None,
    };
    let authority = match url.port() {
        Some(explicit) => format!("{host_str}:{explicit}"),
        None => host_str.to_owned(),
    };
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    let path_and_query = match url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    Ok(ParsedUrl {
        https,
        host: host_str.to_owned(),
        port,
        authority,
        path_and_query,
        literal_ip,
    })
}

async fn resolve_addrs(
    host: &str,
    port: u16,
    literal_ip: Option<IpAddr>,
    deadline: Duration,
) -> Result<Vec<SocketAddr>, HttpTransportError> {
    if let Some(ip) = literal_ip {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let resolved = tokio::time::timeout(deadline, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| HttpTransportError::new(Kind::Exchange, "DNS lookup timed out"))?
        .map_err(|_| HttpTransportError::new(Kind::Exchange, "DNS lookup failed"))?;
    Ok(resolved.collect())
}

enum HttpStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for HttpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for HttpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    deadline: Duration,
) -> Result<TcpStream, HttpTransportError> {
    for &addr in addrs {
        let attempt = tokio::time::timeout(deadline, TcpStream::connect(addr)).await;
        if let Ok(Ok(stream)) = attempt {
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
    }
    Err(HttpTransportError::new(
        Kind::Exchange,
        "could not connect to target endpoint",
    ))
}

async fn execute_http1(
    addrs: &[SocketAddr],
    https: bool,
    tls_host: &str,
    authority: &str,
    path_and_query: &str,
    request: &HttpRequest,
    extra_header: Option<(&'static str, String)>,
    deadline: Duration,
    tls_config: &Arc<rustls::ClientConfig>,
) -> Result<HttpResponse, HttpTransportError> {
    if request.body_bytes().len() > MAX_REQUEST_BODY_BYTES {
        return Err(invalid("request body exceeds transport limit"));
    }
    let method = Method::from_bytes(request.method().as_bytes())
        .map_err(|_| invalid("request method is invalid"))?;
    if method == Method::CONNECT {
        return Err(invalid("CONNECT method is not permitted"));
    }
    if !path_and_query.starts_with('/') || path_and_query.starts_with("//") {
        return Err(invalid("request path is invalid"));
    }

    let mut builder = Request::builder().method(method).uri(path_and_query);
    builder = builder.header(HOST, authority);
    let extra_name = extra_header.as_ref().map(|(name, _)| *name);
    for (name, value) in request.headers() {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid("request header name is invalid"))?;
        if is_controlled_header(&header_name) {
            return Err(invalid("controlled framing header is not permitted"));
        }
        if extra_name.is_some_and(|owned| header_name.as_str().eq_ignore_ascii_case(owned)) {
            continue;
        }
        let header_value = HeaderValue::from_bytes(value)
            .map_err(|_| invalid("request header value is invalid"))?;
        builder = builder.header(header_name, header_value);
    }
    if let Some((name, value)) = extra_header {
        let header_name = HeaderName::from_static(name);
        let header_value = HeaderValue::from_str(&value)
            .map_err(|_| invalid("extra transport header value is invalid"))?;
        builder = builder.header(header_name, header_value);
    }
    let body_bytes = Bytes::copy_from_slice(request.body_bytes());
    let http_req = builder
        .body(Full::new(body_bytes))
        .map_err(|_| invalid("could not build HTTP request"))?;

    let head = tokio::time::timeout(deadline, async {
        let tcp = connect_any(addrs, deadline).await?;
        let stream = if https {
            let server_name = ServerName::try_from(tls_host.to_owned())
                .map_err(|_| invalid("invalid TLS server name"))?;
            let tls = TlsConnector::from(Arc::clone(tls_config))
                .connect(server_name, tcp)
                .await
                .map_err(|_| HttpTransportError::new(Kind::Exchange, "TLS handshake failed"))?;
            HttpStream::Tls(Box::new(tls))
        } else {
            HttpStream::Plain(tcp)
        };
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| HttpTransportError::new(Kind::Exchange, "HTTP/1.1 handshake failed"))?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let response = sender
            .send_request(http_req)
            .await
            .map_err(|_| HttpTransportError::new(Kind::Exchange, "HTTP exchange failed"))?;
        Ok::<_, HttpTransportError>((response, conn_task))
    })
    .await
    .map_err(|_| HttpTransportError::new(Kind::Exchange, "HTTP response head timed out"))??;

    let (response, conn_task) = head;
    let status = response.status().as_u16();
    if response.headers().len() > MAX_RESPONSE_HEADERS {
        conn_task.abort();
        return Err(HttpTransportError::new(
            Kind::Exchange,
            "response exceeded maximum header count",
        ));
    }
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
        .collect();

    let body = futures_util::stream::unfold(
        Some((response.into_body(), AbortConnOnDrop(conn_task))),
        |state| async move {
            let (mut incoming, conn_task) = state?;
            loop {
                match incoming.frame().await {
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data()
                            && !data.is_empty()
                        {
                            return Some((Ok(data.to_vec()), Some((incoming, conn_task))));
                        }
                    }
                    Some(Err(_)) => {
                        return Some((
                            Err(HttpTransportError::new(
                                Kind::Body,
                                "HTTP response body failed",
                            )),
                            None,
                        ));
                    }
                    None => {
                        return None;
                    }
                }
            }
        },
    )
    .boxed();

    Ok(HttpResponse::new(status, headers, body))
}

struct AbortConnOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortConnOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn validate_gateway_request(
    path_and_query: &str,
    request: &HttpRequest,
) -> Result<(), HttpTransportError> {
    const TRANSMISSION_HEADER: &str = "plak-gateway-transmission";
    let method = request.method();
    let discovery = method == "GET" && path_and_query == "/versions";
    let valid_post = method == "POST"
        && matches!(
            path_and_query,
            "/v2/facts"
                | "/v2/refresh"
                | "/v2/relay"
                | "/v2/admin"
                | "/v3/facts"
                | "/v3/refresh"
                | "/v3/relay"
                | "/v3/admin"
                | "/v3/reserve"
                | "/v3/attach"
                | "/v3/cancel"
        );
    if !(discovery || valid_post) {
        return Err(invalid("gateway method or path is not allowed"));
    }
    if discovery && !request.body_bytes().is_empty() {
        return Err(invalid("gateway /versions request must have an empty body"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut has_key = false;
    for (name, value) in request.headers() {
        let lower = name.to_ascii_lowercase();
        let journal_probe = lower == "prefer"
            && value == b"wait=0"
            && matches!(path_and_query, "/v3/attach" | "/v3/cancel");
        let allowed = lower == plakous::gateway::protocol::KEY_HEADER
            || lower == "content-type"
            || (lower == TRANSMISSION_HEADER && path_and_query == "/v3/relay")
            || (lower == plakous::gateway::protocol::LABEL_HEADER
                && path_and_query.ends_with("/relay"))
            || journal_probe;
        if !allowed || !seen.insert(lower.clone()) {
            return Err(invalid(
                "gateway request header is not allowed or duplicated",
            ));
        }
        if lower == plakous::gateway::protocol::KEY_HEADER && !value.is_empty() {
            has_key = true;
        }
    }
    if !has_key {
        return Err(invalid("gateway request requires plak-gateway-key"));
    }
    Ok(())
}

fn is_controlled_header(name: &HeaderName) -> bool {
    *name == HOST
        || *name == CONTENT_LENGTH
        || *name == CONNECTION
        || *name == TRANSFER_ENCODING
        || *name == PROXY_AUTHENTICATE
        || *name == PROXY_AUTHORIZATION
        || *name == UPGRADE
        || *name == TE
        || *name == TRAILER
        || name.as_str() == "proxy-connection"
        || name.as_str() == "keep-alive"
}

fn invalid(message: &str) -> HttpTransportError {
    HttpTransportError::new(Kind::InvalidRequest, message)
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use hyper::service::service_fn;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::*;

    #[test]
    fn public_unicast_blocks_ssrf_ranges_and_admits_public_ips() {
        for blocked in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "224.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:100.64.0.1",
            "64:ff9b::10.0.0.1",
            "2002:7f00:1::",
            "fd7a:115c:a1e0::1",
            "fe80::1",
        ] {
            assert!(
                !is_public_unicast_ip(blocked.parse().unwrap()),
                "must block {blocked}"
            );
        }
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "2606:4700:4700::1111",
        ] {
            assert!(
                is_public_unicast_ip(allowed.parse().unwrap()),
                "must allow {allowed}"
            );
        }
        assert!(refuses_public_hostname("localhost"));
        assert!(refuses_public_hostname("api.localhost."));
        assert!(refuses_public_hostname("metadata.google.internal"));
        assert!(!refuses_public_hostname("example.com"));
    }

    #[tokio::test]
    async fn web_transport_blocks_loopback_private_and_tailnet_ssrf() {
        let ports = NativeHttpPorts::new(None);
        let web = ports.web();
        for url in [
            "http://127.0.0.1:8080/secret",
            "http://[::1]:8080/secret",
            "http://10.0.0.5:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.10:8181/v3/admin",
            "http://localhost:8080/",
            "https://metadata.google.internal/",
        ] {
            let err = web.send(HttpRequest::new("GET", url)).await.unwrap_err();
            assert_eq!(err.kind(), Kind::InvalidRequest, "{url}: {err}");
        }
    }

    #[tokio::test]
    async fn gateway_transport_routes_nominal_url_and_attaches_label_only_on_relay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(tcp),
                            service_fn(move |req: Request<hyper::body::Incoming>| {
                                let tx = tx.clone();
                                async move {
                                    let path = req.uri().path().to_owned();
                                    let label = req
                                        .headers()
                                        .get(plakous::gateway::protocol::LABEL_HEADER)
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned);
                                    let _ = tx.send((path, label)).await;
                                    Ok::<_, Infallible>(hyper::Response::new(Full::new(
                                        Bytes::from_static(br#"{"versions":[3]}"#),
                                    )))
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let origin = EndpointOrigin::parse(&format!("http://{addr}"), false).unwrap();
        let ports = NativeHttpPorts::new(Some(origin));
        let gw = ports.gateway("line-42");

        // Non-relay path MUST NOT carry plak-gateway-label.
        let resp = gw
            .send(
                HttpRequest::new("GET", "http://gateway.invalid/versions")
                    .header(plakous::gateway::protocol::KEY_HEADER, "caller-key-1"),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let mut body = Vec::new();
        let mut stream = resp.into_body();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(body, br#"{"versions":[3]}"#);

        // /relay path MUST attach plak-gateway-label.
        let resp2 = gw
            .send(
                HttpRequest::new("POST", "http://gateway.invalid/v3/relay")
                    .header(plakous::gateway::protocol::KEY_HEADER, "caller-key-1")
                    .header("content-type", "application/json")
                    .body(b"{}".to_vec()),
            )
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200);

        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert_eq!(first, ("/versions".to_owned(), None));
        assert_eq!(second, ("/v3/relay".to_owned(), Some("line-42".to_owned())));

        // Unrelated host, wrong scheme/port on gateway.invalid, unknown path, or disallowed header are refused.
        for bad_req in [
            HttpRequest::new("GET", "https://evil.example/v3/relay")
                .header(plakous::gateway::protocol::KEY_HEADER, "k"),
            HttpRequest::new("GET", "https://gateway.invalid/versions")
                .header(plakous::gateway::protocol::KEY_HEADER, "k"),
            HttpRequest::new("GET", "http://gateway.invalid:8080/versions")
                .header(plakous::gateway::protocol::KEY_HEADER, "k"),
            HttpRequest::new("POST", "http://gateway.invalid/v3/unknown")
                .header(plakous::gateway::protocol::KEY_HEADER, "k"),
            HttpRequest::new("GET", "http://gateway.invalid/versions"),
            HttpRequest::new("GET", "http://gateway.invalid/versions")
                .header(plakous::gateway::protocol::KEY_HEADER, "k")
                .header("x-forbidden", "1"),
        ] {
            let bad = gw.send(bad_req).await.unwrap_err();
            assert_eq!(bad.kind(), Kind::InvalidRequest);
        }

        server.await.unwrap();
    }

    #[tokio::test]
    async fn mcp_transport_pins_origin_and_admits_loopback_private_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    TokioIo::new(tcp),
                    service_fn(|_req: Request<hyper::body::Incoming>| async move {
                        Ok::<_, Infallible>(hyper::Response::new(Full::new(Bytes::from_static(
                            b"ok-mcp",
                        ))))
                    }),
                )
                .await;
            let _ = done_rx.await;
        });

        let ports = NativeHttpPorts::new(None);
        // Public plain HTTP is refused.
        assert!(ports.mcp("http://8.8.8.8:9000/mcp").is_err());
        // Tailnet plain HTTP is admitted at construction.
        assert!(ports.mcp("http://100.100.1.2:9000/mcp").is_ok());

        let url = format!("http://{addr}/mcp");
        let mcp = ports.mcp(&url).unwrap();
        let resp = mcp.send(HttpRequest::new("POST", &url)).await.unwrap();
        assert_eq!(resp.status(), 200);

        // Request to a different origin is refused by the pinned transport.
        let mismatch = mcp
            .send(HttpRequest::new("POST", "https://other.example/mcp"))
            .await
            .unwrap_err();
        assert_eq!(mismatch.kind(), Kind::InvalidRequest);

        let _ = done_tx.send(());
        server.await.unwrap();
    }
}
