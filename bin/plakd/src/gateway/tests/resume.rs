use super::*;
use crate::gateway::product::ProductGateway;
use plakous::gateway::protocol::HexDigest;
use plakous::gateway::protocol::resume::{Attach, Cancelled, Reserve, Transmission};
use plakous::gateway::server::{
    CancellationToken, GatewayService as _, Peer as ServerPeer, RelayServer, http1_upstream,
};
use plakous::gateway::{
    GatewayEndpoint, InMemoryGateway, RelayCallError, RelayClient, SensitiveBytes,
};

type Server = RelayServer<ProductGateway>;
const LOCAL: ServerPeer = ServerPeer::Unix { same_user: true };

fn peer() -> ServerPeer {
    ServerPeer::Tcp("127.0.0.1:4000".parse().unwrap())
}

fn client(server: &Server, peer: ServerPeer, key: Option<&str>) -> RelayClient {
    let server = server.clone();
    let endpoint = GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
        let server = server.clone();
        tokio::spawn(async move { server.serve(io, peer).await.unwrap() });
    }));
    RelayClient::new(
        endpoint,
        key.map(|key| SensitiveBytes::new(key.as_bytes().to_vec())),
    )
    .unwrap()
}

fn scope(account: &GatewayAccount) -> Reserve {
    Reserve {
        account: account.clone(),
        operation: UuidText::new(uuid::Uuid::new_v4().to_string()).unwrap(),
        attempt: 0,
        relay_scope: HexDigest::from_bytes(&[0; 32]),
        deadline_unix_ms: u64::MAX,
    }
}

async fn reserve(client: &RelayClient, scope: &Reserve) -> Transmission {
    call::decode(
        &client
            .call(
                Endpoint::Reserve,
                call::encode(scope).unwrap(),
                &RelayClient::call_control(),
            )
            .await
            .unwrap(),
    )
    .unwrap()
}

async fn refused(client: &RelayClient, ticket: &Transmission) {
    let attach = Attach {
        transmission: ticket.clone(),
        cursor: 0,
    };
    for (endpoint, body) in [
        (Endpoint::Attach, call::encode(&attach).unwrap()),
        (Endpoint::Cancel, call::encode(ticket).unwrap()),
    ] {
        assert!(matches!(
            client
                .call(endpoint, body, &RelayClient::call_control())
                .await,
            Err(RelayCallError::Refused(GatewayRefusal::ScopeDenied {}))
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn rotation_and_local_admin_do_not_inherit_keyed_journals() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let key = mint(&state, "caller", "relay:*", "127.0.0.1");
    let gateway = Arc::new(ProductGateway::new(&paths, state.clone()));
    let server = RelayServer::new(gateway, http1_upstream().unwrap(), state.instance.clone());
    let old = client(&server, peer(), Some(&key));
    let local_client = client(&server, LOCAL, None);
    let scope = scope(&GatewayAccount::new("openai").unwrap());
    let keyed_ticket = reserve(&old, &scope).await;
    let local_ticket = reserve(&local_client, &scope).await;
    refused(&local_client, &keyed_ticket).await;
    refused(&old, &local_ticket).await;
    let AdminResponse::CallerKeyIssued { key, .. } = admin(
        &state,
        &local(),
        None,
        &AdminRequest::CallerRotate {
            caller: CallerId::new("caller").unwrap(),
        },
    ) else {
        panic!("rotation failed")
    };
    let rotated = client(&server, peer(), Some(key.expose()));
    refused(&old, &keyed_ticket).await;
    refused(&rotated, &keyed_ticket).await;
    let reply = local_client
        .call(
            Endpoint::Cancel,
            call::encode(&local_ticket).unwrap(),
            &RelayClient::call_control(),
        )
        .await
        .unwrap();
    assert!(matches!(
        call::decode::<Cancelled>(&reply),
        Ok(Cancelled::NotStarted)
    ));
    let lines = super::super::audit::read_lines(
        &super::super::server_config::audit_dir(&paths),
        None,
        None,
    )
    .unwrap();
    assert!(lines.iter().any(|line| line.contains("relay_cancel")));
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(local_ticket.id.as_str())
                && !line.contains(keyed_ticket.id.as_str()))
    );
}

#[tokio::test(start_paused = true)]
async fn disable_cuts_a_reservation_and_rechecks_after_cut_registration() {
    let (_dir, paths) = home();
    let state = state_for(&paths);
    let gateway = Arc::new(ProductGateway::new(&paths, state.clone()));
    let server = RelayServer::new(
        gateway.clone(),
        http1_upstream().unwrap(),
        state.instance.clone(),
    );
    let account = GatewayAccount::new("openai").unwrap();
    let local_client = client(&server, LOCAL, None);
    let ticket = reserve(&local_client, &scope(&account)).await;
    let principal = gateway.authenticate_control(&LOCAL, None).unwrap();
    gateway.relay_caller(&principal, &account).unwrap();
    let registered = state
        .relays
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .token
        .clone();
    admin(
        &state,
        &local(),
        None,
        &AdminRequest::Disable {
            target: DisableTarget::Account {
                account: account.clone(),
            },
            cut: true,
        },
    );
    assert!(registered.is_cancelled());
    // Simulates the disable winning after preflight but before registration.
    assert!(
        gateway
            .watch_relay_cut(&principal, &account, CancellationToken::new())
            .is_err()
    );
    tokio::task::yield_now().await;
    assert!(state.relays.lock().unwrap().is_empty());
    refused(&local_client, &ticket).await;
}

mod active {
    use super::*;
    use plakous::gateway::protocol::RELAY_REQUEST_CONTENT_TYPE;
    use plakous::gateway::protocol::envelope::{self, RelayEnvelope, RelayLimits};
    use plakous::gateway::protocol::header::RequestHeader;
    use plakous::gateway::protocol::resume::TRANSMISSION_HEADER;
    use sha2::{Digest as _, Sha256};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::oneshot;

    const URL: &str = "https://api.openai.com/v1/responses";
    const PAYLOAD: &str = "fake-journal-payload";
    const REQUEST: &[u8] = b"fake-private-request";

    struct Active {
        server: Server,
        ticket: Transmission,
        caller: tokio::io::DuplexStream,
        connection: tokio::task::JoinHandle<Result<(), plakous::gateway::server::ServeError>>,
        release: oneshot::Sender<()>,
        upstream: tokio::task::JoinHandle<()>,
    }

    async fn start(
        paths: &PlakPaths,
        state: &Arc<GatewayState>,
        account: &GatewayAccount,
        tail_bytes: usize,
    ) -> Active {
        crate::home::secrets::set_api_key(
            paths,
            account.as_str(),
            zeroize::Zeroizing::new("not-a-real-key".to_owned()),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let gateway = Arc::new(ProductGateway::new(paths, state.clone()));
        let server = RelayServer::new(gateway, http1_upstream().unwrap(), state.instance.clone());
        let server = plakous_offline_crash_harness::with_gateway_loopback(
            server,
            "https://api.openai.com",
            port,
        )
        .unwrap();
        let client = client(&server, LOCAL, None);
        let control = RelayClient::call_control();
        let reply = client
            .call(
                Endpoint::Facts,
                call::encode(&FactsRequest {
                    accounts: vec![account.clone()],
                })
                .unwrap(),
                &control,
            )
            .await
            .unwrap();
        let facts: FactsReply = call::decode(&reply).unwrap();
        let expected = facts.facts[0].expected_fence().unwrap();
        let mut scope = scope(account);
        scope.deadline_unix_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
            + 30_000;
        let mut digest = Sha256::new();
        digest.update(b"plak-gateway-v3-relay-scope");
        for field in [
            b"POST".as_slice(),
            URL.as_bytes(),
            expected.account_binding.as_str().as_bytes(),
            &expected.generation.to_be_bytes(),
        ] {
            digest.update(u64::try_from(field.len()).unwrap().to_be_bytes());
            digest.update(field);
        }
        scope.relay_scope = HexDigest::from_bytes(&digest.finalize().into());
        let ticket = reserve(&client, &scope).await;
        let request = envelope::encode_request(
            &RelayEnvelope {
                account: account.clone(),
                operation: scope.operation,
                attempt: scope.attempt,
                method: "POST".to_owned(),
                url: URL.to_owned(),
                expected,
                headers: vec![RequestHeader::custodied("authorization").unwrap()],
                body_len: u64::try_from(REQUEST.len()).unwrap(),
                limits: RelayLimits {
                    head_timeout_ms: 30_000,
                    body_idle_timeout_ms: 30_000,
                    max_response_bytes: 128 * 1024,
                    max_chunk_bytes: 4096,
                },
                deadline_unix_ms: Some(scope.deadline_unix_ms),
            },
            REQUEST,
        )
        .unwrap();
        let (release, wait) = oneshot::channel();
        let upstream = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let mut received = [0; REQUEST.len()];
            reader.read_exact(&mut received).await.unwrap();
            assert_eq!(received, REQUEST);
            let bytes = format!("data: {PAYLOAD}\n\n");
            reader
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{bytes}",
                        bytes.len() + tail_bytes,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            if wait.await.is_ok() {
                let _ = reader.get_mut().write_all(&vec![b'!'; tail_bytes]).await;
            }
        });
        let (mut caller, io) = tokio::io::duplex(8192);
        let serving = server.clone();
        let connection = tokio::spawn(async move { serving.serve(io, LOCAL).await });
        let head = format!(
            "POST /v3/relay HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\nContent-Type: {RELAY_REQUEST_CONTENT_TYPE}\r\nContent-Length: {}\r\n{TRANSMISSION_HEADER}: {}.{}\r\n\r\n",
            request.len(),
            ticket.instance.as_str(),
            ticket.id.as_str(),
        );
        caller.write_all(head.as_bytes()).await.unwrap();
        caller.write_all(&request).await.unwrap();
        // Seeing bytes on the wire proves both claim and journal append succeeded.
        let mut received = Vec::new();
        while !received
            .windows(PAYLOAD.len())
            .any(|window| window == PAYLOAD.as_bytes())
        {
            let mut buffer = [0; 256];
            let n = caller.read(&mut buffer).await.unwrap();
            assert_ne!(n, 0, "relay ended without its fixture payload");
            received.extend_from_slice(&buffer[..n]);
        }
        Active {
            server,
            ticket,
            caller,
            connection,
            release,
            upstream,
        }
    }

    #[tokio::test]
    async fn cut_purges_an_active_journal_and_audits_only_metadata() {
        let (_dir, paths) = home();
        let state = state_for(&paths);
        let account = GatewayAccount::new("openai/fixture").unwrap();
        let Active {
            server,
            ticket,
            mut caller,
            connection,
            release,
            upstream,
        } = start(&paths, &state, &account, 1).await;
        admin(
            &state,
            &local(),
            None,
            &AdminRequest::Disable {
                target: DisableTarget::Account { account },
                cut: true,
            },
        );
        refused(&client(&server, LOCAL, None), &ticket).await;
        // Drain closes the keepalive connection after it flushes the cut.
        server.drain();
        caller.read_to_end(&mut Vec::new()).await.unwrap();
        connection.await.unwrap().unwrap();
        super::super::super::service::finish_connections(tokio::task::JoinSet::new(), &state).await;
        drop(release);
        upstream.await.unwrap();
        let lines = super::super::super::audit::read_lines(
            &super::super::super::server_config::audit_dir(&paths),
            None,
            None,
        )
        .unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("\"gateway_error\":\"cut\""))
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains(ticket.id.as_str()) && !line.contains(PAYLOAD))
        );
    }

    #[tokio::test]
    async fn relay_and_delivery_audit_share_operation_without_recording_ticket_or_payload() {
        let (_dir, paths) = home();
        let state = state_for(&paths);
        let account = GatewayAccount::new("openai/fixture").unwrap();
        let Active {
            server,
            ticket,
            caller,
            connection,
            release,
            upstream,
        } = start(&paths, &state, &account, 1).await;
        drop(caller);
        let _ = connection.await.unwrap();
        release.send(()).unwrap();
        upstream.await.unwrap();
        super::super::super::service::finish_connections(tokio::task::JoinSet::new(), &state).await;
        let body = call::encode(&Attach {
            transmission: ticket.clone(),
            cursor: 0,
        })
        .unwrap();
        let reply = client(&server, LOCAL, None)
            .call(Endpoint::Attach, body, &RelayClient::call_control())
            .await
            .unwrap();
        assert!(
            reply
                .windows(PAYLOAD.len())
                .any(|window| window == PAYLOAD.as_bytes())
        );

        let lines = super::super::super::audit::read_lines(
            &super::super::super::server_config::audit_dir(&paths),
            None,
            None,
        )
        .unwrap();
        assert!(lines.iter().all(|line| !line.contains(ticket.id.as_str())
            && !line.contains(PAYLOAD)
            && !line.contains(std::str::from_utf8(REQUEST).unwrap())));
        let events = lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let event = |verb: &str| events.iter().find(|event| event["verb"] == verb).unwrap();
        let relay = event("relay");
        assert_eq!(relay["bytes_up"], REQUEST.len());
        assert!(relay["operation"].as_str().is_some());
        for verb in ["relay_detach", "relay_reattach"] {
            let delivery = event(verb);
            for field in ["instance", "caller", "account", "operation", "attempt"] {
                assert_eq!(delivery[field], relay[field]);
            }
        }
    }

    #[tokio::test]
    async fn drain_waits_for_a_detached_producer() {
        let (_dir, paths) = home();
        let state = state_for(&paths);
        let account = GatewayAccount::new("openai/fixture").unwrap();
        let Active {
            server,
            caller,
            connection,
            release,
            upstream,
            ..
        } = start(&paths, &state, &account, 1).await;
        drop(caller);
        // Hyper may report a truncated HTTP exchange when the caller drops
        // its connection. The producer must remain active either way.
        let _ = connection.await.unwrap();
        server.drain();
        let finish =
            super::super::super::service::finish_connections(tokio::task::JoinSet::new(), &state);
        tokio::pin!(finish);
        std::future::poll_fn(|cx| {
            assert!(finish.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        release.send(()).unwrap();
        upstream.await.unwrap();
        finish.await;
    }

    #[tokio::test]
    async fn drain_does_not_wait_for_unread_output_after_end() {
        let (_dir, paths) = home();
        let state = state_for(&paths);
        let account = GatewayAccount::new("openai/fixture").unwrap();
        let Active {
            server,
            caller,
            connection,
            release,
            upstream,
            ..
        } = start(&paths, &state, &account, 64 * 1024).await;
        server.drain();
        release.send(()).unwrap();
        upstream.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), connection)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(caller);
    }
}
