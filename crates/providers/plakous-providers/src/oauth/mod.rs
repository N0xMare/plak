//! Subscription OAuth: one core and one custodian for the three logins.
//!
//! An [`OAuthProvider`] is a table of exact endpoints, login modes and
//! token, identity and payload codecs for one login (Codex, `SuperGrok`,
//! Claude). [`OAuthCore`] owns the shared refresh ladder (persist `Unknown`,
//! send, commit or restore) and [`OAuthCustodian`] serves every login as one
//! [`CredentialCustodian`]. Inference requests never pass through here.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use crate::auth::custody::{CredentialField, CredentialFields};
use crate::auth::{AccountBinding, SecretBytes, SecretString};
use serde::{Deserialize, Serialize};

pub mod catalog;
pub mod claude;
pub mod codex;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub mod device;
pub mod grok;
#[cfg(all(feature = "auth-jwt", not(target_arch = "wasm32")))]
pub mod jwt;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub mod loopback;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub mod pkce;
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub mod usage;
pub(crate) mod workflow;

/// The current Unix time in whole seconds; `None` before the epoch.
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub(crate) fn unix_seconds() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub use native::{Login, LoginError, OAuthCore, OAuthCustodian};

/// The exact URLs and client facts of one login.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OAuthEndpoints {
    /// Exact profile of the private slot.
    pub profile: &'static str,
    /// Cross-check the signed subject here at login.
    pub userinfo: Option<&'static str>,
    /// The browser authorize URL.
    pub authorize: &'static str,
    /// The token URL for code exchange and refresh.
    pub token: &'static str,
    /// The revocation URL, when the provider has one.
    pub revoke: Option<&'static str>,
    /// The JWKS URL that verifies id tokens, when identity comes from one.
    pub jwks: Option<&'static str>,
    /// The device authorization URL, when device login is offered.
    pub device: Option<&'static str>,
    /// The public client id.
    pub client_id: &'static str,
    /// The exact scopes requested, in order.
    pub scopes: &'static [&'static str],
}

/// One way a person completes a login.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginMode {
    /// A browser redirect to a loopback listener on one of these ports.
    Loopback {
        /// Ports tried in order.
        ports: &'static [u16],
        /// The callback path.
        path: &'static str,
    },
    /// The person pastes the code the provider's page shows.
    PasteCode {
        /// The registered redirect URI.
        redirect_uri: &'static str,
    },
    /// Device-code polling.
    Device,
}

/// What a token request trades in.
pub enum Grant<'a> {
    /// An authorization code with its PKCE verifier.
    AuthorizationCode {
        /// The code.
        code: &'a SecretString,
        /// The PKCE verifier.
        verifier: &'a SecretString,
        /// The redirect URI the code was issued for.
        redirect_uri: &'a str,
        /// The `state` echoed back, for providers that require it in the body.
        state: Option<&'a str>,
    },
    /// A refresh token.
    Refresh {
        /// The refresh token.
        refresh_token: &'a SecretString,
    },
}

/// How a token request body is encoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenEncoding {
    /// `application/x-www-form-urlencoded`.
    Form,
    /// `application/json`.
    Json,
}

/// One token request body, ready to send to [`OAuthEndpoints::token`].
#[derive(Debug)]
pub struct TokenRequest {
    /// The body encoding.
    pub encoding: TokenEncoding,
    /// The body bytes. They carry secrets.
    pub body: SecretBytes,
}

/// A token response, parsed.
pub struct TokenSet {
    /// Time of receipt, for signed identity checks. Never persisted.
    pub received_at: u64,
    /// Claude's authenticated UUID, independent of its grant lineage.
    pub account_uuid: Option<String>,
    /// The access token.
    pub access_token: SecretString,
    /// The refresh token, when issued or rotated.
    pub refresh_token: Option<SecretString>,
    /// The id token, when issued.
    pub id_token: Option<SecretString>,
    /// When the access token expires, in Unix seconds.
    pub access_expires_at_unix: u64,
    /// The granted scopes, in the provider's order.
    pub scopes: Vec<String>,
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenSet")
            .field("refresh_token", &self.refresh_token.is_some())
            .field("id_token", &self.id_token.is_some())
            .field("access_expires_at_unix", &self.access_expires_at_unix)
            .field("scope_count", &self.scopes.len())
            .finish_non_exhaustive()
    }
}

/// Who a login belongs to. Not secret, but not logged either.
#[derive(Clone, Eq, PartialEq)]
pub struct AccountIdentity {
    /// The provider's subject or account id that binds the credential.
    pub account: String,
    /// Non-secret provider facts. Only wire values are exported to custody.
    pub wire_identity: BTreeMap<String, String>,
}

impl fmt::Debug for AccountIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountIdentity")
            .field(
                "wire_identity",
                &self.wire_identity.keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// Verifies an id token against keys the caller already holds. Fetching and
/// caching keys is the core's job; verification itself does no I/O.
pub trait IdTokenVerifier: Send + Sync {
    /// The verified claims of `id_token` for `audience` at `now_unix`.
    ///
    /// # Errors
    /// Refuses a bad signature, issuer, audience or expiry.
    fn verify(
        &self,
        id_token: &SecretString,
        audience: &str,
        now_unix: u64,
    ) -> Result<serde_json::Map<String, serde_json::Value>, OAuthError>;
}

/// Why a login, refresh or payload step failed. Never carries secrets.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum OAuthError {
    /// The operation did not finish within its budget.
    #[error("OAuth exchange timed out")]
    Expired,
    /// The pinned exchange failed.
    #[error("OAuth exchange failed")]
    Transport,
    /// A newer payload must never be replaced implicitly.
    #[error("login written by a newer build")]
    Newer,
    /// The provider's response did not have the expected shape.
    #[error("the OAuth response is malformed")]
    Malformed,
    /// The provider refused the grant with this error code.
    #[error("the OAuth provider refused the grant: {code}")]
    Refused {
        /// The provider's short error code, such as `invalid_grant`.
        code: String,
    },
    /// The token's identity does not verify or does not match the login.
    #[error("the OAuth identity did not verify")]
    Identity,
    /// The signing-key set could not be fetched or names no usable key.
    #[error("the OAuth signing keys did not verify")]
    SigningKeys,
    /// The provider no longer serves the compiled contract.
    #[error(transparent)]
    Drift(crate::auth::CompatibilityDrift),
    /// The stored payload is not one this build reads.
    #[error("the stored login cannot be read by this build")]
    Payload,
    /// Another process holds the login's callback port.
    #[error("the login callback port is in use")]
    PortInUse,
    /// The login mode is not offered by this provider.
    #[error("this login mode is not offered")]
    UnsupportedMode,
}

/// One subscription login's table. Implementations hold no state.
pub trait OAuthProvider: Send + Sync + 'static {
    /// The gateway account kind: `codex`, `grok` or `claude`.
    fn kind(&self) -> &'static str;

    /// Exact authorize, token, revoke, device and JWKS URLs.
    fn endpoints(&self) -> &'static OAuthEndpoints;

    /// The login modes offered, preferred first.
    fn login_modes(&self) -> &'static [LoginMode];

    /// The token request body for `grant`.
    fn token_request(&self, grant: Grant<'_>) -> TokenRequest;

    /// Parses a token response received at `now_unix`.
    ///
    /// # Errors
    /// Refuses a malformed body or an error response.
    fn parse_token(&self, body: &[u8], now_unix: u64) -> Result<TokenSet, OAuthError>;

    /// The account a token set belongs to: verified id-token claims, or the
    /// account the provider names in the token response.
    ///
    /// # Errors
    /// Refuses an identity that does not verify.
    fn identity(
        &self,
        tokens: &TokenSet,
        verifier: &dyn IdTokenVerifier,
    ) -> Result<AccountIdentity, OAuthError>;

    /// The credential fields one request carries, in injection order.
    fn fields(&self, tokens: &TokenSet, identity: &AccountIdentity) -> CredentialFields;

    /// How long before expiry a refresh is due.
    fn refresh_lead(&self) -> Duration;

    /// Whether a refresh whose outcome is unknown may be reclaimed by a new
    /// refresh instead of quarantining the login (`SuperGrok`).
    fn unknown_is_reclaimable(&self) -> bool;

    /// The stored payload bytes, in the format this login has always stored.
    fn encode_payload(&self, tokens: &TokenSet, identity: &AccountIdentity) -> SecretBytes;

    /// Reads a stored payload.
    ///
    /// # Errors
    /// Refuses a payload this build cannot read.
    fn decode_payload(&self, payload: &[u8]) -> Result<(TokenSet, AccountIdentity), OAuthError>;
}

/// Resolve a subscription kind without any fallback across accounts.
#[must_use]
pub fn provider(kind: &str) -> Option<&'static dyn OAuthProvider> {
    match kind {
        "claude" => Some(&claude::Claude),
        "codex" => Some(&codex::Codex),
        "grok" => Some(&grok::Grok),
        _ => None,
    }
}

fn fields(tokens: &TokenSet, account: Option<(&'static str, &str)>) -> CredentialFields {
    let mut fields = CredentialFields::new();
    fields.push(
        "authorization",
        CredentialField::bearer(tokens.access_token.expose_secret().as_bytes()),
    );
    if let Some((name, value)) = account {
        fields.push(name, CredentialField::exact(value.as_bytes().to_vec()));
    }
    fields
}

fn encode(value: &impl Serialize) -> SecretBytes {
    SecretBytes::new(
        serde_json::to_vec(value).unwrap_or_else(|_| unreachable!("plain JSON fields")),
    )
}

impl TokenRequest {
    fn json(value: &impl Serialize) -> Self {
        Self {
            encoding: TokenEncoding::Json,
            body: encode(value),
        }
    }

    fn form(pairs: &[(&str, &str)]) -> Self {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs.iter().copied())
            .finish();
        Self {
            encoding: TokenEncoding::Form,
            body: SecretBytes::new(body.into_bytes()),
        }
    }
}

#[derive(Deserialize)]
struct Version {
    version: Option<u64>,
}

fn stored<T: serde::de::DeserializeOwned>(bytes: &[u8], version: u64) -> Result<T, OAuthError> {
    if bytes.len() > crate::auth::MAX_CREDENTIAL_PAYLOAD_BYTES {
        return Err(OAuthError::Payload);
    }
    let probe: Version = serde_json::from_slice(bytes).map_err(|_| OAuthError::Payload)?;
    if probe.version.is_some_and(|v| v > version) {
        return Err(OAuthError::Newer);
    }
    serde_json::from_slice(bytes).map_err(|_| OAuthError::Payload)
}

#[derive(Deserialize)]
#[serde(from = "String")]
struct Secret(SecretString);

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value.into())
    }
}

impl Secret {
    fn checked(self, max: usize) -> Result<SecretString, OAuthError> {
        let value = self.0.expose_secret();
        if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
            return Err(OAuthError::Malformed);
        }
        Ok(self.0)
    }
}

#[derive(Deserialize)]
struct Response {
    error: Option<String>,
    access_token: Option<Secret>,
    refresh_token: Option<Secret>,
    id_token: Option<Secret>,
    scope: Option<String>,
    expires_in: Option<u64>,
    account: Option<claude::Account>,
}

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
fn optional_present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<serde::de::IgnoredAny>::deserialize(d)?.is_some())
}

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
fn optional_string_secret<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Secret>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<Secret>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Secret(v.into())))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Secret(v.into())))
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }
    d.deserialize_any(Visitor)
}

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
#[derive(Deserialize)]
struct RotationProbe {
    #[serde(default, deserialize_with = "optional_present")]
    error: bool,
    #[serde(default, deserialize_with = "optional_string_secret")]
    refresh_token: Option<Secret>,
}

/// Detects a valid replacement `refresh_token` in a JSON object before full
/// typed deserialization so a malformed sibling field cannot hide rotation.
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
fn rotated_refresh_token(body: &[u8], current_refresh: &str) -> bool {
    if body.len() > 256 * 1024 {
        return false;
    }
    let Ok(probe) = serde_json::from_slice::<RotationProbe>(body) else {
        return false;
    };
    if probe.error {
        return false;
    }
    probe
        .refresh_token
        .and_then(|secret| secret.checked(64 * 1024).ok())
        .is_some_and(|secret| secret.expose_secret() != current_refresh)
}

fn response(body: &[u8]) -> Result<Response, OAuthError> {
    if body.len() > 256 * 1024 {
        return Err(OAuthError::Malformed);
    }
    let reply: Response = serde_json::from_slice(body).map_err(|_| OAuthError::Malformed)?;
    if let Some(code) = reply.error {
        let code = match code.as_str() {
            "invalid_grant" | "access_denied" | "invalid_client" | "invalid_scope" => code,
            _ => "provider_error".to_owned(),
        };
        return Err(OAuthError::Refused { code });
    }
    Ok(reply)
}

impl TokenSet {
    fn refresh(&self) -> &str {
        self.refresh_token
            .as_ref()
            .map_or("", SecretString::expose_secret)
    }

    fn claims(
        &self,
        provider: &dyn OAuthProvider,
        verifier: &dyn IdTokenVerifier,
    ) -> Result<serde_json::Map<String, serde_json::Value>, OAuthError> {
        verifier.verify(
            self.id_token.as_ref().ok_or(OAuthError::Identity)?,
            provider.endpoints().client_id,
            self.received_at,
        )
    }
}

fn selection() -> Result<String, OAuthError> {
    crate::auth::generate_login_selection_epoch().map_err(|_| OAuthError::Identity)
}

#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
#[allow(
    clippy::unused_async_trait_impl,
    reason = "the orchestrator accepts asynchronous hooks"
)]
mod native {
    #[cfg(feature = "auth-jwt")]
    use super::jwt;
    use super::{
        AccountBinding, AccountIdentity, CredentialFields, Duration, Grant, IdTokenVerifier,
        OAuthError, OAuthProvider, SecretBytes, SecretString, Serialize, TokenRequest, TokenSet,
        codex, fmt, pkce, provider, rotated_refresh_token, usage,
    };
    use crate::auth::custody::{
        AccountFacts, CredentialCustodian, CredentialHold, CustodyError, CustodyFuture,
        CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest, RefreshRequest,
    };
    use crate::auth::oauth_orchestrator::{self as claimed, BuildRequestFailure, ExchangeDialect};
    use crate::auth::{
        ClaimedHttpError, ClaimedHttpResponse, CredentialFence, CredentialGeneration,
        CredentialRecord, CredentialStatus, LoginReplacement, PrivateCredentialStore,
        PrivateStoreError, RefreshClaim,
    };
    use crate::transport::{Client, ExchangeControl, Request};
    use std::sync::Arc;
    use std::time::Instant;

    /// One [`CredentialCustodian`] for all three subscription logins.
    #[derive(Debug)]
    pub struct OAuthCustodian {
        core: Arc<OAuthCore>,
    }

    impl OAuthCustodian {
        /// The custodian over `core`.
        #[must_use]
        pub const fn new(core: Arc<OAuthCore>) -> Self {
            Self { core }
        }

        /// The login this custodian serves.
        #[must_use]
        pub fn provider(&self) -> &'static dyn OAuthProvider {
            self.core.provider()
        }
    }

    impl CredentialCustodian for OAuthCustodian {
        fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
            self.core.facts(slot)
        }

        fn refresh<'a>(
            &'a self,
            slot: &'a CustodySlot,
            request: RefreshRequest,
        ) -> CustodyFuture<'a, AccountFacts> {
            // The refresh runs as its own task, so a dropped waiter neither
            // strands the claim nor leaves its outcome unrecorded.
            let core = Arc::clone(&self.core);
            let slot = slot.clone();
            let task = tokio::spawn(async move { core.refresh(&slot, request).await });
            Box::pin(async move { task.await.map_err(|_| CustodyError::Internal)? })
        }

        fn fields<'a>(
            &'a self,
            slot: &'a CustodySlot,
            expected: &'a ExpectedFence,
        ) -> CustodyFuture<'a, CredentialFields> {
            self.core.fields(slot, expected)
        }
    }

    use plakous_model::subscription_limit::{
        SubscriptionRequestClass, SubscriptionRequestGate, SubscriptionRequestPermit,
    };
    use plakous_model::{Digest, DigestDomain};
    use tokio::sync::Mutex;

    /// A local core owns exactly one selected private store. Even another name
    /// of the same kind cannot borrow its credentials.
    pub struct OAuthCore {
        provider: &'static dyn OAuthProvider,
        slot: CustodySlot,
        store: PrivateCredentialStore,
        pub(super) http: usage::Http,
        flight: Mutex<()>,
        device_id: Option<String>,
        scope: Option<String>,
        gate: Option<Arc<dyn SubscriptionRequestGate>>,
        observer: Option<Arc<dyn claimed::CredentialRefreshObserver>>,
        #[cfg(feature = "auth-jwt")]
        keys: jwt::Keys,
    }
    impl fmt::Debug for OAuthCore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("OAuthCore")
                .field("slot", &self.slot)
                .finish_non_exhaustive()
        }
    }
    fn now() -> Result<u64, CustodyError> {
        crate::oauth::unix_seconds().ok_or(CustodyError::Internal)
    }
    fn digest(parts: &[&[u8]]) -> Digest {
        Digest::sha256(DigestDomain::ModelBinding, 1, parts)
            .unwrap_or_else(|_| unreachable!("static version"))
    }

    impl OAuthCore {
        /// Bind an admitted slot to its reviewed profile and HTTP/1 client.
        pub fn new(
            slot: CustodySlot,
            store: PrivateCredentialStore,
            client: Client,
        ) -> Result<Self, CustodyError> {
            let provider = provider(slot.kind()).ok_or(CustodyError::UnknownAccount)?;
            if store.profile_id().as_str() != provider.endpoints().profile {
                return Err(CustodyError::UnknownAccount);
            }
            #[cfg(not(feature = "auth-jwt"))]
            if provider.endpoints().jwks.is_some() {
                return Err(CustodyError::Disabled);
            }
            Ok(Self {
                provider,
                slot,
                store,
                http: usage::Http::new(client, provider),
                flight: Mutex::new(()),
                device_id: None,
                scope: None,
                gate: None,
                observer: None,
                #[cfg(feature = "auth-jwt")]
                keys: jwt::Keys::new(provider),
            })
        }
        pub fn with_device_id(mut self, id: String) -> Result<Self, CustodyError> {
            if self.slot.kind() != "claude"
                || id.len() != 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(CustodyError::UnknownAccount);
            }
            self.device_id = Some(id);
            Ok(self)
        }
        #[must_use]
        pub fn with_source_scope(mut self, scope: String) -> Self {
            self.scope = Some(scope);
            self
        }
        #[must_use]
        pub fn with_gate(mut self, gate: Arc<dyn SubscriptionRequestGate>) -> Self {
            self.gate = Some(gate);
            self
        }
        pub fn set_observer(&mut self, observer: Arc<dyn claimed::CredentialRefreshObserver>) {
            self.observer = Some(observer);
        }
        pub fn set_gate(&mut self, gate: Arc<dyn SubscriptionRequestGate>) {
            self.gate = Some(gate);
        }
        #[must_use]
        pub fn provider(&self) -> &'static dyn OAuthProvider {
            self.provider
        }

        fn project(
            &self,
            facts: &mut AccountFacts,
            id: AccountIdentity,
            tokens: &TokenSet,
        ) -> Result<(), CustodyError> {
            let profile = self.store.profile_id().as_str().as_bytes();
            let slot = self.store.slot_id().as_str().as_bytes();
            let account = id.account.as_bytes();
            let (binding, authority, selection) = match self.slot.kind() {
                "codex" => {
                    let binding = digest(&[b"plak-native-codex-account", profile, account]);
                    let authority = digest(&[b"plak-native-codex-authority-v2", profile, slot]);
                    let epoch = Digest::sha256(
                        DigestDomain::ModelBinding,
                        2,
                        &[
                            b"plak-native-codex-credential-selection-epoch-v2",
                            profile,
                            &binding.identity_bytes(),
                            &authority.identity_bytes(),
                            id.wire_identity["selection_epoch"].as_bytes(),
                        ],
                    )
                    .map_err(|_| CustodyError::Internal)?;
                    (
                        binding,
                        authority,
                        IdentityDigest::from_bytes(*epoch.bytes()),
                    )
                }
                "grok" => {
                    use sha2::{Digest as _, Sha256};
                    let mut hash = Sha256::new();
                    hash.update(profile);
                    hash.update(b"\0xai-route-credential-authority-v3\0");
                    hash.update(slot);
                    if let Some(scope) = &self.scope {
                        hash.update(b"\0plak.account-scope.v1\0");
                        hash.update(scope);
                    }
                    let hex = IdentityDigest::from_bytes(hash.finalize().into()).to_hex();
                    let authority = format!("plak-native-xai-route:{hex}");
                    let bind = |label: &[u8], value: &[u8]| {
                        digest(&[
                            label,
                            b"xai.grok_subscription",
                            b"https://cli-chat-proxy.grok.com",
                            value,
                        ])
                    };
                    let epoch = IdentityDigest::derive(
                        b"plak.custody.grok-selection.v1",
                        &[
                            authority.as_bytes(),
                            id.wire_identity["grok_selection_epoch"].as_bytes(),
                        ],
                    );
                    let source = bind(
                        b"plakous-xai-credential-authority-binding-v1",
                        authority.as_bytes(),
                    );
                    facts.wire_identity = id.wire_identity;
                    facts
                        .wire_identity
                        .insert("grok_authority_id".into(), authority);
                    (
                        bind(b"plakous-xai-account-binding-v1", account),
                        source,
                        epoch,
                    )
                }
                _ => {
                    let uuid = tokens
                        .account_uuid
                        .as_deref()
                        .ok_or(CustodyError::Unavailable)?
                        .as_bytes();
                    let mut source = digest(&[b"claude-oauth-provider-account-credential", uuid]);
                    if let Some(scope) = &self.scope {
                        source =
                            digest(&[source.bytes(), b"plak.account-scope.v1", scope.as_bytes()]);
                    }
                    facts.wire_identity = id.wire_identity;
                    if let Some(device) = &self.device_id {
                        facts
                            .wire_identity
                            .insert("claude_device_id".into(), device.clone());
                    }
                    (
                        digest(&[b"claude-oauth-provider-account", uuid]),
                        source,
                        IdentityDigest::derive(b"plak.custody.claude-grant.v1", &[account]),
                    )
                }
            };
            facts.account_binding = Some(IdentityDigest::from_bytes(*binding.bytes()));
            facts.credential_authority = Some(IdentityDigest::from_bytes(*authority.bytes()));
            facts.selection_epoch_digest = Some(selection);
            facts.access_expires_at_unix_ms =
                Some(tokens.access_expires_at_unix.saturating_mul(1000));
            Ok(())
        }
        pub(crate) async fn snapshot(
            &self,
            slot: &CustodySlot,
        ) -> Result<(AccountFacts, Option<CredentialFence>), CustodyError> {
            if slot != &self.slot {
                return Err(CustodyError::UnknownAccount);
            }
            let mut facts = AccountFacts::signed_out(slot.clone());
            let read = self.store.on_disk(PrivateCredentialStore::snapshot).await;
            let (state, fence, lease) = match read {
                Err(PrivateStoreError::WrittenByNewerBuild) => {
                    facts.status = CustodyStatus::WrittenByNewerBuild;
                    return Ok((facts, None));
                }
                other => other?,
            };
            let Some(mut fence) = fence else {
                return Ok((facts, None));
            };
            facts.status = CustodyStatus::from_lifecycle(state);
            facts.generation = Some(fence.generation());
            if let Some(lease) = lease {
                match self
                    .provider
                    .decode_payload(lease.payload().expose_secret())
                {
                    Ok((mut tokens, mut id)) if id.account == fence.account_binding().as_str() => {
                        // Older Claude grants have a lineage but no authenticated UUID.
                        // Keep the lease through the profile read, then CAS the upgrade.
                        if slot.kind() == "claude" && tokens.account_uuid.is_none() {
                            if tokens.access_expires_at_unix <= now()? {
                                facts.status = CustodyStatus::RefreshRequired;
                                return Ok((facts, Some(fence)));
                            }
                            let uuid = self
                                .http
                                .claude_uuid(&tokens)
                                .await
                                .map_err(|_| CustodyError::Unavailable)?;
                            id.wire_identity
                                .insert("claude_account_uuid".into(), uuid.clone());
                            tokens.account_uuid = Some(uuid);
                            drop(lease);
                            let next =
                                fence.generation().next().map_err(|_| CustodyError::Store)?;
                            let record = self.record(next, &tokens, &id)?;
                            let policy = LoginReplacement::SameAccount;
                            fence = self
                                .store
                                .on_disk(move |s| s.save_login(Some(&fence), record, policy))
                                .await?;
                            facts.generation = Some(next);
                        }
                        self.project(&mut facts, id, &tokens)?;
                    }
                    Ok(_) => return Err(CustodyError::AccountChanged),
                    Err(OAuthError::Newer) => facts.status = CustodyStatus::WrittenByNewerBuild,
                    Err(_) => facts.status = CustodyStatus::LoginRequired,
                }
            }
            Ok((facts, Some(fence)))
        }
        pub fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
            Box::pin(async move { Ok(self.snapshot(slot).await?.0) })
        }
        pub fn fields<'a>(
            &'a self,
            slot: &'a CustodySlot,
            expected: &'a ExpectedFence,
        ) -> CustodyFuture<'a, CredentialFields> {
            Box::pin(async move {
                let (facts, fence) = self.snapshot(slot).await?;
                facts.check_fence(expected)?;
                let fence = fence.ok_or(CustodyError::Store)?;
                let lease = self.store.on_disk(move |s| s.acquire_ready(&fence)).await?;
                let (tokens, id) = self
                    .provider
                    .decode_payload(lease.payload().expose_secret())
                    .map_err(|_| CustodyError::Store)?;
                if id.account != lease.fence().account_binding().as_str() {
                    return Err(CustodyError::AccountChanged);
                }
                Ok(self
                    .provider
                    .fields(&tokens, &id)
                    .holding(CredentialHold::new(lease)))
            })
        }
        pub fn refresh<'a>(
            &'a self,
            slot: &'a CustodySlot,
            request: RefreshRequest,
        ) -> CustodyFuture<'a, AccountFacts> {
            Box::pin(async move {
                let _flight = if let Ok(guard) = self.flight.try_lock() {
                    guard
                } else {
                    let guard = self.flight.lock().await;
                    if request == RefreshRequest::Operator {
                        return self.facts(slot).await;
                    }
                    guard
                };
                let (before, fence) = self.snapshot(slot).await?;
                let Some(fence) = fence else {
                    return Ok(before);
                };
                let eligible = match request {
                    RefreshRequest::IfDue { expected } => {
                        let due = now()?.saturating_add(self.provider.refresh_lead().as_secs());
                        before.expected_fence() == Some(expected)
                            && before
                                .access_expires_at_unix_ms
                                .is_some_and(|expiry| expiry / 1000 <= due)
                    }
                    RefreshRequest::AfterRejection {
                        rejected,
                        selection_epoch_digest,
                    } => {
                        before.expected_fence() == Some(rejected)
                            && selection_epoch_digest
                                .is_none_or(|s| Some(s) == before.selection_epoch_digest)
                    }
                    RefreshRequest::Operator => {
                        before.status == CustodyStatus::Ready
                            || before.status == CustodyStatus::RefreshRequired
                            || (before.status == CustodyStatus::Quarantined
                                && self.provider.unknown_is_reclaimable()
                                && self.reclaimable_unknown().await?)
                    }
                };
                if !eligible {
                    return Ok(before);
                }
                let mut hooks = Refresh {
                    core: self,
                    fence: Some(fence),
                    permit: None,
                    rotation_received: false,
                    superseded_payload: None,
                };
                claimed::run_claimed_refresh(&self.store, &self.http.client, &mut hooks).await?;
                self.facts(slot).await
            })
        }

        async fn reclaimable_unknown(&self) -> Result<bool, CustodyError> {
            let provider = self.provider;
            Ok(self
                .store
                .on_disk(move |store| {
                    store.inspect_payload(|payload| {
                        provider
                            .decode_payload(payload.expose_secret())
                            .ok()
                            .and_then(|(tokens, _)| tokens.refresh_token)
                            .is_some()
                    })
                })
                .await?
                == Some(true))
        }

        /// Revoke exactly the observed grant. Claude only has local logout.
        pub async fn revoke(
            &self,
            slot: &CustodySlot,
            expected: &ExpectedFence,
        ) -> Result<AccountFacts, CustodyError> {
            let _flight = self.flight.lock().await;
            let (facts, fence) = self.snapshot(slot).await?;
            facts.check_fence(expected)?;
            let fence = fence.ok_or(CustodyError::Store)?;
            if let Some(url) = self.provider.endpoints().revoke {
                let mut hooks = Revoke {
                    core: self,
                    fence: Some(fence),
                    url,
                };
                claimed::run_claimed_revoke(&self.store, &self.http.client, &mut hooks).await?;
            } else {
                self.store
                    .on_disk(move |s| s.logout(fence.generation()))
                    .await?;
            }
            self.facts(slot).await
        }

        fn record(
            &self,
            generation: CredentialGeneration,
            tokens: &TokenSet,
            id: &AccountIdentity,
        ) -> Result<CredentialRecord, CustodyError> {
            let account =
                AccountBinding::new(&id.account).map_err(|_| CustodyError::AccountChanged)?;
            CredentialRecord::new(
                self.store.profile_id().clone(),
                account,
                generation,
                CredentialStatus::Ready,
                self.provider.encode_payload(tokens, id),
            )
            .map_err(|_| CustodyError::Store)
        }

        fn open_claim(
            &self,
            claim: &RefreshClaim,
        ) -> Result<(TokenSet, AccountIdentity), BuildRequestFailure<CustodyError>> {
            let (tokens, id) = self
                .provider
                .decode_payload(claim.payload().expose_secret())
                .map_err(|_| {
                    if claim.previous_status() == CredentialStatus::RefreshOutcomeUnknown {
                        BuildRequestFailure::LeaveQuarantined(CustodyError::Store)
                    } else {
                        BuildRequestFailure::Restore(CustodyError::Store)
                    }
                })?;
            if id.account != claim.fence().account_binding().as_str() {
                return Err(BuildRequestFailure::LeaveQuarantined(
                    CustodyError::AccountChanged,
                ));
            }
            Ok((tokens, id))
        }

        async fn identity(
            &self,
            tokens: &TokenSet,
            nonce: Option<&str>,
        ) -> Result<AccountIdentity, OAuthError> {
            if self.provider.kind() == "claude" {
                return self.provider.identity(tokens, &NoKeys);
            }
            #[cfg(feature = "auth-jwt")]
            {
                let verifier = self.keys.resolve(&self.http, tokens, nonce).await?;
                self.provider.identity(tokens, &verifier)
            }
            #[cfg(not(feature = "auth-jwt"))]
            {
                let _ = nonce;
                Err(OAuthError::UnsupportedMode)
            }
        }

        async fn rotate(
            &self,
            body: &[u8],
            old: TokenSet,
            id: AccountIdentity,
            rotation_received: &mut bool,
        ) -> Result<(TokenSet, AccountIdentity), OAuthError> {
            // Detect a rotated refresh grant before typed deserialization so a
            // malformed sibling field or secondary validation failure never
            // restores the superseded grant.
            if rotated_refresh_token(body, old.refresh()) {
                *rotation_received = true;
            }
            let now = crate::oauth::unix_seconds().ok_or(OAuthError::Expired)?;
            let (mut tokens, check_subject) = if self.provider.kind() == "codex" {
                codex::parse(body, now, Some(&old))?
            } else {
                (self.provider.parse_token(body, now)?, false)
            };
            if tokens.id_token.is_some() {
                let verified = self.identity(&tokens, None).await?;
                if id.account != verified.account
                    || id.wire_identity.get("subject") != verified.wire_identity.get("subject")
                {
                    return Err(OAuthError::Identity);
                }
            }
            if check_subject {
                // Retry only the read. Replaying the grant could invalidate its successor.
                let mut delays = [100, 250].into_iter();
                loop {
                    let result = tokio::time::timeout(
                        Duration::from_secs(5),
                        self.http.check_subject(&tokens, &id),
                    )
                    .await
                    .unwrap_or(Err(OAuthError::Transport));
                    if matches!(result, Err(OAuthError::Transport))
                        && let Some(ms) = delays.next()
                    {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        continue;
                    }
                    result?;
                    break;
                }
            }
            if let (Some(a), Some(b)) = (&tokens.account_uuid, &old.account_uuid)
                && a != b
            {
                return Err(OAuthError::Identity);
            }
            tokens.account_uuid = tokens.account_uuid.or(old.account_uuid);
            tokens.refresh_token = tokens.refresh_token.or(old.refresh_token);
            tokens.id_token = tokens.id_token.or(old.id_token);
            Ok((tokens, id))
        }

        /// Start an interactive login with the exact baseline the commit must replace.
        pub async fn begin_login(self: &Arc<Self>) -> Result<Login, LoginError> {
            let provider = self.provider;
            let baseline = self
                .store
                .on_disk(move |store| {
                    let baseline = store.load()?;
                    if store.inspect_payload(|p| {
                        matches!(
                            provider.decode_payload(p.expose_secret()),
                            Err(OAuthError::Newer)
                        )
                    })? == Some(true)
                    {
                        return Err(PrivateStoreError::WrittenByNewerBuild);
                    }
                    Ok(baseline)
                })
                .await?;
            if self.slot.kind() == "grok" {
                self.http.discovery().await?;
            }
            Ok(Login {
                core: self.clone(),
                baseline,
            })
        }
    }

    struct NoKeys;
    impl IdTokenVerifier for NoKeys {
        fn verify(
            &self,
            _: &SecretString,
            _: &str,
            _: u64,
        ) -> Result<serde_json::Map<String, serde_json::Value>, OAuthError> {
            Err(OAuthError::Identity)
        }
    }

    /// Why a login failed, kept apart so each cause reaches the person as itself.
    #[derive(Debug, thiserror::Error)]
    pub enum LoginError {
        /// The provider exchange or its identity check failed.
        #[error(transparent)]
        OAuth(#[from] OAuthError),
        /// The private store refused the baseline read or the commit.
        #[error(transparent)]
        Store(#[from] PrivateStoreError),
        /// The custodian refused.
        #[error(transparent)]
        Custody(#[from] CustodyError),
    }

    pub struct Login {
        pub(super) core: Arc<OAuthCore>,
        baseline: Option<CredentialFence>,
    }
    impl Login {
        pub async fn complete(
            self,
            authorization: pkce::Authorization,
            policy: LoginReplacement,
        ) -> Result<AccountFacts, LoginError> {
            let core = self.core;
            if core.provider.kind() != authorization.kind {
                return Err(CustodyError::UnknownAccount.into());
            }
            let exchange = async {
                let body = core.provider.token_request(authorization.grant());
                let reply = core
                    .http
                    .post(core.provider.endpoints().token, body)
                    .await?;
                if reply.status != 200 {
                    return Err(match super::response(&reply.body) {
                        Err(refused @ OAuthError::Refused { .. }) => refused,
                        _ => OAuthError::Refused {
                            code: "provider_error".to_owned(),
                        },
                    });
                }
                let mut tokens = core.provider.parse_token(
                    reply.json()?,
                    crate::oauth::unix_seconds().ok_or(OAuthError::Expired)?,
                )?;
                if tokens.refresh_token.is_none() {
                    return Err(OAuthError::Malformed);
                }
                if core.slot.kind() == "claude" && tokens.account_uuid.is_none() {
                    tokens.account_uuid = Some(core.http.claude_uuid(&tokens).await?);
                }
                let nonce = authorization
                    .nonce
                    .as_ref()
                    .map(SecretString::expose_secret);
                let id = core.identity(&tokens, nonce).await?;
                if core.provider.endpoints().userinfo.is_some() {
                    core.http.check_subject(&tokens, &id).await?;
                }
                Ok((tokens, id))
            };
            // Bound the entire network exchange, never the local publication.
            let network_deadline = Instant::now() + Duration::from_secs(20);
            let (tokens, id) = claimed::until_deadline(
                authorization.deadline.min(network_deadline),
                || {
                    if authorization.deadline <= network_deadline {
                        OAuthError::Expired
                    } else {
                        OAuthError::Transport
                    }
                },
                Box::pin(exchange),
            )
            .await?;
            let generation = self
                .baseline
                .as_ref()
                .map_or_else(|| CredentialGeneration::new(1), |f| f.generation().next())
                .map_err(|_| CustodyError::Store)?;
            let record = core.record(generation, &tokens, &id)?;
            // A Claude binding names the grant lineage, which every login
            // renews: keeping the signed-in account compares account UUIDs.
            let same_uuid = (core.slot.kind() == "claude"
                && policy == LoginReplacement::SameAccount
                && self.baseline.is_some())
            .then(|| (core.provider, tokens.account_uuid.clone()));
            core.store
                .on_disk(move |s| {
                    let policy = match same_uuid {
                        Some((provider, uuid)) => {
                            let stored = s.inspect_payload(|payload| {
                                provider
                                    .decode_payload(payload.expose_secret())
                                    .ok()
                                    .and_then(|(stored, _)| stored.account_uuid)
                            })?;
                            if uuid.is_none() || stored.flatten() != uuid {
                                return Err(PrivateStoreError::AccountReplacementRefused);
                            }
                            LoginReplacement::AnyAccount
                        }
                        None => policy,
                    };
                    s.save_login(self.baseline.as_ref(), record, policy)
                })
                .await?;
            Ok(core.facts(&core.slot).await?)
        }
    }

    // Consume the selected fence once. If a competing writer wins the CAS, the
    // orchestrator must not silently retarget this operation at its successor.
    struct Refresh<'a> {
        core: &'a OAuthCore,
        fence: Option<CredentialFence>,
        permit: Option<Box<dyn SubscriptionRequestPermit>>,
        rotation_received: bool,
        superseded_payload: Option<SecretBytes>,
    }
    impl claimed::ClaimedRefreshHooks for Refresh<'_> {
        async fn fence_needing_refresh(&mut self) -> Result<Option<CredentialFence>, CustodyError> {
            if self.fence.is_some() {
                self.permit = self
                    .core
                    .gate
                    .as_ref()
                    .map(|g| g.acquire(SubscriptionRequestClass::AuthRefresh))
                    .transpose()
                    .map_err(|_| CustodyError::Disabled)?;
            }
            Ok(self.fence.take())
        }
        fn reclaim_unknown_refresh(&self) -> bool {
            self.core.provider.unknown_is_reclaimable()
        }
    }
    impl ExchangeDialect for Refresh<'_> {
        fn observer(&self) -> Option<&dyn claimed::CredentialRefreshObserver> {
            self.core.observer.as_deref()
        }
        type Error = CustodyError;
        type Prepared = (TokenSet, AccountIdentity);
        type Validated = CredentialRecord;
        fn build(
            &mut self,
            claim: &RefreshClaim,
        ) -> Result<(Self::Prepared, Request), BuildRequestFailure<CustodyError>> {
            let old = self.core.open_claim(claim)?;
            let refresh_token = old
                .0
                .refresh_token
                .as_ref()
                .ok_or(BuildRequestFailure::Restore(CustodyError::Store))?;
            let provider = self.core.provider;
            let body = provider.token_request(Grant::Refresh { refresh_token });
            let request = self
                .core
                .http
                .request(provider.endpoints().token, Some(body), None)
                .map_err(|_| BuildRequestFailure::Restore(CustodyError::Internal))?;
            Ok((old, request))
        }
        async fn authorize_dispatch(&mut self) -> Result<(), CustodyError> {
            if let Some(permit) = &mut self.permit {
                permit
                    .authorize_dispatch()
                    .map_err(|_| CustodyError::Disabled)?;
            }
            Ok(())
        }
        fn exchange_control(&mut self) -> ExchangeControl {
            ExchangeControl::new(Instant::now() + Duration::from_secs(30))
        }
        async fn validate(
            &mut self,
            (tokens, id): Self::Prepared,
            response: &mut ClaimedHttpResponse,
        ) -> Result<CredentialRecord, CustodyError> {
            if !response.status().is_success()
                || (self.core.slot.kind() == "codex" && !usage::is_json(response.headers()))
            {
                return Err(CustodyError::Unavailable);
            }
            let body = claimed::pull_claimed_body(response, 256 * 1024)
                .await
                .map_err(|_| CustodyError::Unavailable)?;
            let scrubbed = self.core.provider.unknown_is_reclaimable().then(|| {
                let empty = TokenSet {
                    received_at: tokens.received_at,
                    account_uuid: None,
                    access_token: tokens.access_token.expose_secret().into(),
                    refresh_token: None,
                    id_token: None,
                    access_expires_at_unix: tokens.access_expires_at_unix,
                    scopes: tokens.scopes.clone(),
                };
                self.core.provider.encode_payload(&empty, &id)
            });
            let rotated = self
                .core
                .rotate(&body, tokens, id, &mut self.rotation_received)
                .await;
            if self.rotation_received {
                self.superseded_payload = scrubbed;
            }
            let (tokens, id) = rotated.map_err(|error| match error {
                OAuthError::Identity => CustodyError::AccountChanged,
                _ => CustodyError::Unavailable,
            })?;
            let next = response
                .refresh_fence()
                .generation()
                .next()
                .map_err(|_| CustodyError::Store)?;
            self.core.record(next, &tokens, &id)
        }
        fn map_claimed_http_error(&mut self, error: ClaimedHttpError) -> CustodyError {
            if let Some(permit) = &mut self.permit
                && error.transport_failure().is_some_and(|failure| {
                    failure.transmission() == crate::transport::TransmissionFact::NotStarted
                })
                && permit.refund_not_started().is_err()
            {
                return CustodyError::Internal;
            }
            claimed_error(&error)
        }
        fn map_store_error(&mut self, error: PrivateStoreError) -> CustodyError {
            error.into()
        }
        // Never restore a superseded grant or publish an unverified replacement.
        fn restores_ready(&self, error: &CustodyError) -> bool {
            !self.rotation_received && !matches!(error, CustodyError::AccountChanged)
        }
        fn superseded_quarantine_payload(&mut self) -> Option<SecretBytes> {
            self.rotation_received
                .then(|| self.superseded_payload.take())
                .flatten()
        }
    }
    fn claimed_error(error: &ClaimedHttpError) -> CustodyError {
        if error.disposition() == crate::auth::ClaimedHttpDisposition::StoreFailure {
            CustodyError::Store
        } else {
            CustodyError::Unavailable
        }
    }
    struct Revoke<'a> {
        core: &'a OAuthCore,
        fence: Option<CredentialFence>,
        url: &'static str,
    }
    impl claimed::ClaimedRevokeHooks for Revoke<'_> {
        async fn fence_to_revoke(&mut self) -> Result<CredentialFence, CustodyError> {
            self.fence.take().ok_or(CustodyError::AccountChanged)
        }
    }
    impl ExchangeDialect for Revoke<'_> {
        fn observer(&self) -> Option<&dyn claimed::CredentialRefreshObserver> {
            self.core.observer.as_deref()
        }
        type Error = CustodyError;
        type Prepared = ();
        type Validated = ();
        fn build(
            &mut self,
            claim: &RefreshClaim,
        ) -> Result<((), Request), BuildRequestFailure<CustodyError>> {
            #[derive(Serialize)]
            struct Body<'a> {
                token: &'a str,
                token_type_hint: &'a str,
                client_id: &'a str,
            }
            let (tokens, _) = self.core.open_claim(claim)?;
            let token = tokens.refresh();
            let client_id = self.core.provider.endpoints().client_id;
            let body = if self.core.slot.kind() == "codex" {
                TokenRequest::json(&Body {
                    token,
                    token_type_hint: "refresh_token",
                    client_id,
                })
            } else {
                TokenRequest::form(&[
                    ("token", token),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", client_id),
                ])
            };
            self.core
                .http
                .request(self.url, Some(body), None)
                .map(|request| ((), request))
                .map_err(|_| BuildRequestFailure::Restore(CustodyError::Internal))
        }
        fn exchange_control(&mut self) -> ExchangeControl {
            ExchangeControl::new(Instant::now() + Duration::from_secs(30))
        }
        async fn validate(
            &mut self,
            (): (),
            response: &mut ClaimedHttpResponse,
        ) -> Result<(), CustodyError> {
            let body = claimed::pull_claimed_body(response, 256 * 1024)
                .await
                .map_err(|_| CustodyError::Unavailable)?;
            if self.core.slot.kind() == "grok" {
                if !response.status().is_success()
                    || !usage::is_json(response.headers())
                    || !serde_json::from_slice::<serde_json::Value>(&body)
                        .is_ok_and(|v| v == serde_json::json!({}))
                {
                    return Err(CustodyError::Unavailable);
                }
            } else if !matches!(response.status().as_u16(), 200 | 204) {
                return Err(CustodyError::Unavailable);
            }
            Ok(())
        }
        fn map_claimed_http_error(&mut self, error: ClaimedHttpError) -> CustodyError {
            claimed_error(&error)
        }
        fn map_store_error(&mut self, error: PrivateStoreError) -> CustodyError {
            error.into()
        }
    }
}

#[cfg(all(test, feature = "auth-jwt", not(target_arch = "wasm32")))]
#[allow(clippy::unwrap_used, reason = "offline OAuth fixture assertions")]
mod tests;
