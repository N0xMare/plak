//! Credential health reads through existing provider relay pins.

use std::time::{Duration, Instant};

use plakous_providers::auth::custody::{
    CredentialCustodian, CustodyError, CustodySlot, CustodyStatus, RefreshRequest,
};
use plakous_providers::transport::{
    Bytes, Client, ExchangeControl, HeaderMap, HeaderName, HeaderValue, Limits, Method, Origin,
    Request, sensitive_header_value,
};
use serde_json::Value;

use super::GatewayCustody;

/// Content-free reason for a non-OK credential check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialProbeFailure {
    /// No key or OAuth login is configured for this slot.
    NotConfigured,
    /// The access token expired and must be renewed.
    Expired,
    /// The provider refused the credential, or its grant is revoked.
    Unauthorized,
    /// The stored login needs replacement.
    LoginRequired,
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

struct Target {
    origin: &'static str,
    path: String,
    resource: Resource,
}

#[derive(Clone, Copy)]
enum Resource {
    Models,
    Key,
    ClaudeUsage,
    GrokBilling,
    #[cfg(any(feature = "codex", feature = "openai"))]
    CodexModels,
}

impl Target {
    fn for_kind(kind: &str) -> Option<Self> {
        use Resource as R;
        let (origin, path, resource) = match kind {
            "openai" => ("https://api.openai.com", "/v1/models", R::Models),
            "anthropic" => ("https://api.anthropic.com", "/v1/models?limit=1", R::Models),
            "xai-api" => ("https://api.x.ai", "/v1/models", R::Models),
            "openrouter" => ("https://openrouter.ai", "/api/v1/key", R::Key),
            "claude" => (
                "https://api.anthropic.com",
                "/api/oauth/usage",
                R::ClaudeUsage,
            ),
            "grok" => (
                "https://cli-chat-proxy.grok.com",
                "/v1/billing?format=credits",
                R::GrokBilling,
            ),
            #[cfg(any(feature = "codex", feature = "openai"))]
            "codex" => {
                let version = plakous_providers::openai::OPENAI_CODEX_REFERENCE_CLIENT_VERSION;
                return Some(Self {
                    origin: "https://chatgpt.com",
                    path: format!("/backend-api/codex/models?client_version={version}"),
                    resource: R::CodexModels,
                });
            }
            _ => return None,
        };
        Some(Self {
            origin,
            path: path.to_owned(),
            resource,
        })
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("accept", HeaderValue::from_static("application/json"));
        if self.origin == "https://api.anthropic.com" {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        #[cfg(feature = "claude")]
        if matches!(self.resource, Resource::ClaudeUsage) {
            headers.insert(
                "anthropic-beta",
                HeaderValue::from_static("oauth-2025-04-20"),
            );
            headers.insert(
                "user-agent",
                HeaderValue::from_static(
                    plakous_providers::anthropic::CLAUDE_OAUTH_MESSAGES_USER_AGENT,
                ),
            );
            headers.insert("x-app", HeaderValue::from_static("cli"));
            headers.insert("content-type", HeaderValue::from_static("application/json"));
            headers.insert(
                "anthropic-dangerous-direct-browser-access",
                HeaderValue::from_static("true"),
            );
        }
        headers
    }

    fn check_reply(&self, status: u16, body: &[u8]) -> Result<(), Failure> {
        let json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        match status {
            401 | 403 => {
                let code = json["error"]["code"]
                    .as_str()
                    .or_else(|| json["error"]["type"].as_str());
                Err(match code {
                    Some("token_expired" | "expired_token" | "api_key_expired") => Failure::Expired,
                    _ => Failure::Unauthorized,
                })
            }
            200 => {
                let valid = match self.resource {
                    Resource::Models => json["data"].is_array(),
                    Resource::Key => json["data"].is_object(),
                    Resource::ClaudeUsage => json.as_object().is_some_and(|object| {
                        object.keys().any(|key| {
                            key.starts_with("five_hour")
                                || key.starts_with("seven_day")
                                || key == "limits"
                        })
                    }),
                    Resource::GrokBilling => json["config"].is_object(),
                    #[cfg(any(feature = "codex", feature = "openai"))]
                    Resource::CodexModels => json["models"].is_array(),
                };
                valid.then_some(()).ok_or(Failure::InvalidReply)
            }
            _ => Err(Failure::Upstream(status)),
        }
    }
}

fn not_ready(status: CustodyStatus) -> Failure {
    match status {
        CustodyStatus::SignedOut => Failure::NotConfigured,
        CustodyStatus::RefreshRequired => Failure::Expired,
        CustodyStatus::Revoked => Failure::Unauthorized,
        CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => Failure::LoginRequired,
        _ => Failure::Gateway,
    }
}

fn custody_failure(error: CustodyError) -> Failure {
    match error {
        CustodyError::UnknownAccount => Failure::NotConfigured,
        CustodyError::NotReady { facts } => not_ready(facts.status),
        _ => Failure::Gateway,
    }
}

impl GatewayCustody {
    /// Checks one account by relaying a bounded, authenticated GET. OAuth
    /// accounts can run the gateway's normal conditional refresh first.
    /// No provider credential or response body is returned to the caller.
    ///
    /// # Errors
    /// Returns a content-free reason when the credential cannot be verified.
    pub async fn probe_credential(&self, account: &str) -> Result<(), CredentialProbeFailure> {
        tokio::time::timeout(Duration::from_secs(20), self.probe(account))
            .await
            .unwrap_or(Err(Failure::Transport))
    }

    async fn probe(&self, account: &str) -> Result<(), Failure> {
        let slot = CustodySlot::new(account).map_err(custody_failure)?;
        let target = Target::for_kind(slot.kind()).ok_or(Failure::Unsupported)?;
        let custodian = self.custodian();
        let mut facts = custodian.facts(&slot).await.map_err(custody_failure)?;
        if matches!(slot.kind(), "claude" | "codex" | "grok")
            && matches!(
                facts.status,
                CustodyStatus::Ready | CustodyStatus::Refreshing
            )
            && let Some(expected) = facts.expected_fence()
        {
            facts = custodian
                .refresh(&slot, RefreshRequest::IfDue { expected })
                .await
                .map_err(custody_failure)?;
        }
        let fence = facts
            .expected_fence()
            .filter(|_| facts.status == CustodyStatus::Ready)
            .ok_or_else(|| not_ready(facts.status))?;
        let mut fields = custodian
            .fields(&slot, &fence)
            .await
            .map_err(custody_failure)?;
        let mut headers = target.headers();
        let names: Vec<_> = fields.names().collect();
        for name in names {
            let field = fields.take(name).ok_or(Failure::Gateway)?;
            headers.insert(
                HeaderName::from_static(name),
                sensitive_header_value(field.into_header_bytes()).map_err(|_| Failure::Gateway)?,
            );
        }
        let limits = Limits {
            max_response_body_bytes: 4 * 1024 * 1024,
            ..Limits::default()
        };
        let request = Request::new(
            Origin::parse(target.origin).map_err(|_| Failure::Unsupported)?,
            Method::GET,
            &target.path,
            headers,
            Bytes::new(),
            &limits,
        )
        .map_err(|_| Failure::Unsupported)?;
        let client = self
            .transport()
            .client(Client::new(limits).map_err(|_| Failure::Gateway)?);
        let response = client
            .execute(
                request,
                ExchangeControl::new(Instant::now() + Duration::from_secs(15)),
            )
            .await
            .map_err(|_| Failure::Transport)?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        if !matches!(status, 200 | 401 | 403) {
            let _ = body.close().await;
            return Err(Failure::Upstream(status));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next_chunk().await {
            match chunk {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(_) if status != 200 => return Err(Failure::Unauthorized),
                Err(_) => return Err(Failure::Transport),
            }
        }
        target.check_reply(status, &bytes)
    }
}
