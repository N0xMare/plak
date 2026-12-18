//! The Claude subscription route: OAuth Messages at
//! `https://api.anthropic.com/v1/messages?beta=true` in Claude Code's
//! request costume.
//!
//! The row's hooks add the costume headers, prepend the `cch`-attested
//! billing block and refuse what the subscription does not admit. The
//! login itself is [`crate::oauth::claude::Claude`]; this file also holds
//! the enrolled-model readers and the custodied model resolver the facade
//! and hosted lines call.

use std::sync::Arc;

use plakous_model::subscription_limit::SubscriptionRequestGate;
use plakous_model::{
    Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate, CapacityRule, Clock,
    ContextContract, ContextEvidenceSource, CountCertificateKind, Digest, DigestDomain,
    EvidenceFreshness, FactProvenance, FactSource, FeatureSupport, LanguageModel,
    MeasurementCertificate, ModelAdapterProfileId, ModelError, ModelFamilyId, ModelId,
    ModelPreparationErrorKind, ProtocolId, ReasoningEffort, ReasoningPolicy,
    ResolvedModelDescriptor, RouteId, RuntimeModelAuthority, SessionLineage,
    StandardIntegrationAuthority, Support, Timestamp, ToolChoice,
};

use super::anthropic_api::{
    ANTHROPIC_API_VERSION, ANTHROPIC_MESSAGES_PATH, ANTHROPIC_PLATFORM_ORIGIN, AnthropicRetrieval,
    BASE_RECORD, ClaudeCostume,
};
use super::claude_cch::{attest_claude_oauth_cch, claude_oauth_billing_header};
use crate::auth::CompatibilityDrift;
use crate::auth::custody::{
    CredentialCustodian, CustodyError, CustodySlot, PinPath, PinQuery, RefreshRequest, UpstreamPin,
};
use crate::codec::LowerError;
use crate::dispatch::Client;
use crate::dispatch::DispatchGuard;
use crate::registry::models::{self, ClaudeOAuthRow, ModelRow, ModelTable};
use crate::registry::{
    Api, AuthSpec, Compat, HeaderList, MessagesCompat, RecordSpec, RequestCx, RouteHooks, RouteSpec,
};
use crate::seam::{self, ConnectOptions, OpenRequest};
use crate::transport::{Headers, RouteTransport};

/// Exact route identity, isolated from the API-key `anthropic.platform`.
pub const CLAUDE_OAUTH_ROUTE_ID: &str = "anthropic.claude_oauth";
/// Protocol identity shared with the Messages codec.
pub const CLAUDE_OAUTH_PROTOCOL_ID: &str = "anthropic.messages";
/// The compiled compatibility profile and stored-credential profile.
pub const CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID: &str =
    "anthropic.claude.oauth.compat.2026-09-22.r2";
/// Source revision of the reviewed Claude Code capture.
pub const CLAUDE_OAUTH_SOURCE_REVISION: &str = "claude-oauth.2026-09-22.v3";
const CLAUDE_OAUTH_NOTICE_REVISION: &str = "anthropic.claude.oauth.notice.2026-08-20.r1";
/// Kill-switch revision for Claude OAuth compatibility.
pub const CLAUDE_OAUTH_KILL_SWITCH_REVISION: &str = "anthropic.claude.oauth.kill.2026-08-20.r1";
/// Adapter revision for Claude OAuth lowering.
pub const CLAUDE_OAUTH_ADAPTER_REVISION: &str = "anthropic.claude.oauth.2026-11-15.v10";
const CLAUDE_OAUTH_REVIEWED_AT_UNIX: u64 = 1_796_947_200;
/// Observed Claude Code second system block.
pub const CLAUDE_OAUTH_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
/// The OAuth Messages path, including its required beta query.
pub const CLAUDE_OAUTH_MESSAGES_PATH: &str = "/v1/messages?beta=true";
/// Claude Code 2.1.341 Messages `User-Agent`.
pub const CLAUDE_OAUTH_MESSAGES_USER_AGENT: &str = "claude-cli/2.1.341 (external, cli)";
/// The `anthropic-beta` of a model with neither extra flag.
pub const CLAUDE_OAUTH_BASELINE_BETAS: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05,tool-provenance-2026-10-26,thinking-token-count-2026-05-13,advanced-tool-use-2025-11-20,mid-conversation-system-clear-at-2026-08-21,effort-2025-11-24,thinking-binding-controls-2026-08-01,thinking-display-updates-2026-08-18,extended-cache-ttl-2025-04-11,cache-diagnosis-2026-04-07";
/// The Stainless headers of a first Claude Code 2.1.341 attempt, in order.
const STAINLESS: [(&str, &str); 5] = [
    ("x-stainless-package-version", "0.128.0"),
    ("x-stainless-retry-count", "0"),
    ("x-stainless-runtime", "node"),
    ("x-stainless-runtime-version", "v26.12.1"),
    ("x-stainless-timeout", "600"),
];
/// The wire identity key of the authenticated account UUID.
pub const CLAUDE_ACCOUNT_UUID_IDENTITY: &str = "claude_account_uuid";
/// The wire identity key of the installation's device id.
pub const CLAUDE_DEVICE_ID_IDENTITY: &str = "claude_device_id";
const USAGE_PATH: &str = "/api/oauth/usage";
const PROFILE_PATH: &str = "/api/oauth/profile";
const OTHER_MAX_OUTPUT_TOKENS: u32 = 64_000;
/// The reference envelope's evidence lifetime, independent of the pin review.
const ADMISSION_TTL_SECONDS: u64 = 90 * 86_400;

/// The subscription's credential header.
pub const CLAUDE_CREDENTIAL_HEADERS: &[&str] = &["authorization"];
/// Every URL a Claude login may reach.
pub const CLAUDE_UPSTREAM_PINS: &[UpstreamPin] = &[
    UpstreamPin {
        origin: ANTHROPIC_PLATFORM_ORIGIN,
        method: "POST",
        path: PinPath::Exact(ANTHROPIC_MESSAGES_PATH),
        query: PinQuery::Exact("beta=true"),
        credential_headers: CLAUDE_CREDENTIAL_HEADERS,
        pool_inference: true,
    },
    UpstreamPin {
        origin: ANTHROPIC_PLATFORM_ORIGIN,
        method: "GET",
        path: PinPath::Exact(USAGE_PATH),
        query: PinQuery::None,
        credential_headers: CLAUDE_CREDENTIAL_HEADERS,
        pool_inference: false,
    },
    UpstreamPin {
        origin: ANTHROPIC_PLATFORM_ORIGIN,
        method: "GET",
        path: PinPath::Exact(PROFILE_PATH),
        query: PinQuery::None,
        credential_headers: CLAUDE_CREDENTIAL_HEADERS,
        pool_inference: false,
    },
];

/// The Claude subscription row.
pub static SPEC: RouteSpec = RouteSpec {
    route: CLAUDE_OAUTH_ROUTE_ID,
    protocol: CLAUDE_OAUTH_PROTOCOL_ID,
    account_kind: "claude",
    api: Api::Messages,
    origin: ANTHROPIC_PLATFORM_ORIGIN,
    path: CLAUDE_OAUTH_MESSAGES_PATH,
    auth: AuthSpec::OAuth(&crate::oauth::claude::Claude),
    pins: CLAUDE_UPSTREAM_PINS,
    compat: Compat::Messages(MessagesCompat {
        omit_disabled_thinking: true,
        thinking_display: Some("updates"),
        system_prefixes: &[CLAUDE_OAUTH_IDENTITY],
        metadata_user_id: true,
        context_management: true,
        diagnostics: true,
        output_cap_from_model_default: true,
        ..crate::codec::messages::ANTHROPIC
    }),
    hooks: RouteHooks {
        headers,
        finalize_body: Some(finalize_body),
        classify_error: Some(classify_error),
        wrapped_overload: false,
        untyped_stream: false,
        input_tokens: None,
    },
    record: RecordSpec {
        lowering_revision: "anthropic.claude.oauth.lowering.2026-10-09.v12",
        wire_domain: b"plakous-anthropic/claude-oauth-messages-wire-v1",
        missing_measurement: Some("Claude OAuth context measurement is unavailable"),
        ..BASE_RECORD
    },
    // The advisory 90-day re-review window of a subscription profile.
    review_due_unix: CLAUDE_OAUTH_REVIEWED_AT_UNIX + 90 * 86_400,
};

/// Stainless arch label matching the official CLI. A hosted line presents
/// the Linux `x86_64` gateway's reference client.
#[must_use]
pub fn claude_oauth_stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        _ if cfg!(target_arch = "wasm32") => "x64",
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Stainless OS label matching the official CLI.
#[must_use]
pub fn claude_oauth_stainless_os() -> &'static str {
    match std::env::consts::OS {
        _ if cfg!(target_arch = "wasm32") => "Linux",
        "linux" => "Linux",
        "macos" => "MacOS",
        "windows" => "Windows",
        other => other,
    }
}

/// Claude Code's costume headers, from `anthropic-beta` through the
/// Stainless timeout, in capture order.
fn costume(spec: &RouteSpec, model: &str, headers: &mut HeaderList) -> Result<(), LowerError> {
    headers.push(spec, "anthropic-beta", claude_oauth_beta_header(model))?;
    headers.push(spec, "user-agent", CLAUDE_OAUTH_MESSAGES_USER_AGENT)?;
    headers.push(spec, "anthropic-dangerous-direct-browser-access", "true")?;
    headers.push(spec, "x-app", "cli")?;
    headers.push(spec, "x-stainless-arch", claude_oauth_stainless_arch())?;
    headers.push(spec, "x-stainless-lang", "js")?;
    headers.push(spec, "x-stainless-os", claude_oauth_stainless_os())?;
    for (name, value) in STAINLESS {
        headers.push(spec, name, value)?;
    }
    Ok(())
}

fn headers(cx: &RequestCx<'_>, headers: &mut HeaderList) -> Result<(), LowerError> {
    let session = cx
        .context
        .cache_affinity()
        .map(plakous_model::ModelCacheAffinity::session)
        .ok_or_else(|| {
            LowerError::invalid("Claude OAuth requires a runtime logical session identity")
        })?;
    headers.credentials_here();
    costume(cx.spec, cx.model, headers)?;
    // One id per call, from the runtime's attempt identity.
    let attempt = cx.plan.request().metadata().attempt_id().to_string();
    headers.push(cx.spec, "x-client-request-id", &attempt)?;
    headers.push(cx.spec, "x-claude-code-session-id", &session.to_string())?;
    headers.push(cx.spec, "anthropic-version", ANTHROPIC_API_VERSION)?;
    headers.push(cx.spec, "content-type", "application/json")?;
    headers.push(cx.spec, "accept", "application/json")
}

/// Refuses what the subscription does not admit, then prepends the billing
/// block and attests its `cch` over the final bytes.
#[allow(
    clippy::needless_pass_by_value,
    reason = "the finalize hook hands over the lowered body"
)]
fn finalize_body(cx: &RequestCx<'_>, body: Vec<u8>) -> Result<Vec<u8>, LowerError> {
    let refuse = |message| {
        Err(LowerError::new(
            ModelPreparationErrorKind::Projection,
            message,
        ))
    };
    let request = cx.plan.request();
    let disabled = matches!(request.reasoning(), ReasoningPolicy::Disabled);
    match cx.model {
        "claude-fable-5-2" if disabled => {
            return refuse("Claude Fable 5.2 requires adaptive thinking");
        }
        "claude-opus-5-5" | "claude-sonnet-5-5" | "claude-haiku-5-5" if disabled => {
            return refuse("Claude 5.5 requires adaptive thinking");
        }
        "claude-sonnet-5-5"
            if matches!(
                request.tool_choice(),
                ToolChoice::Required | ToolChoice::Specific(_)
            ) =>
        {
            return refuse("Claude Sonnet 5.5 OAuth does not admit forced tool choice");
        }
        _ => {}
    }
    let billing = claude_oauth_billing_header(
        cx.lineage,
        cx.plan,
        cx.context.previous_response_metadata(),
        cx.context.turn_position(),
    );
    // Claude Code writes `type` before `text`; the cch hash covers these bytes.
    let text = serde_json::to_string(&billing)
        .map_err(|_| LowerError::invalid("the billing block could not be encoded"))?;
    let block = format!(r#"{{"type":"text","text":{text}}}"#).into_bytes();
    let marker = b"\"system\":[";
    let at = body
        .windows(marker.len())
        .position(|window| window == marker)
        .ok_or_else(|| LowerError::invalid("Claude OAuth requires a system prompt"))?
        + marker.len();
    let mut out = Vec::with_capacity(body.len() + block.len() + 1);
    out.extend_from_slice(&body[..at]);
    out.extend_from_slice(&block);
    out.push(b',');
    out.extend_from_slice(&body[at..]);
    attest_claude_oauth_cch(&mut out).map_err(LowerError::invalid)?;
    Ok(out)
}

/// A 400 naming one of this build's betas as unknown is compatibility drift,
/// never retried.
fn classify_error(model: &str, status: u16, headers: &Headers, body: &[u8]) -> Option<ModelError> {
    if unknown_beta(status, body) {
        return Some(crate::dispatch::errors::compatibility_drift(
            &CompatibilityDrift::UnknownBeta,
            "Claude",
        ));
    }
    let rate_limited = status == 429
        && serde_json::from_slice::<serde_json::Value>(body).map_or(true, |document| {
            document["error"]["type"]
                .as_str()
                .is_none_or(|kind| kind == "rate_limit_error")
        });
    if !rate_limited {
        return None;
    }
    let pairs = headers.iter().collect::<Vec<_>>();
    // The claim names the Fable family's included weekly window, which its
    // models are taken to share; it attests exhausted quota, not a transient
    // rate limit. On another family it establishes nothing and the 429 stays
    // a rate limit.
    let notice = if claude_enrollment(model).is_some_and(|row| row.family == FABLE_FAMILY)
        && single(&pairs, CLAIM) == Some(b"seven_day_overage_included")
    {
        "You've reached your Fable limit.".to_owned()
    } else {
        subscription_limit_notice(&pairs)?
    };
    Some(ModelError::new(
        plakous_model::ModelErrorKind::QuotaExceeded,
        notice,
    ))
}

const CLAIM: &str = "anthropic-ratelimit-unified-representative-claim";
/// The enrolled family whose included weekly window the overage claim names.
const FABLE_FAMILY: &str = "claude-5-fable";
/// Keeps provider-controlled timestamps inside the HTTP-date formatter's range.
const MAX_RESET_SECONDS: u64 = 253_402_300_799;

type HeaderPairs<'a> = [(
    &'a crate::transport::HeaderName,
    &'a crate::transport::HeaderValue,
)];

fn values<'a>(
    headers: &'a HeaderPairs<'a>,
    name: &'a str,
) -> impl Iterator<Item = &'a [u8]> + Clone {
    headers
        .iter()
        .filter(move |(candidate, _)| candidate.as_str() == name)
        .map(|(_, value)| value.as_bytes())
}

/// The value of a header that occurs exactly once.
fn single<'a>(headers: &'a HeaderPairs<'a>, name: &'a str) -> Option<&'a [u8]> {
    let mut found = values(headers, name);
    let value = found.next()?;
    found.next().is_none().then_some(value)
}

/// The operator notice for a 429 whose unified headers attest a rejected
/// subscription window, as the reviewed native client reads them. A
/// duplicated, unknown or missing attestation, or a request the account's
/// usage credits still admit, establishes nothing.
fn subscription_limit_notice(headers: &HeaderPairs<'_>) -> Option<String> {
    if single(headers, "anthropic-ratelimit-unified-status")? != b"rejected" {
        return None;
    }
    let name = match single(headers, CLAIM)? {
        b"five_hour" => "session limit",
        b"seven_day" => "weekly limit",
        b"seven_day_opus" => "Opus limit",
        b"seven_day_sonnet" => "Sonnet limit",
        _ => return None,
    };
    let mut overage = values(headers, "anthropic-ratelimit-unified-overage-status");
    if overage.clone().count() > 1
        || overage
            .next()
            .is_some_and(|status| matches!(status, b"allowed" | b"allowed_warning"))
    {
        return None;
    }
    #[cfg(target_arch = "wasm32")]
    let now = plakous_model::local_runtime::wall_now().map(|now| now.seconds());
    #[cfg(not(target_arch = "wasm32"))]
    let now = Some(plakous_model::SystemClock.now().seconds());
    let resets_at = single(headers, "anthropic-ratelimit-unified-reset")
        .and_then(|value| std::str::from_utf8(value).ok())
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds <= MAX_RESET_SECONDS && now.is_some_and(|now| *seconds > now))
        .and_then(|seconds| {
            std::time::SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(seconds))
        });
    Some(resets_at.map_or_else(
        || format!("You've hit your Claude {name}; try again after it resets, or switch to another Claude account."),
        |time| format!(
            "You've hit your Claude {name}; try again after {}, or switch to another Claude account.",
            httpdate::fmt_http_date(time)
        ),
    ))
}

fn unknown_beta(status: u16, body: &[u8]) -> bool {
    if status != 400 || body.len() > 64 * 1024 {
        return false;
    }
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let error = &document["error"];
    let Some(rejected) = (error["type"] == "invalid_request_error")
        .then(|| error["message"].as_str())
        .flatten()
        .and_then(|message| message.strip_prefix("Unexpected value(s) "))
        .and_then(|rest| rest.split_once(" for the `anthropic-beta` header"))
    else {
        return false;
    };
    let ours = |value: &str| {
        enrollments().any(|row| row.anthropic_beta.split(',').any(|beta| beta == value))
            || CLAUDE_OAUTH_BASELINE_BETAS
                .split(',')
                .any(|beta| beta == value)
    };
    rejected
        .0
        .split('`')
        .enumerate()
        .any(|(index, value)| index % 2 == 1 && ours(value))
}

fn enrollments() -> impl Iterator<Item = &'static ClaudeOAuthRow> {
    models::bundled()
        .into_iter()
        .flat_map(|tables| tables.rows(ModelTable::ClaudeOAuth))
        .filter_map(|row| match row {
            ModelRow::ClaudeOAuth(row) => Some(row),
            _ => None,
        })
}

/// The enrolled row for `model`.
#[must_use]
pub fn claude_enrollment(model: &str) -> Option<&'static ClaudeOAuthRow> {
    enrollments().find(|row| row.id == model)
}

/// Every enrolled model, in picker order.
pub fn claude_oauth_enrolled_models() -> impl Iterator<Item = &'static str> {
    enrollments().map(|row| row.id.as_str())
}

/// The adaptive-thinking efforts of an enrolled model; none otherwise.
#[must_use]
pub fn claude_oauth_reasoning_effort_options(model: &str) -> &'static [ReasoningEffort] {
    claude_enrollment(model).map_or(&[], |row| row.efforts.as_slice())
}

/// The exact `anthropic-beta` for `model`; the baseline when not enrolled.
#[must_use]
pub fn claude_oauth_beta_header(model: &str) -> &'static str {
    claude_enrollment(model).map_or(CLAUDE_OAUTH_BASELINE_BETAS, |row| &row.anthropic_beta)
}

/// The reviewed output ceiling; unknown ids fail closed to 64,000.
#[must_use]
pub fn claude_max_output_tokens(model: &str) -> u32 {
    claude_enrollment(model).map_or(OTHER_MAX_OUTPUT_TOKENS, |row| row.max_tokens)
}

/// Whether `value` is a canonical lowercase, non-nil UUID.
#[must_use]
pub fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value != "00000000-0000-0000-0000-000000000000"
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

/// The installation's application-owned Claude device id.
#[derive(Clone, Eq, PartialEq)]
pub struct ClaudeClientDeviceId(String);

impl ClaudeClientDeviceId {
    /// Validates 64 lowercase hex digits.
    ///
    /// # Errors
    /// Refuses any other value.
    pub fn new(value: impl Into<String>) -> Result<Self, ClaudeNativeAuthError> {
        let value = value.into();
        if value.len() != 64
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ClaudeNativeAuthError::InvalidStoredCredential);
        }
        Ok(Self(value))
    }

    /// The lowercase hex value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ClaudeClientDeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaudeClientDeviceId(<redacted>)")
    }
}

/// The compiled Claude compatibility profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClaudeSubscriptionIntegrationProfile;

impl ClaudeSubscriptionIntegrationProfile {
    /// The profile id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID
    }

    /// The reviewed source revision.
    #[must_use]
    pub const fn source_revision(self) -> &'static str {
        CLAUDE_OAUTH_SOURCE_REVISION
    }

    /// The notice revision a consent names.
    #[must_use]
    pub const fn notice_revision(self) -> &'static str {
        CLAUDE_OAUTH_NOTICE_REVISION
    }

    /// When the pins were reviewed, in Unix seconds.
    #[must_use]
    pub const fn reviewed_at(self) -> u64 {
        CLAUDE_OAUTH_REVIEWED_AT_UNIX
    }

    /// When the pins are due for review; advisory.
    #[must_use]
    pub const fn review_due_at(self) -> u64 {
        SPEC.review_due_unix
    }

    /// The kill-switch revision.
    #[must_use]
    pub const fn kill_switch_revision(self) -> &'static str {
        CLAUDE_OAUTH_KILL_SWITCH_REVISION
    }

    /// Whether this build's profile is killed.
    #[must_use]
    pub const fn is_killed(self) -> bool {
        false
    }
}

/// An operator's exact acceptance of this build's Claude profile.
#[derive(Clone, Copy)]
pub struct ClaudeCompatibilityAcceptance(());

impl ClaudeCompatibilityAcceptance {
    /// Accepts exactly this build's pinned revisions.
    ///
    /// # Errors
    /// Refuses any other revision.
    pub fn accept_exact(
        profile_id: &str,
        source_revision: &str,
        notice_revision: &str,
        kill_switch_revision: &str,
        _accepted_at: Timestamp,
    ) -> Result<Self, ClaudeNativeAuthError> {
        let profile = ClaudeSubscriptionIntegrationProfile;
        if (
            profile_id,
            source_revision,
            notice_revision,
            kill_switch_revision,
        ) != (
            profile.id(),
            profile.source_revision(),
            profile.notice_revision(),
            profile.kill_switch_revision(),
        ) {
            return Err(ClaudeNativeAuthError::CompatibilityNotAccepted);
        }
        Ok(Self(()))
    }
}

impl std::fmt::Debug for ClaudeCompatibilityAcceptance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClaudeCompatibilityAcceptance(<exact pinned revision>)")
    }
}

/// Why a Claude subscription operation refused. Nothing was sent upstream
/// unless the variant says so.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClaudeNativeAuthError {
    /// The acceptance names another revision.
    #[error("the Claude compatibility notice was not accepted")]
    CompatibilityNotAccepted,
    /// The model is not enrolled or the login is not ready.
    #[error("the Claude login or model is not ready")]
    NotReady,
    /// The custodian holds no authenticated account identity.
    #[error("the Claude account identity is unavailable")]
    AccountIdentityUnavailable,
    /// A stored or custodied credential value is invalid.
    #[error("the stored Claude credential is invalid")]
    InvalidStoredCredential,
    /// The custodian refused.
    #[error(transparent)]
    Custody(#[from] CustodyError),
    /// The private store refused.
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Store(#[from] crate::auth::PrivateStoreError),
    /// The route could not be opened.
    #[error(transparent)]
    Connect(#[from] seam::ConnectError),
    /// The login exchange refused.
    #[error(transparent)]
    Login(crate::oauth::OAuthError),
}

/// One pending paste-code Claude login.
#[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
pub struct ClaudeOAuthLogin {
    core: Arc<crate::oauth::OAuthCore>,
    attempt: crate::oauth::pkce::Attempt,
    url: String,
    state: String,
    replacement: crate::auth::LoginReplacement,
}

#[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
impl ClaudeOAuthLogin {
    /// The authorize URL the operator opens.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.url
    }

    /// Which provider account this login may replace in a signed-in slot.
    pub fn set_replacement(&mut self, replacement: crate::auth::LoginReplacement) {
        self.replacement = replacement;
    }

    /// Checks a paste without consuming the attempt.
    ///
    /// # Errors
    /// Refuses input that names no code for this attempt's state.
    pub fn validate_authorization_input(&self, input: &str) -> Result<(), ClaudeNativeAuthError> {
        crate::oauth::pkce::parse_claude_oauth_authorization_input(input, &self.state)
            .map(|_| ())
            .ok_or(ClaudeNativeAuthError::Login(
                crate::oauth::OAuthError::Malformed,
            ))
    }

    /// Exchanges the pasted code and commits the login.
    ///
    /// # Errors
    /// Refuses a bad paste, a failed exchange and a refused commit.
    pub async fn complete(
        self,
        input: &str,
    ) -> Result<crate::auth::custody::AccountFacts, ClaudeNativeAuthError> {
        let authorization = self
            .attempt
            .pasted(input)
            .map_err(ClaudeNativeAuthError::Login)?;
        Ok(self
            .core
            .begin_login()
            .await?
            .complete(authorization, self.replacement)
            .await?)
    }
}

/// Resolves enrolled Claude models over any custodian of a Claude login:
/// local custody, or a credential gateway's.
pub struct ClaudeNativeAuthManager {
    custody: Custody,
    slot: CustodySlot,
    #[cfg(not(target_arch = "wasm32"))]
    client: Option<Client>,
    gate: Option<Arc<dyn SubscriptionRequestGate>>,
    scope: Option<String>,
    clock: Arc<dyn Clock>,
}

/// A remote custodian asked to refresh only when the access token is due.
struct DueOnly {
    inner: Arc<dyn CredentialCustodian>,
    clock: Arc<dyn Clock>,
}

impl CredentialCustodian for DueOnly {
    fn facts<'a>(
        &'a self,
        slot: &'a CustodySlot,
    ) -> crate::auth::custody::CustodyFuture<'a, crate::auth::custody::AccountFacts> {
        self.inner.facts(slot)
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> crate::auth::custody::CustodyFuture<'a, crate::auth::custody::AccountFacts> {
        Box::pin(async move {
            if let RefreshRequest::IfDue { expected } = request {
                use crate::oauth::OAuthProvider as _;
                let facts = self.inner.facts(slot).await?;
                let due = self
                    .clock
                    .now()
                    .seconds()
                    .saturating_add(crate::oauth::claude::Claude.refresh_lead().as_secs());
                let current = facts.expected_fence() == Some(expected)
                    && facts
                        .access_expires_at_unix_ms
                        .is_some_and(|expiry| expiry / 1000 > due);
                if current {
                    return Ok(facts);
                }
            }
            self.inner.refresh(slot, request).await
        })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a crate::auth::custody::ExpectedFence,
    ) -> crate::auth::custody::CustodyFuture<'a, crate::auth::custody::CredentialFields> {
        self.inner.fields(slot, expected)
    }
}

/// Who holds the login.
enum Custody {
    /// Another custodian, such as a credential gateway.
    Remote(Arc<dyn CredentialCustodian>),
    /// This process's own store, through the OAuth core.
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    Local(Arc<crate::oauth::OAuthCore>),
}

impl ClaudeNativeAuthManager {
    /// A resolver over `custodian`'s `slot`.
    #[must_use]
    pub fn new(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            custody: Custody::Remote(custodian),
            slot,
            #[cfg(not(target_arch = "wasm32"))]
            client: None,
            gate: None,
            scope: None,
            clock,
        }
    }

    /// A resolver over a custodied login under an exact acceptance; `client`
    /// reaches the login's control plane (usage reads).
    ///
    /// # Errors
    /// Never today; kept fallible for the hosts that call it.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the hosts await this constructor"
    )]
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        _acceptance: ClaudeCompatibilityAcceptance,
    ) -> Result<Self, ClaudeNativeAuthError> {
        let mut manager = Self::new(custodian, slot, Arc::new(plakous_model::SystemClock));
        manager.client = Some(client);
        Ok(manager)
    }

    /// A resolver over a gateway-custodied login under an exact acceptance.
    ///
    /// # Errors
    /// Never today; kept fallible for the hosts that call it.
    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the hosts await this constructor"
    )]
    pub async fn gateway_custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        _acceptance: ClaudeCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ClaudeNativeAuthError> {
        Ok(Self::new(custodian, slot, clock))
    }

    /// The custodian of the login.
    #[must_use]
    pub fn custodian(&self) -> Arc<dyn CredentialCustodian> {
        match &self.custody {
            Custody::Remote(custodian) => Arc::clone(custodian),
            #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
            Custody::Local(core) => Arc::new(crate::oauth::OAuthCustodian::new(Arc::clone(core))),
        }
    }

    /// The custodian requests dispatch through. A remote custodian answers
    /// `IfDue` with a round trip even when nothing is due, so it is asked
    /// only once the token is within the refresh lead, the same rule the
    /// local core applies.
    fn dispatch_custodian(&self) -> Arc<dyn CredentialCustodian> {
        match &self.custody {
            Custody::Remote(custodian) => Arc::new(DueOnly {
                inner: Arc::clone(custodian),
                clock: Arc::clone(&self.clock),
            }),
            #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
            Custody::Local(_) => self.custodian(),
        }
    }

    /// The login's custody slot.
    #[must_use]
    pub const fn slot(&self) -> &CustodySlot {
        &self.slot
    }

    /// Rebuilds a local core while this manager is its only holder.
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    fn local(
        mut self,
        update: impl FnOnce(crate::oauth::OAuthCore) -> crate::oauth::OAuthCore,
    ) -> Self {
        if let Custody::Local(core) = self.custody {
            self.custody = Custody::Local(match Arc::try_unwrap(core) {
                Ok(core) => Arc::new(update(core)),
                Err(core) => core,
            });
        }
        self
    }

    /// Meters every inference request, and a local login's refreshes,
    /// through `gate`.
    #[must_use]
    pub fn with_subscription_request_gate(
        mut self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Self {
        #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
        {
            let refresh = Arc::clone(&gate);
            self = self.local(|core| core.with_gate(refresh));
        }
        self.gate = Some(gate);
        self
    }

    /// Binds the credential authority to the operator's account scope.
    #[must_use]
    pub fn with_credential_source_scope(mut self, scope: String) -> Self {
        #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
        {
            let local = scope.clone();
            self = self.local(|core| core.with_source_scope(local));
        }
        self.scope = Some(scope);
        self
    }

    /// The login's current facts.
    ///
    /// # Errors
    /// Returns the custodian's refusal.
    pub async fn facts(&self) -> Result<crate::auth::custody::AccountFacts, ClaudeNativeAuthError> {
        Ok(self.custodian().facts(&self.slot).await?)
    }

    /// Refreshes the current grant as if a request had been refused with it.
    ///
    /// # Errors
    /// Returns the custodian's refusal, or `NotReady` when no login is held.
    pub async fn refresh_after_rejection(&self) -> Result<(), ClaudeNativeAuthError> {
        let custodian = self.custodian();
        let facts = custodian.facts(&self.slot).await?;
        let rejected = facts
            .expected_fence()
            .ok_or(ClaudeNativeAuthError::NotReady)?;
        let request = RefreshRequest::AfterRejection {
            rejected,
            selection_epoch_digest: facts.selection_epoch_digest,
        };
        custodian.refresh(&self.slot, request).await?;
        Ok(())
    }

    /// Claude Code's `/usage` and `/profile` reads over the login's
    /// control-plane client.
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    pub async fn subscription_usage(&self) -> plakous_model::SubscriptionUsageRead {
        let Some(client) = &self.client else {
            return plakous_model::SubscriptionUsageRead::Unavailable {
                observed_at: self.clock.now(),
                reason: plakous_model::SubscriptionUsageUnavailable::Unqualified,
            };
        };
        crate::oauth::usage::subscription_usage(client, self.custodian().as_ref(), &self.slot).await
    }

    /// Opens this process's own Claude login: `slot` of the store at
    /// `path`, refreshed and read over `client`, under an exact acceptance.
    ///
    /// # Errors
    /// Refuses a store that cannot be opened and an invalid device id.
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    pub fn open_selected_slot(
        path: impl Into<std::path::PathBuf>,
        slot: crate::auth::CredentialSlotId,
        custody: CustodySlot,
        client: Client,
        _acceptance: ClaudeCompatibilityAcceptance,
        device: &ClaudeClientDeviceId,
    ) -> Result<Self, ClaudeNativeAuthError> {
        let profile = crate::auth::SubscriptionIntegrationProfileId::new(
            CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
        )
        .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?;
        let store = crate::auth::PrivateCredentialStore::open_slot(path, profile, slot)?;
        let core = crate::oauth::OAuthCore::new(custody.clone(), store, client.clone())?
            .with_device_id(device.as_str().to_owned())?;
        Ok(Self {
            custody: Custody::Local(Arc::new(core)),
            slot: custody,
            client: Some(client),
            gate: None,
            scope: None,
            clock: Arc::new(plakous_model::SystemClock),
        })
    }

    /// Starts a paste-code login for this process's own store.
    ///
    /// # Errors
    /// `NotReady` under another custodian.
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    pub fn begin_login(&self) -> Result<ClaudeOAuthLogin, ClaudeNativeAuthError> {
        let Custody::Local(core) = &self.custody else {
            return Err(ClaudeNativeAuthError::NotReady);
        };
        let attempt = crate::oauth::pkce::Attempt::paste(&crate::oauth::claude::Claude)
            .map_err(ClaudeNativeAuthError::Login)?;
        let url = attempt.authorization_url().expose_secret().to_owned();
        let state = url::Url::parse(&url)
            .ok()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(key, _)| key == "state")
                    .map(|(_, value)| value.into_owned())
            })
            .ok_or(ClaudeNativeAuthError::InvalidStoredCredential)?;
        Ok(ClaudeOAuthLogin {
            core: Arc::clone(core),
            attempt,
            url,
            state,
            replacement: crate::auth::LoginReplacement::AnyAccount,
        })
    }

    /// Signs this process's own login out; Claude has no revoke endpoint.
    ///
    /// # Errors
    /// `NotReady` without a login or under another custodian, and the
    /// store's refusal.
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    pub async fn revoke(&self) -> Result<(), ClaudeNativeAuthError> {
        let Custody::Local(core) = &self.custody else {
            return Err(ClaudeNativeAuthError::NotReady);
        };
        let facts = core.facts(&self.slot).await?;
        let expected = facts
            .expected_fence()
            .ok_or(ClaudeNativeAuthError::NotReady)?;
        core.revoke(&self.slot, &expected).await?;
        Ok(())
    }

    /// Refreshes the login when its access token is due.
    ///
    /// # Errors
    /// Returns the custodian's refusal.
    pub async fn refresh_if_needed(&self) -> Result<(), ClaudeNativeAuthError> {
        let custodian = self.custodian();
        let facts = custodian.facts(&self.slot).await?;
        if let Some(expected) = facts.expected_fence() {
            custodian
                .refresh(&self.slot, RefreshRequest::IfDue { expected })
                .await?;
        }
        Ok(())
    }

    /// Resolves one enrolled model for Messages dispatch over `client`.
    ///
    /// # Errors
    /// Requires a ready login with its account identity and an enrolled model.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn resolve_model(
        &self,
        model: &str,
        client: Client,
        lineage: SessionLineage,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            RuntimeModelAuthority,
            ResolvedModelDescriptor,
        ),
        ClaudeNativeAuthError,
    > {
        let resolved = self
            .open(model, RouteTransport::with_client(client), lineage)
            .await?;
        Ok((resolved.0, resolved.1, resolved.2))
    }

    /// [`Self::resolve_model`] with the hosted-retrieval port on the same
    /// route, account and model, for the logical session `session_id`.
    ///
    /// # Errors
    /// As [`Self::resolve_model`].
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn resolve_model_with_retrieval(
        &self,
        model: &str,
        client: Client,
        lineage: SessionLineage,
        session_id: plakous_model::SessionId,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            RuntimeModelAuthority,
            ResolvedModelDescriptor,
            AnthropicRetrieval,
        ),
        ClaudeNativeAuthError,
    > {
        let transport = RouteTransport::with_client(client.clone());
        self.with_retrieval(model, transport, client, lineage, session_id)
            .await
    }

    /// As [`Self::resolve_model_with_retrieval`] on a hosted line: inference
    /// and side requests relay through the gateway's `transport`.
    ///
    /// # Errors
    /// As [`Self::resolve_model`], and `NotReady` for a transport that is not
    /// a gateway's.
    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn resolve_model_with_gateway(
        &self,
        model: &str,
        transport: &RouteTransport,
        lineage: SessionLineage,
        session_id: plakous_model::SessionId,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            RuntimeModelAuthority,
            ResolvedModelDescriptor,
            AnthropicRetrieval,
        ),
        ClaudeNativeAuthError,
    > {
        let client = Client::relayed_route(
            transport,
            crate::transport::Limits::for_streaming_inference(),
        )
        .ok_or(ClaudeNativeAuthError::NotReady)?;
        self.with_retrieval(model, transport.clone(), client, lineage, session_id)
            .await
    }

    async fn with_retrieval(
        &self,
        model: &str,
        transport: RouteTransport,
        client: Client,
        lineage: SessionLineage,
        session_id: plakous_model::SessionId,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            RuntimeModelAuthority,
            ResolvedModelDescriptor,
            AnthropicRetrieval,
        ),
        ClaudeNativeAuthError,
    > {
        let (route_model, authority, descriptor, identity) =
            self.open(model, transport.clone(), lineage).await?;
        let device = identity
            .get(CLAUDE_DEVICE_ID_IDENTITY)
            .ok_or(ClaudeNativeAuthError::AccountIdentityUnavailable)?;
        let account = identity
            .get(CLAUDE_ACCOUNT_UUID_IDENTITY)
            .ok_or(ClaudeNativeAuthError::AccountIdentityUnavailable)?;
        let user_id = serde_json::json!({
            "device_id": device,
            "account_uuid": account,
            "session_id": session_id.to_string(),
        })
        .to_string();
        let mut headers = HeaderList::new();
        costume(&SPEC, model, &mut headers)
            .and_then(|()| headers.push(&SPEC, "x-claude-code-session-id", &session_id.to_string()))
            .and_then(|()| headers.push(&SPEC, "anthropic-version", ANTHROPIC_API_VERSION))
            .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?;
        let guard = DispatchGuard::new(
            self.dispatch_custodian(),
            self.slot.clone(),
            self.gate.clone(),
        );
        let effort = (!claude_oauth_reasoning_effort_options(model).is_empty()).then_some("low");
        let retrieval = AnthropicRetrieval::new(&SPEC, client, &transport, guard, model, effort)
            .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?
            .claude(ClaudeCostume { lineage, user_id }, headers);
        Ok((route_model, authority, descriptor, retrieval))
    }

    async fn open(
        &self,
        model: &str,
        transport: RouteTransport,
        lineage: SessionLineage,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            RuntimeModelAuthority,
            ResolvedModelDescriptor,
            std::collections::BTreeMap<String, String>,
        ),
        ClaudeNativeAuthError,
    > {
        let row = claude_enrollment(model).ok_or(ClaudeNativeAuthError::NotReady)?;
        let max_output = std::num::NonZeroU32::new(row.request_max_tokens)
            .ok_or(ClaudeNativeAuthError::NotReady)?;
        let custodian = self.dispatch_custodian();
        let facts = custodian.facts(&self.slot).await?;
        let uuid = facts
            .wire_identity
            .get(CLAUDE_ACCOUNT_UUID_IDENTITY)
            .filter(|uuid| canonical_uuid(uuid))
            .ok_or(ClaudeNativeAuthError::AccountIdentityUnavailable)?;
        let (account_binding, credential_authority) =
            claude_route_bindings(uuid, self.scope.as_deref())?;
        let now = self.clock.now();
        let authority_class =
            RuntimeModelAuthority::authority_class_for(account_binding, credential_authority)
                .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?;
        let descriptor = descriptor(row, authority_class, now)
            .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?;
        let (route_model, authority) = seam::open(
            OpenRequest {
                route: CLAUDE_OAUTH_ROUTE_ID.to_owned(),
                model: model.to_owned(),
                descriptor: descriptor.clone(),
                custodian,
                slot: self.slot.clone(),
                gate: self.gate.clone(),
                transport,
                clock: Arc::clone(&self.clock),
                account_binding,
                credential_authority,
                max_output,
                extensions: serde_json::Map::new(),
            },
            &ConnectOptions {
                lineage,
                authority_valid_for: Some(ADMISSION_TTL_SECONDS),
                ..ConnectOptions::default()
            },
        )
        .await?;
        Ok((route_model, authority, descriptor, facts.wire_identity))
    }
}

/// The account and credential-authority bindings a session binds to, for
/// `account` under an optional operator account `scope`.
fn claude_route_bindings(
    account: &str,
    scope: Option<&str>,
) -> Result<(Digest, Digest), ClaudeNativeAuthError> {
    let digest = |parts: &[&[u8]]| {
        Digest::sha256(DigestDomain::ModelBinding, 1, parts)
            .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)
    };
    let account_binding = digest(&[b"claude-oauth-provider-account", account.as_bytes()])?;
    let mut credential = digest(&[
        b"claude-oauth-provider-account-credential",
        account.as_bytes(),
    ])?;
    if let Some(scope) = scope {
        credential = digest(&[
            credential.bytes(),
            b"plak.account-scope.v1",
            scope.as_bytes(),
        ])?;
    }
    Ok((account_binding, credential))
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "aarch64"),
    target_arch = "wasm32"
)))]
compile_error!(
    "Claude OAuth envelope pin is Apple Silicon macOS, Linux x86_64 or Linux aarch64 only"
);
/// Claude Code 2.1.284 executable identity from the official manifest:
/// the reference client whose context envelope a session is bound to.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const REFERENCE_ARTIFACT: [&str; 3] = [
    "claude-code-2.1.284-darwin-aarch64",
    "2.1.284-darwin-aarch64",
    "50a14c2f50f56668380fdda490167f1d3630d5cc18fb8aed3073c2c7ea7314fe",
];
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    target_arch = "wasm32"
))]
const REFERENCE_ARTIFACT: [&str; 3] = [
    "claude-code-2.1.284-linux-x86_64",
    "2.1.284-linux-x86_64",
    "5cd90aabd83f8a15136c35aa37bb1d92b348993573316643dc3fe4e04afbf88f",
];
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const REFERENCE_ARTIFACT: [&str; 3] = [
    "claude-code-2.1.284-linux-aarch64",
    "2.1.284-linux-aarch64",
    "3dd0f96d7ada463152d20300186f6cfc6ab94b57e218f49e3ac86db42ac695a6",
];
const REFERENCE_REVISION: &str = "claude-code-2.1.284-context-reference-v1";
const REFERENCE_CAPACITY_REVISION: &str = "claude-code-2.1.284-context-envelope-v1";
const REFERENCE_MEASUREMENT_ID: &str = "claude-complete-messages-wire-byte-upper-bound";
const REFERENCE_MEASUREMENT_REVISION: &str = "claude-code-2.1.284-wire-bytes-v1";
/// The reference client compacts against the whole window.
const REFERENCE_INPUT_PERCENT: u64 = 100;

/// The enrolled model's descriptor, bound to the reference client's context
/// envelope for `authority` until the admission evidence expires.
fn descriptor(
    row: &ClaudeOAuthRow,
    authority: Digest,
    now: Timestamp,
) -> Result<ResolvedModelDescriptor, String> {
    let expires_at = Timestamp::new(
        now.seconds().saturating_add(ADMISSION_TTL_SECONDS),
        now.nanoseconds(),
    )
    .map_err(bad)?;
    let provenance = FactProvenance::new(FactSource::RouteEvidence, now, Some(expires_at));
    let native = |feature: &str| {
        FeatureSupport::new(
            Support::Native,
            CapabilityConstraints::new(
                None,
                Some(format!("{CLAUDE_OAUTH_ADAPTER_REVISION}:{feature}")),
            ),
            provenance,
        )
    };
    let mut features = std::collections::BTreeMap::from([
        (Capability::Streaming, native("streaming")),
        (Capability::Tools, native("client-tools")),
        (Capability::ParallelTools, native("parallel-tools")),
        (Capability::ImageInput, native("image-input")),
        (
            Capability::Caching,
            native(&format!("prompt-caching-scope:{REFERENCE_REVISION}")),
        ),
    ]);
    if !row.efforts.is_empty() {
        let efforts = row
            .efforts
            .iter()
            .map(|effort| format!("{effort:?}").to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(",");
        features.insert(
            Capability::Reasoning,
            native(&format!("adaptive-thinking:{efforts}")),
        );
    }
    let remote = ModelId::new(&row.id).map_err(bad)?;
    Ok(ResolvedModelDescriptor::new(
        &StandardIntegrationAuthority::release_owned(),
        ProtocolId::new(CLAUDE_OAUTH_PROTOCOL_ID).map_err(bad)?,
        RouteId::new(CLAUDE_OAUTH_ROUTE_ID).map_err(bad)?,
        remote.clone(),
        Some(remote),
        Some(ModelFamilyId::new(&row.family).map_err(bad)?),
        ModelAdapterProfileId::new(CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID).map_err(bad)?,
        CapabilitySet::new(features, std::collections::BTreeMap::new()),
    )
    .with_context_contract(context_contract(
        &row.id,
        row.max_input_tokens,
        authority,
        now,
        expires_at,
    )?))
}

fn context_contract(
    model: &str,
    window: u64,
    authority: Digest,
    observed_at: Timestamp,
    expires_at: Timestamp,
) -> Result<ContextContract, String> {
    let maximum = window.saturating_mul(REFERENCE_INPUT_PERCENT) / 100;
    let [artifact, artifact_revision, artifact_sha256] = REFERENCE_ARTIFACT;
    let receipt = Digest::sha256(
        DigestDomain::ContextBudget,
        2,
        &[
            b"plakous-anthropic/claude-reference-client-context-row-v2",
            artifact.as_bytes(),
            artifact_revision.as_bytes(),
            artifact_sha256.as_bytes(),
            REFERENCE_REVISION.as_bytes(),
            CLAUDE_OAUTH_SOURCE_REVISION.as_bytes(),
            &authority.identity_bytes(),
            model.as_bytes(),
            &window.to_be_bytes(),
            &REFERENCE_INPUT_PERCENT.to_be_bytes(),
            &maximum.to_be_bytes(),
        ],
    )
    .map_err(bad)?;
    let freshness = EvidenceFreshness::new(observed_at, Some(expires_at)).map_err(bad)?;
    let capacity = CapacityCertificate::reference_client_envelope(
        &StandardIntegrationAuthority::release_owned(),
        "claude-authenticated-reference-input-envelope",
        REFERENCE_CAPACITY_REVISION,
        CapacityRule::ProviderReservedInput {
            reported_context_window: Some(window),
            maximum_projected_input: maximum,
            auto_compact_input: None,
        },
        authority,
        freshness,
        receipt,
        REFERENCE_REVISION,
    )
    .map_err(bad)?;
    let measurement = MeasurementCertificate::standard(
        &StandardIntegrationAuthority::release_owned(),
        REFERENCE_MEASUREMENT_ID,
        REFERENCE_MEASUREMENT_REVISION,
        "complete-lowered-messages-wire-utf8-byte-upper-bound",
        REFERENCE_MEASUREMENT_REVISION,
        ContextEvidenceSource::AuthenticatedDiscovery,
        CountCertificateKind::ReferenceClientEnvelopeUpperBound {
            catalog_receipt: receipt,
        },
        Some(authority),
        freshness,
    )
    .map_err(bad)?;
    ContextContract::new(
        ProtocolId::new("messages").map_err(bad)?,
        BASE_RECORD.accounting_revision,
        BASE_RECORD.projection_revision,
        "reference-client-envelope-no-output-authority-v1",
        capacity,
        vec![measurement],
    )
    .map_err(bad)
}

fn bad(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// The reviewed Claude usage probe the gateway runs for an operator.
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
#[must_use]
pub fn usage_probe() -> crate::auth::custody::ProbeRead {
    use crate::transport::{HeaderMap, HeaderName, HeaderValue};
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("accept", "application/json"),
        ("content-type", "application/json"),
        ("user-agent", CLAUDE_OAUTH_MESSAGES_USER_AGENT),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("anthropic-dangerous-direct-browser-access", "true"),
        ("x-app", "cli"),
    ] {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    crate::auth::custody::ProbeRead::new(ANTHROPIC_PLATFORM_ORIGIN, USAGE_PATH, headers)
}

/// Credential-free maintenance of one selected Claude slot: status, local
/// logout and the upstream account fingerprint.
#[cfg(not(target_arch = "wasm32"))]
pub struct ClaudeOfflineSelectedSlot(crate::auth::PrivateCredentialStore);

#[cfg(not(target_arch = "wasm32"))]
impl ClaudeOfflineSelectedSlot {
    /// Opens `slot` of the Claude store at `path`.
    ///
    /// # Errors
    /// Returns the store's refusal.
    pub fn open_explicit(
        path: impl Into<std::path::PathBuf>,
        slot: crate::auth::CredentialSlotId,
    ) -> Result<Self, ClaudeNativeAuthError> {
        let profile = crate::auth::SubscriptionIntegrationProfileId::new(
            CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
        )
        .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?;
        Ok(Self(crate::auth::PrivateCredentialStore::open_slot(
            path, profile, slot,
        )?))
    }

    /// The slot's lifecycle; a record or payload from a newer build reads as
    /// such without being opened.
    ///
    /// # Errors
    /// Returns the store's refusal.
    pub fn status(&self) -> Result<crate::auth::OfflineCredentialLifecycle, ClaudeNativeAuthError> {
        use crate::auth::{OfflineCredentialLifecycle, PrivateStoreError};
        use crate::oauth::{OAuthError, OAuthProvider as _};
        let newer = self.0.inspect_payload(|payload| {
            matches!(
                crate::oauth::claude::Claude.decode_payload(payload.expose_secret()),
                Err(OAuthError::Newer)
            )
        });
        match (newer, self.0.offline_lifecycle()) {
            (Ok(Some(true)) | Err(PrivateStoreError::WrittenByNewerBuild), _)
            | (_, Err(PrivateStoreError::WrittenByNewerBuild)) => {
                Ok(OfflineCredentialLifecycle::WrittenByNewerBuild)
            }
            (_, status) => Ok(status?),
        }
    }

    /// Signs the slot out locally.
    ///
    /// # Errors
    /// Returns the store's refusal.
    pub fn logout_local(
        &self,
    ) -> Result<crate::auth::OfflineCredentialLifecycle, ClaudeNativeAuthError> {
        Ok(self.0.logout_local()?)
    }

    /// The digest of the ready login's provider account, when known.
    ///
    /// # Errors
    /// Returns the store's refusal or an invalid stored credential.
    pub fn upstream_account_fingerprint(&self) -> Result<Option<Digest>, ClaudeNativeAuthError> {
        use crate::auth::CredentialStatus;
        use crate::oauth::OAuthProvider as _;
        let Some(fence) = self.0.load()? else {
            return Ok(None);
        };
        if fence.status() != CredentialStatus::Ready {
            return Ok(None);
        }
        let Some(lease) = self.0.try_acquire_ready(&fence)? else {
            return Ok(None);
        };
        let (tokens, _) = crate::oauth::claude::Claude
            .decode_payload(lease.payload().expose_secret())
            .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?;
        tokens
            .account_uuid
            .map(|account| {
                Digest::sha256(
                    DigestDomain::ModelBinding,
                    1,
                    &[
                        b"plak.native-upstream-account.v1",
                        b"claude",
                        account.as_bytes(),
                    ],
                )
                .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests;
