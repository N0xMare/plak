//! Option 2b native authentication:
//! - File-backed `tokens.toml` (`0600`) storing SHA-256 hashes only (never
//!   plaintext tokens), verified in constant time.
//! - Stateless HMAC-SHA256 (`ring::hmac`) signed web session cookies
//!   (`plak_session=<base64url(payload)>.<base64url(mac)>`) issued exclusively
//!   for `User` tokens (strictly refusing `Owner` tokens!) and re-checked
//!   against the live `TokenStore` on every request so revoking a token
//!   immediately invalidates its cookies.
//! - Local Unix admin socket peer identity returning `Owner`.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use plakd_core::home::IngressIdentity;
use ring::hmac;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::io_file::{open_private_ro, read_private_bytes, write_private};

/// Cookie name used for browser sessions.
pub const SESSION_COOKIE_NAME: &str = "plak_session";
/// Default principal assigned to local Unix admin socket peers.
pub const UNIX_ADMIN_PRINCIPAL: &str = "local-admin";
/// Default synthetic expiry horizon for stateless bearer verification (1 hour).
pub const BEARER_IDENTITY_HORIZON_SECS: i64 = 3_600;
const COOKIE_KEY_LEN: usize = 32;
const TOKEN_BYTES_LEN: usize = 32;
const MAX_TOKENS_FILE_BYTES: usize = 512 * 1024;
const MAX_COOKIE_VALUE_BYTES: usize = 2048;

/// Privilege role of an authenticated caller.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRole {
    /// Ordinary user/device token; eligible for web session cookies.
    User,
    /// Host owner/admin token; NEVER eligible for browser cookies.
    Owner,
}

/// Failure loading, mutating, or issuing authentication material.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// A token with this name already exists.
    #[error("token already exists: {0}")]
    DuplicateToken(String),
    /// No active token has this name.
    #[error("unknown token: {0}")]
    UnknownToken(String),
    /// Token name, principal, or TTL is invalid.
    #[error("invalid authentication input: {0}")]
    InvalidInput(&'static str),
    /// Bearer token did not match any active token.
    #[error("invalid bearer token")]
    Unauthorized,
    /// Owner tokens may never be exchanged for browser cookies.
    #[error("owner tokens cannot be exchanged for web session cookies")]
    OwnerCookieForbidden,
    /// `tokens.toml` or `cookie.key` is malformed.
    #[error("malformed auth store: {0}")]
    Malformed(String),
    /// Underlying I/O or permission error.
    #[error("auth I/O error: {0}")]
    Io(#[from] io::Error),
    /// Atomic private-file write failed.
    #[error("auth write error: {0}")]
    Write(#[from] plakous::auth::private_fs::WriteError),
}

/// Public non-secret metadata for one stored token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TokenSummary {
    /// Unique operator-chosen token name.
    pub name: String,
    /// Principal admitted by this token.
    pub principal: String,
    /// Role (`User` or `Owner`).
    pub role: AuthRole,
    /// Creation timestamp in Unix seconds.
    pub created_at_unix: u64,
}

#[derive(Clone)]
struct TokenRecord {
    name: String,
    sha256: [u8; 32],
    principal: String,
    role: AuthRole,
    created_at_unix: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredTokensFile {
    version: u32,
    #[serde(default)]
    tokens: Vec<StoredToken>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredToken {
    name: String,
    sha256: String,
    principal: String,
    role: AuthRole,
    created_at_unix: u64,
}

/// File-backed `0600` bearer token store (`tokens.toml`).
pub struct TokenStore {
    path: PathBuf,
    records: Vec<TokenRecord>,
}

impl TokenStore {
    /// Loads `tokens.toml` (`0600`, `O_NOFOLLOW`, owner-only). A missing file
    /// starts an empty store until the first token is added.
    pub fn load(path: &Path) -> Result<Self, AuthError> {
        let text = match open_private_ro(path) {
            Ok(file) => {
                let mut text = String::new();
                let cap = u64::try_from(MAX_TOKENS_FILE_BYTES + 1).unwrap_or(u64::MAX);
                file.take(cap).read_to_string(&mut text)?;
                if text.len() > MAX_TOKENS_FILE_BYTES {
                    return Err(AuthError::Malformed(
                        "tokens.toml exceeds maximum allowed size".to_owned(),
                    ));
                }
                text
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(AuthError::Io(error)),
        };

        let records = if text.trim().is_empty() {
            Vec::new()
        } else {
            let file: StoredTokensFile = toml::from_str(&text)
                .map_err(|_| AuthError::Malformed("tokens.toml syntax is invalid".to_owned()))?;
            if file.version != 1 {
                return Err(AuthError::Malformed(
                    "tokens.toml version must be 1".to_owned(),
                ));
            }
            let mut records = Vec::with_capacity(file.tokens.len());
            for stored in file.tokens {
                validate_token_name(&stored.name)?;
                validate_principal(&stored.principal)?;
                let sha256 = decode_hex32(&stored.sha256).ok_or_else(|| {
                    AuthError::Malformed("tokens.toml contains a malformed sha256 hash".to_owned())
                })?;
                if records
                    .iter()
                    .any(|existing: &TokenRecord| existing.name == stored.name)
                {
                    return Err(AuthError::Malformed(
                        "tokens.toml contains duplicate token names".to_owned(),
                    ));
                }
                records.push(TokenRecord {
                    name: stored.name,
                    sha256,
                    principal: stored.principal,
                    role: stored.role,
                    created_at_unix: stored.created_at_unix,
                });
            }
            records
        };

        Ok(Self {
            path: path.to_path_buf(),
            records,
        })
    }

    /// Generates a fresh 32-byte base64url token, persists its SHA-256 hash
    /// atomically to `tokens.toml` (`0600`), and returns the plaintext token
    /// exactly once.
    pub fn add_token(
        &mut self,
        name: &str,
        principal: &str,
        role: AuthRole,
        now_unix_secs: u64,
    ) -> Result<Zeroizing<String>, AuthError> {
        validate_token_name(name)?;
        validate_principal(principal)?;
        if self.records.iter().any(|record| record.name == name) {
            return Err(AuthError::DuplicateToken(name.to_owned()));
        }
        let mut raw = Zeroizing::new([0_u8; TOKEN_BYTES_LEN]);
        getrandom::fill(&mut *raw).map_err(|error| AuthError::Io(io::Error::other(error)))?;
        let plaintext = Zeroizing::new(URL_SAFE_NO_PAD.encode(*raw));
        let digest = sha256_array(plaintext.as_bytes());

        let mut next = self.records.clone();
        next.push(TokenRecord {
            name: name.to_owned(),
            sha256: digest,
            principal: principal.to_owned(),
            role,
            created_at_unix: now_unix_secs,
        });
        self.persist(next)?;
        Ok(plaintext)
    }

    /// Lists all active tokens (non-secret metadata only).
    pub fn list_tokens(&self) -> Vec<TokenSummary> {
        self.records
            .iter()
            .map(|record| TokenSummary {
                name: record.name.clone(),
                principal: record.principal.clone(),
                role: record.role,
                created_at_unix: record.created_at_unix,
            })
            .collect()
    }

    /// Revokes the token named `name` and atomically writes the updated `0600` file.
    pub fn revoke_token(&mut self, name: &str) -> Result<(), AuthError> {
        let Some(index) = self.records.iter().position(|record| record.name == name) else {
            return Err(AuthError::UnknownToken(name.to_owned()));
        };
        let mut next = self.records.clone();
        next.remove(index);
        self.persist(next)
    }

    /// Constant-time lookup by SHA-256 digest of `plaintext`.
    fn authenticate(&self, plaintext: &str) -> Option<&TokenRecord> {
        if plaintext.is_empty() || !plaintext.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let digest = sha256_array(plaintext.as_bytes());
        let mut matched: Option<&TokenRecord> = None;
        for record in &self.records {
            if bool::from(record.sha256.ct_eq(&digest)) {
                matched = Some(record);
            }
        }
        matched
    }

    fn has_active(&self, name: &str, principal: &str, token_fp: &str, role: AuthRole) -> bool {
        let mut matched = false;
        for record in &self.records {
            if record.name == name && record.principal == principal && record.role == role {
                let expected_fp = token_fingerprint(&record.sha256);
                if expected_fp.len() == token_fp.len()
                    && bool::from(expected_fp.as_bytes().ct_eq(token_fp.as_bytes()))
                {
                    matched = true;
                }
            }
        }
        matched
    }

    fn persist(&mut self, next: Vec<TokenRecord>) -> Result<(), AuthError> {
        let file = StoredTokensFile {
            version: 1,
            tokens: next
                .iter()
                .map(|record| StoredToken {
                    name: record.name.clone(),
                    sha256: encode_hex(&record.sha256),
                    principal: record.principal.clone(),
                    role: record.role,
                    created_at_unix: record.created_at_unix,
                })
                .collect(),
        };
        let rendered = toml::to_string_pretty(&file)
            .map_err(|error| AuthError::Malformed(error.to_string()))?;
        let saved = write_private(&self.path, rendered.as_bytes());
        if !matches!(
            saved,
            Err(plakous::auth::private_fs::WriteError::Refused(_))
        ) {
            self.records = next;
        }
        saved.map_err(AuthError::Write)
    }
}

/// 32-byte HMAC-SHA256 signing key for stateless web session cookies.
pub struct CookieKey {
    bytes: Zeroizing<[u8; COOKIE_KEY_LEN]>,
}

impl std::fmt::Debug for CookieKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CookieKey(<redacted>)")
    }
}

impl CookieKey {
    /// Wraps an in-memory 32-byte key.
    pub fn from_bytes(bytes: [u8; COOKIE_KEY_LEN]) -> Self {
        Self {
            bytes: Zeroizing::new(bytes),
        }
    }

    /// Loads an existing `0600` 32-byte `cookie.key` file.
    pub fn load(path: &Path) -> Result<Self, AuthError> {
        let raw = read_private_bytes(path, COOKIE_KEY_LEN)?;
        let bytes: [u8; COOKIE_KEY_LEN] = (*raw).clone().try_into().map_err(|_| {
            AuthError::Malformed("cookie.key must contain exactly 32 raw bytes".to_owned())
        })?;
        Ok(Self::from_bytes(bytes))
    }

    /// Generates and atomically writes a fresh `0600` 32-byte `cookie.key`.
    pub fn generate(path: &Path) -> Result<Self, AuthError> {
        let mut bytes = Zeroizing::new([0_u8; COOKIE_KEY_LEN]);
        getrandom::fill(&mut *bytes).map_err(|error| AuthError::Io(io::Error::other(error)))?;
        write_private(path, &*bytes)?;
        Ok(Self { bytes })
    }

    /// Loads `path` if it exists, or generates and persists a new key.
    pub fn load_or_create(path: &Path) -> Result<Self, AuthError> {
        match Self::load(path) {
            Ok(key) => Ok(key),
            Err(AuthError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                Self::generate(path)
            }
            Err(error) => Err(error),
        }
    }

    fn hmac_key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &*self.bytes)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CookiePayload {
    principal: String,
    token_name: String,
    /// Domain-separated SHA-256 fingerprint of the backing token's hash so
    /// revoking and re-creating a token under the same name never resurrects
    /// cookies from the revoked token.
    token_fp: String,
    exp: i64,
}

/// Result of exchanging a `User` bearer token for a signed web session cookie.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssuedCookie {
    /// Raw cookie value (`<base64url(payload)>.<base64url(mac)>`).
    pub value: String,
    /// Full `Set-Cookie` header value with `HttpOnly; SameSite=Strict; Path=/; Max-Age=...`
    /// plus `; Secure` when `web_origin` is `https://`.
    pub set_cookie_header: String,
    /// Expiration timestamp in Unix seconds.
    pub exp: i64,
}

/// Verified web session cookie.
#[derive(Debug)]
pub struct VerifiedWebSession {
    /// Authenticated role (always [`AuthRole::User`]).
    pub role: AuthRole,
    /// Backing token name verified active in [`TokenStore`].
    pub token_name: String,
    /// Verified ingress identity.
    pub identity: IngressIdentity,
}

/// Combined Option 2b authenticator: bearer token verification, HMAC-SHA256
/// web session cookie issuance/verification with live revocation checks, and
/// local Unix admin peer identity.
pub struct TokenAuth {
    store: RwLock<TokenStore>,
    cookie_key: CookieKey,
    secure_cookie: bool,
}

impl TokenAuth {
    /// Constructs a `TokenAuth` over `store` and `cookie_key`.
    /// `secure_cookie` MUST be `web_origin.is_https()`.
    pub fn new(store: TokenStore, cookie_key: CookieKey, secure_cookie: bool) -> Self {
        Self {
            store: RwLock::new(store),
            cookie_key,
            secure_cookie,
        }
    }

    /// Adds a new token to the live store and returns its plaintext once.
    pub fn add_token(
        &self,
        name: &str,
        principal: &str,
        role: AuthRole,
        now_unix_secs: u64,
    ) -> Result<Zeroizing<String>, AuthError> {
        let mut store = self
            .store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store.add_token(name, principal, role, now_unix_secs)
    }

    /// Lists all active tokens (non-secret metadata only).
    pub fn list_tokens(&self) -> Vec<TokenSummary> {
        let store = self
            .store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store.list_tokens()
    }

    /// Revokes `name` from the live store, immediately invalidating both the
    /// bearer token and any web session cookies derived from it.
    pub fn revoke_token(&self, name: &str) -> Result<(), AuthError> {
        let mut store = self
            .store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store.revoke_token(name)
    }

    /// Exchanges a raw bearer token (without the `Bearer ` prefix) for a
    /// signed web session cookie.
    ///
    /// Strictly refuses `Owner` tokens: owner tokens can NEVER become browser
    /// cookies.
    pub fn issue_web_cookie(
        &self,
        bearer_token: &str,
        now_ms: i64,
        ttl_secs: u64,
    ) -> Result<IssuedCookie, AuthError> {
        if ttl_secs == 0 {
            return Err(AuthError::InvalidInput("cookie ttl_secs must be positive"));
        }
        let ttl_i64 = i64::try_from(ttl_secs)
            .map_err(|_| AuthError::InvalidInput("cookie ttl_secs overflows i64"))?;
        let (token_name, principal, role, token_fp) = {
            let store = self
                .store
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let record = store
                .authenticate(bearer_token)
                .ok_or(AuthError::Unauthorized)?;
            (
                record.name.clone(),
                record.principal.clone(),
                record.role,
                token_fingerprint(&record.sha256),
            )
        };
        if role != AuthRole::User {
            return Err(AuthError::OwnerCookieForbidden);
        }
        let now_secs = now_ms.div_euclid(1_000);
        let exp = now_secs
            .checked_add(ttl_i64)
            .ok_or(AuthError::InvalidInput("cookie expiration overflows"))?;
        let payload = CookiePayload {
            principal,
            token_name,
            token_fp,
            exp,
        };
        let payload_json = serde_json::to_vec(&payload)
            .map_err(|error| AuthError::Malformed(error.to_string()))?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(&payload_json);
        let tag = hmac::sign(&self.cookie_key.hmac_key(), payload_b64.as_bytes());
        let mac_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
        let value = format!("{payload_b64}.{mac_b64}");
        let secure = if self.secure_cookie { "; Secure" } else { "" };
        let set_cookie_header = format!(
            "{SESSION_COOKIE_NAME}={value}; HttpOnly; SameSite=Strict; Path=/; Max-Age={ttl_secs}{secure}"
        );
        Ok(IssuedCookie {
            value,
            set_cookie_header,
            exp,
        })
    }

    /// Returns a `Set-Cookie` header that clears `plak_session`.
    pub fn clear_web_cookie_header(&self) -> String {
        let secure = if self.secure_cookie { "; Secure" } else { "" };
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure}")
    }

    /// Verifies an HTTP `Cookie` header against the HMAC key, expiry, AND live
    /// `TokenStore` (so revoking a token immediately invalidates its cookies).
    pub fn verify_web_cookie(
        &self,
        cookie_header: &str,
        now_ms: i64,
    ) -> Option<VerifiedWebSession> {
        let raw_value = extract_cookie(cookie_header, SESSION_COOKIE_NAME)?;
        if raw_value.len() > MAX_COOKIE_VALUE_BYTES {
            return None;
        }
        let (payload_b64, mac_b64) = raw_value.split_once('.')?;
        if mac_b64.contains('.') || payload_b64.is_empty() || mac_b64.is_empty() {
            return None;
        }
        let mac_bytes = URL_SAFE_NO_PAD.decode(mac_b64).ok()?;
        if mac_bytes.len() != 32 {
            return None;
        }
        hmac::verify(
            &self.cookie_key.hmac_key(),
            payload_b64.as_bytes(),
            &mac_bytes,
        )
        .ok()?;
        let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
        let payload: CookiePayload = serde_json::from_slice(&payload_bytes).ok()?;
        let now_secs = now_ms.div_euclid(1_000);
        if payload.exp <= now_secs || payload.principal.is_empty() {
            return None;
        }
        let still_active = {
            let store = self
                .store
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            store.has_active(
                &payload.token_name,
                &payload.principal,
                &payload.token_fp,
                AuthRole::User,
            )
        };
        if !still_active {
            return None;
        }
        Some(VerifiedWebSession {
            role: AuthRole::User,
            token_name: payload.token_name,
            identity: IngressIdentity {
                principal: payload.principal,
                exp: payload.exp,
            },
        })
    }

    /// Verifies an HTTP `Authorization: Bearer <token>` header in constant time.
    pub fn verify_bearer(
        &self,
        auth_header: &str,
        now_ms: i64,
    ) -> Option<(AuthRole, IngressIdentity)> {
        let token = auth_header.strip_prefix("Bearer ")?;
        if token.is_empty() || token.contains(char::is_whitespace) {
            return None;
        }
        let store = self
            .store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = store.authenticate(token)?;
        let exp = now_ms
            .div_euclid(1_000)
            .saturating_add(BEARER_IDENTITY_HORIZON_SECS);
        Some((
            record.role,
            IngressIdentity {
                principal: record.principal.clone(),
                exp,
            },
        ))
    }

    /// Verifies an HTTP `Cookie` header and returns `(AuthRole::User, IngressIdentity)`.
    pub fn verify_cookie(
        &self,
        cookie_header: &str,
        now_ms: i64,
    ) -> Option<(AuthRole, IngressIdentity)> {
        let verified = self.verify_web_cookie(cookie_header, now_ms)?;
        Some((verified.role, verified.identity))
    }

    /// Trust constructor returning an `Owner` identity for a peer connected
    /// over the `0600` local Unix admin socket after peer UID verification.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "used by tests and internal helpers")
    )]
    pub(crate) fn verify_unix_admin_peer(now_ms: i64) -> (AuthRole, IngressIdentity) {
        Self::verify_unix_admin_peer_as(UNIX_ADMIN_PRINCIPAL, now_ms)
    }

    /// Trust constructor returning an `Owner` identity bound to `owner_principal`
    /// for a peer connected over the `0600` local Unix admin socket after peer
    /// UID verification.
    pub(crate) fn verify_unix_admin_peer_as(
        owner_principal: &str,
        now_ms: i64,
    ) -> (AuthRole, IngressIdentity) {
        let principal = if owner_principal.is_empty() {
            UNIX_ADMIN_PRINCIPAL
        } else {
            owner_principal
        };
        let exp = now_ms
            .div_euclid(1_000)
            .saturating_add(BEARER_IDENTITY_HORIZON_SECS);
        (
            AuthRole::Owner,
            IngressIdentity {
                principal: principal.to_owned(),
                exp,
            },
        )
    }

    /// Verifies kernel peer credentials (`SO_PEERCRED` / `getpeereid`) on a
    /// connected Unix admin socket stream against the host process effective
    /// UID before minting an `Owner` identity.
    pub fn verify_unix_stream_admin_peer(
        stream: &tokio::net::UnixStream,
        owner_principal: &str,
        now_ms: i64,
    ) -> Result<(AuthRole, IngressIdentity), AuthError> {
        let cred = stream.peer_cred()?;
        let expected_uid = rustix::process::geteuid().as_raw();
        if cred.uid() != expected_uid {
            return Err(AuthError::Unauthorized);
        }
        Ok(Self::verify_unix_admin_peer_as(owner_principal, now_ms))
    }
}

/// Non-secret, domain-separated per-token fingerprint (32 lowercase hex chars)
/// derived from the stored token SHA-256 digest.
fn token_fingerprint(token_sha256: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"plak.native.cookie-binding.v1:");
    hasher.update(token_sha256);
    let digest = hasher.finalize();
    encode_hex(&digest[..16])
}

fn extract_cookie<'a>(header: &'a str, target_name: &str) -> Option<&'a str> {
    let mut found = None;
    for part in header.split(';') {
        let trimmed = part.trim();
        let Some((name, value)) = trimmed.split_once('=') else {
            continue;
        };
        if name.trim() == target_name {
            // Fail closed on duplicate session cookies (cookie shadowing).
            if found.is_some() {
                return None;
            }
            found = Some(value.trim());
        }
    }
    found
}

fn validate_token_name(name: &str) -> Result<(), AuthError> {
    if name.is_empty() || name.len() > 64 {
        return Err(AuthError::InvalidInput("token name must be 1..=64 bytes"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(AuthError::InvalidInput(
            "token name may contain only ASCII alphanumeric, '.', '-', or '_'",
        ));
    }
    Ok(())
}

fn validate_principal(principal: &str) -> Result<(), AuthError> {
    if principal.is_empty()
        || principal.len() > 256
        || principal
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(AuthError::InvalidInput(
            "principal must be 1..=256 non-whitespace printable characters",
        ));
    }
    Ok(())
}

fn sha256_array(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn decode_hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = [0_u8; 32];
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[index * 2])?;
        let lo = hex_nibble(bytes[index * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    #[test]
    fn token_store_hashes_tokens_persists_0600_and_revokes() {
        let (_dir, root) = private_tempdir();
        let path = root.join("tokens.toml");

        let mut store = TokenStore::load(&path).unwrap();
        let user_tok = store
            .add_token(
                "laptop",
                "alice@example.test",
                AuthRole::User,
                1_700_000_000,
            )
            .unwrap();
        let owner_tok = store
            .add_token("ops", "owner@example.test", AuthRole::Owner, 1_700_000_001)
            .unwrap();

        // File must be 0600 and contain zero plaintext tokens.
        assert_eq!(
            fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains(user_tok.as_str()));
        assert!(!disk.contains(owner_tok.as_str()));
        assert!(disk.contains("version = 1"));

        // Duplicate name rejected.
        assert!(matches!(
            store.add_token(
                "laptop",
                "other@example.test",
                AuthRole::User,
                1_700_000_002
            ),
            Err(AuthError::DuplicateToken(_))
        ));

        // Reload from disk and verify listing + revocation.
        let mut reloaded = TokenStore::load(&path).unwrap();
        assert_eq!(reloaded.list_tokens().len(), 2);
        reloaded.revoke_token("laptop").unwrap();
        assert_eq!(reloaded.list_tokens().len(), 1);
        assert!(matches!(
            reloaded.revoke_token("laptop"),
            Err(AuthError::UnknownToken(_))
        ));
    }

    #[test]
    fn cookies_forbid_owner_tokens_enforce_secure_and_honor_live_revocation() {
        let (_dir, root) = private_tempdir();
        let tokens_path = root.join("tokens.toml");
        let key_path = root.join("cookie.key");

        let store = TokenStore::load(&tokens_path).unwrap();
        let key = CookieKey::load_or_create(&key_path).unwrap();
        assert_eq!(
            fs::symlink_metadata(&key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(fs::read(&key_path).unwrap().len(), 32);

        let auth_https = TokenAuth::new(store, key, true);
        let now_ms = 1_700_000_000_000_i64;
        let user_tok = auth_https
            .add_token(
                "browser",
                "alice@example.test",
                AuthRole::User,
                1_700_000_000,
            )
            .unwrap();
        let owner_tok = auth_https
            .add_token(
                "admin",
                "owner@example.test",
                AuthRole::Owner,
                1_700_000_000,
            )
            .unwrap();

        // Bearer verification distinguishes User vs Owner.
        let (role, id) = auth_https
            .verify_bearer(&format!("Bearer {}", user_tok.as_str()), now_ms)
            .unwrap();
        assert_eq!(role, AuthRole::User);
        assert_eq!(id.principal, "alice@example.test");

        let (owner_role, owner_id) = auth_https
            .verify_bearer(&format!("Bearer {}", owner_tok.as_str()), now_ms)
            .unwrap();
        assert_eq!(owner_role, AuthRole::Owner);
        assert!(owner_id.is_owner("owner@example.test", now_ms));

        // Owner token MUST NEVER be exchanged for a web session cookie.
        assert!(matches!(
            auth_https.issue_web_cookie(owner_tok.as_str(), now_ms, 3600),
            Err(AuthError::OwnerCookieForbidden)
        ));

        // User token gets HttpOnly + SameSite=Strict + Secure (since web_origin is https://).
        let issued = auth_https
            .issue_web_cookie(user_tok.as_str(), now_ms, 3600)
            .unwrap();
        assert!(issued.set_cookie_header.contains("HttpOnly"));
        assert!(issued.set_cookie_header.contains("SameSite=Strict"));
        assert!(issued.set_cookie_header.contains("Path=/"));
        assert!(issued.set_cookie_header.contains("Max-Age=3600"));
        assert!(issued.set_cookie_header.contains("; Secure"));

        let cookie_hdr = format!("other=1; {SESSION_COOKIE_NAME}={}", issued.value);
        let (cookie_role, cookie_id) = auth_https.verify_cookie(&cookie_hdr, now_ms).unwrap();
        assert_eq!(cookie_role, AuthRole::User);
        assert_eq!(cookie_id.principal, "alice@example.test");

        // Expired cookie is rejected.
        let after_exp_ms = (issued.exp + 1) * 1_000;
        assert!(
            auth_https
                .verify_cookie(&cookie_hdr, after_exp_ms)
                .is_none()
        );

        // Tampered MAC or payload is rejected.
        let tampered = format!("{SESSION_COOKIE_NAME}={}x", issued.value);
        assert!(auth_https.verify_cookie(&tampered, now_ms).is_none());

        // Duplicate session cookies are rejected (fail-closed against shadowing).
        let shadowed = format!(
            "{SESSION_COOKIE_NAME}=forged.mac; {SESSION_COOKIE_NAME}={}",
            issued.value
        );
        assert!(auth_https.verify_cookie(&shadowed, now_ms).is_none());

        // Revoking the backing token IMMEDIATELY invalidates its web cookie.
        auth_https.revoke_token("browser").unwrap();
        assert!(auth_https.verify_cookie(&cookie_hdr, now_ms).is_none());
        assert!(
            auth_https
                .verify_bearer(&format!("Bearer {}", user_tok.as_str()), now_ms)
                .is_none()
        );

        // Re-creating a token with the SAME name & principal MUST NOT resurrect
        // cookies issued under the old revoked token (B1 regression test).
        let replacement_tok = auth_https
            .add_token(
                "browser",
                "alice@example.test",
                AuthRole::User,
                1_700_000_010,
            )
            .unwrap();
        assert!(auth_https.verify_cookie(&cookie_hdr, now_ms).is_none());
        let new_cookie = auth_https
            .issue_web_cookie(replacement_tok.as_str(), now_ms, 3600)
            .unwrap();
        assert!(
            auth_https
                .verify_cookie(
                    &format!("{SESSION_COOKIE_NAME}={}", new_cookie.value),
                    now_ms
                )
                .is_some()
        );

        // Loopback HTTP origin omits `; Secure`.
        let http_store = TokenStore::load(&root.join("tokens-http.toml")).unwrap();
        let http_auth = TokenAuth::new(http_store, CookieKey::from_bytes([7_u8; 32]), false);
        let tok = http_auth
            .add_token("dev", "dev@example.test", AuthRole::User, 1_700_000_000)
            .unwrap();
        let local_cookie = http_auth
            .issue_web_cookie(tok.as_str(), now_ms, 600)
            .unwrap();
        assert!(!local_cookie.set_cookie_header.contains("Secure"));
        assert!(local_cookie.set_cookie_header.contains("HttpOnly"));
    }

    #[test]
    fn unix_admin_peer_returns_owner_identity() {
        let now_ms = 1_700_000_000_000_i64;
        let (role, identity) = TokenAuth::verify_unix_admin_peer(now_ms);
        assert_eq!(role, AuthRole::Owner);
        assert!(identity.is_owner(UNIX_ADMIN_PRINCIPAL, now_ms));

        let (role2, identity2) = TokenAuth::verify_unix_admin_peer_as("owner@example.test", now_ms);
        assert_eq!(role2, AuthRole::Owner);
        assert!(identity2.is_owner("owner@example.test", now_ms));
    }

    #[test]
    fn refuses_world_readable_or_symlinked_auth_files() {
        let (_dir, root) = private_tempdir();
        let tokens_path = root.join("tokens.toml");
        fs::write(&tokens_path, "version = 1\ntokens = []\n").unwrap();
        fs::set_permissions(&tokens_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(TokenStore::load(&tokens_path).is_err());

        let key_path = root.join("cookie.key");
        fs::write(&key_path, [1_u8; 32]).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(CookieKey::load(&key_path).is_err());

        // Wrong length cookie key is rejected even at 0600.
        let short_key = root.join("short.key");
        fs::write(&short_key, [1_u8; 16]).unwrap();
        fs::set_permissions(&short_key, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            CookieKey::load(&short_key),
            Err(AuthError::Malformed(_))
        ));
    }

    #[tokio::test]
    async fn unix_stream_peer_cred_verifies_same_uid() {
        let (server, _client) = tokio::net::UnixStream::pair().unwrap();
        let now_ms = 1_700_000_000_000_i64;
        let (role, identity) =
            TokenAuth::verify_unix_stream_admin_peer(&server, "owner@example.test", now_ms)
                .unwrap();
        assert_eq!(role, AuthRole::Owner);
        assert!(identity.is_owner("owner@example.test", now_ms));
    }
}
