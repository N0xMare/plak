//! The stored binding is the initial grant lineage, not a rotated token or UUID.
use super::{
    AccountBinding, AccountIdentity, CredentialFields, Deserialize, Duration, Grant,
    IdTokenVerifier, LoginMode, OAuthEndpoints, OAuthError, OAuthProvider, Secret, SecretBytes,
    Serialize, TokenRequest, TokenSet, encode, fields, response, stored,
};
use plakous_model::{Digest, DigestDomain};

pub struct Claude;
pub const REDIRECT: &str = "https://platform.claude.com/oauth/code/callback";
const MAX: usize = 64 * 1024;

#[derive(Deserialize)]
pub(super) struct Account {
    pub(super) uuid: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored<S> {
    account_uuid: Option<String>,
    version: u32,
    client_id: String,
    scope: String,
    access_token: S,
    refresh_token: S,
    expires_at: u64,
    grant_binding: String,
}

pub(super) fn uuid(value: Option<String>) -> Result<Option<String>, OAuthError> {
    if let Some(s) = &value
        && (s.len() != 36
            || s == "00000000-0000-0000-0000-000000000000"
            || !s.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                }
            }))
    {
        return Err(OAuthError::Identity);
    }
    Ok(value)
}
fn scopes(scope: &str) -> Result<Vec<String>, OAuthError> {
    crate::oauth::workflow::validate_granted_scope(Some(scope), "user:inference")
        .map_err(OAuthError::Drift)?;
    Ok(scope.split(' ').map(str::to_owned).collect())
}
fn identity(account: String, tokens: &TokenSet) -> AccountIdentity {
    AccountIdentity {
        account,
        wire_identity: tokens
            .account_uuid
            .iter()
            .map(|uuid| ("claude_account_uuid".into(), uuid.clone()))
            .collect(),
    }
}
impl OAuthProvider for Claude {
    fn kind(&self) -> &'static str {
        "claude"
    }
    fn endpoints(&self) -> &'static OAuthEndpoints {
        &OAuthEndpoints {
            profile: "anthropic.claude.oauth.compat.2026-09-22.r2",
            authorize: "https://claude.com/cai/oauth/authorize",
            token: "https://platform.claude.com/v1/oauth/token",
            revoke: None,
            userinfo: None,
            jwks: None,
            device: None,
            client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
            scopes: &[
                "org:create_api_key",
                "user:profile",
                "user:inference",
                "user:sessions:claude_code",
                "user:mcp_servers",
                "user:file_upload",
            ],
        }
    }
    fn login_modes(&self) -> &'static [LoginMode] {
        &[LoginMode::PasteCode {
            redirect_uri: REDIRECT,
        }]
    }
    fn token_request(&self, grant: Grant<'_>) -> TokenRequest {
        let pins = self.endpoints();
        let client_id = pins.client_id;
        match grant {
            Grant::AuthorizationCode {
                code,
                verifier,
                redirect_uri,
                state,
            } => TokenRequest::json(
                &serde_json::json!({"grant_type":"authorization_code","code":code.expose_secret(),"redirect_uri":redirect_uri,"client_id":client_id,"code_verifier":verifier.expose_secret(),"state":state}),
            ),
            Grant::Refresh { refresh_token } => TokenRequest::json(
                &serde_json::json!({"grant_type":"refresh_token","refresh_token":refresh_token.expose_secret(),"client_id":client_id,"scope":pins.scopes[1..].join(" ")}),
            ),
        }
    }
    fn parse_token(&self, body: &[u8], now: u64) -> Result<TokenSet, OAuthError> {
        let wire = response(body)?;
        let expiry = now
            .checked_add(
                wire.expires_in
                    .filter(|v| *v > 0)
                    .ok_or(OAuthError::Malformed)?,
            )
            .ok_or(OAuthError::Malformed)?;
        Ok(TokenSet {
            received_at: now,
            account_uuid: uuid(wire.account.and_then(|a| a.uuid))?,
            access_token: wire
                .access_token
                .ok_or(OAuthError::Malformed)?
                .checked(MAX)?,
            refresh_token: wire
                .refresh_token
                .filter(|t| !t.0.expose_secret().is_empty())
                .map(|s| s.checked(MAX))
                .transpose()?,
            id_token: None,
            access_expires_at_unix: expiry,
            scopes: scopes(wire.scope.as_deref().unwrap_or_default())?,
        })
    }
    fn identity(
        &self,
        tokens: &TokenSet,
        _: &dyn IdTokenVerifier,
    ) -> Result<AccountIdentity, OAuthError> {
        let refresh = tokens.refresh_token.as_ref().ok_or(OAuthError::Malformed)?;
        let digest = Digest::sha256(
            DigestDomain::ProviderAuthorityBinding,
            1,
            &[
                b"anthropic-claude-oauth-grant-lineage",
                self.endpoints().client_id.as_bytes(),
                refresh.expose_secret().as_bytes(),
            ],
        )
        .map_err(|_| OAuthError::Identity)?;
        Ok(identity(format!("grant-{digest}"), tokens))
    }
    fn fields(&self, tokens: &TokenSet, _: &AccountIdentity) -> CredentialFields {
        fields(tokens, None)
    }
    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(120)
    }
    fn unknown_is_reclaimable(&self) -> bool {
        false
    }
    fn encode_payload(&self, tokens: &TokenSet, id: &AccountIdentity) -> SecretBytes {
        encode(&Stored {
            account_uuid: tokens.account_uuid.clone(),
            version: 3,
            client_id: self.endpoints().client_id.into(),
            scope: tokens.scopes.join(" "),
            access_token: tokens.access_token.expose_secret(),
            refresh_token: tokens.refresh(),
            expires_at: tokens.access_expires_at_unix,
            grant_binding: id.account.clone(),
        })
    }
    fn decode_payload(&self, payload: &[u8]) -> Result<(TokenSet, AccountIdentity), OAuthError> {
        let row: Stored<Secret> = stored(payload, 3)?;
        if row.version != 3
            || row.client_id != self.endpoints().client_id
            || row.expires_at == 0
            || AccountBinding::new(&row.grant_binding).is_err()
        {
            return Err(OAuthError::Payload);
        }
        let tokens = TokenSet {
            received_at: 0,
            account_uuid: uuid(row.account_uuid)?,
            access_token: row.access_token.checked(MAX)?,
            refresh_token: Some(row.refresh_token.checked(MAX)?),
            id_token: None,
            access_expires_at_unix: row.expires_at,
            scopes: scopes(&row.scope)?,
        };
        let id = identity(row.grant_binding, &tokens);
        Ok((tokens, id))
    }
}

#[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
impl From<super::LoginError> for crate::routes::claude_oauth::ClaudeNativeAuthError {
    fn from(error: super::LoginError) -> Self {
        match error {
            super::LoginError::OAuth(error) => Self::Login(error),
            super::LoginError::Store(error) => Self::Store(error),
            super::LoginError::Custody(error) => Self::Custody(error),
        }
    }
}
