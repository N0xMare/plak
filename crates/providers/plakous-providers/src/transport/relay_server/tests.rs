//! The relay client and server core end to end over an in-memory gateway,
//! with a loopback fixture upstream behind the test-only dial override.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::gateway::protocol::envelope::RelayEnvelope;
use crate::gateway::protocol::facts::{
    AccountFacts, CredentialFacts, CredentialStatus, WireIdentity,
};
use crate::gateway::protocol::refusal::GatewayRefusal;
use crate::gateway::protocol::{Endpoint, GatewayAccount, HexDigest, UuidText};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::{GatewayService, Injection, Peer, RelayServer, ServiceFuture};
use crate::transport::native::test_hop::Fixture;
use crate::transport::relay::{
    GatewayEndpoint, InMemoryGateway, RelayCallError, RelayClient, custodied_placeholder,
};
use crate::transport::{
    Client, ErrorKind, ExchangeControl, HeaderMap, HeaderName, HeaderValue, Limits, Method, Origin,
    Phase, Request, SensitiveBytes, TransmissionFact, sensitive_header_value,
};

const LOGICAL: &str = "https://api.example.test";
const SECOND_ORIGIN: &str = "https://other.example.test";
const ACCOUNT: &str = "example/work";
const SECRET: &[u8] = b"Bearer synthetic-secret";

fn binding() -> HexDigest {
    HexDigest::from_bytes(&[0xab; 32])
}

/// A fixture upstream: records every raw request and answers each with the
/// next scripted reply, then closes the connection.
struct Upstream {
    origin: Origin,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    accepted: Arc<AtomicUsize>,
    closed: Arc<Notify>,
}

#[derive(Clone)]
enum Script {
    /// Write these bytes, then close.
    Reply(Vec<u8>),
    /// Write a head and part of a body, then hang until the caller leaves.
    HangAfter(Vec<u8>),
    FinishAfter(Vec<u8>, Arc<Notify>, Vec<u8>),
}

async fn upstream(script: Script) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let accepted = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(Notify::new());
    let (recorded, counter, notify) = (requests.clone(), accepted.clone(), closed.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let (recorded, notify, script) = (recorded.clone(), notify.clone(), script.clone());
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                recorded.lock().unwrap().push(request);
                match script {
                    Script::Reply(reply) => {
                        let _ = socket.write_all(&reply).await;
                        let _ = socket.shutdown().await;
                    }
                    Script::HangAfter(prefix) => {
                        let _ = socket.write_all(&prefix).await;
                        let mut rest = [0_u8; 16];
                        while matches!(socket.read(&mut rest).await, Ok(read) if read > 0) {}
                        notify.notify_one();
                    }
                    Script::FinishAfter(prefix, release, suffix) => {
                        let _ = socket.write_all(&prefix).await;
                        release.notified().await;
                        let _ = socket.write_all(&suffix).await;
                        let _ = socket.shutdown().await;
                    }
                }
            });
        }
    });
    Upstream {
        origin: Origin::loopback_http(IpAddr::V4(Ipv4Addr::LOCALHOST), port).unwrap(),
        requests,
        accepted,
        closed,
    }
}

/// Whether `bytes` hold one whole HTTP/1.1 message with a content length
/// (or none, for a bodiless one).
fn complete_message(bytes: &[u8]) -> bool {
    let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |value| value.trim().parse::<usize>().unwrap());
    bytes.len() >= end + 4 + length
}

async fn read_request(socket: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |value| value.trim().parse::<usize>().unwrap());
            if request.len() >= end + 4 + length {
                return request;
            }
        }
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => return request,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
}

fn ok_reply(content_type: &str, body: &[u8]) -> Vec<u8> {
    [
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\nx-upstream: kept\r\n\r\n",
            body.len()
        )
        .as_bytes(),
        body,
    ]
    .concat()
}

/// The test gateway's policy: one pinned origin and path prefix, one
/// custodied `authorization`, and a fence whose generation a test can move.
struct Service {
    binding: Mutex<HexDigest>,
    generation: AtomicU64,
    moves_per_inject: AtomicU64,
    held: Arc<AtomicUsize>,
    audited: Mutex<Vec<super::RelayOutcome>>,
    upstream_failure: Mutex<Option<crate::transport::Failure>>,
    failure_audited: Notify,
    cut: Mutex<Option<crate::transport::CancellationToken>>,
    facts_gate: Option<Arc<FactsGate>>,
    permit: AtomicBool,
    /// Relays still to refuse `busy` from `inject`, and its advice.
    busy: AtomicU64,
    busy_after_ms: AtomicU64,
    /// Relays still to refuse `busy` from `admit_relay`, as a gateway at
    /// capacity does.
    admit_busy: AtomicU64,
    /// When each ask reached the service.
    asks: Mutex<Vec<Instant>>,
    /// Relay guards alive, when `guard_relays`.
    guard_relays: AtomicBool,
    relay_guards: Arc<AtomicUsize>,
}

#[derive(Default)]
struct FactsGate {
    entered: Notify,
    release: Notify,
}

/// Counts itself held until dropped, as a store's Ready lease would be.
struct Hold(Arc<AtomicUsize>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Service {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            binding: Mutex::new(binding()),
            generation: AtomicU64::new(7),
            moves_per_inject: AtomicU64::new(0),
            held: Arc::new(AtomicUsize::new(0)),
            audited: Mutex::new(Vec::new()),
            upstream_failure: Mutex::new(None),
            failure_audited: Notify::new(),
            cut: Mutex::new(None),
            facts_gate: None,
            permit: AtomicBool::new(true),
            busy: AtomicU64::new(0),
            busy_after_ms: AtomicU64::new(0),
            admit_busy: AtomicU64::new(0),
            asks: Mutex::new(Vec::new()),
            guard_relays: AtomicBool::new(false),
            relay_guards: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn facts(&self) -> AccountFacts {
        AccountFacts {
            account: GatewayAccount::new(ACCOUNT).unwrap(),
            instance: UuidText::new("0b9e5f4c-7d3a-4e21-9f80-1a2b3c4d5e6f").unwrap(),
            observed_at_unix_ms: 1,
            credential: CredentialFacts {
                status: CredentialStatus::Ready,
                generation: Some(self.generation.load(Ordering::SeqCst)),
                access_expires_at_unix_ms: None,
                selection_epoch_digest: None,
            },
            identity: Some(crate::gateway::protocol::facts::IdentityFacts {
                account_binding: self.binding.lock().unwrap().clone(),
                credential_authority: binding(),
                email: None,
                plan: None,
            }),
            wire_identity: WireIdentity::default(),
            profile: None,
            key: None,
        }
    }
}

impl GatewayService for Service {
    type Principal = ();

    fn authenticate(&self, peer: &Peer, _key: Option<&[u8]>) -> Result<(), GatewayRefusal> {
        match peer {
            Peer::InProcess => Ok(()),
            _ => Err(GatewayRefusal::Unauthenticated {}),
        }
    }

    fn relay_caller(&self, (): &(), account: &GatewayAccount) -> Result<String, GatewayRefusal> {
        if account.as_str() != ACCOUNT || !self.permit.load(Ordering::SeqCst) {
            return Err(GatewayRefusal::ScopeDenied {});
        }
        Ok(String::new())
    }

    fn admit_relay(
        &self,
        (): &(),
    ) -> Result<Option<Box<dyn std::any::Any + Send>>, GatewayRefusal> {
        if take_one(&self.admit_busy) {
            self.asks.lock().unwrap().push(Instant::now());
            return Err(GatewayRefusal::Busy {
                retry_after_ms: 500,
            });
        }
        Ok(None)
    }

    fn inject<'a>(
        &'a self,
        (): &'a (),
        _version: u16,
        envelope: &'a RelayEnvelope,
    ) -> ServiceFuture<'a, Injection> {
        Box::pin(async move {
            self.asks.lock().unwrap().push(Instant::now());
            if take_one(&self.busy) {
                return Err(GatewayRefusal::Busy {
                    retry_after_ms: self.busy_after_ms.load(Ordering::SeqCst),
                });
            }
            if !self.permit.load(Ordering::SeqCst) {
                return Err(GatewayRefusal::ScopeDenied {});
            }
            let path = [LOGICAL, SECOND_ORIGIN]
                .into_iter()
                .find_map(|origin| envelope.url.strip_prefix(origin))
                .filter(|path| path.starts_with("/v1/"));
            let Some(path) = path.filter(|path| {
                envelope.method == "POST" || (envelope.method == "GET" && *path == "/v1/catalog")
            }) else {
                return Err(GatewayRefusal::UpstreamNotPinned {});
            };
            if envelope.custodied_names().collect::<Vec<_>>() != ["authorization"] {
                return Err(GatewayRefusal::CustodiedHeadersMismatch {});
            }
            let moves = self.moves_per_inject.load(Ordering::SeqCst);
            if moves > 0 {
                self.moves_per_inject.store(moves - 1, Ordering::SeqCst);
                self.generation.fetch_add(1, Ordering::SeqCst);
            }
            if envelope.expected.account_binding != *self.binding.lock().unwrap() {
                return Err(GatewayRefusal::AccountChanged {});
            }
            if envelope.expected.generation != self.generation.load(Ordering::SeqCst) {
                return Err(GatewayRefusal::FenceMoved {
                    facts: Box::new(self.facts()),
                });
            }
            self.held.fetch_add(1, Ordering::SeqCst);
            let injection = Injection::new(vec![SensitiveBytes::new(SECRET.to_vec())])
                .holding(Box::new(Hold(self.held.clone())));
            let injection = if path == "/v1/one-shot" {
                injection
            } else {
                injection.resumable()
            };
            let injection = if self.guard_relays.load(Ordering::SeqCst) {
                self.relay_guards.fetch_add(1, Ordering::SeqCst);
                injection.guarded_by(Box::new(Hold(self.relay_guards.clone())))
            } else {
                injection
            };
            Ok(match self.cut.lock().unwrap().clone() {
                Some(cut) => injection.cut_by(cut),
                None => injection,
            })
        })
    }

    fn call<'a>(
        &'a self,
        (): &'a (),
        _version: u16,
        endpoint: Endpoint,
        body: &'a [u8],
    ) -> ServiceFuture<'a, Vec<u8>> {
        Box::pin(async move {
            match endpoint {
                Endpoint::Facts => {
                    if let Some(gate) = &self.facts_gate {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    Ok(body.to_vec())
                }
                _ => Err(GatewayRefusal::ScopeDenied {}),
            }
        })
    }

    fn audit(&self, record: super::RelayRecord) {
        self.audited.lock().unwrap().push(record.outcome);
        if let Some(failure) = record.upstream_failure {
            *self.upstream_failure.lock().unwrap() = Some(failure);
            self.failure_audited.notify_one();
        }
    }
}

/// Takes one from a positive count; `false` at zero.
fn take_one(count: &AtomicU64) -> bool {
    count
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

fn gateway(service: Arc<Service>, upstream: &Upstream, peer: Peer) -> GatewayEndpoint {
    gateway_with(
        service,
        upstream,
        peer,
        Client::new_http1(Limits::default()).unwrap(),
    )
}

fn gateway_with(
    service: Arc<Service>,
    upstream: &Upstream,
    peer: Peer,
    client: Client,
) -> GatewayEndpoint {
    let server = RelayServer::new(service, client, super::new_instance().unwrap())
        .with_dial_override(LOGICAL, upstream.origin.clone());
    endpoint(server, peer)
}

fn endpoint(server: RelayServer<Service>, peer: Peer) -> GatewayEndpoint {
    GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
        let server = server.clone();
        tokio::spawn(async move {
            let _ = server.serve(io, peer).await;
        });
    }))
}

mod caller_hop;
mod upstream;

fn relayed(endpoint: GatewayEndpoint) -> Client {
    Client::new_http1(Limits::default())
        .unwrap()
        .with_relay(Arc::new(RelayClient::new(endpoint, None).unwrap()))
}

fn headers(authorization: HeaderValue) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("application/json"),
    );
    headers.insert(HeaderName::from_static("authorization"), authorization);
    headers.append(
        HeaderName::from_static("x-order"),
        HeaderValue::from_static("one"),
    );
    headers.append(
        HeaderName::from_static("x-order"),
        HeaderValue::from_static("two"),
    );
    headers.insert(
        HeaderName::from_static("anthropic-version"),
        HeaderValue::from_static("2023-06-01"),
    );
    headers
}

fn placeholder(generation: u64) -> HeaderValue {
    sensitive_header_value(custodied_placeholder(
        ACCOUNT,
        binding().as_str(),
        generation,
    ))
    .unwrap()
}

fn request(origin: Origin, path: &str, authorization: HeaderValue) -> Request {
    Request::new(
        origin,
        Method::POST,
        path,
        headers(authorization),
        crate::transport::Bytes::from_static(b"{\"model\":\"m\"}"),
        &Limits::default(),
    )
    .unwrap()
}

fn control() -> ExchangeControl {
    ExchangeControl::new(Instant::now() + Duration::from_secs(10))
}

async fn body_chunks(
    response: crate::transport::Response,
) -> Result<Vec<Vec<u8>>, crate::transport::Failure> {
    let mut body = response.into_body();
    let mut chunks = Vec::new();
    while let Some(chunk) = body.next_chunk().await {
        chunks.push(chunk?.to_vec());
    }
    Ok(chunks)
}

#[tokio::test]
async fn relayed_requests_reach_upstream_byte_identical_to_direct_ones() {
    let reply = ok_reply("application/json", b"{\"ok\":true}");
    let direct_upstream = upstream(Script::Reply(reply.clone())).await;
    let direct = Client::new_http1(Limits::default()).unwrap();
    let response = direct
        .execute(
            request(
                direct_upstream.origin.clone(),
                "/v1/messages?beta=true",
                sensitive_header_value(SECRET.to_vec()).unwrap(),
            ),
            control(),
        )
        .await
        .unwrap();
    let direct_body = body_chunks(response).await.unwrap().concat();

    let relay_upstream = upstream(Script::Reply(reply)).await;
    let client = relayed(gateway(Service::new(), &relay_upstream, Peer::InProcess));
    let response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/messages?beta=true",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        response
            .headers()
            .get(&HeaderName::from_static("x-upstream"))
            .is_some()
    );
    assert!(
        response
            .headers()
            .get(&HeaderName::from_static("connection"))
            .is_none()
    );
    let relayed_body = body_chunks(response).await.unwrap().concat();
    assert_eq!(relayed_body, direct_body);

    // The direct request's Host names its loopback origin; the relayed one
    // names the override's, which is the same fixture authority shape.
    let normalize = |request: &[u8], origin: &Origin| {
        String::from_utf8(request.to_vec())
            .unwrap()
            .replace(origin.binding_authority(), "<host>")
    };
    let direct_request = normalize(
        &direct_upstream.requests.lock().unwrap()[0],
        &direct_upstream.origin,
    );
    let relayed_request = normalize(
        &relay_upstream.requests.lock().unwrap()[0],
        &relay_upstream.origin,
    );
    assert_eq!(relayed_request, direct_request);
    assert!(relayed_request.contains("authorization: Bearer synthetic-secret\r\n"));
    let order: Vec<&str> = relayed_request
        .lines()
        .skip(1)
        .map(|line| line.split(':').next().unwrap())
        .take_while(|name| !name.is_empty())
        .collect();
    assert_eq!(
        order,
        [
            "content-type",
            "authorization",
            "x-order",
            "x-order",
            "anthropic-version",
            "host",
            "content-length"
        ]
    );
}

#[tokio::test]
async fn a_direct_exchange_never_sends_a_custodied_placeholder() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    let failure = Client::new_http1(Limits::default())
        .unwrap()
        .execute(
            request(fixture.origin.clone(), "/v1/x", placeholder(7)),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::NotStarted);
    assert_eq!(failure.kind(), ErrorKind::Internal);
    assert_eq!(failure.cause(), Some("custodied_placeholder"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn event_streams_arrive_one_frame_per_event() {
    let events: &[u8] = b"event: a\ndata: 1\n\nevent: b\ndata: 2\n\n";
    let fixture = upstream(Script::Reply(ok_reply("text/event-stream", events))).await;
    let client = relayed(gateway(Service::new(), &fixture, Peer::InProcess));
    let response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/stream",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    assert_eq!(
        body_chunks(response).await.unwrap(),
        vec![
            b"event: a\ndata: 1\n\n".to_vec(),
            b"event: b\ndata: 2\n\n".to_vec()
        ]
    );
}

#[tokio::test]
async fn live_relay_drop_detaches_but_explicit_cancellation_stops_the_producer() {
    use crate::gateway::protocol::resume::{Cancelled, Transmission};
    use crate::gateway::protocol::{PROTOCOL_VERSION, call};

    let prefix = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 100\r\n\r\nx";
    let fixture = upstream(Script::HangAfter(prefix.to_vec())).await;
    let server = RelayServer::new(
        Service::new(),
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    )
    .with_dial_override(LOGICAL, fixture.origin.clone());
    let gateway = endpoint(server.clone(), Peer::InProcess);
    let rotated = RelayClient::new(
        gateway.clone(),
        Some(SensitiveBytes::new(b"rotated-fixture-key".to_vec())),
    )
    .unwrap();
    let relay = Arc::new(RelayClient::new(gateway, None).unwrap());
    let client = Client::new_http1(Limits::default())
        .unwrap()
        .with_relay(relay.clone());
    let request = || request(Origin::parse(LOGICAL).unwrap(), "/v1/x", placeholder(7));
    let response = client
        .execute(request(), control().with_resumable_relay())
        .await
        .unwrap();
    drop(response);
    let id = super::journal::lock(&server.inner.records)
        .keys()
        .next()
        .unwrap()
        .clone();
    let mut identity = Transmission {
        instance: server.instance().clone(),
        id,
    };
    let body = call::encode(&identity).unwrap();
    assert!(matches!(
        rotated
            .call(Endpoint::Cancel, body.clone(), &control())
            .await,
        Err(RelayCallError::Refused(GatewayRefusal::ScopeDenied {}))
    ));

    identity.instance = super::new_instance().unwrap();
    assert!(matches!(
        relay
            .call(
                Endpoint::Cancel,
                call::encode(&identity).unwrap(),
                &control()
            )
            .await,
        Err(RelayCallError::Refused(GatewayRefusal::ScopeDenied {}))
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), fixture.closed.notified())
            .await
            .is_err()
    );
    assert!(matches!(
        call::decode::<Cancelled>(
            &relay
                .call(Endpoint::Cancel, body, &control())
                .await
                .unwrap()
        ),
        Ok(Cancelled::Claimed)
    ));
    tokio::time::timeout(Duration::from_secs(2), fixture.closed.notified())
        .await
        .unwrap();

    let control = control().with_resumable_relay();
    let response = client.execute(request(), control.clone()).await.unwrap();
    control.cancellation().cancel();
    response.into_body().close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), fixture.closed.notified())
        .await
        .unwrap();
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 2);
    assert_eq!(relay.version(&control).await.unwrap(), PROTOCOL_VERSION);
}

#[tokio::test]
async fn draining_flushes_an_attached_resumable_relay_through_end() {
    let prefix = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 2\r\n\r\nx";
    let release = Arc::new(Notify::new());
    let fixture = upstream(Script::FinishAfter(
        prefix.to_vec(),
        release.clone(),
        b"y".to_vec(),
    ))
    .await;
    let server = RelayServer::new(
        Service::new(),
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    )
    .with_dial_override(LOGICAL, fixture.origin.clone());
    let (connections, mut accepted) = tokio::sync::mpsc::unbounded_channel();
    let serving = server.clone();
    let endpoint = GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
        let server = serving.clone();
        connections
            .send(tokio::spawn(async move {
                server.serve(io, Peer::InProcess).await
            }))
            .unwrap();
    }));
    let response = relayed(endpoint)
        .execute(
            request(Origin::parse(LOGICAL).unwrap(), "/v1/x", placeholder(7)),
            control().with_resumable_relay(),
        )
        .await
        .unwrap();
    server.drain();
    release.notify_one();
    assert_eq!(body_chunks(response).await.unwrap().concat(), b"xy");
    // Discovery, reserve and relay each opened a separate connection.
    for _ in 0..3 {
        let task = accepted.recv().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn losing_end_after_the_gateway_queued_it_does_not_lose_the_exchange() {
    use crate::gateway::protocol::frame::{Frame, RelayEnd};

    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"output"))).await;
    let server = RelayServer::new(
        Service::new(),
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    )
    .with_dial_override(LOGICAL, fixture.origin.clone());
    let opened = Arc::new(AtomicUsize::new(0));
    let counted = opened.clone();
    let endpoint = GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
        let server = server.clone();
        let connection = counted.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            // Discovery and reserve are unchanged. Cut the relay's reply
            // after the gateway has given every frame to its HTTP writer.
            if connection != 2 {
                server.serve(io, Peer::InProcess).await.unwrap();
                return;
            }
            let (hop, gateway) = tokio::io::duplex(8192);
            let serving = tokio::spawn(async move { server.serve(gateway, Peer::InProcess).await });
            let (mut outgoing, mut incoming) = tokio::io::split(io);
            let (mut reply, mut request) = tokio::io::split(hop);
            let forwarding =
                tokio::spawn(async move { tokio::io::copy(&mut outgoing, &mut request).await });
            let mut queued = Vec::new();
            reply.read_to_end(&mut queued).await.unwrap();
            serving.await.unwrap().unwrap();
            let end = Frame::End(RelayEnd::Complete {}).encode().unwrap();
            let cut = queued
                .windows(end.len())
                .position(|bytes| bytes == end)
                .unwrap();
            incoming.write_all(&queued[..cut]).await.unwrap();
            incoming.shutdown().await.unwrap();
            forwarding.abort();
        });
    }));
    let response = relayed(endpoint)
        .execute(logical_request(), control().with_resumable_relay())
        .await
        .unwrap();
    assert_eq!(body_chunks(response).await.unwrap().concat(), b"output");
    assert_eq!(opened.load(Ordering::SeqCst), 4);
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cold_attach_replays_zero_after_delivery_or_consumes_an_unclaimed_reservation() {
    use crate::gateway::protocol::resume::{Cancelled, RelayTransmission};
    use crate::transport::relay::RelayBodyFrame;
    use plakous_model::ModelDispatchFence;

    // A gateway of the previous version resumes too, and a locator stored
    // before either end was updated stays usable.
    let versions = crate::gateway::protocol::SUPPORTED_VERSIONS;
    for (cut, version) in (0..3).flat_map(|cut| versions.iter().map(move |version| (cut, *version)))
    {
        let sent = cut != 0;
        let release = Arc::new(Notify::new());
        let fixture = upstream(if cut == 1 {
            Script::FinishAfter(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 6\r\n\r\nout"
                    .to_vec(),
                release.clone(),
                b"put".to_vec(),
            )
        } else {
            Script::Reply(ok_reply("text/plain", b"output"))
        })
        .await;
        let endpoint = gateway(Service::new(), &fixture, Peer::InProcess);
        let (locator_tx, mut locator_rx) = tokio::sync::mpsc::channel(1);
        let (ack, admitted) = tokio::sync::oneshot::channel();
        let admitted = Arc::new(tokio::sync::Mutex::new(Some(admitted)));
        let fence = ModelDispatchFence::new(move |locator, _| {
            let locator_tx = locator_tx.clone();
            let admitted = admitted.clone();
            Box::pin(async move {
                locator_tx.send(locator.unwrap()).await.unwrap();
                admitted.lock().await.take().unwrap().await.is_ok()
            })
        });
        let gateway = RelayClient::new(endpoint.clone(), None)
            .unwrap()
            .with_test_version(version);
        let client = Client::new_http1(Limits::default())
            .unwrap()
            .with_relay(Arc::new(gateway));
        let exchange = client.execute(
            logical_request(),
            control()
                .with_resumable_relay()
                .with_dispatch_fence(Some(fence)),
        );
        let mut exchange = Box::pin(exchange);
        let captured = tokio::select! {
            result = &mut exchange => panic!("relay completed before durable admission: {}", result.is_ok()),
            locator = locator_rx.recv() => locator.unwrap(),
        };
        let locator: RelayTransmission = serde_json::from_str(&captured.reference).unwrap();
        assert_eq!(locator.protocol, version);
        assert_eq!(locator.deadline_unix_ms, captured.deadline_unix_ms);
        assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
        if sent {
            ack.send(()).unwrap();
            let response = exchange.await.unwrap();
            if cut == 1 {
                let mut body = response.into_body();
                assert_eq!(body.next_chunk().await.unwrap().unwrap(), b"out"[..]);
                drop(body);
            } else {
                assert_eq!(body_chunks(response).await.unwrap().concat(), b"output");
            }
        } else {
            drop(exchange);
            drop(ack);
        }
        let reopened = RelayClient::new(endpoint, None).unwrap();
        let limits = Limits::default();
        let response = reopened
            .attach_transmission(&locator, &limits, control())
            .await;
        if sent {
            let mut response = response.unwrap();
            release.notify_one();
            let mut replay = Vec::new();
            while let Some(frame) = response.next_frame().await {
                let RelayBodyFrame::Data(bytes) = frame.unwrap() else {
                    panic!("unexpected trailers")
                };
                replay.extend_from_slice(&bytes);
            }
            assert_eq!(replay, b"output");
        } else {
            assert!(
                matches!(response, Err(error) if error.cause() == Some("gateway_attach_refused"))
            );
            assert!(matches!(
                reopened
                    .cancel_transmission(&locator, &limits, control())
                    .await,
                Some(Cancelled::NotStarted)
            ));
        }
        assert_eq!(fixture.accepted.load(Ordering::SeqCst), usize::from(sent));
    }
}

#[tokio::test]
async fn one_caller_can_keep_sixteen_resumable_rounds_in_flight() {
    let prefix = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 100\r\n\r\nx";
    let fixture = upstream(Script::HangAfter(prefix.to_vec())).await;
    let client = relayed(gateway(Service::new(), &fixture, Peer::InProcess));
    let results = futures_util::future::join_all(
        (0..16).map(|_| client.execute(logical_request(), control().with_resumable_relay())),
    )
    .await;
    let readers = results.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 16);
    drop(readers);
}

#[tokio::test]
async fn concurrent_duplicate_claims_send_upstream_once() {
    use crate::gateway::protocol::header::RequestHeader;
    use crate::gateway::protocol::resume::{Reserve, Transmission};
    use crate::gateway::protocol::{
        call,
        envelope::{ExpectedFence, RelayLimits, encode_request},
    };
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    let endpoint = gateway(Service::new(), &fixture, Peer::InProcess);
    let relay = RelayClient::new(endpoint.clone(), None).unwrap();
    let GatewayEndpoint::InMemory(gateway) = endpoint else {
        unreachable!()
    };
    let envelope = RelayEnvelope {
        account: GatewayAccount::new(ACCOUNT).unwrap(),
        operation: super::new_instance().unwrap(),
        attempt: 0,
        method: "POST".into(),
        url: format!("{LOGICAL}/v1/x"),
        headers: vec![RequestHeader::custodied("authorization").unwrap()],
        expected: ExpectedFence {
            account_binding: binding(),
            generation: 7,
        },
        limits: RelayLimits {
            head_timeout_ms: 5000,
            body_idle_timeout_ms: 5000,
            max_response_bytes: 1024,
            max_chunk_bytes: 1024,
        },
        deadline_unix_ms: None,
        body_len: 0,
    };
    let scope = Reserve {
        account: envelope.account.clone(),
        operation: envelope.operation.clone(),
        attempt: envelope.attempt,
        relay_scope: crate::transport::gateway_wire::relay_scope(&envelope),
        deadline_unix_ms: u64::MAX,
    };
    let ticket: Transmission = call::decode(
        &relay
            .call(Endpoint::Reserve, call::encode(&scope).unwrap(), &control())
            .await
            .unwrap(),
    )
    .unwrap();
    let body = encode_request(&envelope, b"").unwrap();
    let head = format!(
        "POST /v3/relay HTTP/1.1\r\nhost: gateway.invalid\r\nconnection: close\r\ncontent-type: application/vnd.plak.relay\r\ncontent-length: {}\r\nplak-gateway-transmission: {}.{}\r\n\r\n",
        body.len(),
        ticket.instance.as_str(),
        ticket.id.as_str()
    );
    let post = || async {
        let mut socket = gateway.open();
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
        let mut reply = Vec::new();
        socket.read_to_end(&mut reply).await.unwrap();
        reply
    };
    let (first, second) = tokio::join!(post(), post());
    let replies = [first, second];
    assert_eq!(
        replies
            .iter()
            .filter(|reply| reply.starts_with(b"HTTP/1.1 200"))
            .count(),
        1
    );
    assert_eq!(
        replies
            .iter()
            .filter(|reply| String::from_utf8_lossy(reply)
                .contains("plak-gateway-error: already_claimed"))
            .count(),
        1
    );
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refusals_are_unsent_and_keep_their_class() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    let logical = || Origin::parse(&format!("{LOGICAL}/")).unwrap();

    let unauthenticated = relayed(gateway(
        Service::new(),
        &fixture,
        Peer::Tcp("100.64.0.1:1".parse().unwrap()),
    ))
    .execute(request(logical(), "/v1/x", placeholder(7)), control())
    .await
    .unwrap_err();
    assert_eq!(unauthenticated.transmission(), TransmissionFact::NotStarted);

    let client = relayed(gateway(Service::new(), &fixture, Peer::InProcess));
    let not_pinned = client
        .execute(
            request(logical(), "/v2/elsewhere", placeholder(7)),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(not_pinned.transmission(), TransmissionFact::NotStarted);
    assert_eq!(not_pinned.kind(), ErrorKind::InvalidResponse);
    assert_eq!(not_pinned.cause(), Some("gateway_upstream_not_pinned"));

    let other = Origin::parse("https://elsewhere.example.test/").unwrap();
    let off_table = client
        .execute(request(other, "/v1/x", placeholder(7)), control())
        .await
        .unwrap_err();
    assert_eq!(off_table.cause(), Some("gateway_upstream_not_pinned"));

    let wrong_account = client
        .execute(
            request(
                logical(),
                "/v1/x",
                sensitive_header_value(custodied_placeholder(ACCOUNT, &"cd".repeat(32), 7))
                    .unwrap(),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_account.cause(), Some("gateway_account_changed"));

    let mut extra = headers(placeholder(7));
    extra.insert(HeaderName::from_static("x-api-key"), placeholder(7));
    let mismatch = client
        .execute(
            Request::new(
                logical(),
                Method::POST,
                "/v1/x",
                extra,
                crate::transport::Bytes::new(),
                &Limits::default(),
            )
            .unwrap(),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(mismatch.cause(), Some("gateway_custodied_headers_mismatch"));

    let unsent = client
        .execute(
            request(
                logical(),
                "/v1/x",
                sensitive_header_value(SECRET.to_vec()).unwrap(),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(unsent.cause(), Some("relay_without_custody"));

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fixture.accepted.load(Ordering::SeqCst),
        0,
        "no refusal dials upstream"
    );
}

#[tokio::test]
async fn a_moved_fence_is_prepared_again_at_most_twice() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    let service = Service::new();
    service.moves_per_inject.store(2, Ordering::SeqCst);
    let client = relayed(gateway(service.clone(), &fixture, Peer::InProcess));
    let logical = || Origin::parse(&format!("{LOGICAL}/")).unwrap();
    let response = client
        .execute(request(logical(), "/v1/x", placeholder(7)), control())
        .await
        .unwrap();
    assert_eq!(body_chunks(response).await.unwrap().concat(), b"ok");
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);

    service.moves_per_inject.store(3, Ordering::SeqCst);
    let generation = service.generation.load(Ordering::SeqCst);
    let failure = client
        .execute(
            request(logical(), "/v1/x", placeholder(generation)),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::NotStarted);
    assert_eq!(failure.cause(), Some("gateway_fence_moved"));
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn upstream_facts_before_the_head_arrive_verbatim() {
    // A closed port: the gateway's upstream connect fails unsent.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let fixture = Upstream {
        origin: Origin::loopback_http(IpAddr::V4(Ipv4Addr::LOCALHOST), closed).unwrap(),
        requests: Arc::default(),
        accepted: Arc::default(),
        closed: Arc::default(),
    };
    let failure = relayed(gateway(Service::new(), &fixture, Peer::InProcess))
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.phase(), Phase::Connect);
    assert_eq!(failure.transmission(), TransmissionFact::NotStarted);
    assert_eq!(failure.cause(), Some("gateway_upstream"));
}

#[tokio::test]
async fn a_break_after_the_head_may_have_transmitted_and_leaving_cancels_upstream() {
    let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: 1\n\n".to_vec();
    let fixture = upstream(Script::HangAfter(head)).await;
    let client = relayed(gateway(Service::new(), &fixture, Peer::InProcess));
    let response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/stream",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    let mut body = response.into_body();
    assert_eq!(
        body.next_chunk().await.unwrap().unwrap().as_ref(),
        b"data: 1\n\n"
    );
    drop(body);
    tokio::time::timeout(Duration::from_secs(1), fixture.closed.notified())
        .await
        .expect("dropping the relayed body cancels the upstream exchange within 1 s");

    let truncated = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"partial\"".to_vec();
    let fixture = upstream(Script::Reply(truncated)).await;
    let client = relayed(gateway(Service::new(), &fixture, Peer::InProcess));
    let response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    let failure = body_chunks(response).await.unwrap_err();
    assert_eq!(failure.phase(), Phase::ResponseBody);
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);
}

#[tokio::test]
async fn a_cut_ends_a_streaming_relay_and_drops_the_upstream_exchange() {
    let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: 1\n\n".to_vec();
    let fixture = upstream(Script::HangAfter(head)).await;
    let service = Service::new();
    let cut = crate::transport::CancellationToken::new();
    *service.cut.lock().unwrap() = Some(cut.clone());
    let client = relayed(gateway(Arc::clone(&service), &fixture, Peer::InProcess));
    let response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/stream",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    let mut body = response.into_body();
    assert_eq!(
        body.next_chunk().await.unwrap().unwrap().as_ref(),
        b"data: 1\n\n"
    );
    cut.cancel();
    let next = tokio::time::timeout(Duration::from_secs(1), body.next_chunk())
        .await
        .expect("a cut relay ends within 1 s");
    assert!(
        !matches!(next, Some(Ok(_))),
        "a cut relay carries no more data"
    );
    tokio::time::timeout(Duration::from_secs(1), fixture.closed.notified())
        .await
        .expect("a cut drops the upstream exchange within 1 s");
    tokio::time::timeout(Duration::from_secs(1), async {
        while !service
            .audited
            .lock()
            .unwrap()
            .contains(&super::RelayOutcome::Cut)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cut is audited");
}

#[tokio::test]
async fn the_custodian_hold_lasts_until_the_upstream_head() {
    let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: 1\n\n".to_vec();
    let fixture = upstream(Script::HangAfter(head)).await;
    let service = Service::new();
    let holds = service.held.clone();
    let client = relayed(gateway(service, &fixture, Peer::InProcess));
    let response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/stream",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    // The head has arrived while the body is still streaming: the gateway
    // released the hold at the head, not at the end of the body.
    assert_eq!(holds.load(Ordering::SeqCst), 0);
    let mut body = response.into_body();
    assert_eq!(
        body.next_chunk().await.unwrap().unwrap().as_ref(),
        b"data: 1\n\n"
    );
}

#[tokio::test]
async fn redirects_are_relayed_not_followed() {
    let redirect = b"HTTP/1.1 302 Found\r\nlocation: https://elsewhere.example.test/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec();
    let fixture = upstream(Script::Reply(redirect)).await;
    let response = relayed(gateway(Service::new(), &fixture, Peer::InProcess))
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 302);
    assert_eq!(body_chunks(response).await.unwrap(), Vec::<Vec<u8>>::new());
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn nothing_is_dialed_before_the_whole_request_is_read() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    let GatewayEndpoint::InMemory(gateway) = gateway(Service::new(), &fixture, Peer::InProcess)
    else {
        unreachable!()
    };
    let mut io = gateway.open();
    io.write_all(
        b"POST /v3/relay HTTP/1.1\r\nhost: gateway.invalid\r\ncontent-type: application/vnd.plak.relay\r\ncontent-length: 4096\r\n\r\n\x00\x00\x01\x00{",
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(io);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_lost_hop_maps_by_how_much_of_the_relay_request_the_gateway_holds() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    // The gateway end closes at once: the relay request was not sent whole.
    let refuse = GatewayEndpoint::InMemory(InMemoryGateway::new(drop));
    let failure = relayed(refuse)
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::NotStarted);

    // A gateway that answers `/versions`, then reads a relay request whole
    // and drops the connection: the upstream may have been sent.
    let lost = GatewayEndpoint::InMemory(InMemoryGateway::new(
        |mut io: tokio::io::DuplexStream| {
            tokio::spawn(async move {
                let mut whole = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    match io.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => whole.extend_from_slice(&buffer[..read]),
                    }
                    if !complete_message(&whole) {
                        continue;
                    }
                    if whole.starts_with(b"GET /versions") {
                        let body = br#"{"versions":[3],"instance":"0b9e5f4c-7d3a-4e21-9f80-1a2b3c4d5e6f"}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                            body.len()
                        );
                        let _ = io.write_all(reply.as_bytes()).await;
                        let _ = io.write_all(body).await;
                        whole.clear();
                    } else {
                        return;
                    }
                }
            });
        },
    ));
    let failure = relayed(lost)
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn calls_and_versions_are_path_versioned() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    let relay = RelayClient::new(gateway(Service::new(), &fixture, Peer::InProcess), None).unwrap();
    let echoed = relay
        .call(Endpoint::Facts, b"{\"accounts\":[]}".to_vec(), &control())
        .await
        .unwrap();
    assert_eq!(echoed, b"{\"accounts\":[]}");
    assert_eq!(
        relay
            .call(Endpoint::Admin, b"{}".to_vec(), &control())
            .await,
        Err(RelayCallError::Refused(GatewayRefusal::ScopeDenied {}))
    );

    let GatewayEndpoint::InMemory(gateway) = gateway(Service::new(), &fixture, Peer::InProcess)
    else {
        unreachable!()
    };
    let mut io = gateway.open();
    io.write_all(b"POST /v9/facts HTTP/1.1\r\nhost: g\r\ncontent-length: 2\r\n\r\n{}")
        .await
        .unwrap();
    let mut reply = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !complete_message(&reply) {
        let read = io.read(&mut buffer).await.unwrap();
        assert!(read > 0, "the gateway answers before closing");
        reply.extend_from_slice(&buffer[..read]);
    }
    let reply = String::from_utf8_lossy(&reply).to_string();
    assert!(reply.starts_with("HTTP/1.1 426"), "{reply}");
    assert!(
        reply.contains("plak-gateway-error: version_unsupported"),
        "{reply}"
    );
    assert!(reply.contains("\"supported\":[3,4]"), "{reply}");
}

#[tokio::test]
async fn draining_flushes_an_accepted_reply_and_closes_the_connection() {
    let gate = Arc::new(FactsGate::default());
    let mut service = Service::new();
    Arc::get_mut(&mut service).unwrap().facts_gate = Some(Arc::clone(&gate));
    let server = RelayServer::new(
        service,
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    );
    let (mut caller, socket) = tokio::io::duplex(1024);
    let serving = server.clone();
    let task = tokio::spawn(async move { serving.serve(socket, Peer::InProcess).await });
    caller
        .write_all(b"POST /v3/facts HTTP/1.1\r\nhost: g\r\ncontent-length: 2\r\n\r\n{}")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), gate.entered.notified())
        .await
        .unwrap();
    server.drain();
    gate.release.notify_one();
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(1), caller.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.contains("\r\n{}\r\n"), "{reply}");
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn upstream_faults_apply_to_the_gateway_upstream_hop_only() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"x"))).await;
    // Only the gateway's upstream client sees the dialed fixture host.
    let upstream_client =
        Client::new_http1(Limits::default())
            .unwrap()
            .with_fixture(Fixture::Throttle(
                "127.0.0.1",
                HeaderValue::from_static("5"),
            ));
    let relaying = Client::new_http1(Limits::default())
        .unwrap()
        .with_fixture(Fixture::UpstreamConnect)
        .with_relay(Arc::new(
            RelayClient::new(
                gateway_with(Service::new(), &fixture, Peer::InProcess, upstream_client),
                None,
            )
            .unwrap(),
        ));
    let response = relaying
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 429);
    assert_eq!(
        response
            .headers()
            .get(&HeaderName::from_static("retry-after"))
            .map(HeaderValue::as_bytes),
        Some(b"5".as_slice())
    );
    assert_eq!(
        fixture.accepted.load(Ordering::SeqCst),
        0,
        "the injected status never dials"
    );
}

#[tokio::test]
async fn a_head_the_frames_cannot_carry_is_a_gateway_failure_not_an_abandonment() {
    // More upstream headers than a Head frame carries, within the gateway
    // upstream client's own bounds.
    let mut reply =
        String::from("HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 1\r\n");
    for index in 0..crate::gateway::protocol::frame::MAX_RESPONSE_HEADERS {
        std::fmt::Write::write_fmt(&mut reply, format_args!("x-extra-{index}: v\r\n")).unwrap();
    }
    reply.push_str("\r\nx");
    let fixture = upstream(Script::Reply(reply.into_bytes())).await;
    let service = Service::new();
    let upstream_client = Client::new_http1(Limits {
        max_response_headers: 4 * crate::gateway::protocol::frame::MAX_RESPONSE_HEADERS,
        ..Limits::default()
    })
    .unwrap();
    let client = relayed(gateway_with(
        service.clone(),
        &fixture,
        Peer::InProcess,
        upstream_client,
    ));
    let failure = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(failure.cause(), Some("gateway_ended"));
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
    for _ in 0..100 {
        if !service.audited.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        *service.audited.lock().unwrap(),
        [super::RelayOutcome::UpstreamFailed(
            TransmissionFact::MayHaveTransmitted
        )]
    );
}

/// A relaying client through a real gateway, with one interruption.
fn faulty(fault: Fixture, service: Arc<Service>, fixture: &Upstream) -> Client {
    Client::new_http1(Limits::default())
        .unwrap()
        .with_fixture(fault)
        .with_relay(Arc::new(
            RelayClient::new(gateway(service, fixture, Peer::InProcess), None).unwrap(),
        ))
}

fn logical_request() -> Request {
    request(
        Origin::parse(&format!("{LOGICAL}/")).unwrap(),
        "/v1/x",
        placeholder(7),
    )
}

#[tokio::test]
async fn gateway_hop_faults_before_the_send_are_unsent_upstream() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    // Unsent before the gateway holds the request, or refused in its place:
    // nothing reaches upstream.
    for (fault, phase, kind, cause) in [
        (Fixture::Connect, Phase::Connect, ErrorKind::Io, None),
        (
            Fixture::WriteReset,
            Phase::RequestWriteOrResponseHead,
            ErrorKind::Protocol,
            None,
        ),
        (
            Fixture::Refusal(GatewayRefusal::Busy { retry_after_ms: 5 }),
            Phase::Connect,
            ErrorKind::Io,
            Some("gateway_busy"),
        ),
        (
            Fixture::Refusal(GatewayRefusal::Internal {}),
            Phase::RequestWrite,
            ErrorKind::InvalidResponse,
            Some("gateway_internal"),
        ),
        (
            Fixture::Refusal(GatewayRefusal::AccountDisabled {}),
            Phase::RequestWrite,
            ErrorKind::InvalidResponse,
            Some("gateway_account_disabled"),
        ),
        (
            Fixture::Refusal(GatewayRefusal::CredentialNotReady {
                status: CredentialStatus::Refreshing,
            }),
            Phase::RequestWrite,
            ErrorKind::InvalidResponse,
            Some("gateway_credential_not_ready"),
        ),
    ] {
        let failure = faulty(fault.clone(), Service::new(), &fixture)
            .execute(logical_request(), control())
            .await
            .unwrap_err();
        assert_eq!(
            (failure.phase(), failure.transmission(), failure.kind()),
            (phase, TransmissionFact::NotStarted, kind),
            "{fault:?}"
        );
        if cause.is_some() {
            assert_eq!(failure.cause(), cause, "{fault:?}");
        }
    }
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn gateway_hop_faults_after_the_send_may_have_transmitted() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    // A status in the gateway's place carries no refusal marker: the
    // request may have been sent.
    let failure = faulty(Fixture::Unmarked, Service::new(), &fixture)
        .execute(logical_request(), control())
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);
    assert_eq!(failure.cause(), Some("gateway_unmarked"));
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);

    // Lost before the relayed head: sent, outcome unknown.
    let failure = faulty(Fixture::BeforeHead, Service::new(), &fixture)
        .execute(logical_request(), control())
        .await
        .unwrap_err();
    assert_eq!(
        (failure.phase(), failure.transmission(), failure.kind()),
        (
            Phase::ResponseHead,
            TransmissionFact::MayHaveTransmitted,
            ErrorKind::Io
        )
    );
    assert_eq!(failure.cause(), Some("gateway_lost"));

    // Lost after the relayed head: the upstream head arrives, then the body
    // breaks after possible transmission.
    let response = faulty(Fixture::AfterHead, Service::new(), &fixture)
        .execute(logical_request(), control())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let failure = body_chunks(response).await.unwrap_err();
    assert_eq!(
        (failure.phase(), failure.transmission()),
        (Phase::ResponseBody, TransmissionFact::MayHaveTransmitted)
    );

    // A stream fault cuts the relayed body.
    let response = faulty(Fixture::Reset(1), Service::new(), &fixture)
        .execute(logical_request(), control())
        .await
        .unwrap();
    let mut body = response.into_body();
    assert_eq!(
        body.next_chunk().await.unwrap().unwrap().as_ref(),
        b"o".as_slice()
    );
    let failure = body.next_chunk().await.unwrap().unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::MayHaveTransmitted);

    // A scripted fence move is prepared again inside the attempt and dials
    // once; an upstream-hop rule is never applied to the gateway hop.
    let service = Service::new();
    service.moves_per_inject.store(1, Ordering::SeqCst);
    let before = fixture.accepted.load(Ordering::SeqCst);
    let response = faulty(Fixture::UpstreamConnect, service, &fixture)
        .execute(logical_request(), control())
        .await
        .unwrap();
    assert_eq!(body_chunks(response).await.unwrap().concat(), b"ok");
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), before + 1);
}

#[test]
fn untrusted_deadline_unix_ms_clamps_without_panic() {
    let envelope = RelayEnvelope {
        account: GatewayAccount::new(ACCOUNT).unwrap(),
        operation: UuidText::new("0b9e5f4c-7d3a-4e21-9f80-1a2b3c4d5e6f").unwrap(),
        attempt: 0,
        method: "POST".to_owned(),
        url: format!("{LOGICAL}/v1/x"),
        headers: Vec::new(),
        expected: crate::gateway::protocol::envelope::ExpectedFence {
            account_binding: binding(),
            generation: 7,
        },
        limits: crate::gateway::protocol::envelope::RelayLimits {
            head_timeout_ms: 1000,
            body_idle_timeout_ms: 1000,
            max_response_bytes: 1024,
            max_chunk_bytes: 1024,
        },
        deadline_unix_ms: Some(u64::MAX),
        body_len: 0,
    };
    let before = Instant::now();
    let deadline = super::envelope_deadline(&envelope);
    let max_expected = before + super::MAX_RELAY_DURATION + Duration::from_secs(5);
    assert!(deadline >= before);
    assert!(
        deadline <= max_expected,
        "deadline {deadline:?} exceeded cap {max_expected:?}"
    );
}

#[tokio::test]
async fn header_read_timeout_and_body_timeout_bound_stalled_callers() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    let server = RelayServer::new(
        Service::new(),
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    )
    .with_dial_override(LOGICAL, fixture.origin.clone())
    .with_header_read_timeout(Duration::from_millis(80))
    .with_request_body_timeout(Duration::from_millis(80));

    // Stalled header (Slowloris): connection closes within header_read_timeout.
    let (mut client_io, server_io) = tokio::io::duplex(4096);
    let serving = server.clone();
    let task = tokio::spawn(async move { serving.serve(server_io, Peer::InProcess).await });
    client_io
        .write_all(b"POST /v3/relay HTTP/1.1\r\nhost: g\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client_io.read_to_end(&mut buf))
        .await
        .expect("stalled headers must time out promptly")
        .unwrap();
    let _ = task.await.unwrap();

    // Stalled chunked body: returns refusal within request_body_timeout and never over-reserves budget.
    let (mut client_io, server_io) = tokio::io::duplex(4096);
    let serving = server.clone();
    let task = tokio::spawn(async move { serving.serve(server_io, Peer::InProcess).await });
    client_io
        .write_all(
            b"POST /v3/relay HTTP/1.1\r\nhost: g\r\ncontent-type: application/vnd.plak.relay\r\ntransfer-encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
    // While stalled with 0 body bytes sent, the shared 512 MiB budget must not lose 32 MiB.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        server.inner.request_budget.available_permits(),
        super::RELAY_BUFFER_BUDGET_BYTES,
        "chunked body must not reserve 32 MiB before bytes arrive"
    );
    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client_io.read_to_end(&mut reply))
        .await
        .expect("stalled chunked body must time out promptly")
        .unwrap();
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.starts_with("HTTP/1.1 408")
            && text.contains("plak-gateway-error: busy")
            && text.contains(r#""gateway_error":{"code":"busy","retry_after_ms":500}"#),
        "expected refusal on body timeout, got: {text}"
    );
    drop(client_io);
    let _ = task.await.unwrap();
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
    assert_eq!(
        server.inner.request_budget.available_permits(),
        super::RELAY_BUFFER_BUDGET_BYTES
    );
}

#[tokio::test]
async fn gateway_http_timeout_proves_no_upstream_dispatch() {
    let endpoint = GatewayEndpoint::InMemory(InMemoryGateway::new(|io| {
        tokio::spawn(async move {
            let service = hyper::service::service_fn(
                |request: http::Request<hyper::body::Incoming>| async move {
                    let reply = if request.uri().path() == "/versions" {
                        super::bytes_reply(
                        http::StatusCode::OK,
                        "application/json",
                        br#"{"versions":[2,3],"instance":"0b9e5f4c-7d3a-4e21-9f80-1a2b3c4d5e6f"}"#.to_vec(),
                    )
                    } else {
                        super::body_timeout_reply()
                    };
                    Ok::<_, std::convert::Infallible>(reply)
                },
            );
            hyper::server::conn::http1::Builder::new()
                .header_read_timeout(None)
                .serve_connection(hyper_util::rt::TokioIo::new(io), service)
                .await
                .unwrap();
        });
    }));
    let failure = relayed(endpoint)
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/x",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure.transmission(), TransmissionFact::NotStarted);
    assert_eq!(failure.kind(), ErrorKind::DeadlineExceeded);
    assert_eq!(failure.phase(), Phase::Connect);
}

#[tokio::test]
async fn connection_cap_refuses_excess_connections_and_recovers() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    let server = RelayServer::new(
        Service::new(),
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    )
    .with_dial_override(LOGICAL, fixture.origin.clone())
    .with_max_connections(1);

    let (mut first_client, first_server) = tokio::io::duplex(4096);
    let s1 = server.clone();
    let t1 = tokio::spawn(async move { s1.serve(first_server, Peer::InProcess).await });
    // Keep the first connection open via /versions keep-alive.
    first_client
        .write_all(b"GET /versions HTTP/1.1\r\nhost: g\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0_u8; 1024];
    let n = first_client.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

    // The second connection gets a typed refusal without sending any body.
    let (mut second_client, second_server) = tokio::io::duplex(4096);
    let s2 = server.clone();
    let t2 = tokio::spawn(async move { s2.serve(second_server, Peer::InProcess).await });
    second_client
        .write_all(b"POST /v3/relay HTTP/1.1\r\nhost: g\r\ncontent-length: 10\r\n\r\n")
        .await
        .unwrap();
    let mut overflow = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(1),
        second_client.read_to_end(&mut overflow),
    )
    .await
    .unwrap()
    .unwrap();
    let overflow = String::from_utf8(overflow).unwrap();
    assert!(overflow.starts_with("HTTP/1.1 503"), "{overflow}");
    assert!(overflow.contains("plak-gateway-error: busy"), "{overflow}");
    assert!(
        overflow.contains(r#""code":"busy","retry_after_ms":500"#),
        "{overflow}"
    );
    t2.await.unwrap().unwrap();

    // Closing the first connection frees the slot.
    drop(first_client);
    t1.await.unwrap().unwrap();
    let (mut third_client, third_server) = tokio::io::duplex(4096);
    let s3 = server.clone();
    let t3 = tokio::spawn(async move { s3.serve(third_server, Peer::InProcess).await });
    third_client
        .write_all(b"GET /versions HTTP/1.1\r\nhost: g\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut reply = Vec::new();
    third_client.read_to_end(&mut reply).await.unwrap();
    assert!(String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 200"));
    t3.await.unwrap().unwrap();
}

#[tokio::test]
async fn admit_relay_runs_before_request_budget_and_buffer_hold_releases_before_streaming() {
    struct GatedService {
        inner: Arc<Service>,
        admit_calls: AtomicUsize,
        allow_admit: AtomicBool,
    }
    impl GatewayService for GatedService {
        type Principal = ();
        fn relay_caller(
            &self,
            principal: &(),
            account: &GatewayAccount,
        ) -> Result<String, GatewayRefusal> {
            self.inner.relay_caller(principal, account)
        }
        fn authenticate(&self, peer: &Peer, key: Option<&[u8]>) -> Result<(), GatewayRefusal> {
            self.inner.authenticate(peer, key)
        }
        fn admit_relay(
            &self,
            _principal: &(),
        ) -> Result<Option<Box<dyn std::any::Any + Send>>, GatewayRefusal> {
            self.admit_calls.fetch_add(1, Ordering::SeqCst);
            if !self.allow_admit.load(Ordering::SeqCst) {
                return Err(GatewayRefusal::Busy {
                    retry_after_ms: 500,
                });
            }
            Ok(None)
        }
        fn inject<'a>(
            &'a self,
            principal: &'a (),
            version: u16,
            envelope: &'a RelayEnvelope,
        ) -> ServiceFuture<'a, Injection> {
            self.inner.inject(principal, version, envelope)
        }
        fn call<'a>(
            &'a self,
            principal: &'a (),
            version: u16,
            endpoint: Endpoint,
            body: &'a [u8],
        ) -> ServiceFuture<'a, Vec<u8>> {
            self.inner.call(principal, version, endpoint, body)
        }
        fn audit(&self, record: super::RelayRecord) {
            self.inner.audit(record);
        }
    }

    let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: 1\n\n".to_vec();
    let fixture = upstream(Script::HangAfter(head)).await;
    let service = Arc::new(GatedService {
        inner: Service::new(),
        admit_calls: AtomicUsize::new(0),
        allow_admit: AtomicBool::new(false),
    });
    let server = RelayServer::new(
        Arc::clone(&service),
        Client::new_http1(Limits::default()).unwrap(),
        super::new_instance().unwrap(),
    )
    .with_dial_override(LOGICAL, fixture.origin.clone());

    // Refuse at admit_relay before reserving budget or reading a stalled chunked body.
    let (mut client_io, server_io) = tokio::io::duplex(4096);
    let serving = server.clone();
    let task = tokio::spawn(async move { serving.serve(server_io, Peer::InProcess).await });
    client_io
        .write_all(
            b"POST /v3/relay HTTP/1.1\r\nhost: g\r\ncontent-type: application/vnd.plak.relay\r\ntransfer-encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf = [0_u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(1), client_io.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.contains("503") && text.contains("busy"), "{text}");
    assert_eq!(service.admit_calls.load(Ordering::SeqCst), 1);
    drop(client_io);
    let _ = task.await.unwrap();

    // Now allow admit_relay and send a large-ish body to a streaming upstream that hangs after head:
    // once response head arrives, buffer_hold MUST already be released even while body is streaming!
    service.allow_admit.store(true, Ordering::SeqCst);
    let gw = GatewayEndpoint::InMemory(InMemoryGateway::new({
        let server = server.clone();
        move |io| {
            let server = server.clone();
            tokio::spawn(async move {
                let _ = server.serve(io, Peer::InProcess).await;
            });
        }
    }));
    let client = relayed(gw);
    let big_body = crate::transport::Bytes::from(vec![b'a'; 128 * 1024]);
    let req = Request::new(
        Origin::parse(&format!("{LOGICAL}/")).unwrap(),
        Method::POST,
        "/v1/stream",
        headers(placeholder(7)),
        big_body,
        &Limits::default(),
    )
    .unwrap();
    let response = client.execute(req, control()).await.unwrap();
    let mut body = response.into_body();
    assert_eq!(
        body.next_chunk().await.unwrap().unwrap().as_ref(),
        b"data: 1\n\n"
    );
    // While the response stream is still open and hanging, request_budget must be fully restored!
    assert_eq!(
        server.inner.request_budget.available_permits(),
        super::RELAY_BUFFER_BUDGET_BYTES,
        "buffer_hold must be released before response streaming completes"
    );
    drop(body);
}

/// Streaming control with a parking meter, as the runtime installs for a
/// turn's or compaction's dispatch.
fn parked_control(
    head: Duration,
) -> (
    ExchangeControl,
    plakous_model::ModelDispatchParking,
    crate::transport::CancellationToken,
) {
    let parking = plakous_model::ModelDispatchParking::new();
    let cancellation = crate::transport::CancellationToken::new();
    let control = ExchangeControl::streaming(Instant::now() + head, cancellation.clone())
        .with_dispatch_parking(Some(parking.clone()));
    (control, parking, cancellation)
}

#[tokio::test]
async fn a_busy_gateway_is_asked_again_no_faster_than_the_floor_until_it_admits() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    // Without a meter a busy answer is an unsent failure, as before.
    let service = Service::new();
    service.busy.store(1, Ordering::SeqCst);
    let failure = relayed(gateway(Arc::clone(&service), &fixture, Peer::InProcess))
        .execute(logical_request(), control())
        .await
        .unwrap_err();
    assert_eq!(
        (failure.transmission(), failure.cause()),
        (TransmissionFact::NotStarted, Some("gateway_busy"))
    );
    assert_eq!(service.asks.lock().unwrap().len(), 1);

    // With one, a relay refused at once by the account limit (advice 0)
    // and by a gateway at capacity (advice 500 ms) keeps asking, at least
    // the floor apart, past its 300 ms head deadline, and then runs.
    let service = Service::new();
    service.busy.store(2, Ordering::SeqCst);
    service.admit_busy.store(1, Ordering::SeqCst);
    let (control, parking, _cancellation) = parked_control(Duration::from_millis(300));
    let started = Instant::now();
    let response = relayed(gateway(Arc::clone(&service), &fixture, Peer::InProcess))
        .execute(logical_request(), control)
        .await
        .unwrap();
    assert_eq!(body_chunks(response).await.unwrap().concat(), b"ok");
    let asks = service.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 4, "three refusals and the admitted ask");
    let floor = crate::transport::relay::BUSY_ASK_SPACING.saturating_sub(Duration::from_millis(50));
    for pair in asks.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= floor, "{gap:?}");
    }
    assert!(parking.parked() >= 3 * floor, "{:?}", parking.parked());
    assert!(started.elapsed() >= 3 * floor);
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelling_the_pause_between_asks_ends_the_wait_unsent() {
    let fixture = upstream(Script::Reply(ok_reply("text/plain", b"ok"))).await;
    let service = Service::new();
    service.busy.store(u64::MAX, Ordering::SeqCst);
    service.busy_after_ms.store(10_000, Ordering::SeqCst);
    let (control, _parking, cancellation) = parked_control(Duration::from_secs(10));
    let client = relayed(gateway(Arc::clone(&service), &fixture, Peer::InProcess));
    let started = Instant::now();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancellation.cancel();
    });
    let failure = client
        .execute(logical_request(), control)
        .await
        .unwrap_err();
    canceller.await.unwrap();
    assert_eq!(
        (failure.kind(), failure.transmission()),
        (ErrorKind::Cancelled, TransmissionFact::NotStarted)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(service.asks.lock().unwrap().len(), 1);
    assert_eq!(fixture.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_relay_guard_lives_until_the_relay_ends_however_it_ends() {
    let streaming =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: 1\n\n"
            .to_vec();
    let truncated =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 64\r\n\r\npart".to_vec();
    let released = |service: &Arc<Service>| {
        let guards = service.relay_guards.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                while guards.load(Ordering::SeqCst) != 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the relay guard was released");
        }
    };
    for ending in ["complete", "upstream-failed", "cut", "abandoned"] {
        let script = match ending {
            "complete" => Script::Reply(ok_reply("text/plain", b"ok")),
            "upstream-failed" => Script::Reply(truncated.clone()),
            _ => Script::HangAfter(streaming.clone()),
        };
        let fixture = upstream(script).await;
        let service = Service::new();
        service.guard_relays.store(true, Ordering::SeqCst);
        let cut = crate::transport::CancellationToken::new();
        *service.cut.lock().unwrap() = Some(cut.clone());
        let response = relayed(gateway(Arc::clone(&service), &fixture, Peer::InProcess))
            .execute(logical_request(), control())
            .await
            .unwrap();
        let mut body = response.into_body();
        match ending {
            "complete" | "upstream-failed" => while body.next_chunk().await.is_some() {},
            "cut" => {
                assert!(body.next_chunk().await.unwrap().is_ok());
                assert_eq!(service.relay_guards.load(Ordering::SeqCst), 1);
                cut.cancel();
            }
            _ => {
                assert!(body.next_chunk().await.unwrap().is_ok());
                assert_eq!(service.relay_guards.load(Ordering::SeqCst), 1);
                drop(body);
            }
        }
        released(&service).await;
    }
}

/// A connected caller that stops reading cannot pin its relay: a cut ends
/// the stalled frame send and releases the account's relay guard.
#[tokio::test]
async fn a_cut_releases_a_relay_whose_caller_stopped_reading() {
    let mut head =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n".to_vec();
    let frame = format!("data: {}\n\n", "x".repeat(1018));
    for _ in 0..16 * 1024 {
        head.extend_from_slice(frame.as_bytes());
    }
    let fixture = upstream(Script::HangAfter(head)).await;
    let service = Service::new();
    service.guard_relays.store(true, Ordering::SeqCst);
    let cut = crate::transport::CancellationToken::new();
    *service.cut.lock().unwrap() = Some(cut.clone());
    let client = relayed(gateway(Arc::clone(&service), &fixture, Peer::InProcess));
    // The caller holds its response and never reads the body.
    let _response = client
        .execute(
            request(
                Origin::parse(&format!("{LOGICAL}/")).unwrap(),
                "/v1/stream",
                placeholder(7),
            ),
            control(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(service.relay_guards.load(Ordering::SeqCst), 1);
    cut.cancel();
    tokio::time::timeout(Duration::from_secs(2), async {
        while service.relay_guards.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a cut releases a stalled relay's guard within 2 s");
    tokio::time::timeout(Duration::from_secs(1), async {
        while !service
            .audited
            .lock()
            .unwrap()
            .contains(&super::RelayOutcome::Cut)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cut is audited");
}
