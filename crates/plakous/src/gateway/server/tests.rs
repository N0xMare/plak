use std::sync::{Arc, Mutex};

use plakous_providers::auth::api_key::{ApiKey, CredentialProviderTag};
use plakous_providers::auth::custody::gateway::GatewayCustodian;
use plakous_providers::auth::custody::{
    CredentialCustodian, CustodyError, CustodySlot, KeyHeaderForm, KeyInjection, KeySource,
    LocalKey, LocalKeyCustodian, LocalKeyStore, RefreshRequest,
};
use plakous_providers::gateway::protocol::envelope::{ExpectedFence, RelayEnvelope, RelayLimits};
use plakous_providers::gateway::protocol::header::{RequestHeader, WireHeader};
use plakous_providers::gateway::protocol::refusal::GatewayRefusal;
use plakous_providers::gateway::protocol::{GatewayAccount, HexDigest};

use super::{InProcessGateway, LocalCustody, new_instance};
use crate::gateway::RelayClient;

const KIND: &str = "openai";

#[test]
fn inference_and_gateway_body_bounds_cover_the_exact_prepared_wire() {
    let prepared_limit = plakous_model::MAX_PREPARED_WIRE_BYTES;
    let direct = plakous_providers::transport::Limits::for_streaming_inference();
    let gateway = super::http1_upstream().unwrap();
    assert_eq!(direct.max_request_body_bytes as u64, prepared_limit);
    assert_eq!(
        gateway.limits().max_request_body_bytes as u64,
        prepared_limit
    );
    assert_eq!(
        plakous_providers::transport::relay_server::DEFAULT_MAX_REQUEST_BODY_BYTES as u64,
        prepared_limit
    );
}

struct Keys(Mutex<&'static str>);

impl LocalKeyStore for Keys {
    fn key(&self, _slot: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
        Ok(Some(LocalKey {
            key: ApiKey::new(*self.0.lock().unwrap()).unwrap(),
            source: KeySource::File,
            env_var: None,
        }))
    }
}

fn injection(kind: &str) -> Option<KeyInjection> {
    (kind == KIND).then_some(KeyInjection {
        provider: CredentialProviderTag::OpenAiPlatform,
        header: "authorization",
        form: KeyHeaderForm::Bearer,
    })
}

fn custody(keys: &Arc<Keys>) -> (Arc<LocalKeyCustodian>, LocalCustody) {
    let custodian = Arc::new(LocalKeyCustodian::new(keys.clone(), injection));
    let custody = LocalCustody::new(new_instance().unwrap()).with_kind(
        KIND,
        custodian.clone(),
        crate::gateway::pins::openai::OPENAI_API_UPSTREAM_PINS,
    );
    (custodian, custody)
}

async fn fence(custodian: &LocalKeyCustodian, slot: &CustodySlot) -> ExpectedFence {
    let fence = custodian
        .facts(slot)
        .await
        .unwrap()
        .expected_fence()
        .unwrap();
    ExpectedFence {
        account_binding: HexDigest::from_bytes(fence.account_binding.as_bytes()),
        generation: fence.generation.get(),
    }
}

fn envelope(
    account: &str,
    url: &str,
    expected: ExpectedFence,
    custodied: &[&str],
) -> RelayEnvelope {
    let mut headers = vec![RequestHeader::Value(
        WireHeader::new("content-type", b"application/json".to_vec()).unwrap(),
    )];
    headers.extend(
        custodied
            .iter()
            .map(|name| RequestHeader::custodied(*name).unwrap()),
    );
    RelayEnvelope {
        operation: new_instance().unwrap(),
        attempt: 0,
        account: GatewayAccount::new(account).unwrap(),
        expected,
        method: "POST".into(),
        url: url.into(),
        headers,
        body_len: 0,
        limits: RelayLimits {
            head_timeout_ms: 1,
            body_idle_timeout_ms: 1,
            max_response_bytes: 1,
            max_chunk_bytes: 1,
        },
        deadline_unix_ms: None,
    }
}

#[tokio::test]
async fn configured_post_pin_refuses_every_out_of_scope_envelope() {
    const ACCOUNT: &str = "openai-compat";
    const URL: &str = "http://127.0.0.1:8080/v1/chat/completions";
    let custodian = Arc::new(LocalKeyCustodian::new(
        Arc::new(Keys(Mutex::new("synthetic-key-one"))),
        |kind| {
            (kind == ACCOUNT).then_some(KeyInjection {
                provider: CredentialProviderTag::OpenAiCompat,
                header: "authorization",
                form: KeyHeaderForm::Bearer,
            })
        },
    ));
    let expected = fence(&custodian, &CustodySlot::new(ACCOUNT).unwrap()).await;
    let custody = LocalCustody::new(new_instance().unwrap()).with_exact_post(
        ACCOUNT,
        custodian,
        URL.to_owned(),
        "operator-binding".to_owned(),
        &["authorization"],
    );
    let version = plakous_providers::gateway::protocol::PROTOCOL_VERSION;
    let request = || envelope(ACCOUNT, URL, expected.clone(), &["authorization"]);
    assert!(custody.inject(version, &request()).await.is_ok());
    let mut wrong_url = request();
    wrong_url.url = format!("{URL}?other=1");
    let mut wrong_method = request();
    wrong_method.method = "GET".to_owned();
    let mut delete = request();
    delete.method = "DELETE".to_owned();
    let mut named_account = request();
    named_account.account = GatewayAccount::new("openai-compat/x").unwrap();
    let mut wrong_headers = request();
    wrong_headers.headers.truncate(1);
    for (request, refusal) in [
        (wrong_url, GatewayRefusal::UpstreamNotPinned {}),
        (wrong_method, GatewayRefusal::UpstreamNotPinned {}),
        (delete, GatewayRefusal::UpstreamNotPinned {}),
        (named_account, GatewayRefusal::AccountUnknown {}),
        (wrong_headers, GatewayRefusal::CustodiedHeadersMismatch {}),
    ] {
        assert_eq!(
            custody.inject(version, &request).await.unwrap_err(),
            refusal
        );
    }
}

/// An MCP endpoint's URL also takes the DELETE that closes its session,
/// and still no other method.
#[tokio::test]
async fn a_configured_mcp_pin_takes_post_and_the_closing_delete() {
    const ACCOUNT: &str = "mcp-linear";
    const URL: &str = "https://mcp.example.test/mcp";
    let custodian = Arc::new(LocalKeyCustodian::new(
        Arc::new(Keys(Mutex::new("synthetic-key-one"))),
        |kind| {
            (kind == ACCOUNT).then_some(KeyInjection {
                provider: CredentialProviderTag::Mcp,
                header: "authorization",
                form: KeyHeaderForm::Bearer,
            })
        },
    ));
    let expected = fence(&custodian, &CustodySlot::new(ACCOUNT).unwrap()).await;
    let custody = LocalCustody::new(new_instance().unwrap()).with_exact_mcp(
        ACCOUNT,
        custodian,
        URL.to_owned(),
        "operator-binding".to_owned(),
        &["authorization"],
    );
    let version = plakous_providers::gateway::protocol::PROTOCOL_VERSION;
    let request = |method: &str| {
        let mut request = envelope(ACCOUNT, URL, expected.clone(), &["authorization"]);
        method.clone_into(&mut request.method);
        request
    };
    for method in ["POST", "DELETE"] {
        assert!(
            custody.inject(version, &request(method)).await.is_ok(),
            "{method}"
        );
    }
    assert_eq!(
        custody.inject(version, &request("GET")).await.unwrap_err(),
        GatewayRefusal::UpstreamNotPinned {}
    );
}

struct NoKey;

impl LocalKeyStore for NoKey {
    fn key(&self, _slot: &CustodySlot) -> Result<Option<LocalKey>, CustodyError> {
        Ok(None)
    }
}

#[tokio::test]
async fn a_configured_post_pin_without_a_key_relays_without_credentials() {
    const ACCOUNT: &str = "openai-compat";
    const URL: &str = "http://192.168.50.3:8080/v1/chat/completions";
    fn injection(kind: &str) -> Option<KeyInjection> {
        (kind == ACCOUNT).then_some(KeyInjection {
            provider: CredentialProviderTag::OpenAiCompat,
            header: "authorization",
            form: KeyHeaderForm::Bearer,
        })
    }
    let configured = |custodian: Arc<LocalKeyCustodian>| {
        LocalCustody::new(new_instance().unwrap()).with_exact_post(
            ACCOUNT,
            custodian,
            URL.to_owned(),
            "operator-binding".to_owned(),
            &["authorization"],
        )
    };
    let version = plakous_providers::gateway::protocol::PROTOCOL_VERSION;

    // A required key that is unset refuses: nothing is sent unauthenticated.
    let required = Arc::new(LocalKeyCustodian::new(Arc::new(NoKey), injection));
    let stale = ExpectedFence {
        account_binding: HexDigest::from_bytes(&[7; 32]),
        generation: 1,
    };
    assert!(matches!(
        configured(required)
            .inject(
                version,
                &envelope(ACCOUNT, URL, stale.clone(), &["authorization"])
            )
            .await
            .unwrap_err(),
        GatewayRefusal::CredentialNotReady { .. }
    ));

    let optional = Arc::new(LocalKeyCustodian::new(Arc::new(NoKey), injection).with_optional_key());
    let expected = fence(&optional, &CustodySlot::new(ACCOUNT).unwrap()).await;
    let custody = configured(optional);
    let injected = custody
        .inject(
            version,
            &envelope(ACCOUNT, URL, expected.clone(), &["authorization"]),
        )
        .await
        .unwrap();
    assert!(injected.omits_credentials());
    assert_eq!(
        format!("{injected:?}"),
        "Injection { values: 0, holding: false, cut: false, guarded: false, resumable: true, omit_custodied: true }"
    );
    // The pin, the custodied names and the fence are checked all the same.
    for (request, refusal) in [
        (
            envelope(
                ACCOUNT,
                &format!("{URL}?other=1"),
                expected.clone(),
                &["authorization"],
            ),
            GatewayRefusal::UpstreamNotPinned {},
        ),
        (
            envelope(ACCOUNT, URL, expected.clone(), &[]),
            GatewayRefusal::CustodiedHeadersMismatch {},
        ),
        (
            envelope(ACCOUNT, URL, stale, &["authorization"]),
            GatewayRefusal::AccountChanged {},
        ),
    ] {
        assert_eq!(
            custody.inject(version, &request).await.unwrap_err(),
            refusal
        );
    }
    // A keyed pin keeps injecting its bearer.
    let keyed = Arc::new(
        LocalKeyCustodian::new(Arc::new(Keys(Mutex::new("synthetic-key-one"))), injection)
            .with_optional_key(),
    );
    let expected = fence(&keyed, &CustodySlot::new(ACCOUNT).unwrap()).await;
    let injected = configured(keyed)
        .inject(
            version,
            &envelope(ACCOUNT, URL, expected, &["authorization"]),
        )
        .await
        .unwrap();
    assert!(!injected.omits_credentials());
    assert!(format!("{injected:?}").starts_with("Injection { values: 1,"));
}

#[tokio::test]
async fn injection_checks_the_pin_row_names_and_fence_before_lowering_the_key() {
    let keys = Arc::new(Keys(Mutex::new("synthetic-key-one")));
    let (custodian, custody) = custody(&keys);
    let slot = CustodySlot::new("openai/work").unwrap();
    let expected = fence(&custodian, &slot).await;
    let url = "https://api.openai.com/v1/responses";

    let injected = custody
        .inject(
            plakous_providers::gateway::protocol::PROTOCOL_VERSION,
            &envelope("openai/work", url, expected.clone(), &["authorization"]),
        )
        .await
        .unwrap();
    assert_eq!(
        format!("{injected:?}"),
        "Injection { values: 1, holding: false, cut: false, guarded: false, resumable: true, omit_custodied: false }"
    );
    let mut catalog = envelope(
        "openai/work",
        "https://api.openai.com/v1/models",
        expected.clone(),
        &["authorization"],
    );
    catalog.method = "GET".into();
    let injected = custody
        .inject(
            plakous_providers::gateway::protocol::PROTOCOL_VERSION,
            &catalog,
        )
        .await
        .unwrap();
    assert_eq!(
        format!("{injected:?}"),
        "Injection { values: 1, holding: false, cut: false, guarded: false, resumable: false, omit_custodied: false }"
    );

    let custody = &custody;
    let refused = |envelope| async move {
        custody
            .inject(
                plakous_providers::gateway::protocol::PROTOCOL_VERSION,
                &envelope,
            )
            .await
            .unwrap_err()
    };
    assert_eq!(
        refused(envelope(
            "openai/work",
            "https://api.openai.com/v1/elsewhere",
            expected.clone(),
            &["authorization"]
        ))
        .await,
        GatewayRefusal::UpstreamNotPinned {}
    );
    assert_eq!(
        refused(envelope(
            "openai/work",
            "https://evil.example.test/v1/responses",
            expected.clone(),
            &["authorization"]
        ))
        .await,
        GatewayRefusal::UpstreamNotPinned {}
    );
    assert_eq!(
        refused(envelope(
            "openai/work",
            url,
            expected.clone(),
            &["x-api-key"]
        ))
        .await,
        GatewayRefusal::CustodiedHeadersMismatch {}
    );
    assert_eq!(
        refused(envelope(
            "other/work",
            url,
            expected.clone(),
            &["authorization"]
        ))
        .await,
        GatewayRefusal::AccountUnknown {}
    );
    let other_account = fence(&custodian, &CustodySlot::new("openai/other").unwrap()).await;
    assert_eq!(
        refused(envelope(
            "openai/work",
            url,
            other_account,
            &["authorization"]
        ))
        .await,
        GatewayRefusal::AccountChanged {}
    );

    *keys.0.lock().unwrap() = "synthetic-key-two";
    let GatewayRefusal::FenceMoved { facts } = refused(envelope(
        "openai/work",
        url,
        expected.clone(),
        &["authorization"],
    ))
    .await
    else {
        panic!("a replaced key moves the fence");
    };
    let moved = facts.expected_fence().unwrap();
    assert_eq!(moved.account_binding, expected.account_binding);
    assert_ne!(moved.generation, expected.generation);
}

#[tokio::test]
async fn gateway_custody_reports_the_same_identity_as_local_custody() {
    let keys = Arc::new(Keys(Mutex::new("synthetic-key-one")));
    let (custodian, custody) = custody(&keys);
    let endpoint = InProcessGateway::endpoint(
        custody,
        plakous_providers::transport::Client::new_http1(
            plakous_providers::transport::Limits::default(),
        )
        .unwrap(),
    );
    let remote = GatewayCustodian::new(
        Arc::new(RelayClient::new(endpoint, None).unwrap()),
        |kind| {
            (kind == KIND).then_some(crate::gateway::pins::openai::OPENAI_API_CREDENTIAL_HEADERS)
        },
    );
    let slot = CustodySlot::new("openai/work").unwrap();

    let local = custodian.facts(&slot).await.unwrap();
    let relayed = remote.facts(&slot).await.unwrap();
    assert_eq!(relayed, local, "custody location never changes the facts");

    let fence = local.expected_fence().unwrap();
    for request in [
        RefreshRequest::IfDue { expected: fence },
        RefreshRequest::AfterRejection {
            rejected: fence,
            selection_epoch_digest: None,
        },
        RefreshRequest::Operator,
    ] {
        assert_eq!(remote.refresh(&slot, request).await.unwrap(), local);
    }

    let mut fields = remote.fields(&slot, &fence).await.unwrap();
    let placeholder = fields.take("authorization").unwrap().into_header_bytes();
    assert!(placeholder.starts_with(b"\xffplak-custodied openai/work "));
    assert!(
        !placeholder
            .windows(b"synthetic".len())
            .any(|window| window == b"synthetic")
    );

    assert_eq!(
        remote.facts(&CustodySlot::new("other").unwrap()).await,
        Err(CustodyError::UnknownAccount)
    );
}

#[test]
fn the_upstream_hop_never_shortens_a_streaming_callers_silence_bounds() {
    let upstream = super::http1_upstream().unwrap();
    let streaming = plakous_providers::transport::Limits::for_streaming_inference();
    assert_eq!(
        upstream.limits().response_head_timeout,
        streaming.response_head_timeout
    );
    assert_eq!(
        upstream.limits().response_body_timeout,
        streaming.response_body_timeout
    );
}
