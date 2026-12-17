//! Bounded, read-only control-plane requests. No refresh, retry or fallback
//! on usage reads. Keep the lease until decode finishes.
use super::{
    AccountIdentity, CredentialField, OAuthError, OAuthProvider, TokenEncoding, TokenRequest,
    TokenSet, grok,
};
use crate::auth::custody::CredentialFields;
#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "openrouter"
))]
use crate::auth::custody::{CredentialCustodian, CustodySlot};
use crate::auth::oauth_orchestrator::{SubjectClaim, is_json_media_type, pull_auth_body};
use crate::transport::{
    Client, ExchangeControl, HeaderMap, HeaderName, HeaderValue, Headers, Method, Origin, Request,
    SensitiveBytes, sensitive_header_value,
};
#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
use plakous_model::SubscriptionUsageRead;
#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "openrouter"
))]
use plakous_model::{SubscriptionUsageUnavailable as Reason, Timestamp};
use serde::Deserialize;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const PROFILE: &str = "https://api.anthropic.com/api/oauth/profile";
pub(super) struct Http {
    pub client: Client,
    provider: &'static dyn OAuthProvider,
    #[cfg(test)]
    pub origin: Option<Origin>,
}
pub(super) struct Reply {
    pub status: u16,
    pub headers: Headers,
    pub body: Zeroizing<Vec<u8>>,
}
pub(super) fn is_json(headers: &Headers) -> bool {
    let mut values = headers
        .iter()
        .filter(|(name, _)| name.as_str() == "content-type");
    values
        .next()
        .and_then(|(_, v)| v.to_str().ok())
        .is_some_and(is_json_media_type)
        && values.next().is_none()
}
impl Reply {
    pub fn json(&self) -> Result<&[u8], OAuthError> {
        if self.status != 200 || !is_json(&self.headers) {
            return Err(OAuthError::Malformed);
        }
        Ok(&self.body)
    }
}
fn headers(kind: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("application/json"));
    headers.insert(
        "user-agent",
        HeaderValue::from_static(crate::transport::identity::client_identity().user_agent()),
    );
    if kind == "codex" {
        headers.insert("originator", HeaderValue::from_static("plak"));
    }
    if kind == "grok" {
        headers.insert("content-type", HeaderValue::from_static("application/json"));
    }
    headers
}
fn claude_headers() -> HeaderMap {
    let mut headers = headers("claude");
    for (name, value) in [
        ("content-type", "application/json"),
        ("user-agent", "claude-cli/2.1.341 (external, cli)"),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("anthropic-dangerous-direct-browser-access", "true"),
        ("x-app", "cli"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
}
fn make_request(
    client: &Client,
    url: &str,
    headers: HeaderMap,
    body: Option<TokenRequest>,
    fixture: Option<Origin>,
) -> Result<Request, OAuthError> {
    let url = url::Url::parse(url).map_err(|_| OAuthError::Malformed)?;
    let origin =
        Origin::parse(&url.origin().ascii_serialization()).map_err(|_| OAuthError::Malformed)?;
    let path = &url[url::Position::BeforePath..];
    let (method, bytes) = body.map_or_else(
        || (Method::GET, Vec::new()),
        |b| (Method::POST, b.body.expose_secret().to_vec()),
    );
    Request::new(
        fixture.unwrap_or(origin),
        method,
        path,
        headers,
        SensitiveBytes::new(bytes).into_bytes(),
        client.limits(),
    )
    .map_err(|_| OAuthError::Malformed)
}
pub(super) async fn execute(
    client: &Client,
    request: Request,
    limit: usize,
) -> Result<Reply, OAuthError> {
    let response = client
        .execute(
            request,
            ExchangeControl::new(Instant::now() + Duration::from_secs(30)),
        )
        .await
        .map_err(|_| OAuthError::Transport)?;
    Ok(Reply {
        status: response.status().as_u16(),
        headers: response.headers().clone(),
        body: pull_auth_body(response.into_body(), limit)
            .await
            .map_err(|_| OAuthError::Transport)?,
    })
}
impl Http {
    pub fn new(client: Client, provider: &'static dyn OAuthProvider) -> Self {
        Self {
            client,
            provider,
            #[cfg(test)]
            origin: None,
        }
    }
    pub fn request(
        &self,
        url: &'static str,
        body: Option<TokenRequest>,
        bearer: Option<&TokenSet>,
    ) -> Result<Request, OAuthError> {
        let mut headers = if url == PROFILE {
            claude_headers()
        } else {
            headers(self.provider.kind())
        };
        if let Some(request) = &body {
            let content_type = match request.encoding {
                TokenEncoding::Form => {
                    if self.provider.kind() == "codex" {
                        headers.clear();
                    }
                    "application/x-www-form-urlencoded"
                }
                TokenEncoding::Json => "application/json",
            };
            headers.insert("content-type", HeaderValue::from_static(content_type));
        }
        if let Some(tokens) = bearer {
            let field = CredentialField::bearer(tokens.access_token.expose_secret().as_bytes());
            headers.insert(
                "authorization",
                sensitive_header_value(field.into_header_bytes())
                    .map_err(|_| OAuthError::Malformed)?,
            );
        }
        #[cfg(test)]
        let fixture = self.origin.clone();
        #[cfg(not(test))]
        let fixture = None;
        make_request(&self.client, url, headers, body, fixture)
    }
    pub async fn get(
        &self,
        url: &'static str,
        bearer: Option<&TokenSet>,
    ) -> Result<Reply, OAuthError> {
        execute(&self.client, self.request(url, None, bearer)?, 256 * 1024).await
    }
    pub async fn post(&self, url: &'static str, body: TokenRequest) -> Result<Reply, OAuthError> {
        execute(
            &self.client,
            self.request(url, Some(body), None)?,
            256 * 1024,
        )
        .await
    }
    pub async fn discovery(&self) -> Result<(), OAuthError> {
        let reply = self
            .get("https://auth.x.ai/.well-known/openid-configuration", None)
            .await?;
        grok::check_discovery(
            &serde_json::from_slice(reply.json()?).map_err(|_| OAuthError::Malformed)?,
        )
    }
    pub async fn check_subject(
        &self,
        tokens: &TokenSet,
        id: &AccountIdentity,
    ) -> Result<(), OAuthError> {
        let url = self
            .provider
            .endpoints()
            .userinfo
            .ok_or(OAuthError::Identity)?;
        let reply = self.get(url, Some(tokens)).await?;
        let info: SubjectClaim =
            serde_json::from_slice(reply.json()?).map_err(|_| OAuthError::Identity)?;
        let subject = id.wire_identity.get("subject").unwrap_or(&id.account);
        if &info.sub != subject {
            return Err(OAuthError::Identity);
        }
        Ok(())
    }
    pub async fn claude_uuid(&self, tokens: &TokenSet) -> Result<String, OAuthError> {
        #[derive(Deserialize)]
        struct Profile {
            account: super::claude::Account,
        }
        let reply = self.get(PROFILE, Some(tokens)).await?;
        let profile: Profile =
            serde_json::from_slice(reply.json()?).map_err(|_| OAuthError::Identity)?;
        super::claude::uuid(profile.account.uuid)?.ok_or(OAuthError::Identity)
    }
}

pub(super) fn authenticated(
    client: &Client,
    kind: &str,
    url: &'static str,
    fields: CredentialFields,
    catalog: bool,
) -> Result<Request, OAuthError> {
    let mut headers = match kind {
        "claude" => claude_headers(),
        "codex" if !catalog => headers("usage"),
        "grok" => {
            let mut headers = if catalog {
                headers(kind)
            } else {
                HeaderMap::new()
            };
            headers.insert("x-xai-token-auth", HeaderValue::from_static("xai-grok-cli"));
            headers.insert("x-grok-client-version", HeaderValue::from_static("1.0.106"));
            headers.insert(
                "x-grok-client-mode",
                HeaderValue::from_static("interactive"),
            );
            if catalog {
                headers.insert(
                    "x-grok-client-identifier",
                    HeaderValue::from_static("plakous"),
                );
            }
            headers
        }
        "openrouter" => {
            let mut headers = HeaderMap::new();
            headers.insert("accept", HeaderValue::from_static("application/json"));
            headers
        }
        _ => headers(kind),
    };
    let expected: &[&str] = match kind {
        "codex" => &["authorization", "chatgpt-account-id"],
        "grok" => &["authorization", "x-userid"],
        _ => &["authorization"],
    };
    if !fields.names().eq(expected.iter().copied()) {
        return Err(OAuthError::Identity);
    }
    for (name, field) in fields {
        headers.insert(
            HeaderName::from_static(name),
            sensitive_header_value(field.into_header_bytes()).map_err(|_| OAuthError::Malformed)?,
        );
    }
    make_request(client, url, headers, None, None)
}

#[cfg(any(
    feature = "openai",
    feature = "anthropic",
    feature = "xai",
    feature = "openrouter"
))]
fn observed() -> Timestamp {
    Timestamp::new(crate::auth::native_auth::unix_seconds().unwrap_or(0), 0)
        .unwrap_or_else(|_| unreachable!("whole seconds"))
}

#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
async fn read(
    client: &Client,
    custodian: &dyn CredentialCustodian,
    slot: &CustodySlot,
) -> Result<plakous_model::SubscriptionUsageSnapshot, Reason> {
    use crate::auth::custody::CustodyStatus;
    use plakous_model::SubscriptionUsageCredentialState as State;
    let url = match slot.kind() {
        #[cfg(feature = "openai")]
        "codex" => "https://chatgpt.com/backend-api/wham/usage",
        #[cfg(feature = "xai")]
        "grok" => "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
        #[cfg(feature = "anthropic")]
        "claude" => "https://api.anthropic.com/api/oauth/usage",
        _ => return Err(Reason::Unqualified),
    };
    let facts = custodian
        .facts(slot)
        .await
        .map_err(|_| Reason::LocalState)?;
    match facts.status {
        CustodyStatus::Ready => (),
        CustodyStatus::SignedOut => return Err(Reason::NotConnected),
        CustodyStatus::Refreshing => return Err(Reason::Busy),
        CustodyStatus::Revoked => return Err(Reason::CredentialState(State::Revoked)),
        CustodyStatus::Quarantined => return Err(Reason::CredentialState(State::Quarantined)),
        CustodyStatus::WrittenByNewerBuild => {
            return Err(Reason::CredentialState(State::WrittenByNewerBuild));
        }
        _ => return Err(Reason::CredentialState(State::RefreshRequired)),
    }
    if facts
        .access_expires_at_unix_ms
        .is_none_or(|e| e / 1000 <= observed().seconds())
    {
        return Err(Reason::CredentialState(State::RefreshRequired));
    }
    let fence = facts.expected_fence().ok_or(Reason::LocalState)?;
    let mut fields = custodian
        .fields(slot, &fence)
        .await
        .map_err(|_| Reason::AccountChanged)?;
    let _hold = fields.take_hold();
    let request =
        authenticated(client, slot.kind(), url, fields, false).map_err(|_| Reason::LocalState)?;
    let reply = execute(client, request, 256 * 1024)
        .await
        .map_err(|_| Reason::Transport(None))?;
    match reply.status {
        200 => (),
        401 | 403 => return Err(Reason::Unauthorized),
        429 => return Err(Reason::RateLimited),
        _ => return Err(Reason::ProviderUnavailable),
    }
    let body = reply.json().map_err(|_| Reason::InvalidResponse)?;
    let snapshot: plakous_model::SubscriptionUsageSnapshot = match slot.kind() {
        #[cfg(feature = "openai")]
        "codex" => crate::routes::codex_oauth::decode_codex_subscription_usage(body, observed()),
        #[cfg(feature = "xai")]
        "grok" => crate::routes::supergrok_oauth::decode_grok_subscription_usage(body, observed()),
        #[cfg(feature = "anthropic")]
        "claude" => {
            let mut snapshot =
                crate::routes::claude_usage::decode_claude_subscription_usage(body, observed())
                    .map_err(|_| Reason::InvalidResponse)?;
            if let Ok(fields) = custodian.fields(slot, &fence).await
                && let Ok(req) = authenticated(client, "claude", PROFILE, fields, false)
                && let Ok(profile) = execute(client, req, 256 * 1024).await
                && let Ok(bytes) = profile.json()
                && let Ok(info) = crate::routes::claude_usage::decode_claude_oauth_profile(bytes)
            {
                if let Some(email) = info.email
                    && let Ok(next) = snapshot.clone().with_account(Some(email))
                {
                    snapshot = next;
                }
                if let Some(plan) = info.plan
                    && let Ok(next) = snapshot.clone().with_plan(Some(plan))
                {
                    snapshot = next;
                }
            }
            Ok(snapshot)
        }
        _ => return Err(Reason::Unqualified),
    }
    .map_err(|_: plakous_model::SubscriptionUsageValueError| Reason::InvalidResponse)?;
    if snapshot.contains_ended_window() {
        return Err(Reason::Stale);
    }
    Ok(snapshot)
}

#[cfg(any(feature = "openai", feature = "anthropic", feature = "xai"))]
pub async fn subscription_usage(
    client: &Client,
    custodian: &dyn CredentialCustodian,
    slot: &CustodySlot,
) -> SubscriptionUsageRead {
    match read(client, custodian, slot).await {
        Ok(snapshot) => SubscriptionUsageRead::Snapshot(snapshot),
        Err(reason) => SubscriptionUsageRead::Unavailable {
            observed_at: observed(),
            reason,
        },
    }
}

#[cfg(feature = "openrouter")]
pub async fn openrouter_key_usage(
    client: &Client,
    custodian: &dyn CredentialCustodian,
    slot: &CustodySlot,
) -> Result<crate::routes::openrouter::OpenRouterKeyUsage, Reason> {
    if slot.kind() != "openrouter" {
        return Err(Reason::Unqualified);
    }
    let facts = custodian
        .facts(slot)
        .await
        .map_err(|_| Reason::LocalState)?;
    let expected = facts.expected_fence().ok_or(Reason::NotConnected)?;
    facts
        .check_fence(&expected)
        .map_err(|_| Reason::LocalState)?;
    let mut fields = custodian
        .fields(slot, &expected)
        .await
        .map_err(|_| Reason::AccountChanged)?;
    let _hold = fields.take_hold();
    let req = authenticated(
        client,
        slot.kind(),
        "https://openrouter.ai/api/v1/key",
        fields,
        false,
    )
    .map_err(|_| Reason::LocalState)?;
    let reply = execute(client, req, 256 * 1024)
        .await
        .map_err(|_| Reason::Transport(None))?;
    match reply.status {
        401 | 403 => Err(Reason::Unauthorized),
        429 => Err(Reason::RateLimited),
        200 => crate::routes::openrouter::decode_openrouter_key_usage(
            reply.json().map_err(|_| Reason::InvalidResponse)?,
            observed(),
        )
        .map_err(|_| Reason::InvalidResponse),
        _ => Err(Reason::ProviderUnavailable),
    }
}
