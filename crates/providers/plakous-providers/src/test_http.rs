//! Loopback TLS and HTTP/1.1 framing for provider contract tests.

use std::io;
use std::sync::Arc;

#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "auth-refresh"
))]
use crate::transport::{Client, Limits};
use crate::transport::{Origin, TlsConfigIdentity};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::AsyncReadExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// Fixture failures retain their underlying transport/configuration source.
pub(crate) type TestError = Box<dyn std::error::Error + Send + Sync>;
/// Result of an isolated fixture operation.
pub(crate) type TestResult<T = ()> = Result<T, TestError>;

/// Unassembled endpoint for tests that vary transport limits and TLS identity.
pub(crate) struct WireEndpoint {
    pub(crate) listener: TcpListener,
    pub(crate) acceptor: TlsAcceptor,
    pub(crate) client_config: ClientConfig,
    pub(crate) tls_identity: TlsConfigIdentity,
    pub(crate) origin: Origin,
}

/// Loopback-only TLS endpoint; the caller owns its serving task.
#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "auth-refresh"
))]
pub(crate) struct TestEndpoint {
    /// Bound IPv4 loopback listener.
    pub(crate) listener: TcpListener,
    /// TLS acceptor for the generated certificate.
    pub(crate) acceptor: TlsAcceptor,
    /// Client trusting only this fixture's certificate.
    pub(crate) client: Client,
    /// Exact bound loopback origin.
    pub(crate) origin: String,
}

/// Creates a loopback TLS endpoint with a fresh certificate and transport identity.
///
/// # Errors
///
/// Returns certificate, TLS configuration, bind, or transport configuration errors.
#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "auth-refresh"
))]
pub(crate) async fn test_endpoint() -> TestResult<TestEndpoint> {
    let WireEndpoint {
        listener,
        acceptor,
        client_config,
        tls_identity,
        origin,
    } = wire_endpoint().await?;
    let origin = format!("https://{}/", origin.binding_authority());
    let client =
        Client::with_tls_config_and_identity(Limits::default(), client_config, tls_identity)?;
    Ok(TestEndpoint {
        listener,
        acceptor,
        client,
        origin,
    })
}

pub(crate) async fn wire_endpoint() -> TestResult<WireEndpoint> {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])?;
    let certificate = certified.cert.der().clone();
    let private_key =
        rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], private_key.into())?;
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tls_identity = TlsConfigIdentity::from_parts(1, &[certificate.as_ref(), b"test-http"])?;
    let mut roots = RootCertStore::empty();
    roots.add(certificate)?;
    let client_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = Origin::parse(&format!("https://{}", listener.local_addr()?))?;
    Ok(WireEndpoint {
        listener,
        acceptor: TlsAcceptor::from(Arc::new(server)),
        client_config,
        tls_identity,
        origin,
    })
}

/// Frames one controlled HTTP/1.1 response.
#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
#[must_use]
pub(crate) fn response(status: &str, content_type: &str, body: &[u8], extra: &str) -> Vec<u8> {
    let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
            body.len()
        )
        .into_bytes();
    response.extend_from_slice(body);
    response
}

#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
pub(crate) fn http_response(status: &str, body: &[u8]) -> Vec<u8> {
    response(status, "application/json", body, "")
}

/// An expired listing must refuse before connecting, even with valid authority.
#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
pub(crate) async fn expired_listing<T, E: std::fmt::Display>(
    list: impl AsyncFnOnce(&Client, Origin, std::time::Instant) -> Result<T, E>,
) -> TestResult {
    use std::time::{Duration, Instant};
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = Origin::parse(&format!("https://{}/", listener.local_addr()?))?;
    let client = Client::new_http1(Limits::default())?;
    let deadline = Instant::now();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let Err(error) = list(&client, origin, deadline).await else {
        return Err("expired listing succeeded".into());
    };
    assert!(error.to_string().contains("DeadlineExceeded"), "{error}");
    let accepted = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
    assert!(
        accepted.is_err(),
        "a past deadline must not open a connection"
    );
    Ok(())
}

/// One request per connection. A client enforcing a body bound may close early.
#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
#[allow(
    clippy::expect_used,
    reason = "fixture setup and request capture must succeed"
)]
pub(crate) async fn serve(
    responses: Vec<Vec<u8>>,
) -> (Client, Origin, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::AsyncWriteExt as _;
    let endpoint = test_endpoint().await.expect("test server");
    let origin = Origin::parse(&endpoint.origin).expect("loopback origin");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in responses {
            let (stream, _) = endpoint.listener.accept().await.expect("accept");
            let mut stream = endpoint.acceptor.accept(stream).await.expect("tls");
            let request = read_request(&mut stream).await.expect("read");
            requests.push(String::from_utf8(request).expect("utf8"));
            let _ = stream.write_all(&reply).await;
            let _ = stream.shutdown().await;
        }
        requests
    });
    (endpoint.client, origin, server)
}

/// Reads one complete request, refusing truncated headers or bodies.
///
/// # Errors
///
/// Returns I/O, UTF-8, or premature-EOF errors from the controlled peer.
pub(crate) async fn read_request(
    stream: &mut tokio_rustls::server::TlsStream<TcpStream>,
) -> TestResult<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    let head_end = loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(io::Error::other("request ended before head").into());
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if request.len() > 128 * 1024 {
            return Err(io::Error::other("test request head exceeded bound").into());
        }
    };
    let head = std::str::from_utf8(&request[..head_end])?;
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while request.len() < head_end.saturating_add(length) {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(io::Error::other("request ended before body").into());
        }
        request.extend_from_slice(&buffer[..read]);
    }
    Ok(request)
}
