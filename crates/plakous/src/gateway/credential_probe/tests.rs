use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use plakous_providers::auth::CredentialGeneration;
use plakous_providers::auth::custody::{
    AccountFacts, CredentialField, CredentialFields, CustodyFuture, ExpectedFence, KeyFacts,
    UpstreamPin, pinned,
};
use plakous_providers::transport::FaultPlan;

use super::*;
use crate::gateway::pins::{anthropic, openai, openrouter, xai};
use crate::gateway::server::{InProcessGateway, LocalCustody, new_instance};
use crate::gateway::test_upstream::{Upstream, upstream_with};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type ProbeCase = (
    &'static str,
    &'static [UpstreamPin],
    &'static [&'static str],
    &'static str,
);

const CASES: &[ProbeCase] = &[
    (
        "openai",
        openai::OPENAI_API_UPSTREAM_PINS,
        openai::OPENAI_API_CREDENTIAL_HEADERS,
        r#"{"data":[]}"#,
    ),
    (
        "anthropic",
        anthropic::ANTHROPIC_API_UPSTREAM_PINS,
        anthropic::ANTHROPIC_API_CREDENTIAL_HEADERS,
        r#"{"data":[]}"#,
    ),
    (
        "xai-api",
        xai::XAI_API_UPSTREAM_PINS,
        xai::XAI_API_CREDENTIAL_HEADERS,
        r#"{"data":[]}"#,
    ),
    (
        "openrouter",
        openrouter::OPENROUTER_UPSTREAM_PINS,
        openrouter::OPENROUTER_CREDENTIAL_HEADERS,
        r#"{"data":{"limit_remaining":1}}"#,
    ),
    (
        "codex",
        openai::CODEX_UPSTREAM_PINS,
        openai::CODEX_CREDENTIAL_HEADERS,
        r#"{"models":[]}"#,
    ),
    (
        "claude",
        anthropic::CLAUDE_UPSTREAM_PINS,
        anthropic::CLAUDE_CREDENTIAL_HEADERS,
        r#"{"five_hour":null}"#,
    ),
    (
        "grok",
        xai::SUPERGROK_UPSTREAM_PINS,
        xai::SUPERGROK_CREDENTIAL_HEADERS,
        r#"{"config":{}}"#,
    ),
];

fn headers(kind: &str) -> Option<&'static [&'static str]> {
    CASES
        .iter()
        .find(|(account, ..)| *account == kind)
        .map(|(_, _, headers, _)| *headers)
}

#[test]
fn every_probe_has_an_exact_non_inference_pin() {
    for (kind, pins, headers, _) in CASES {
        let target = ProbeRead::for_kind(kind).unwrap();
        let pin = pinned(
            pins,
            "GET",
            target.origin.trim_end_matches('/'),
            &target.path,
        )
        .unwrap_or_else(|| panic!("{kind} probe does not match a pin"));
        assert_eq!(pin.credential_headers, *headers, "{kind}");
        assert!(!pin.pool_inference, "{kind}");
    }
}

struct Store {
    initial: CustodyStatus,
    generation: AtomicU64,
    reads: AtomicU64,
    refreshes: AtomicU64,
    injections: AtomicU64,
    refresh_due: bool,
    fence_moves: u64,
    environment: bool,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            initial: CustodyStatus::Ready,
            generation: AtomicU64::new(1),
            reads: AtomicU64::new(0),
            refreshes: AtomicU64::new(0),
            injections: AtomicU64::new(0),
            refresh_due: false,
            fence_moves: 0,
            environment: false,
        }
    }
}

impl Store {
    fn current(&self, slot: &CustodySlot) -> AccountFacts {
        let status = if self.initial == CustodyStatus::Refreshing && self.reads.load(Relaxed) > 1 {
            CustodyStatus::Ready
        } else {
            self.initial
        };
        AccountFacts {
            status,
            account_binding: Some(IdentityDigest::derive(
                b"fixture-account",
                &[slot.as_str().as_bytes()],
            )),
            credential_authority: Some(IdentityDigest::derive(
                b"fixture-authority",
                &[slot.as_str().as_bytes()],
            )),
            generation: Some(CredentialGeneration::new(self.generation.load(Relaxed)).unwrap()),
            key: self.environment.then(|| KeyFacts {
                source: KeySource::Environment,
                fingerprint: None,
                env_var: Some("OPENROUTER_API_KEY".to_owned()),
            }),
            ..AccountFacts::signed_out(slot.clone())
        }
    }
}

impl CredentialCustodian for Store {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            self.reads.fetch_add(1, Relaxed);
            Ok(self.current(slot))
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let RefreshRequest::IfDue { expected } = request else {
                panic!("the probe must not force a refresh");
            };
            self.current(slot).check_fence(&expected)?;
            self.refreshes.fetch_add(1, Relaxed);
            if self.refresh_due {
                self.generation.fetch_add(1, Relaxed);
            }
            Ok(self.current(slot))
        })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            if self.injections.fetch_add(1, Relaxed) < self.fence_moves {
                self.generation.fetch_add(1, Relaxed);
            }
            let facts = self.current(slot);
            facts.check_fence(expected)?;
            let mut fields = CredentialFields::new();
            for name in headers(slot.kind()).unwrap() {
                let value = if *name == "authorization" {
                    format!("Bearer synthetic-{}", expected.generation.get())
                } else {
                    "synthetic-control".to_owned()
                };
                fields.push(name, CredentialField::exact(value.into_bytes()));
            }
            Ok(fields)
        })
    }
}

fn gateway(
    kind: &str,
    store: Arc<Store>,
    upstream: &Upstream,
    faults: Option<&str>,
) -> TestResult<GatewayCustody> {
    let (_, pins, _, _) = CASES.iter().find(|(account, ..)| *account == kind).unwrap();
    let custody =
        LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(kind, store, pins);
    let target = ProbeRead::for_kind(kind).unwrap();
    let client = Client::new_http1(Limits::default())?.with_test_dial_override(
        Origin::parse(target.origin)?,
        upstream.origin.clone(),
        upstream
            .client
            .clone()
            .with_faults(faults.map(FaultPlan::parse).transpose()?),
    );
    Ok(GatewayCustody::connect(
        InProcessGateway::endpoint(custody, client),
        None,
        headers,
    )?)
}

async fn reply(status: &'static str, body: &'static str) -> TestResult<Upstream> {
    upstream_with(Arc::new(move |_| {
        (status, "application/json", body.as_bytes().to_vec())
    }))
    .await
}

#[tokio::test]
async fn every_compiled_account_sends_its_reviewed_headers_and_only_one_get() -> TestResult {
    for (kind, _, credential_headers, expected_body) in CASES {
        let store = Arc::new(Store::default());
        let upstream = reply("200 OK", expected_body).await?;
        let probe = gateway(kind, store.clone(), &upstream, None)?;
        assert_eq!(probe.probe_credential(kind).await, Ok(()), "{kind}");
        let requests = upstream.take();
        let [request] = requests.as_slice() else {
            panic!("expected one GET for {kind}")
        };
        let wire = std::str::from_utf8(request)?;
        let target = ProbeRead::for_kind(kind).unwrap();
        assert!(
            wire.starts_with(&format!("GET {} HTTP/1.1\r\n", target.path)),
            "{kind}"
        );
        assert!(wire.ends_with("\r\n\r\n"), "{kind}");
        for header in *credential_headers {
            assert!(wire.contains(&format!("\r\n{header}: ")), "{kind}");
        }
        let expected_headers: &[&str] = match *kind {
            "codex" => &["originator", "user-agent"],
            "grok" => &[
                "x-xai-token-auth",
                "x-grok-client-version",
                "x-grok-client-mode",
            ],
            "claude" => &["anthropic-beta", "user-agent"],
            "anthropic" => &["anthropic-version"],
            _ => &["accept"],
        };
        for header in expected_headers {
            assert!(wire.contains(&format!("\r\n{header}: ")), "{kind}");
        }
        let oauth = matches!(*kind, "claude" | "codex" | "grok");
        assert_eq!(store.refreshes.load(Relaxed), u64::from(oauth), "{kind}");
        if !oauth {
            let refused = reply("401 Unauthorized", "{}").await?;
            let probe = gateway(kind, store.clone(), &refused, None)?;
            assert_eq!(
                probe.probe_credential(kind).await,
                Err(Failure::Unauthorized { environment: false }),
                "{kind}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn openrouter_key_info_distinguishes_provisioning_exhaustion_and_failures() -> TestResult {
    for (status, body, outcome) in [
        (
            "200 OK",
            r#"{"data":{"is_provisioning_key":true}}"#,
            Failure::ProvisioningKey { environment: true },
        ),
        (
            "200 OK",
            r#"{"data":{"is_management_key":true}}"#,
            Failure::ProvisioningKey { environment: true },
        ),
        (
            "200 OK",
            r#"{"data":{"limit_remaining":0}}"#,
            Failure::LimitExhausted,
        ),
        (
            "200 OK",
            r#"{"data":{"limit_remaining":-1}}"#,
            Failure::LimitExhausted,
        ),
        (
            "200 OK",
            r#"{"data":{"limit_remaining":"invalid"}}"#,
            Failure::InvalidReply,
        ),
        (
            "401 Unauthorized",
            r#"{"error":{"message":"fixture credential refusal"}}"#,
            Failure::Unauthorized { environment: true },
        ),
        ("503 Service Unavailable", "{}", Failure::Upstream(503)),
    ] {
        let upstream = upstream_with(Arc::new(move |request| {
            // Catalog access can succeed even when the key cannot do inference.
            if request.starts_with(b"GET /api/v1/key ") {
                (status, "application/json", body.as_bytes().to_vec())
            } else {
                ("200 OK", "application/json", br#"{"data":[]}"#.to_vec())
            }
        }))
        .await?;
        let store = Arc::new(Store {
            environment: true,
            ..Store::default()
        });
        assert_eq!(
            gateway("openrouter", store, &upstream, None)?
                .probe_credential("openrouter")
                .await,
            Err(outcome)
        );
    }
    Ok(())
}

#[tokio::test]
async fn claude_forbidden_usage_does_not_disprove_inference_scope() -> TestResult {
    let upstream = reply(
        "403 Forbidden",
        r#"{"type":"error","error":{"type":"permission_error"}}"#,
    )
    .await?;
    let gateway = gateway("claude", Arc::new(Store::default()), &upstream, None)?;
    assert_eq!(
        gateway.probe_credential("claude").await,
        Err(Failure::ScopeNotVerifiable)
    );
    Ok(())
}

#[tokio::test]
async fn oauth_probe_handles_not_ready_states_and_rechecks_one_concurrent_move() -> TestResult {
    let upstream = reply("200 OK", r#"{"models":[]}"#).await?;
    for (state, expected) in [
        (CustodyStatus::SignedOut, Failure::NotConfigured),
        (
            CustodyStatus::RefreshRequired,
            Failure::NotReady(CustodyStatus::RefreshRequired),
        ),
        (
            CustodyStatus::Revoked,
            Failure::NotReady(CustodyStatus::Revoked),
        ),
        (
            CustodyStatus::LoginRequired,
            Failure::NotReady(CustodyStatus::LoginRequired),
        ),
        (
            CustodyStatus::Quarantined,
            Failure::NotReady(CustodyStatus::Quarantined),
        ),
        (
            CustodyStatus::WrittenByNewerBuild,
            Failure::NotReady(CustodyStatus::WrittenByNewerBuild),
        ),
    ] {
        let store = Arc::new(Store {
            initial: state,
            ..Store::default()
        });
        assert_eq!(
            gateway("codex", store.clone(), &upstream, None)?
                .probe_credential("codex")
                .await,
            Err(expected)
        );
        assert_eq!(store.refreshes.load(Relaxed), 0);
        assert_eq!(upstream.take().len(), 0);
    }
    for (store, reads, refreshes, generation) in [
        (
            Store {
                refresh_due: true,
                ..Store::default()
            },
            1,
            1,
            2,
        ),
        (
            Store {
                fence_moves: 1,
                ..Store::default()
            },
            2,
            2,
            2,
        ),
        (
            Store {
                initial: CustodyStatus::Refreshing,
                ..Store::default()
            },
            2,
            1,
            1,
        ),
    ] {
        let store = Arc::new(store);
        assert_eq!(
            gateway("codex", store.clone(), &upstream, None)?
                .probe_credential("codex")
                .await,
            Ok(())
        );
        assert_eq!(store.reads.load(Relaxed), reads);
        assert_eq!(store.refreshes.load(Relaxed), refreshes);
        let requests = upstream.take();
        let [request] = requests.as_slice() else {
            panic!("one authorized provider GET")
        };
        assert!(
            std::str::from_utf8(request)?
                .contains(&format!("authorization: Bearer synthetic-{generation}\r\n"))
        );
    }
    let store = Arc::new(Store {
        fence_moves: 2,
        ..Store::default()
    });
    assert_eq!(
        gateway("codex", store.clone(), &upstream, None)?
            .probe_credential("codex")
            .await,
        Err(Failure::FenceMoved)
    );
    assert_eq!(store.reads.load(Relaxed), 2);
    assert_eq!(upstream.take().len(), 0);
    Ok(())
}

#[tokio::test]
async fn probe_is_bounded_and_does_not_replay_transport_failures() -> TestResult {
    let upstream = reply("200 OK", r#"{"data":[]}"#).await?;
    let store = Arc::new(Store::default());
    let unreachable = gateway("openai", store.clone(), &upstream, Some("fault=connect"))?;
    assert_eq!(
        unreachable.probe_credential("openai").await,
        Err(Failure::Transport)
    );
    assert_eq!(store.injections.load(Relaxed), 1);
    let hung = gateway(
        "openai",
        Arc::new(Store::default()),
        &upstream,
        Some("fault=hang,seconds=60"),
    )?;
    assert_eq!(
        hung.probe_with_timeout("openai", Duration::from_millis(100))
            .await,
        Err(Failure::Transport)
    );
    assert_eq!(upstream.take().len(), 0);
    Ok(())
}
