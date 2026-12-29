use super::*;
use tokio::io::duplex;
use tokio_tungstenite::tungstenite::protocol::Role as WebSocketRole;

#[test]
fn upgrade_diagnostics_include_status_not_response_content() {
    use tokio_tungstenite::tungstenite::http::Response;
    let rejected = Response::builder()
        .status(403)
        .header("x-fixture", "not for diagnostics")
        .body(Some(b"not for diagnostics".to_vec()))
        .unwrap();
    assert_eq!(
        diagnostic(&upgrade_error(WebSocketError::Http(Box::new(rejected)))),
        "relay HTTP 403: Access or relay admission denied",
    );
}

async fn fake_relay() -> (
    DuplexStream,
    WebSocketStream<DuplexStream>,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let (client, server) = duplex(8192);
    let client = WebSocketStream::from_raw_socket(client, WebSocketRole::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, WebSocketRole::Server, None).await;
    let (local, wire) = duplex(8192);
    let probe = tokio::time::interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
    (
        local,
        server,
        tokio::spawn(bridge(client, wire, probe, None)),
    )
}

#[tokio::test(start_paused = true)]
async fn backpressure_consumption_and_close() {
    let (mut local, mut server, bridge) = fake_relay().await;
    for _ in 0..WINDOW {
        local.write_all(b"x").await.unwrap();
        assert_eq!(
            server.next().await.unwrap().unwrap(),
            Message::Binary(b"x".to_vec().into())
        );
    }
    local.write_all(b"y").await.unwrap();
    assert!(
        timeout(Duration::from_millis(1), server.next())
            .await
            .is_err()
    );
    server.send(Message::Text(CREDIT.into())).await.unwrap();
    assert_eq!(
        server.next().await.unwrap().unwrap(),
        Message::Binary(b"y".to_vec().into())
    );

    let receipt = uuid::Uuid::new_v4();
    server
        .send(Message::Binary(format!("{receipt}z").into_bytes().into()))
        .await
        .unwrap();
    assert_eq!(local.read_u8().await.unwrap(), b'z');
    assert_eq!(
        server.next().await.unwrap().unwrap(),
        Message::Text(format!("{READ}{receipt}").into())
    );

    server.send(Message::Close(None)).await.unwrap();
    assert_eq!(local.read(&mut [0]).await.unwrap(), 0);
    assert!(bridge.await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn spurious_credit_and_bad_receipt_close_without_delivering_data() {
    for message in [
        Message::Text(CREDIT.into()),
        Message::Binary(vec![b'x'; RECEIPT + 1].into()),
    ] {
        let (mut local, mut server, bridge) = fake_relay().await;
        server.send(message).await.unwrap();
        assert_eq!(local.read(&mut [0]).await.unwrap(), 0);
        assert!(bridge.await.unwrap().is_err());
    }
}

#[test]
fn auth_headers_support_bearer_and_access_and_refuse_malformed() {
    for raw in [
        b"native-host-token".as_slice(),
        b"native-host-token\n",
        b"native-host-token\r\n",
    ] {
        let bearer = auth_headers(raw).unwrap();
        assert_eq!(bearer.len(), 1);
        assert_eq!(bearer[0].0, "authorization");
        assert_eq!(bearer[0].1.to_str().unwrap(), "Bearer native-host-token");
        assert!(bearer[0].1.is_sensitive());
    }

    for raw in [
        b"client-id.access\nclient-secret".as_slice(),
        b"client-id.access\nclient-secret\n",
        b"client-id.access\r\nclient-secret\r\n",
    ] {
        let access = auth_headers(raw).unwrap();
        assert_eq!(access.len(), 2);
        assert_eq!(access[0].0, "cf-access-client-id");
        assert_eq!(access[0].1.to_str().unwrap(), "client-id.access");
        assert!(access[0].1.is_sensitive());
        assert_eq!(access[1].0, "cf-access-client-secret");
        assert_eq!(access[1].1.to_str().unwrap(), "client-secret");
        assert!(access[1].1.is_sensitive());
    }

    for invalid in [
        b"".as_slice(),
        b"\n",
        b"\r\n",
        b"\n   \n",
        b"\nsecret\n",
        b"id.access\n\nsecret\n",
        b"secret\n\n",
        b"id.access\n\n",
        b"id.access\nsecret\n\n",
        b"  native-host-token \n",
        b"one\ntwo\nthree\n",
        b"bad token\n",
        b"id.access\nbad secret\n",
        b"tok\x00en\n",
        b"tok\ren\n",
        b"\xff\xfe\n",
    ] {
        assert!(auth_headers(invalid).is_err(), "{invalid:?}");
    }
}

/// A relay closes a leg on text it does not know, so each hears only what its
/// upgrade response asked for.
#[tokio::test]
async fn a_relay_gets_the_readings_only_if_it_asks_for_them() {
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    const HOME: &str = "00000000-0000-4000-8000-000000000001";
    let machine = "a".repeat(64);
    for (asks, hears) in [
        (None, None),
        (Some("1"), Some("edge-load-v1:brief")),
        (Some("2"), Some("edge-load-v1:full")),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay = Relay::parse(&format!("ws://127.0.0.1:{port}/v1/test/{machine}/{HOME}"));
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            #[allow(
                clippy::result_large_err,
                reason = "tungstenite accept_hdr_async callback fixes Err = ErrorResponse"
            )]
            let answer = |_: &Request, mut response: Response| {
                if let Some(asks) = asks {
                    let value = HeaderValue::from_static(asks);
                    response.headers_mut().insert("plak-runner-load", value);
                }
                Ok(response)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, answer)
                .await
                .unwrap();
            let report = async {
                loop {
                    let message = ws.next().await.unwrap().unwrap();
                    if message != Message::Text(PROBE.into()) {
                        return message;
                    }
                }
            };
            let heard = timeout(Duration::from_millis(500), report).await.ok();
            ws.send(Message::Text(READY.into())).await.unwrap();
            heard
        };
        let (samples, load) = watch::channel(None);
        samples.send_replace(Some(Load {
            brief: "brief".into(),
            full: "full".into(),
        }));
        let relay = relay.unwrap();
        let leg = open_leg(
            &relay,
            Role::Runner,
            b"local-bearer-token\n",
            false,
            None,
            None,
            Some(load),
        );
        let (heard, leg) = tokio::join!(server, leg);
        assert!(leg.is_ok());
        assert_eq!(heard, hears.map(|text| Message::Text(text.into())));
    }
}

#[tokio::test]
async fn dial_loopback_ws_sends_bearer_or_access_and_runs_ed25519_carrier() {
    use sha2::Digest as _;
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    const HOME: &str = "00000000-0000-4000-8000-000000000001";
    let machine = super::super::hex_digest(&sha2::Sha256::digest("fixture-machine"));

    // Verify 1-line Bearer auth and 2-line CF Access auth headers on loopback ws://127.0.0.1.
    for (token, expect_bearer) in [
        (b"local-bearer-token\n".as_slice(), true),
        (b"id.access\nsecret-val\n".as_slice(), false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://127.0.0.1:{}/v1/test/{machine}/{HOME}", addr.port());
        let relay = Relay::parse(&url).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut captured = None;
            #[allow(
                clippy::result_large_err,
                reason = "tungstenite accept_hdr_async callback fixes Err = ErrorResponse"
            )]
            let capture = |req: &Request, response: Response| {
                let auth = req
                    .headers()
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_owned());
                let cf_id = req
                    .headers()
                    .get("cf-access-client-id")
                    .map(|v| v.to_str().unwrap().to_owned());
                let cf_secret = req
                    .headers()
                    .get("cf-access-client-secret")
                    .map(|v| v.to_str().unwrap().to_owned());
                captured = Some((auth, cf_id, cf_secret));
                Ok(response)
            };
            let _ws = tokio_tungstenite::accept_hdr_async(tcp, capture)
                .await
                .unwrap();
            tx.send(captured.unwrap()).unwrap();
        });

        let (mut socket, _) = dial(&relay, Role::Runner, token, false, None, None)
            .await
            .unwrap();
        let (auth, cf_id, cf_secret) = rx.await.unwrap();
        if expect_bearer {
            assert_eq!(auth.as_deref(), Some("Bearer local-bearer-token"));
            assert_eq!(cf_id, None);
            assert_eq!(cf_secret, None);
        } else {
            assert_eq!(auth, None);
            assert_eq!(cf_id.as_deref(), Some("id.access"));
            assert_eq!(cf_secret.as_deref(), Some("secret-val"));
        }
        let _ = socket.close(None).await;
        server.await.unwrap();
    }

    // Verify full open_leg + RFC 7250 Ed25519 TLS 1.3 carrier over ws://127.0.0.1 with Bearer auth.
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = dir.path().canonicalize().unwrap();
    let [host_key, runner_key] = ["host", "runner"].map(|name| {
        let path = root.join(name);
        super::super::keys::generate(&path, false).unwrap();
        super::super::keys::load(&path).unwrap()
    });
    let host_pin = host_key.cert[0].as_ref().to_vec();
    let runner_pin = runner_key.cert[0].as_ref().to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("ws://127.0.0.1:{}/v1/test/{machine}/{HOME}", addr.port());
    let relay = Relay::parse(&url).unwrap();

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let server_relay = relay.clone();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        ws.send(Message::Text(READY.into())).await.unwrap();
        let (host_local, host_wire) = duplex(64 * 1024);
        let host_bridge = tokio::spawn(async move {
            let (mut sink, mut source) = ws.split();
            let (mut from_host, mut to_host) = tokio::io::split(host_wire);
            let mut buf = vec![0u8; 4096];
            loop {
                tokio::select! {
                    msg = source.next() => match msg {
                        Some(Ok(Message::Binary(bytes))) => {
                            to_host.write_all(&bytes).await.unwrap();
                            sink.send(Message::Text(CREDIT.into())).await.unwrap();
                        }
                        Some(Ok(Message::Text(text))) if text.starts_with(READ) => {}
                        Some(Ok(Message::Close(_))) | None => break,
                        _ => {}
                    },
                    read = from_host.read(&mut buf) => {
                        let n = read.unwrap();
                        if n == 0 {
                            break;
                        }
                        let receipt = uuid::Uuid::new_v4();
                        let mut payload = format!("{receipt}").into_bytes();
                        payload.extend_from_slice(&buf[..n]);
                        sink.send(Message::Binary(payload.into())).await.unwrap();
                    }
                }
            }
        });
        let mut tls = super::super::carrier::authenticate(
            host_local,
            &server_relay,
            Role::Host,
            host_key,
            runner_pin,
        )
        .await
        .unwrap();
        let mut msg = [0u8; 4];
        tls.read_exact(&mut msg).await.unwrap();
        assert_eq!(&msg, b"ping");
        tls.write_all(b"pong").await.unwrap();
        tls.flush().await.unwrap();
        let _ = done_rx.await;
        host_bridge.abort();
    });

    let (wire, leg_bridge) = open_leg(
        &relay,
        Role::Runner,
        b"local-bearer-token\n",
        false,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let leg_task = tokio::spawn(leg_bridge);
    let mut tls =
        super::super::carrier::authenticate(wire, &relay, Role::Runner, runner_key, host_pin)
            .await
            .unwrap();
    tls.write_all(b"ping").await.unwrap();
    tls.flush().await.unwrap();
    let mut reply = [0u8; 4];
    tls.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"pong");
    let _ = done_tx.send(());
    server.await.unwrap();
    leg_task.abort();
}
