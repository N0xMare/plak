//! Local custody of the stored Codex login: facts equal to the route
//! binding, fields under the Ready lease, and the single writer's refresh.

use crate::auth::custody::local;
use crate::auth::custody::{CustodySlot, CustodyStatus, IdentityDigest};

use super::*;

fn slot() -> TestResult<CustodySlot> {
    Ok(CustodySlot::new("codex")?)
}

#[tokio::test]
async fn custody_matches_the_resolved_account_and_rejects_foreign_fields() -> TestResult {
    use crate::native_auth_fixture::custody as suite;
    let model = "gpt-5.6-luna";
    let (temp, resolver, _) =
        resolver_for_catalog_values("custody-account", vec![catalog_model_value(model)]).await?;
    let (_, evidence) = resolver.resolve_with_evidence(model)?;
    let rendered = format!("{evidence:?} {}", serde_json::to_string(&evidence)?);
    for forbidden in [
        "custody-account",
        "fixture-access",
        "fixture-refresh",
        "fixture-id",
        temp.path().to_string_lossy().as_ref(),
    ] {
        assert!(!rendered.contains(forbidden));
    }
    let manager = resolver.manager.as_ref();
    let slot = slot()?;
    let facts = local::facts(manager, &slot).await?;
    assert_eq!(
        facts.account_binding.unwrap().as_bytes(),
        evidence.account_fingerprint().bytes()
    );
    assert_eq!(
        facts.credential_authority.unwrap().as_bytes(),
        evidence.credential_authority_binding().bytes()
    );
    assert_eq!(
        facts.selection_epoch_digest.unwrap().as_bytes(),
        evidence.credential_selection_epoch().bytes()
    );
    assert_eq!(
        facts.generation.unwrap().get(),
        evidence.selected_credential_generation()
    );
    suite::fields_hold_exact_fence(
        manager,
        &slot,
        &[
            ("authorization", b"Bearer fixture-access"),
            ("chatgpt-account-id", b"custody-account"),
        ],
    )
    .await?;
    suite::rejection_names_current_selection(manager, &slot).await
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
        let (_temp, manager, _peer) = seeded("custody-relay-race-account", 3600).await?;
        let slot = slot()?;
        let expected = local::facts(manager.as_ref(), &slot)
            .await?
            .expected_fence()
            .ok_or("no fence")?;
        let (dial, accepted) = upstream().await?;
        let instance = crate::transport::relay_server::new_instance().ok_or("instance")?;
        let gateway = Arc::new(Gateway {
            manager: Arc::clone(&manager),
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
            manager.store()?.path(),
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
