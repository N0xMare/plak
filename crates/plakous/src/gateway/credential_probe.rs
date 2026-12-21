//! Credential health reads through existing provider relay pins.

use std::time::{Duration, Instant};

#[cfg(any(feature = "openrouter", feature = "claude"))]
use plakous_model::{Clock as _, SystemClock};
use plakous_providers::auth::custody::{
    CredentialCustodian, CustodyError, CustodySlot, CustodyStatus, IdentityDigest, KeySource,
    ProbeRead, RefreshRequest,
};
use plakous_providers::transport::{
    Bytes, Client, ExchangeControl, HeaderName, Limits, Method, Origin, Request,
    sensitive_header_value,
};

use super::GatewayCustody;

/// Content-free reason for a non-OK credential check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialProbeFailure {
    /// No key or OAuth login is configured for this slot.
    NotConfigured,
    /// The gateway's classified OAuth credential state.
    NotReady(CustodyStatus),
    /// The provider refused the credential.
    Unauthorized {
        /// An environment variable overrides this account's stored key.
        environment: bool,
    },
    /// The key is for provisioning, not inference.
    ProvisioningKey {
        /// An environment variable overrides this account's stored key.
        environment: bool,
    },
    /// The provider reports that the key has no allowance remaining.
    LimitExhausted,
    /// The grant may authorize inference but not the read-only probe.
    ScopeNotVerifiable,
    /// The caller is not allowed to relay this account.
    ScopeDenied,
    /// A concurrent credential change prevented verification.
    FenceMoved,
    /// The slot now belongs to a different provider account.
    AccountChanged,
    /// The gateway declined the old credential without reporting its state.
    CredentialChanged,
    /// The gateway could not safely supply the credential.
    Gateway,
    /// The request did not complete.
    Transport,
    /// Upstream returned a non-authentication HTTP failure.
    Upstream(u16),
    /// The upstream reply did not match the expected authenticated resource.
    InvalidReply,
    /// This route has no pinned non-inference credential check.
    Unsupported,
}

use CredentialProbeFailure as Failure;

struct Probe {
    read: ProbeRead,
    refresh: bool,
    scope_limited: bool,
    validate: fn(&[u8], bool) -> Result<(), Failure>,
}

fn probe_read(kind: &str) -> Option<Probe> {
    #[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
    let models = |read| Probe {
        read,
        refresh: false,
        scope_limited: false,
        validate: |body, _| check_json(body, |json| json["data"].is_array()),
    };
    match kind {
        #[cfg(feature = "openai")]
        "openai" => Some(models(plakous_providers::routes::openai_api::models_probe())),
        #[cfg(feature = "anthropic")]
        "anthropic" => Some(models(
            plakous_providers::routes::anthropic_api::models_probe(),
        )),
        #[cfg(feature = "xai")]
        "xai-api" => Some(models(plakous_providers::routes::xai_api::models_probe())),
        #[cfg(feature = "openrouter")]
        "openrouter" => Some(Probe {
            read: plakous_providers::routes::openrouter::key_usage_probe(),
            refresh: false,
            scope_limited: false,
            validate: check_openrouter,
        }),
        #[cfg(feature = "claude")]
        "claude" => Some(Probe {
            read: plakous_providers::routes::claude_oauth::usage_probe(),
            refresh: true,
            scope_limited: true,
            validate: check_claude,
        }),
        #[cfg(feature = "grok")]
        "grok" => Some(Probe {
            read: plakous_providers::routes::supergrok_oauth::usage_probe(),
            refresh: true,
            scope_limited: false,
            validate: |body, _| check_json(body, |json| json["config"].is_object()),
        }),
        #[cfg(feature = "codex")]
        "codex" => Some(Probe {
            read: plakous_providers::routes::codex_oauth::catalog_probe(),
            refresh: true,
            scope_limited: false,
            validate: |body, _| check_json(body, |json| json["models"].is_array()),
        }),
        _ => None,
    }
}

#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "grok",
    feature = "codex"
))]
fn check_json(body: &[u8], valid: fn(&serde_json::Value) -> bool) -> Result<(), Failure> {
    let json = serde_json::from_slice(body).map_err(|_| Failure::InvalidReply)?;
    valid(&json).then_some(()).ok_or(Failure::InvalidReply)
}

#[cfg(feature = "openrouter")]
fn check_openrouter(body: &[u8], environment: bool) -> Result<(), Failure> {
    let usage =
        plakous_providers::routes::openrouter::decode_openrouter_key_usage(body, SystemClock.now())
            .map_err(|_| Failure::InvalidReply)?;
    if usage.is_provisioning_key() {
        return Err(Failure::ProvisioningKey { environment });
    }
    if usage
        .limit_remaining()
        .is_some_and(|remaining| remaining <= 0.0)
    {
        return Err(Failure::LimitExhausted);
    }
    Ok(())
}
#[cfg(feature = "claude")]
fn check_claude(body: &[u8], _: bool) -> Result<(), Failure> {
    plakous_providers::routes::claude_usage::decode_claude_subscription_usage(
        body,
        SystemClock.now(),
    )
    .map_err(|_| Failure::InvalidReply)?;
    // The allowance decoder deliberately accepts absent meters. For
    // authentication, require recognizable usage data, not just {}.
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value.as_object().map(|object| {
                object.keys().any(|key| {
                    key.starts_with("five_hour") || key.starts_with("seven_day") || key == "limits"
                })
            })
        })
        .filter(|valid| *valid)
        .map(|_| ())
        .ok_or(Failure::InvalidReply)
}

fn not_ready(status: CustodyStatus) -> Failure {
    match status {
        CustodyStatus::SignedOut => Failure::NotConfigured,
        CustodyStatus::Ready => Failure::Gateway,
        _ => Failure::NotReady(status),
    }
}

fn custody_failure(error: CustodyError) -> Failure {
    match error {
        CustodyError::UnknownAccount => Failure::NotConfigured,
        CustodyError::NotReady { facts } => not_ready(facts.status),
        CustodyError::FenceMoved { .. } => Failure::FenceMoved,
        CustodyError::AccountChanged => Failure::AccountChanged,
        CustodyError::ScopeDenied => Failure::ScopeDenied,
        _ => Failure::Gateway,
    }
}

fn relay_failure(error: plakous_providers::transport::Failure) -> Failure {
    match error.cause() {
        Some("gateway_scope_denied" | "gateway_unauthenticated") => Failure::ScopeDenied,
        Some("gateway_fence_moved") => Failure::FenceMoved,
        Some("gateway_account_changed") => Failure::AccountChanged,
        Some("gateway_credential_not_ready") => Failure::CredentialChanged,
        _ => Failure::Transport,
    }
}

fn bind_account(
    binding: &mut Option<IdentityDigest>,
    current: Option<IdentityDigest>,
) -> Result<(), Failure> {
    if let Some(current) = current {
        if binding.is_some_and(|previous| previous != current) {
            return Err(Failure::AccountChanged);
        }
        *binding = Some(current);
    }
    Ok(())
}

impl GatewayCustody {
    /// Checks one account by relaying a bounded, authenticated GET. OAuth
    /// accounts can run the gateway's normal conditional refresh first.
    /// No provider credential or response body is returned to the caller.
    ///
    /// # Errors
    /// Returns a content-free reason when the credential cannot be verified.
    pub async fn probe_credential(&self, account: &str) -> Result<(), CredentialProbeFailure> {
        self.probe_with_timeout(account, Duration::from_secs(20))
            .await
    }

    async fn probe_with_timeout(&self, account: &str, timeout: Duration) -> Result<(), Failure> {
        let slot = CustodySlot::new(account).map_err(custody_failure)?;
        let limits = Limits {
            max_response_body_bytes: 4 * 1024 * 1024,
            ..Limits::default()
        };
        let client = self
            .transport()
            .client(Client::new(limits).map_err(|_| Failure::Gateway)?);
        let deadline = Instant::now() + timeout;
        let mut binding = None;
        tokio::time::timeout(timeout, async {
            let first = self
                .probe_once(&client, &slot, &mut binding, deadline)
                .await;
            if matches!(
                first,
                Err(Failure::FenceMoved
                    | Failure::CredentialChanged
                    | Failure::NotReady(CustodyStatus::Refreshing))
            ) {
                return self
                    .probe_once(&client, &slot, &mut binding, deadline)
                    .await;
            }
            first
        })
        .await
        .unwrap_or(Err(Failure::Transport))
    }

    async fn probe_once(
        &self,
        client: &Client,
        slot: &CustodySlot,
        binding: &mut Option<IdentityDigest>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let probe = probe_read(slot.kind()).ok_or(Failure::Unsupported)?;
        let ProbeRead {
            origin,
            path,
            mut headers,
        } = probe.read;
        let custodian = self.custodian();
        let mut facts = custodian.facts(slot).await.map_err(custody_failure)?;
        bind_account(binding, facts.account_binding)?;
        if probe.refresh
            && facts.status == CustodyStatus::Ready
            && let Some(expected) = facts.expected_fence()
        {
            facts = custodian
                .refresh(slot, RefreshRequest::IfDue { expected })
                .await
                .map_err(custody_failure)?;
            bind_account(binding, facts.account_binding)?;
        }
        let environment = facts
            .key
            .as_ref()
            .is_some_and(|key| key.source == KeySource::Environment);
        let fence = facts
            .expected_fence()
            .filter(|_| facts.status == CustodyStatus::Ready)
            .ok_or_else(|| not_ready(facts.status))?;
        let mut fields = custodian
            .fields(slot, &fence)
            .await
            .map_err(custody_failure)?;
        let names: Vec<_> = fields.names().collect();
        for name in names {
            let field = fields.take(name).ok_or(Failure::Gateway)?;
            headers.insert(
                HeaderName::from_static(name),
                sensitive_header_value(field.into_header_bytes()).map_err(|_| Failure::Gateway)?,
            );
        }
        let request = Request::new(
            Origin::parse(origin).map_err(|_| Failure::Unsupported)?,
            Method::GET,
            &path,
            headers,
            Bytes::new(),
            client.limits(),
        )
        .map_err(|_| Failure::Unsupported)?;
        let response = client
            .execute(request, ExchangeControl::new(deadline).with_exact_fence())
            .await
            .map_err(relay_failure)?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        let failure = match status {
            200 => None,
            403 if probe.scope_limited => Some(Failure::ScopeNotVerifiable),
            401 | 403 => Some(Failure::Unauthorized { environment }),
            _ => Some(Failure::Upstream(status)),
        };
        if let Some(failure) = failure {
            let _ = body.close().await;
            return Err(failure);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next_chunk().await {
            bytes.extend_from_slice(&chunk.map_err(|_| Failure::Transport)?);
        }
        (probe.validate)(&bytes, environment)
    }
}

#[cfg(all(
    test,
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "openrouter",
    feature = "claude",
    feature = "codex",
    feature = "grok"
))]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
