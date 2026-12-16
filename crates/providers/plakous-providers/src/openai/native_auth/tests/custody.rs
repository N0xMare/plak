//! Local custody of the stored Codex login: facts equal to the route
//! binding, fields under the Ready lease, and the single writer's refresh.

use crate::auth::custody::local;
use crate::auth::custody::{CustodySlot, CustodyStatus, IdentityDigest};

use super::*;

fn slot() -> TestResult<CustodySlot> {
    Ok(CustodySlot::new("codex")?)
}

mod conformance {
    use super::*;
    use crate::native_auth_fixture::custody as suite;

    #[tokio::test]
    async fn exact_lease_and_moved_fence() -> TestResult {
        let account = "custody-conformance-fields-account";
        let subject = "custody-conformance-fields-subject";
        let (fixture, _peers, server) =
            renew_fixture(account, subject, now_unix_secs() + 3_600, 0, Vec::new()).await?;
        let slot = slot()?;
        suite::fields_hold_exact_fence(
            fixture.manager.as_ref(),
            &slot,
            &[
                ("authorization", b"Bearer opaque-seeded-access"),
                ("chatgpt-account-id", account.as_bytes()),
            ],
        )
        .await?;
        suite::fields_name_the_moved_fence(fixture.manager.as_ref(), &slot, &fixture.slot).await?;
        let (requests, unexpected) = server.await??;
        assert_eq!(request_kinds(&requests), ["catalog"]);
        assert!(!unexpected);
        Ok(())
    }

    #[tokio::test]
    async fn custody_refusal_and_settlement() -> TestResult {
        let (_fixture, mut peers, _server) = renew_fixture(
            "custody-refusal-account",
            "custody-refusal-subject",
            now_unix_secs() + 3_600,
            1,
            Vec::new(),
        )
        .await?;
        let mut manager = peers.pop().ok_or("no peer")?;
        let slot = slot()?;
        let active = manager.as_ref();
        suite::moving_snapshots_are_busy(active, &slot, active.store()?).await?;
        suite::rejection_names_current_selection(active, &slot).await?;
        suite::rejection_waits_for_peer_refresh(active, &slot, active.store()?).await?;
        Arc::get_mut(&mut manager)
            .ok_or("shared manager")?
            .acceptance
            .accepted_at = u64::MAX;
        suite::inactive_profile_refuses_fields(manager.as_ref(), &slot).await
    }

    #[tokio::test]
    async fn rejection_refresh_returns_busy_while_an_exchange_holds_the_ready_lease() -> TestResult
    {
        let account = "custody-conformance-busy";
        let (fixture, _peers, _server) =
            renew_fixture(account, account, now_unix_secs() + 3_600, 0, Vec::new()).await?;
        suite::rejected_while_leased_is_busy(fixture.manager.as_ref(), &slot()?).await
    }

    #[tokio::test]
    async fn concurrent_rejections_of_one_generation_claim_exactly_one_grant() -> TestResult {
        let account = "custody-conformance-single-writer-account";
        let subject = "custody-conformance-single-writer-subject";
        let (fixture, peers, server) = renew_fixture(
            account,
            subject,
            now_unix_secs() + 3_600,
            1,
            refresh_exchange(subject)?,
        )
        .await?;
        suite::concurrent_rejections_adopt_one_replacement(
            fixture.manager.as_ref(),
            peers.first().ok_or("no peer")?,
            &slot()?,
        )
        .await?;
        let (requests, unexpected) = tokio::time::timeout(Duration::from_secs(15), server)
            .await
            .map_err(|_| "custody refresh server stalled after all four refreshes returned")???;
        assert_eq!(request_kinds(&requests), ["catalog", "refresh", "userinfo"]);
        assert!(!unexpected, "a second grant reached the token endpoint");
        Ok(())
    }
}

#[tokio::test]
async fn custody_facts_carry_the_exact_route_binding() -> TestResult {
    let account = "custody-facts-account";
    let subject = "custody-facts-subject";
    let (fixture, _peers, server) =
        renew_fixture(account, subject, now_unix_secs() + 3_600, 0, Vec::new()).await?;
    let facts = local::facts(fixture.manager.as_ref(), &slot()?).await?;
    assert_eq!(facts.status, CustodyStatus::Ready);
    assert_eq!(
        facts.account_binding.map(|digest| *digest.as_bytes()),
        Some(*fixture.evidence.account_fingerprint().bytes())
    );
    assert_eq!(
        facts.credential_authority.map(|digest| *digest.as_bytes()),
        Some(*fixture.evidence.credential_authority_binding().bytes())
    );
    assert_eq!(
        facts
            .selection_epoch_digest
            .map(|digest| *digest.as_bytes()),
        Some(*fixture.evidence.credential_selection_epoch().bytes())
    );
    assert_eq!(
        facts.generation.map(CredentialGeneration::get),
        Some(fixture.evidence.selected_credential_generation())
    );
    assert_eq!(
        facts.access_expires_at_unix_ms,
        Some((now_unix_secs() + 3_600) * 1000)
    );
    let (requests, unexpected) = server.await??;
    assert_eq!(request_kinds(&requests), ["catalog"]);
    assert!(!unexpected, "reading custody facts reached the wire");
    Ok(())
}

#[cfg(all(feature = "auth-gateway", feature = "gateway-server"))]
mod relayed {
    //! The race end to end: a relay prepared against a generation a refresh
    //! replaces between the custodian's two reads is prepared again exactly
    //! once and dials upstream exactly once.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::auth::custody::gateway::gateway_refusal;
    use crate::auth::custody::{CredentialField, ExpectedFence, IdentityDigest};
    use crate::gateway::protocol::envelope::RelayEnvelope;
    use crate::gateway::protocol::refusal::GatewayRefusal;
    use crate::gateway::protocol::{Endpoint, UuidText};
    use crate::transport::relay::{GatewayEndpoint, InMemoryGateway, RelayClient};
    use crate::transport::relay_server::{
        GatewayService, Injection, Peer, RelayServer, ServiceFuture,
    };
    use crate::transport::{
        Bytes, ExchangeControl, HeaderMap, HeaderName, Limits, Method, Origin, Request,
        SensitiveBytes, sensitive_header_value,
    };

    /// A gateway serving one Codex login through its local custodian.
    struct Gateway {
        manager: Arc<CodexSubscriptionCredentialManager>,
        instance: UuidText,
        injections: AtomicUsize,
    }

    impl GatewayService for Gateway {
        type Principal = ();

        fn relay_caller(
            &self,
            (): &(),
            _: &crate::gateway::protocol::GatewayAccount,
        ) -> Result<String, GatewayRefusal> {
            Ok(String::new())
        }

        fn authenticate(&self, peer: &Peer, _key: Option<&[u8]>) -> Result<(), GatewayRefusal> {
            match peer {
                Peer::InProcess => Ok(()),
                _ => Err(GatewayRefusal::Unauthenticated {}),
            }
        }

        fn inject<'a>(
            &'a self,
            (): &'a (),
            _version: u16,
            envelope: &'a RelayEnvelope,
        ) -> ServiceFuture<'a, Injection> {
            Box::pin(async move {
                self.injections.fetch_add(1, Ordering::SeqCst);
                let slot = CustodySlot::new(envelope.account.as_str())
                    .map_err(|_| GatewayRefusal::AccountUnknown {})?;
                let expected = ExpectedFence {
                    account_binding: IdentityDigest::from_hex(
                        envelope.expected.account_binding.as_str(),
                    )
                    .ok_or(GatewayRefusal::EnvelopeInvalid {})?,
                    generation: CredentialGeneration::new(envelope.expected.generation)
                        .map_err(|_| GatewayRefusal::EnvelopeInvalid {})?,
                };
                let mut fields = local::fields(self.manager.as_ref(), &slot, &expected)
                    .await
                    .map_err(|error| gateway_refusal(&error, &self.instance))?;
                let values = envelope
                    .custodied_names()
                    .map(|name| {
                        fields
                            .take(name)
                            .map(|field| SensitiveBytes::new(field.into_header_bytes()))
                            .ok_or(GatewayRefusal::CustodiedHeadersMismatch {})
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let injection = Injection::new(values);
                Ok(match fields.take_hold() {
                    Some(hold) => injection.holding(hold.into_inner()),
                    None => injection,
                })
            })
        }

        fn call<'a>(
            &'a self,
            (): &'a (),
            _version: u16,
            _endpoint: Endpoint,
            _body: &'a [u8],
        ) -> ServiceFuture<'a, Vec<u8>> {
            Box::pin(async { Err(GatewayRefusal::ScopeDenied {}) })
        }
    }

    /// A loopback upstream answering `200`, counting its connections.
    async fn upstream() -> TestResult<(Origin, Arc<AtomicUsize>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                        .await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Ok((
            Origin::loopback_http(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port)?,
            accepted,
        ))
    }

    #[tokio::test]
    async fn a_refresh_between_the_reads_is_prepared_again_once_and_dialed_once() -> TestResult {
        let account = "custody-relay-race-account";
        let (fixture, _peers, _server) = renew_fixture(
            account,
            "custody-relay-race-subject",
            now_unix_secs() + 3_600,
            0,
            Vec::new(),
        )
        .await?;
        let slot = slot()?;
        let expected = local::facts(fixture.manager.as_ref(), &slot)
            .await?
            .expected_fence()
            .ok_or("no fence")?;
        let (dial, accepted) = upstream().await?;
        let instance = crate::transport::relay_server::new_instance().ok_or("instance")?;
        let gateway = Arc::new(Gateway {
            manager: Arc::clone(&fixture.manager),
            instance: instance.clone(),
            injections: AtomicUsize::new(0),
        });
        let server = RelayServer::new(
            Arc::clone(&gateway),
            Client::new_http1(Limits::default())?,
            instance,
        )
        .with_dial_override("https://chatgpt.com", dial);
        let relay = RelayClient::new(
            GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
                let server = server.clone();
                tokio::spawn(async move {
                    let _ = server.serve(io, Peer::InProcess).await;
                });
            })),
            None,
        )?;
        let client = Client::new_http1(Limits::default())?.with_relay(Arc::new(relay));
        let mut headers = HeaderMap::new();
        for name in ["authorization", "chatgpt-account-id"] {
            headers.insert(
                HeaderName::from_static(name),
                sensitive_header_value(
                    CredentialField::custodied(&slot, &expected).into_header_bytes(),
                )?,
            );
        }
        use crate::native_auth_fixture::custody::{
            LeaseRead, advance_ready_unchanged, install_before_lease,
        };
        install_before_lease(
            &fixture.slot,
            LeaseRead::Fields,
            Box::new(advance_ready_unchanged),
        );
        let response = client
            .execute(
                Request::new(
                    Origin::parse("https://chatgpt.com/")?,
                    Method::POST,
                    "/backend-api/codex/responses",
                    headers,
                    Bytes::from_static(b"{}"),
                    &Limits::default(),
                )?,
                ExchangeControl::new(Instant::now() + Duration::from_secs(10)),
            )
            .await?;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            gateway.injections.load(Ordering::SeqCst),
            2,
            "exactly one re-preparation"
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "exactly one upstream dial"
        );
        Ok(())
    }
}

/// A custodied login asks its custodian for `IfDue` only when its facts are
/// due: Ready outside the refresh skew sends nothing, inside it or while a
/// claimed refresh is in flight sends `IfDue`, and a 401 on the current
/// generation sends `AfterRejection`.
#[tokio::test]
async fn a_custodied_login_refreshes_only_when_due_or_rejected() -> TestResult {
    use crate::auth::custody::RefreshRequest;
    use crate::native_auth_fixture::custody::ScriptedCustodian;
    let slot = slot()?;
    let custodian = ScriptedCustodian::ready(
        &slot,
        Duration::from_secs(60 * 60),
        &[],
        &["authorization", "chatgpt-account-id"],
    )
    .map_err(|error| error.to_string())?;
    let manager = CodexSubscriptionCredentialManager::custodied(
        custodian.clone(),
        slot,
        Client::new_http1(Limits::default())?,
        acceptance()?,
    )
    .await?;

    manager.refresh_if_needed().await?;
    assert_eq!(custodian.take_refreshes(), []);

    // Inside the five-minute skew.
    let due = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?
        + Duration::from_secs(4 * 60);
    custodian.set(|facts| facts.access_expires_at_unix_ms = u64::try_from(due.as_millis()).ok());
    manager.refresh_if_needed().await?;
    assert!(matches!(
        custodian.take_refreshes()[..],
        [RefreshRequest::IfDue { .. }]
    ));

    // A claimed refresh in flight: one `IfDue` waits on it, and the settled
    // Ready facts need no other.
    custodian.set(|facts| facts.status = CustodyStatus::Refreshing);
    manager.refresh_if_needed().await?;
    assert!(matches!(
        custodian.take_refreshes()[..],
        [RefreshRequest::IfDue { .. }]
    ));

    // A 401 refreshes even a token far from expiry.
    let login = manager.custodied.as_ref().ok_or("custodied login")?;
    let rejected = login.last_fence()?;
    let selection =
        crate::auth::custody::login::binding_digest(IdentityDigest::from_bytes([3; 32]), 2)
            .ok_or("selection digest")?;
    manager
        .refresh_rejected_selection(&rejected, selection)
        .await?;
    assert!(matches!(
        custodian.take_refreshes()[..],
        [RefreshRequest::AfterRejection { .. }]
    ));
    Ok(())
}
