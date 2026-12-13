//! The per-account bound over the served relay core: a relay past the
//! account's limit waits inside the gateway, sends nothing upstream, and
//! runs once a running relay's stream ends; another account is not held.

use super::*;
use crate::product::ProductGateway;
use plakous::gateway::protocol::RELAY_REQUEST_CONTENT_TYPE;
use plakous::gateway::protocol::envelope::{self, ExpectedFence, RelayEnvelope, RelayLimits};
use plakous::gateway::protocol::header::RequestHeader;
use plakous::gateway::server::{Peer as ServerPeer, RelayServer, http1_upstream};
use plakous::gateway::{GatewayEndpoint, InMemoryGateway, RelayClient};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};

type Server = RelayServer<ProductGateway>;
const LOCAL: ServerPeer = ServerPeer::Unix { same_user: true };
const URL: &str = "https://api.openai.com/v1/responses";
const REQUEST: &[u8] = b"fake-request";
const PAYLOAD: &str = "data: fixture\n\n";

/// A loopback upstream: each request gets a head and part of a body, then
/// hangs until the test releases it, when the connection drops mid-body.
async fn upstream() -> (u16, mpsc::UnboundedReceiver<oneshot::Sender<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (release, wait) = oneshot::channel::<()>();
            accepted.send(release).unwrap();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = [0; REQUEST.len()];
                reader.read_exact(&mut body).await.unwrap();
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 4096\r\n\r\n{PAYLOAD}"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let _ = wait.await;
            });
        }
    });
    (port, receiver)
}

async fn fence(server: &Server, account: &GatewayAccount) -> ExpectedFence {
    let server = server.clone();
    let client = RelayClient::new(
        GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
            let server = server.clone();
            tokio::spawn(async move { server.serve(io, LOCAL).await.unwrap() });
        })),
        None,
    )
    .unwrap();
    let reply = client
        .call(
            Endpoint::Facts,
            call::encode(&FactsRequest {
                accounts: vec![account.clone()],
            })
            .unwrap(),
            &RelayClient::call_control(),
        )
        .await
        .unwrap();
    let facts: FactsReply = call::decode(&reply).unwrap();
    facts.facts[0].expected_fence().unwrap()
}

/// Sends one relay for `account`; the caller's end of its connection.
async fn relay(server: &Server, account: &GatewayAccount) -> tokio::io::DuplexStream {
    let expected = fence(server, account).await;
    let deadline = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let request = envelope::encode_request(
        &RelayEnvelope {
            account: account.clone(),
            operation: UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap(),
            attempt: 0,
            method: "POST".to_owned(),
            url: URL.to_owned(),
            expected,
            headers: vec![RequestHeader::custodied("authorization").unwrap()],
            body_len: u64::try_from(REQUEST.len()).unwrap(),
            limits: RelayLimits {
                head_timeout_ms: 60_000,
                body_idle_timeout_ms: 60_000,
                max_response_bytes: 128 * 1024,
                max_chunk_bytes: 4096,
            },
            deadline_unix_ms: Some(u64::try_from(deadline).unwrap() + 60_000),
        },
        REQUEST,
    )
    .unwrap();
    let (mut caller, io) = tokio::io::duplex(64 * 1024);
    let serving = server.clone();
    tokio::spawn(async move {
        let _ = serving.serve(io, LOCAL).await;
    });
    let head = format!(
        "POST /v2/relay HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\nContent-Type: {RELAY_REQUEST_CONTENT_TYPE}\r\nContent-Length: {}\r\n\r\n",
        request.len(),
    );
    caller.write_all(head.as_bytes()).await.unwrap();
    caller.write_all(&request).await.unwrap();
    caller
}

/// Reads until the relayed payload arrives.
async fn relayed(caller: &mut tokio::io::DuplexStream) {
    let mut received = Vec::new();
    while !received
        .windows(PAYLOAD.len())
        .any(|window| window == PAYLOAD.as_bytes())
    {
        let mut buffer = [0; 1024];
        let n = tokio::time::timeout(Duration::from_secs(10), caller.read(&mut buffer))
            .await
            .expect("the relay ran")
            .unwrap();
        assert_ne!(n, 0, "the relay ended without its payload");
        received.extend_from_slice(&buffer[..n]);
    }
}

#[tokio::test]
async fn a_relay_past_the_account_limit_waits_until_a_stream_ends_and_another_account_does_not() {
    let (_dir, paths) = home();
    let state = state_with(&paths, "max_inflight_per_account = 1\n");
    let (one, two) = (
        GatewayAccount::new("openai/one").unwrap(),
        GatewayAccount::new("openai/two").unwrap(),
    );
    for account in [&one, &two] {
        plakd_accounts::secrets::set_api_key(
            &paths,
            account.as_str(),
            zeroize::Zeroizing::new("not-a-real-key".to_owned()),
        )
        .unwrap();
    }
    let (port, mut accepted) = upstream().await;
    let gateway = Arc::new(ProductGateway::new(&paths, state.clone(), None));
    let server = RelayServer::new(gateway, http1_upstream().unwrap(), state.instance.clone());
    let server = plakous_offline_crash_harness::with_gateway_loopback(
        server,
        "https://api.openai.com",
        port,
    )
    .unwrap();

    let mut first = relay(&server, &one).await;
    relayed(&mut first).await;
    let first_upstream = accepted.recv().await.unwrap();

    // The second relay for the same account sends nothing upstream.
    let mut second = relay(&server, &one).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(500), accepted.recv())
            .await
            .is_err(),
        "a relay past the limit reached upstream"
    );

    // Another account has its own count.
    let mut other = relay(&server, &two).await;
    relayed(&mut other).await;
    let _other_upstream = accepted.recv().await.unwrap();

    // The first relay's upstream breaks mid-body; its slot passes on.
    drop(first_upstream);
    let _second_upstream = tokio::time::timeout(Duration::from_secs(10), accepted.recv())
        .await
        .expect("the waiting relay ran once the first ended")
        .unwrap();
    relayed(&mut second).await;
    drop(first);
}
