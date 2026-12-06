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
    for _ in 0..CREDIT_WINDOW {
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
        Message::Text(format!("{CONSUMED}{receipt}").into())
    );

    server.send(Message::Close(None)).await.unwrap();
    assert_eq!(local.read(&mut [0]).await.unwrap(), 0);
    assert!(bridge.await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn spurious_credit_and_bad_receipt_close_without_delivering_data() {
    for message in [
        Message::Text(CREDIT.into()),
        Message::Binary(vec![b'x'; RECEIPT_BYTES + 1].into()),
    ] {
        let (mut local, mut server, bridge) = fake_relay().await;
        server.send(message).await.unwrap();
        assert_eq!(local.read(&mut [0]).await.unwrap(), 0);
        assert!(bridge.await.unwrap().is_err());
    }
}
