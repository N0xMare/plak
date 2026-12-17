//! Subscription OAuth: one core and one custodian for the three logins.
//!
//! An [`OAuthProvider`] is a table of exact endpoints, login modes and
//! token, identity and payload codecs for one login (Codex, `SuperGrok`,
//! Claude). [`OAuthCore`] owns the shared refresh ladder (persist `Unknown`,
//! send, commit or restore) and [`OAuthCustodian`] serves every login as one
//! [`CredentialCustodian`]. Inference requests never pass through here.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    ExpectedFence, RefreshRequest,
};
use crate::auth::{SecretBytes, SecretString};

/// The exact URLs and client facts of one login.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OAuthEndpoints {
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
#[derive(Debug)]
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
    /// A device code.
    DeviceCode {
        /// The device code.
        device_code: &'a SecretString,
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
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// Who a login belongs to. Not secret, but not logged either.
#[derive(Clone, Eq, PartialEq)]
pub struct AccountIdentity {
    /// The provider's subject or account id that binds the credential.
    pub account: String,
    /// Raw non-secret identity values requests carry, under provider-owned
    /// keys; they become [`AccountFacts::wire_identity`].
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
    /// The granted scopes differ from the requested ones.
    #[error("the OAuth grant has unexpected scopes")]
    Scopes,
    /// The stored payload is not one this build reads.
    #[error("the stored login cannot be read by this build")]
    Payload,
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

/// The shared custody of every subscription login: facts, fields at an
/// exact fence, the claimed single-writer refresh ladder and revoke.
///
/// Until the ladder lands it refuses every slot as unavailable, so nothing
/// can send with a credential it did not fence.
pub struct OAuthCore {
    provider: &'static dyn OAuthProvider,
}

impl fmt::Debug for OAuthCore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthCore")
            .field("kind", &self.provider.kind())
            .finish_non_exhaustive()
    }
}

impl OAuthCore {
    /// The core for `provider`'s logins.
    #[must_use]
    pub fn new(provider: &'static dyn OAuthProvider) -> Self {
        Self { provider }
    }

    /// The login this core serves.
    #[must_use]
    pub fn provider(&self) -> &'static dyn OAuthProvider {
        self.provider
    }

    /// Current facts for `slot`.
    pub fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        let _ = slot;
        Box::pin(async { Err(CustodyError::Unavailable) })
    }

    /// One claimed refresh for `slot`, or current facts when `request`'s
    /// condition does not hold.
    pub fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        let _ = (slot, request);
        Box::pin(async { Err(CustodyError::Unavailable) })
    }

    /// The fields of one request prepared against `expected`.
    pub fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        let _ = (slot, expected);
        Box::pin(async { Err(CustodyError::Unavailable) })
    }
}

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
        self.core.refresh(slot, request)
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        self.core.fields(slot, expected)
    }
}
