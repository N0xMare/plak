//! Codex uses form code exchange, JSON refresh and a versionless payload.
use super::{
    AccountBinding, AccountIdentity, CredentialFields, Deserialize, Duration, Grant,
    IdTokenVerifier, LoginMode, OAuthEndpoints, OAuthError, OAuthProvider, Secret, SecretBytes,
    SecretString, Serialize, TokenRequest, TokenSet, encode, fields, response, selection, stored,
};
use crate::oauth::workflow::{authorization_code_token_form, unsigned_access_token_exp};

pub struct Codex;
pub const REDIRECT: &str = "http://localhost:1455/auth/callback";
pub const PORTS: &[u16] = &[1455, 1457];
const MAX: usize = 128 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored<S> {
    access_token: S,
    refresh_token: S,
    id_token: S,
    subject: String,
    account_id: String,
    scopes: Vec<String>,
    access_expires_at: u64,
    selection_epoch: String,
}

fn scopes() -> Vec<String> {
    let mut scopes: Vec<_> = Codex
        .endpoints()
        .scopes
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    scopes.sort();
    scopes
}

impl OAuthProvider for Codex {
    fn kind(&self) -> &'static str {
        "codex"
    }
    fn endpoints(&self) -> &'static OAuthEndpoints {
        &OAuthEndpoints {
            profile: "openai.codex.compat.2026-07-31.r1",
            authorize: "https://auth.openai.com/oauth/authorize",
            token: "https://auth.openai.com/oauth/token",
            revoke: Some("https://auth.openai.com/oauth/revoke"),
            userinfo: Some("https://auth.openai.com/api/accounts/oauth/userinfo"),
            jwks: Some("https://auth.openai.com/.well-known/jwks.json"),
            device: Some("https://auth.openai.com/api/accounts/deviceauth/usercode"),
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann",
            scopes: &[
                "openid",
                "profile",
                "email",
                "offline_access",
                "api.connectors.read",
                "api.connectors.invoke",
            ],
        }
    }
    fn login_modes(&self) -> &'static [LoginMode] {
        &[
            LoginMode::Loopback {
                ports: PORTS,
                path: "/auth/callback",
            },
            LoginMode::Device,
        ]
    }
    fn token_request(&self, grant: Grant<'_>) -> TokenRequest {
        let client_id = self.endpoints().client_id;
        match grant {
            Grant::AuthorizationCode {
                code,
                verifier,
                redirect_uri,
                ..
            } => TokenRequest::form(&authorization_code_token_form(
                code.expose_secret(),
                redirect_uri,
                client_id,
                verifier.expose_secret(),
            )),
            Grant::Refresh { refresh_token } => {
                #[derive(Serialize)]
                struct Body<'a> {
                    client_id: &'a str,
                    grant_type: &'a str,
                    refresh_token: &'a str,
                }
                TokenRequest::json(&Body {
                    client_id,
                    grant_type: "refresh_token",
                    refresh_token: refresh_token.expose_secret(),
                })
            }
        }
    }
    fn parse_token(&self, body: &[u8], now: u64) -> Result<TokenSet, OAuthError> {
        parse(body, now, None).map(|(tokens, _)| tokens)
    }
    fn identity(
        &self,
        tokens: &TokenSet,
        verifier: &dyn IdTokenVerifier,
    ) -> Result<AccountIdentity, OAuthError> {
        let claims = tokens.claims(self, verifier)?;
        let subject = claims
            .get("sub")
            .and_then(serde_json::Value::as_str)
            .ok_or(OAuthError::Identity)?;
        let account = claims
            .get("https://api.openai.com/auth")
            .and_then(|v| v.get("chatgpt_account_id"))
            .and_then(serde_json::Value::as_str)
            .ok_or(OAuthError::Identity)?;
        AccountBinding::new(account).map_err(|_| OAuthError::Identity)?;
        Ok(AccountIdentity {
            account: account.into(),
            wire_identity: [
                ("subject".into(), subject.into()),
                ("selection_epoch".into(), selection()?),
            ]
            .into(),
        })
    }
    fn fields(&self, tokens: &TokenSet, identity: &AccountIdentity) -> CredentialFields {
        fields(tokens, Some(("chatgpt-account-id", &identity.account)))
    }
    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
    fn unknown_is_reclaimable(&self) -> bool {
        false
    }
    fn encode_payload(&self, tokens: &TokenSet, id: &AccountIdentity) -> SecretBytes {
        encode(&Stored {
            access_token: tokens.access_token.expose_secret(),
            refresh_token: tokens.refresh(),
            id_token: tokens
                .id_token
                .as_ref()
                .map_or("", SecretString::expose_secret),
            subject: id.wire_identity["subject"].clone(),
            account_id: id.account.clone(),
            scopes: tokens.scopes.clone(),
            access_expires_at: tokens.access_expires_at_unix,
            selection_epoch: id.wire_identity["selection_epoch"].clone(),
        })
    }
    fn decode_payload(&self, payload: &[u8]) -> Result<(TokenSet, AccountIdentity), OAuthError> {
        let row: Stored<Secret> = stored(payload, 1)?;
        // Older logins retained the authorization request's scope order.
        let mut granted = row.scopes.clone();
        granted.sort();
        if !crate::auth::valid_login_selection_epoch(&row.selection_epoch)
            || row.subject.is_empty()
            || row.subject.len() > 256
            || AccountBinding::new(&row.account_id).is_err()
            || granted != scopes()
        {
            return Err(OAuthError::Payload);
        }
        Ok((
            TokenSet {
                received_at: 0,
                account_uuid: None,
                access_token: row.access_token.checked(MAX)?,
                refresh_token: Some(row.refresh_token.checked(MAX)?),
                id_token: Some(row.id_token.checked(MAX)?),
                access_expires_at_unix: row.access_expires_at,
                scopes: row.scopes,
            },
            AccountIdentity {
                account: row.account_id,
                wire_identity: [
                    ("subject".into(), row.subject),
                    ("selection_epoch".into(), row.selection_epoch),
                ]
                .into(),
            },
        ))
    }
}

// On refresh Codex can replace any subset, including only the refresh token.
pub(super) fn parse(
    body: &[u8],
    now: u64,
    refresh: Option<(&TokenSet, &mut bool)>,
) -> Result<(TokenSet, bool), OAuthError> {
    let wire = response(body)?;
    let refresh_token = wire.refresh_token.map(|s| s.checked(MAX)).transpose()?;
    // A valid successor supersedes the grant even if another field is unusable.
    let old = refresh.map(|(old, rotation_received)| {
        *rotation_received = refresh_token.is_some();
        old
    });
    let replaced = wire.access_token.is_some();
    let id_token = wire.id_token.map(|s| s.checked(MAX)).transpose()?;
    if !replaced && refresh_token.is_none() && id_token.is_none()
        || old.is_none() && (refresh_token.is_none() || id_token.is_none())
    {
        return Err(OAuthError::Malformed);
    }
    let (access_token, expiry) = if let Some(access) = wire.access_token {
        let access = access.checked(MAX)?;
        let expiry = unsigned_access_token_exp(access.expose_secret(), MAX)
            .or_else(|| {
                id_token
                    .as_ref()
                    .and_then(|id| unsigned_access_token_exp(id.expose_secret(), MAX))
            })
            .or_else(|| now.checked_add(3600))
            .ok_or(OAuthError::Malformed)?;
        if expiry <= now.saturating_add(300) {
            return Err(OAuthError::Expired);
        }
        (access, expiry)
    } else {
        let old = old.ok_or(OAuthError::Malformed)?;
        (
            old.access_token.expose_secret().into(),
            old.access_expires_at_unix,
        )
    };
    let tokens = TokenSet {
        received_at: now,
        account_uuid: None,
        access_token,
        refresh_token,
        id_token,
        access_expires_at_unix: expiry,
        scopes: scopes(),
    };
    Ok((tokens, replaced))
}
