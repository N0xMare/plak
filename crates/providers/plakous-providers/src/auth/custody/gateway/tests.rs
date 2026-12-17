#![allow(clippy::expect_used, reason = "offline fixture assertions")]

use super::*;
use crate::transport::relay::{GatewayEndpoint, InMemoryGateway};
use plakous_model::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind,
};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Peer {
    facts: AtomicUsize,
    refreshes: AtomicUsize,
}

impl Peer {
    fn custodian(self: Arc<Self>) -> TestResult<GatewayCustodian> {
        let endpoint = GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
            let peer = Arc::clone(&self);
            tokio::spawn(async move { peer.serve(io).await });
        }));
        Ok(GatewayCustodian::new(
            Arc::new(RelayClient::new(endpoint, None)?),
            |_| None,
        ))
    }

    async fn serve(&self, mut io: DuplexStream) -> TestResult {
        let mut reader = BufReader::new(&mut io);
        let mut request = String::new();
        reader.read_line(&mut request).await?;
        let path = request
            .split_whitespace()
            .nth(1)
            .ok_or("missing request path")?;
        let mut body_len = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await? == 0 {
                return Err("incomplete request head".into());
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, length)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                body_len = length.trim().parse()?;
            }
        }
        let mut body = vec![0; body_len];
        reader.read_exact(&mut body).await?;
        if path.ends_with("/refresh") {
            let _: protocol::facts::RefreshRequest = protocol::call::decode(&body)?;
            self.refreshes.fetch_add(1, Ordering::Relaxed);
            // The entire refresh was read; close before returning any answer.
            return Ok(());
        }
        let instance = protocol::UuidText::new("00000000-0000-0000-0000-000000000001")?;
        let (status, headers, reply) = if path == protocol::VERSIONS_PATH {
            (
                "200 OK",
                "",
                protocol::call::encode(&protocol::VersionsReply {
                    versions: protocol::SUPPORTED_VERSIONS.to_vec(),
                    instance,
                })?,
            )
        } else {
            assert!(path.ends_with("/facts"));
            let _: protocol::facts::FactsRequest = protocol::call::decode(&body)?;
            if self.facts.fetch_add(1, Ordering::Relaxed) == 0 {
                (
                    "503 Service Unavailable",
                    "plak-gateway-error: busy\r\n",
                    protocol::call::encode(&protocol::refusal::RefusalBody {
                        gateway_error: GatewayRefusal::Busy {
                            retry_after_ms: 250,
                        },
                    })?,
                )
            } else {
                let facts = AccountFacts::signed_out(CustodySlot::new("fixture")?);
                (
                    "200 OK",
                    "",
                    protocol::call::encode(&protocol::facts::FactsReply {
                        facts: vec![wire_facts(&facts, &instance, 0)?],
                    })?,
                )
            }
        };
        io.write_all(
            format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            )
            .as_bytes(),
        )
        .await?;
        io.write_all(&reply).await?;
        io.shutdown().await?;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn busy_facts_waits_but_eof_after_refresh_write_is_not_retried() -> TestResult {
    let peer = Arc::new(Peer {
        facts: AtomicUsize::new(0),
        refreshes: AtomicUsize::new(0),
    });
    let custodian = Arc::clone(&peer).custodian()?;
    let slot = CustodySlot::new("fixture")?;
    let expected = ExpectedFence {
        account_binding: IdentityDigest::from_bytes([1; 32]),
        generation: CredentialGeneration::new(1)?,
    };
    let (observed, replies) = tokio::sync::oneshot::channel();
    let operation = Box::pin(async move {
        let facts = custodian.facts(&slot).await;
        let refresh = custodian
            .refresh(&slot, RefreshRequest::IfDue { expected })
            .await;
        let _ = observed.send((facts, refresh));
        Err(RuntimeModelAuthorityError::Unavailable)
    });
    let mut check = authority_acquisition::Check::new(operation, Duration::from_secs(60));
    let authority_acquisition::Step::Continue(backoff) = check.step().await else {
        return Err("Busy did not park the facts call".into());
    };
    assert_eq!(backoff.delay, Duration::from_millis(250));
    assert_eq!(peer.facts.load(Ordering::Relaxed), 1);
    tokio::time::sleep(backoff.delay).await;
    assert!(matches!(
        check.step().await,
        authority_acquisition::Step::Break(..)
    ));
    let (facts, refresh) = replies.await?;
    assert_eq!(facts?.status, CustodyStatus::SignedOut);
    assert!(matches!(refresh, Err(CustodyError::Unavailable)));
    assert_eq!(peer.facts.load(Ordering::Relaxed), 2);
    assert_eq!(peer.refreshes.load(Ordering::Relaxed), 1);
    Ok(())
}

type HttpReply = (&'static str, Result<HttpResponse, HttpTransportError>);

struct HttpPeer(Mutex<VecDeque<HttpReply>>);

impl HttpTransport for HttpPeer {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let (path, result) = self
            .0
            .lock()
            .expect("HTTP script lock")
            .pop_front()
            .expect("unexpected gateway request");
        assert_eq!(request.url(), format!("http://gateway.invalid{path}"));
        Box::pin(async { result })
    }
}

#[tokio::test(start_paused = true)]
async fn bound_preparation_waits_only_for_marked_read_only_busy() -> TestResult {
    use crate::transport::SensitiveBytes;

    let slot = CustodySlot::new("fixture")?;
    let instance = protocol::UuidText::new("00000000-0000-0000-0000-000000000001")?;
    let reply = |status, headers, bytes| {
        Ok(HttpResponse::new(
            status,
            headers,
            Box::pin(futures_util::stream::iter([Ok(bytes)])),
        ))
    };
    let busy_bytes = protocol::call::encode(&protocol::refusal::RefusalBody {
        gateway_error: GatewayRefusal::Busy {
            retry_after_ms: 250,
        },
    })?;
    let busy = || {
        reply(
            503,
            vec![(protocol::ERROR_HEADER.to_owned(), b"busy".to_vec())],
            busy_bytes.clone(),
        )
    };
    let peer = Arc::new(HttpPeer(Mutex::new(VecDeque::from([
        (protocol::VERSIONS_PATH, busy()),
        (
            protocol::VERSIONS_PATH,
            reply(
                200,
                vec![],
                protocol::call::encode(&protocol::VersionsReply {
                    versions: vec![protocol::PROTOCOL_VERSION],
                    instance: instance.clone(),
                })?,
            ),
        ),
        ("/v3/refresh", busy()),
        ("/v3/refresh", busy()),
        ("/v3/facts", busy()),
        (
            "/v3/facts",
            reply(
                200,
                vec![],
                protocol::call::encode(&protocol::facts::FactsReply {
                    facts: vec![wire_facts(
                        &AccountFacts::signed_out(slot.clone()),
                        &instance,
                        0,
                    )?],
                })?,
            ),
        ),
        (
            "/v3/facts",
            Err(HttpTransportError::new(
                HttpTransportErrorKind::Exchange,
                "opaque binding failure",
            )),
        ),
    ]))));
    let custodian = GatewayCustodian::new(
        Arc::new(RelayClient::with_http_transport(
            peer.clone(),
            SensitiveBytes::new(b"fixture-key".to_vec()),
        )?),
        |_| None,
    );
    let expected = ExpectedFence {
        account_binding: IdentityDigest::from_bytes([1; 32]),
        generation: CredentialGeneration::new(1)?,
    };
    let check = |custodian: GatewayCustodian, slot: CustodySlot, refresh: Option<ExpectedFence>| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let operation = Box::pin(async move {
            let result = match refresh {
                Some(expected) => {
                    custodian
                        .refresh(&slot, RefreshRequest::IfDue { expected })
                        .await
                }
                None => custodian.facts(&slot).await,
            };
            let _ = tx.send(result);
            Err(RuntimeModelAuthorityError::Unavailable)
        });
        (
            authority_acquisition::Check::new(operation, Duration::from_secs(1)),
            rx,
        )
    };
    let (mut refresh, result) = check(custodian.clone(), slot.clone(), Some(expected));
    let authority_acquisition::Step::Continue(backoff) = refresh.step().await else {
        return Err("marked Busy discovery did not wait".into());
    };
    tokio::time::sleep(backoff.delay).await;
    assert!(matches!(
        refresh.step().await,
        authority_acquisition::Step::Break((_, true))
    ));
    assert!(matches!(result.await?, Err(CustodyError::Busy { .. })));

    let (mut refresh, result) = check(custodian.clone(), slot.clone(), Some(expected));
    assert!(matches!(
        refresh.step().await,
        authority_acquisition::Step::Break((_, false))
    ));
    assert!(matches!(result.await?, Err(CustodyError::Busy { .. })));

    let (mut facts, result) = check(custodian.clone(), slot.clone(), None);
    let authority_acquisition::Step::Continue(backoff) = facts.step().await else {
        return Err("marked Busy facts did not wait".into());
    };
    assert_eq!(backoff.delay, Duration::from_millis(250));
    tokio::time::sleep(backoff.delay).await;
    assert!(matches!(
        facts.step().await,
        authority_acquisition::Step::Break((_, true))
    ));
    assert_eq!(result.await??.status, CustodyStatus::SignedOut);

    let (mut opaque, result) = check(custodian, slot, None);
    assert!(matches!(
        opaque.step().await,
        authority_acquisition::Step::Break((_, false))
    ));
    assert!(matches!(result.await?, Err(CustodyError::Unavailable)));
    assert!(peer.0.lock().expect("HTTP script lock").is_empty());
    Ok(())
}

/// A gateway over HTTP that answers `facts` and `refresh` with its current
/// facts, or once with a scripted refusal, and counts both.
struct FactsGateway {
    facts: Mutex<AccountFacts>,
    refuse: Mutex<Option<GatewayRefusal>>,
    facts_calls: AtomicUsize,
    refresh_calls: AtomicUsize,
}

impl FactsGateway {
    fn new(facts: AccountFacts) -> Arc<Self> {
        Arc::new(Self {
            facts: Mutex::new(facts),
            refuse: Mutex::new(None),
            facts_calls: AtomicUsize::new(0),
            refresh_calls: AtomicUsize::new(0),
        })
    }

    fn custodian(self: &Arc<Self>) -> TestResult<GatewayCustodian> {
        use crate::transport::SensitiveBytes;
        Ok(GatewayCustodian::new(
            Arc::new(RelayClient::with_http_transport(
                self.clone(),
                SensitiveBytes::new(b"fixture-key".to_vec()),
            )?),
            |_| None,
        ))
    }

    fn set(&self, change: impl FnOnce(&mut AccountFacts)) {
        change(&mut self.facts.lock().expect("facts lock"));
    }

    fn calls(&self) -> (usize, usize) {
        (
            self.facts_calls.load(Ordering::Relaxed),
            self.refresh_calls.load(Ordering::Relaxed),
        )
    }
}

impl HttpTransport for FactsGateway {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let instance = protocol::UuidText::new("00000000-0000-0000-0000-000000000001")
            .expect("fixture instance");
        let url = request.url().to_owned();
        let wire = |facts: &AccountFacts| wire_facts(facts, &instance, 0).expect("wire facts");
        let current = wire(&self.facts.lock().expect("facts lock"));
        let (status, headers, body) = if url.ends_with(protocol::VERSIONS_PATH) {
            let reply = protocol::VersionsReply {
                versions: vec![protocol::PROTOCOL_VERSION],
                instance: instance.clone(),
            };
            (
                200,
                vec![],
                protocol::call::encode(&reply).expect("versions"),
            )
        } else {
            if url.ends_with("/facts") {
                self.facts_calls.fetch_add(1, Ordering::Relaxed);
            } else {
                assert!(url.ends_with("/refresh"), "unexpected call {url}");
                self.refresh_calls.fetch_add(1, Ordering::Relaxed);
            }
            match self.refuse.lock().expect("refusal lock").take() {
                Some(refusal) => (
                    409,
                    vec![(
                        protocol::ERROR_HEADER.to_owned(),
                        refusal.code().as_bytes().to_vec(),
                    )],
                    protocol::call::encode(&protocol::refusal::RefusalBody {
                        gateway_error: refusal,
                    })
                    .expect("refusal"),
                ),
                None if url.ends_with("/facts") => (
                    200,
                    vec![],
                    protocol::call::encode(&protocol::facts::FactsReply {
                        facts: vec![current],
                    })
                    .expect("facts"),
                ),
                None => (
                    200,
                    vec![],
                    protocol::call::encode(&protocol::facts::RefreshReply { facts: current })
                        .expect("refresh"),
                ),
            }
        };
        Box::pin(async move {
            Ok(HttpResponse::new(
                status,
                headers,
                Box::pin(futures_util::stream::iter([Ok(body)])),
            ))
        })
    }
}

fn unix_ms_in(from_now: Duration) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after the epoch");
    u64::try_from((now + from_now).as_millis()).expect("milliseconds fit")
}

fn ready(slot: &CustodySlot, generation: u64) -> TestResult<AccountFacts> {
    Ok(AccountFacts {
        status: CustodyStatus::Ready,
        generation: Some(CredentialGeneration::new(generation)?),
        access_expires_at_unix_ms: Some(unix_ms_in(Duration::from_secs(60 * 60))),
        selection_epoch_digest: Some(IdentityDigest::from_bytes([3; 32])),
        account_binding: Some(IdentityDigest::from_bytes([1; 32])),
        credential_authority: Some(IdentityDigest::from_bytes([2; 32])),
        profile: Some(ProfileFacts {
            id: "fixture-profile".to_owned(),
            contract_revision: "fixture-notice".to_owned(),
            consent: Consent::Current,
            review_expires_at_unix_ms: None,
        }),
        ..AccountFacts::signed_out(slot.clone())
    })
}

#[tokio::test(start_paused = true)]
async fn ready_facts_answer_every_clone_until_the_ttl() -> TestResult {
    let slot = CustodySlot::new("codex")?;
    let gateway = FactsGateway::new(ready(&slot, 1)?);
    let custodian = gateway.custodian()?;
    let clone = custodian.clone();
    assert_eq!(
        custodian.facts(&slot).await?.generation,
        Some(CredentialGeneration::new(1)?)
    );
    assert_eq!(clone.facts(&slot).await?.status, CustodyStatus::Ready);
    tokio::time::sleep(Duration::from_secs(9)).await;
    custodian.facts(&slot).await?;
    assert_eq!(gateway.calls(), (1, 0));
    // Past the TTL the gateway answers again, and the new answer is kept.
    tokio::time::sleep(Duration::from_secs(2)).await;
    gateway.set(|facts| facts.generation = CredentialGeneration::new(2).ok());
    assert_eq!(
        clone.facts(&slot).await?.generation,
        Some(CredentialGeneration::new(2)?)
    );
    custodian.facts(&slot).await?;
    assert_eq!(gateway.calls(), (2, 0));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn facts_not_ready_or_near_expiry_are_never_kept() -> TestResult {
    let slot = CustodySlot::new("claude")?;
    let changes: [fn(&mut AccountFacts); 4] = [
        |facts| facts.status = CustodyStatus::Refreshing,
        |facts| facts.status = CustodyStatus::RefreshRequired,
        // Inside every provider's refresh lead plus the TTL.
        |facts| facts.access_expires_at_unix_ms = Some(unix_ms_in(Duration::from_secs(4 * 60))),
        |facts| {
            if let Some(profile) = &mut facts.profile {
                profile.consent = Consent::Required;
            }
        },
    ];
    for change in changes {
        let mut facts = ready(&slot, 1)?;
        change(&mut facts);
        let gateway = FactsGateway::new(facts);
        let custodian = gateway.custodian()?;
        custodian.facts(&slot).await?;
        custodian.facts(&slot).await?;
        assert_eq!(gateway.calls(), (2, 0));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn refresh_replaces_kept_facts_and_refusals_drop_them() -> TestResult {
    let slot = CustodySlot::new("codex")?;
    let gateway = FactsGateway::new(ready(&slot, 1)?);
    let custodian = gateway.custodian()?;
    let first = custodian.facts(&slot).await?;
    let expected = first.expected_fence().ok_or("fixture fence")?;

    // The refresh answer replaces the entry: the next read is gen 2, unasked.
    gateway.set(|facts| facts.generation = CredentialGeneration::new(2).ok());
    custodian
        .refresh(&slot, RefreshRequest::IfDue { expected })
        .await?;
    assert_eq!(
        custodian.facts(&slot).await?.generation,
        Some(CredentialGeneration::new(2)?)
    );
    assert_eq!(gateway.calls(), (1, 1));

    // A refresh the gateway refuses with fence_moved drops the entry.
    let moved = wire_facts(
        &ready(&slot, 3)?,
        &protocol::UuidText::new("00000000-0000-0000-0000-000000000001")?,
        0,
    )?;
    *gateway.refuse.lock().expect("refusal lock") = Some(GatewayRefusal::FenceMoved {
        facts: Box::new(moved),
    });
    gateway.set(|facts| facts.generation = CredentialGeneration::new(3).ok());
    let refused = custodian
        .refresh(&slot, RefreshRequest::IfDue { expected })
        .await;
    assert!(matches!(refused, Err(CustodyError::FenceMoved { .. })));
    assert_eq!(
        custodian.facts(&slot).await?.generation,
        Some(CredentialGeneration::new(3)?)
    );
    assert_eq!(gateway.calls(), (2, 2));

    // A refused facts read drops it too, and nothing refused is kept.
    tokio::time::sleep(Duration::from_secs(11)).await;
    *gateway.refuse.lock().expect("refusal lock") = Some(GatewayRefusal::AccountChanged {});
    assert!(matches!(
        custodian.facts(&slot).await,
        Err(CustodyError::AccountChanged)
    ));
    custodian.facts(&slot).await?;
    custodian.facts(&slot).await?;
    assert_eq!(gateway.calls(), (4, 2));
    Ok(())
}

#[test]
fn operator_refreshed_matches_admin_response_wire_shape()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let slot = CustodySlot::new("claude")?;
    let instance = protocol::UuidText::new("00000000-0000-0000-0000-000000000001")?;
    let expected = wire_facts(&ready(&slot, 2)?, &instance, 1_700_000_000_000)?;
    let wire = protocol::call::encode(&protocol::admin::AdminResponse::Refreshed {
        facts: Box::new(expected.clone()),
    })?;
    let decoded: OperatorRefreshed = protocol::call::decode(&wire)?;
    assert_eq!(decoded.facts, expected);

    let refused = protocol::call::encode(&protocol::admin::AdminResponse::Refused {
        refusal: protocol::admin::AdminRefusal::AccountBusy {},
    })?;
    assert!(protocol::call::decode::<OperatorRefreshed>(&refused).is_err());

    let mut extra: serde_json::Value = serde_json::from_slice(&wire)?;
    extra
        .as_object_mut()
        .expect("refreshed response is an object")
        .insert("extra".to_owned(), serde_json::Value::Bool(true));
    let extra = serde_json::to_vec(&extra)?;
    assert!(protocol::call::decode::<OperatorRefreshed>(&extra).is_err());
    Ok(())
}
