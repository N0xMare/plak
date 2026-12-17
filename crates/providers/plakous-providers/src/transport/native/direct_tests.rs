//! Loopback TLS tests for one-shot HTTP/1 and HTTP/2 exchanges.

use std::convert::Infallible;
use std::error::Error;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ClientConfig;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_rustls::server::TlsStream;

use crate::transport::native::test_tls::{Endpoint, endpoint_with_versions};
use crate::transport::{
    Bytes, CancellationToken, Client, ConnectionUse, ErrorKind, ExchangeControl, Failure,
    HeaderMap, Limits, Method, Origin, Phase, Request, TransmissionFact, WireProtocol,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const H1: &[u8] = b"http/1.1";
const H2: &[u8] = b"h2";

async fn endpoint(alpn: &[u8]) -> TestResult<Endpoint> {
    endpoint_with_versions(alpn, rustls::DEFAULT_VERSIONS).await
}

/// A keep-alive peer that counts the connections it accepted and closed.
/// `/big` answers 256 KiB, `/close` asks an HTTP/1.1 client to close, and
struct Server {
    client: ClientConfig,
    origin: Origin,
    connections: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    _task: JoinHandle<()>,
}

impl Server {
    async fn start(alpn: &'static [u8]) -> TestResult<Self> {
        let Endpoint {
            listener,
            acceptor,
            client,
            origin,
        } = endpoint(alpn).await?;
        let connections = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        let ended = Arc::clone(&closed);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let ended = Arc::clone(&ended);
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        serve(stream, alpn).await;
                    }
                    ended.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        Ok(Self {
            client,
            origin,
            connections,
            closed,
            _task: task,
        })
    }

    fn pooled_client(&self, limits: Limits) -> TestResult<Client> {
        Ok(Client::with_tls_config(limits, self.client.clone())?.pooled())
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }
}

async fn serve(stream: TlsStream<TcpStream>, alpn: &[u8]) {
    let io = TokioIo::new(stream);
    let service = service_fn(respond);
    if alpn == H2 {
        let connection = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(io, service);
        let _ = connection.await;
    } else {
        let connection = hyper::server::conn::http1::Builder::new().serve_connection(io, service);
        let _ = connection.await;
    }
}

async fn respond(
    request: hyper::Request<Incoming>,
) -> Result<hyper::Response<Full<Bytes>>, Infallible> {
    let path = request.uri().path().to_owned();
    let _ = request.into_body().collect().await;
    let body = if path == "/big" {
        Bytes::from(vec![b'x'; 256 * 1_024])
    } else {
        Bytes::from_static(b"ok")
    };
    let mut response = hyper::Response::new(Full::new(body));
    if path == "/close" {
        response.headers_mut().insert(
            hyper::header::CONNECTION,
            hyper::header::HeaderValue::from_static("close"),
        );
    }
    Ok(response)
}

fn request(origin: &Origin, path: &str, body: Bytes, limits: &Limits) -> TestResult<Request> {
    Ok(Request::new(
        origin.clone(),
        Method::POST,
        path,
        HeaderMap::new(),
        body,
        limits,
    )?)
}

fn control() -> ExchangeControl {
    ExchangeControl::new(Instant::now() + Duration::from_secs(10))
}

/// Runs one exchange to its clean end and reports how its connection was used.
async fn exchange(client: &Client, origin: &Origin, path: &str) -> TestResult<ConnectionUse> {
    let limits = client.limits().clone();
    let response = client
        .execute(
            request(origin, path, Bytes::from_static(b"{}"), &limits)?,
            control(),
        )
        .await?;
    let connection = response
        .connection_use()
        .ok_or("a real exchange names its connection")?;
    let mut body = response.into_body();
    while let Some(chunk) = body.next_chunk().await {
        chunk?;
    }
    Ok(connection)
}

async fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    for _ in 0..500 {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}

#[tokio::test]
async fn an_unpooled_client_opens_a_fresh_connection_every_time() -> TestResult {
    for alpn in [H1, H2] {
        let server = Server::start(alpn).await?;
        let client = Client::with_tls_config(Limits::default(), server.client.clone())?;
        for _ in 0..2 {
            assert_eq!(
                exchange(&client, &server.origin, "/ok").await?,
                ConnectionUse::Fresh
            );
        }
        assert_eq!(server.connections(), 2);
        assert!(eventually(|| server.closed() == 2).await);
    }
    Ok(())
}

#[tokio::test]
async fn one_provider_authority_cannot_share_sockets_between_accounts_or_routes() -> TestResult {
    let server = Server::start(H1).await?;
    let client = server.pooled_client(Limits::default())?;
    for (route, account, grant, expected) in [
        ("oauth", b"a", b"x", ConnectionUse::Fresh),
        ("oauth", b"b", b"x", ConnectionUse::Fresh),
        ("api", b"a", b"x", ConnectionUse::Fresh),
        ("oauth", b"a", b"y", ConnectionUse::Fresh),
        ("oauth", b"a", b"x", ConnectionUse::Fresh),
        ("oauth", b"b", b"x", ConnectionUse::Fresh),
    ] {
        let client = client.with_credential_scope(route, account, grant);
        assert_eq!(exchange(&client, &server.origin, "/ok").await?, expected);
    }
    assert_eq!(server.connections(), 6);
    Ok(())
}

/// Every way an exchange can end short of a clean, fully read body closes
/// its connection, so the next exchange opens a fresh one.
#[tokio::test]
async fn a_connection_is_never_kept_after_an_unclean_end() -> TestResult {
    for alpn in [H1, H2] {
        let server = Server::start(alpn).await?;
        let client = server.pooled_client(Limits::default())?;
        let limits = client.limits().clone();
        let origin = &server.origin;
        let big = || request(origin, "/big", Bytes::from_static(b"{}"), &limits);

        // Dropped after one chunk.
        let mut body = client.execute(big()?, control()).await?.into_body();
        assert!(matches!(body.next_chunk().await, Some(Ok(_))));
        drop(body);

        // Closed before the end.
        let body = client.execute(big()?, control()).await?.into_body();
        body.close().await?;

        // Cancelled mid-body.
        let cancel = CancellationToken::new();
        let cancellable = ExchangeControl::with_cancellation(
            Instant::now() + Duration::from_secs(10),
            cancel.clone(),
        );
        let mut body = client.execute(big()?, cancellable).await?.into_body();
        assert!(matches!(body.next_chunk().await, Some(Ok(_))));
        cancel.cancel();
        assert!(matches!(
            body.next_chunk().await,
            Some(Err(failure)) if failure.kind() == ErrorKind::Cancelled
                && failure.connection_use() == Some(ConnectionUse::Fresh)
        ));

        // Failed on a body limit.
        let small = client.with_limits(Limits {
            max_response_body_bytes: 1_024,
            ..Limits::default()
        })?;
        // A declared length over the limit fails at the head, a streamed one
        // in the body; neither keeps the connection.
        let failure = match small.execute(big()?, control()).await {
            Err(failure) => Some(failure),
            Ok(response) => {
                let mut body = response.into_body();
                let mut failure = None;
                while let Some(chunk) = body.next_chunk().await {
                    if let Err(error) = chunk {
                        failure = Some(error);
                    }
                }
                failure
            }
        };
        assert!(matches!(
            failure,
            Some(failure) if matches!(failure.kind(), ErrorKind::LimitExceeded(_))
        ));

        assert_eq!(server.connections(), 4);
        assert_eq!(
            exchange(&client, origin, "/ok").await?,
            ConnectionUse::Fresh
        );
        assert_eq!(server.connections(), 5);
        assert!(eventually(|| server.closed() == 5).await);
    }
    Ok(())
}

#[tokio::test]
async fn a_response_asking_to_close_is_not_kept() -> TestResult {
    let server = Server::start(H1).await?;
    let client = server.pooled_client(Limits::default())?;
    assert_eq!(
        exchange(&client, &server.origin, "/close").await?,
        ConnectionUse::Fresh
    );
    assert_eq!(
        exchange(&client, &server.origin, "/ok").await?,
        ConnectionUse::Fresh
    );
    assert_eq!(server.connections(), 2);
    Ok(())
}

/// What a raw HTTP/1.1 peer does with each request it reads.
#[derive(Clone, Copy)]
enum Action {
    /// Reads the request head and closes with the body unread.
    CloseAfterHead,
    /// Reads the whole request and closes without answering.
    CloseAfterRequest,
    /// Answers 429 after the request head and holds the connection open
    /// without reading the body.
    RespondBeforeBody,
    /// Answers with a chunked body that never sends its terminal frame.
    EndPending,
}

async fn raw_peer(action: Action) -> TestResult<(Client, Origin, Arc<AtomicUsize>)> {
    let Endpoint {
        listener,
        acceptor,
        client,
        origin,
    } = endpoint(H1).await?;
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            let Ok(content_length) = read_head(&mut stream).await else {
                continue;
            };
            match action {
                Action::CloseAfterHead => continue,
                Action::RespondBeforeBody => {
                    let early = b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 2\r\n\r\nno";
                    let _ = stream.write_all(early).await;
                    // Hold the connection without reading the body.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
                Action::CloseAfterRequest | Action::EndPending => {}
            }
            if read_body(&mut stream, content_length).await.is_err() {
                continue;
            }
            if matches!(action, Action::CloseAfterRequest) {
                continue;
            }
            let response = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n";
            if stream.write_all(response).await.is_err() {
                continue;
            }
            let _ = stream.read(&mut [0_u8; 1]).await;
        }
    });
    let limits = Limits {
        max_request_body_bytes: 64 * 1_024 * 1_024,
        ..Limits::default()
    };
    let client = Client::with_tls_config(limits, client)?.pooled();
    Ok((client, origin, connections))
}

/// Reads one request head byte by byte, so nothing past it is consumed.
async fn read_head(stream: &mut TlsStream<TcpStream>) -> io::Result<usize> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
        if head.len() > 64 * 1_024 {
            return Err(io::Error::other("request head exceeded bound"));
        }
    }
    let head = String::from_utf8_lossy(&head);
    Ok(head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0))
}

async fn read_body(stream: &mut TlsStream<TcpStream>, length: usize) -> io::Result<()> {
    let mut buffer = vec![0_u8; 64 * 1_024];
    let mut remaining = length;
    while remaining > 0 {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        remaining = remaining.saturating_sub(read);
    }
    Ok(())
}

async fn failed_exchange(client: &Client, origin: &Origin, body: Bytes) -> TestResult<Failure> {
    let request = request(origin, "/turn", body, client.limits())?;
    match client.execute(request, control()).await {
        Ok(_) => Err("the exchange succeeded".into()),
        Err(failure) => Ok(failure),
    }
}

/// Once a reused connection took part of the request, its death is reported
/// with what the peer may have seen and is never retried.
#[tokio::test]
async fn a_connection_dying_mid_request_is_not_retried() -> TestResult {
    let (client, origin, connections) = raw_peer(Action::CloseAfterHead).await?;
    let failure = failed_exchange(
        &client,
        &origin,
        Bytes::from(vec![b'x'; 32 * 1_024 * 1_024]),
    )
    .await?;
    assert_eq!(failure.connection_use(), Some(ConnectionUse::Fresh));
    assert_eq!(failure.transmission(), TransmissionFact::RequestIncomplete);
    assert_eq!(failure.phase(), Phase::RequestWriteOrResponseHead);
    assert_eq!(failure.kind(), ErrorKind::Protocol);
    assert_eq!(failure.wire_protocol(), Some(WireProtocol::Http1));
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_connection_dying_after_the_request_is_not_retried() -> TestResult {
    let (client, origin, connections) = raw_peer(Action::CloseAfterRequest).await?;
    let failure = failed_exchange(&client, &origin, Bytes::from_static(b"{}")).await?;
    assert_eq!(failure.connection_use(), Some(ConnectionUse::Fresh));
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    Ok(())
}

/// A response that arrives while the request body is still going out ends
/// its exchange at once and never pools the connection.
#[tokio::test]
async fn an_early_response_to_an_unfinished_upload_is_not_kept() -> TestResult {
    let (client, origin, connections) = raw_peer(Action::RespondBeforeBody).await?;
    let request = request(
        &origin,
        "/upload",
        Bytes::from(vec![b'x'; 32 * 1_024 * 1_024]),
        client.limits(),
    )?;
    let response = client.execute(request, control()).await?;
    assert_eq!(response.status().as_u16(), 429);
    let mut body = response.into_body();
    assert!(matches!(body.next_chunk().await, Some(Ok(chunk)) if chunk.as_ref() == b"no"));
    let started = Instant::now();
    assert!(body.next_chunk().await.is_none());
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the body end waited {:?}",
        started.elapsed()
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_protocol_terminal_close_before_the_body_end_closes_at_once() -> TestResult {
    let (client, origin, _connections) = raw_peer(Action::EndPending).await?;
    let request = request(&origin, "/turn", Bytes::from_static(b"{}"), client.limits())?;
    let mut body = client.execute(request, control()).await?.into_body();
    assert!(matches!(body.next_chunk().await, Some(Ok(chunk)) if chunk.as_ref() == b"ok"));
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    body.close_after_protocol_terminal().await?;
    let elapsed = started.elapsed();
    assert!(elapsed.is_zero(), "waited {elapsed:?} for EOF");
    tokio::time::resume();
    Ok(())
}
