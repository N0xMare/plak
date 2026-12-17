//! `SuperGrok`: paste-only OIDC login. Only this provider can reclaim Unknown.
use super::{
    AccountBinding, AccountIdentity, CredentialFields, Deserialize, Duration, Grant,
    IdTokenVerifier, LoginMode, OAuthEndpoints, OAuthError, OAuthProvider, Secret, SecretBytes,
    Serialize, TokenRequest, TokenSet, encode, fields, response, selection, stored,
};
use crate::auth::CompatibilityDrift;
use crate::oauth::workflow::{
    authorization_code_token_form, refresh_token_form, unsigned_access_token_exp,
};

pub struct Grok;
pub const ISSUER: &str = "https://auth.x.ai";
pub const REDIRECT: &str = "http://127.0.0.1:56121/callback";
const MAX: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
struct Stored<S> {
    version: u32,
    issuer: String,
    client_id: String,
    subject: String,
    scope: String,
    access_token: S,
    refresh_token: S,
    expires_at: u64,
    selection_epoch: String,
}

impl OAuthProvider for Grok {
    fn kind(&self) -> &'static str {
        "grok"
    }
    fn endpoints(&self) -> &'static OAuthEndpoints {
        &OAuthEndpoints {
            profile: "xai.grok.compat.2026-07-31.r1",
            authorize: "https://auth.x.ai/oauth2/authorize",
            token: "https://auth.x.ai/oauth2/token",
            revoke: Some("https://auth.x.ai/oauth2/revoke"),
            userinfo: Some("https://auth.x.ai/oauth2/userinfo"),
            jwks: Some("https://auth.x.ai/.well-known/jwks.json"),
            device: Some("https://auth.x.ai/oauth2/device/code"),
            client_id: "b1a00492-073a-47ea-816f-4c329264a828",
            scopes: &[
                "openid",
                "profile",
                "email",
                "offline_access",
                "grok-cli:access",
                "api:access",
            ],
        }
    }
    fn login_modes(&self) -> &'static [LoginMode] {
        &[LoginMode::PasteCode {
            redirect_uri: REDIRECT,
        }]
    }
    fn token_request(&self, grant: Grant<'_>) -> TokenRequest {
        let id = self.endpoints().client_id;
        match grant {
            Grant::AuthorizationCode {
                code,
                verifier,
                redirect_uri,
                ..
            } => TokenRequest::form(&authorization_code_token_form(
                code.expose_secret(),
                redirect_uri,
                id,
                verifier.expose_secret(),
            )),
            Grant::Refresh { refresh_token } => {
                TokenRequest::form(&refresh_token_form(refresh_token.expose_secret(), id))
            }
        }
    }
    fn parse_token(&self, body: &[u8], now: u64) -> Result<TokenSet, OAuthError> {
        let reply = response(body)?;
        let access_token = reply
            .access_token
            .ok_or(OAuthError::Malformed)?
            .checked(MAX)?;
        let reported = now
            .checked_add(reply.expires_in.unwrap_or(3600))
            .ok_or(OAuthError::Malformed)?;
        let expiry = unsigned_access_token_exp(access_token.expose_secret(), MAX)
            .map_or(reported, |e| e.min(reported));
        if expiry <= now.saturating_add(60) {
            return Err(OAuthError::Expired);
        }
        Ok(TokenSet {
            received_at: now,
            account_uuid: None,
            access_token,
            refresh_token: reply
                .refresh_token
                .filter(|t| !t.0.expose_secret().is_empty())
                .map(|t| t.checked(MAX))
                .transpose()?,
            id_token: reply.id_token.map(|t| t.checked(MAX)).transpose()?,
            access_expires_at_unix: expiry,
            scopes: self
                .endpoints()
                .scopes
                .iter()
                .map(|s| (*s).into())
                .collect(),
        })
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
        AccountBinding::new(subject).map_err(|_| OAuthError::Identity)?;
        Ok(identity(subject.into(), selection()?))
    }
    fn fields(&self, tokens: &TokenSet, id: &AccountIdentity) -> CredentialFields {
        fields(tokens, Some(("x-userid", &id.account)))
    }
    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
    fn unknown_is_reclaimable(&self) -> bool {
        true
    }
    fn encode_payload(&self, tokens: &TokenSet, id: &AccountIdentity) -> SecretBytes {
        encode(&Stored {
            version: 3,
            issuer: ISSUER.into(),
            client_id: self.endpoints().client_id.into(),
            subject: id.account.clone(),
            scope: tokens.scopes.join(" "),
            access_token: tokens.access_token.expose_secret(),
            refresh_token: tokens.refresh(),
            expires_at: tokens.access_expires_at_unix,
            selection_epoch: id.wire_identity["grok_selection_epoch"].clone(),
        })
    }
    fn decode_payload(&self, payload: &[u8]) -> Result<(TokenSet, AccountIdentity), OAuthError> {
        let row: Stored<Secret> = stored(payload, 3)?;
        if row.version != 3
            || row.issuer != ISSUER
            || row.client_id != self.endpoints().client_id
            || row.scope != self.endpoints().scopes.join(" ")
            || !crate::auth::valid_login_selection_epoch(&row.selection_epoch)
            || AccountBinding::new(&row.subject).is_err()
        {
            return Err(OAuthError::Payload);
        }
        Ok((
            TokenSet {
                received_at: 0,
                account_uuid: None,
                access_token: row.access_token.checked(MAX)?,
                refresh_token: Some(row.refresh_token.checked(MAX)?),
                id_token: None,
                access_expires_at_unix: row.expires_at,
                scopes: row.scope.split(' ').map(str::to_owned).collect(),
            },
            identity(row.subject, row.selection_epoch),
        ))
    }
}
fn identity(subject: String, epoch: String) -> AccountIdentity {
    AccountIdentity {
        wire_identity: [
            ("grok_subject".into(), subject.clone()),
            ("grok_selection_epoch".into(), epoch),
        ]
        .into(),
        account: subject,
    }
}

/// Validate discovery against the pins. Never use discovered URLs for requests.
pub fn check_discovery(doc: &serde_json::Value) -> Result<(), OAuthError> {
    let pins = Grok.endpoints();
    for (field, expected) in [
        ("issuer", Some(ISSUER)),
        ("authorization_endpoint", Some(pins.authorize)),
        ("token_endpoint", Some(pins.token)),
        ("device_authorization_endpoint", pins.device),
        ("revocation_endpoint", pins.revoke),
        ("userinfo_endpoint", pins.userinfo),
        ("jwks_uri", pins.jwks),
    ] {
        if doc[field].as_str() != expected {
            return Err(OAuthError::Drift(CompatibilityDrift::Endpoint { field }));
        }
    }
    if let Some(value) = doc.get("scopes_supported") {
        let drift = OAuthError::Drift(CompatibilityDrift::Endpoint {
            field: "scopes_supported",
        });
        let scopes = value.as_array().ok_or_else(|| drift.clone())?;
        if scopes.iter().any(|s| !s.is_string())
            || pins
                .scopes
                .iter()
                .any(|s| !scopes.iter().any(|v| v.as_str() == Some(s)))
        {
            return Err(drift);
        }
    }
    Ok(())
}
