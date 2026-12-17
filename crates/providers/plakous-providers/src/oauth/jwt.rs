//! Signing keys are scoped to one pinned issuer. A cache miss, including
//! the HTTP fetch, runs under the shared single-flight cache's deadline.
use super::{
    IdTokenVerifier, OAuthError, OAuthProvider, SecretString, TokenSet, grok, pkce, usage::Http,
};
use crate::auth::oauth_orchestrator::{
    AudienceClaim, FetchedJwks, JwksCache, JwksResolvePolicy, jwt::decode,
    parse_cache_control_max_age,
};
use crate::transport::HeaderName;
use OAuthError::{Identity, SigningKeys};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode_header};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(super) struct Keys {
    cache: JwksCache<DecodingKey>,
    provider: &'static dyn OAuthProvider,
}
impl Keys {
    pub fn new(provider: &'static dyn OAuthProvider) -> Self {
        let policy = if provider.kind() == "codex" {
            JwksResolvePolicy::codex()
        } else {
            JwksResolvePolicy::xai()
        };
        Self {
            cache: JwksCache::new(policy, 64),
            provider,
        }
    }
    pub async fn resolve<'a>(
        &self,
        http: &Http,
        tokens: &TokenSet,
        nonce: Option<&'a str>,
    ) -> Result<Verifier<'a>, OAuthError> {
        let codex = self.provider.kind() == "codex";
        let url = self.provider.endpoints().jwks.ok_or(Identity)?;
        let token = tokens.id_token.as_ref().ok_or(Identity)?;
        let header = decode_header(token.expose_secret()).map_err(|_| Identity)?;
        let algorithm = if codex {
            Algorithm::RS256
        } else {
            Algorithm::ES256
        };
        let kid = header.kid.ok_or(Identity)?;
        if header.alg != algorithm
            || !valid_component(&kid, 128, codex)
            || header.typ.is_some_and(|t| {
                if codex {
                    !t.eq_ignore_ascii_case("JWT")
                } else {
                    t != "JWT"
                }
            })
            || header.jku.is_some()
            || header.jwk.is_some()
            || header.x5u.is_some()
            || header.x5c.is_some()
            || header.x5t.is_some()
            || header.x5t_s256.is_some()
            || header.cty.is_some()
            || header.crit.is_some()
            || header.enc.is_some()
            || header.zip.is_some()
            || (!codex && !header.extras.inner().is_empty())
        {
            return Err(Identity);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let key = self
            .cache
            .resolve(
                &kid,
                Some(deadline),
                || OAuthError::Expired,
                || SigningKeys,
                || async {
                    let reply = http.get(url, None).await.map_err(|_| SigningKeys)?;
                    let keys = parse_keys(reply.json().map_err(|_| SigningKeys)?, codex)?;
                    let ttl = if codex {
                        reply
                            .headers
                            .get(&HeaderName::from_static("cache-control"))
                            .and_then(|v| v.to_str().ok())
                            .and_then(parse_cache_control_max_age)
                            .unwrap_or(Duration::from_secs(300))
                            .min(Duration::from_secs(3600))
                    } else {
                        Duration::from_secs(600)
                    };
                    Ok(FetchedJwks {
                        keys,
                        expires_at: Instant::now() + ttl,
                    })
                },
            )
            .await?;
        Ok(Verifier {
            algorithm,
            key,
            nonce,
        })
    }
}
fn valid_component(value: &str, max: usize, codex: bool) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'.' | b'_' | b':')
                || b == if codex { b'/' } else { b'~' }
        })
}
#[derive(Deserialize)]
struct Document {
    keys: Vec<Value>,
}
fn parse_keys(body: &[u8], codex: bool) -> Result<BTreeMap<String, DecodingKey>, OAuthError> {
    let doc: Document = serde_json::from_slice(body).map_err(|_| SigningKeys)?;
    if doc.keys.len() > 16 {
        return Err(SigningKeys);
    }
    if codex && !doc.keys.iter().any(|row| row["alg"] == "RS256") {
        return Err(OAuthError::Drift(
            crate::auth::CompatibilityDrift::SigningAlgorithm,
        ));
    }
    let mut keys = BTreeMap::new();
    for row in doc.keys {
        if codex && row["alg"] != "RS256" {
            continue;
        }
        let kid = row["kid"].as_str().ok_or(SigningKeys)?;
        if !valid_component(kid, 128, codex)
            || row["use"] != "sig"
            || row
                .get("key_ops")
                .is_some_and(|ops| ops != &serde_json::json!(["verify"]))
        {
            return Err(SigningKeys);
        }
        let key = if codex {
            let n = row["n"].as_str().ok_or(SigningKeys)?;
            let e = row["e"].as_str().ok_or(SigningKeys)?;
            if row["kty"] != "RSA" || n.len() > 2048 || e != "AQAB" {
                return Err(SigningKeys);
            }
            let modulus = URL_SAFE_NO_PAD.decode(n).map_err(|_| SigningKeys)?;
            let size = modulus.iter().position(|b| *b != 0).ok_or(SigningKeys)?;
            let significant = &modulus[size..];
            if significant.len() < 256 || (significant.len() == 256 && significant[0] < 128) {
                return Err(SigningKeys);
            }
            DecodingKey::from_rsa_components(n, e)
        } else {
            let x = row["x"].as_str().ok_or(SigningKeys)?;
            let y = row["y"].as_str().ok_or(SigningKeys)?;
            if row["alg"] != "ES256"
                || row["kty"] != "EC"
                || row["crv"] != "P-256"
                || x.len() != 43
                || y.len() != 43
            {
                return Err(SigningKeys);
            }
            DecodingKey::from_ec_components(x, y)
        }
        .map_err(|_| SigningKeys)?;
        if keys.insert(kid.into(), key).is_some() {
            return Err(SigningKeys);
        }
    }
    if keys.is_empty() {
        return Err(SigningKeys);
    }
    Ok(keys)
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    iss: String,
    aud: AudienceClaim,
    azp: Option<String>,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    nonce: Option<String>,
    #[serde(rename = "https://api.openai.com/auth")]
    auth: Option<OpenAiAuth>,
}
#[derive(Deserialize)]
struct OpenAiAuth {
    chatgpt_account_id: String,
}

pub(super) struct Verifier<'a> {
    algorithm: Algorithm,
    key: DecodingKey,
    nonce: Option<&'a str>,
}
impl IdTokenVerifier for Verifier<'_> {
    fn verify(
        &self,
        token: &SecretString,
        audience: &str,
        now: u64,
    ) -> Result<Map<String, Value>, OAuthError> {
        let codex = self.algorithm == Algorithm::RS256;
        let issuer = if codex {
            "https://auth.openai.com"
        } else {
            grok::ISSUER
        };
        let mut validation = Validation::new(self.algorithm);
        validation.set_audience(&[audience]);
        validation.set_issuer(&[issuer]);
        // Apply both time bounds against the same receipt clock, below.
        validation.validate_exp = false;
        let c = decode::<Claims>(token.expose_secret(), &self.key, &validation)
            .map_err(|_| Identity)?
            .claims;
        let latest = now.saturating_add(if codex { 30 } else { 60 });
        if c.iss != issuer
            || !c.aud.is_exact(audience)
            || c.azp.is_some_and(|party| party != audience)
            || c.iat > latest
            || c.nbf.is_some_and(|v| v > latest)
            || c.sub.is_empty()
            || c.sub.len() > 256
            || self.nonce.is_some_and(|expected| {
                c.nonce
                    .as_deref()
                    .is_none_or(|n| !pkce::matches(expected, n))
            })
        {
            return Err(Identity);
        }
        let mut claims = Map::new();
        if codex {
            if c.exp <= now.saturating_add(300) || c.exp <= c.iat || c.exp - c.iat > 86400 {
                return Err(Identity);
            }
            claims.insert("https://api.openai.com/auth".into(),serde_json::json!({"chatgpt_account_id":c.auth.ok_or(Identity)?.chatgpt_account_id}));
        } else if c.exp.saturating_add(60) < now || !valid_component(&c.sub, 256, false) {
            return Err(Identity);
        }
        claims.insert("sub".into(), c.sub.into());
        Ok(claims)
    }
}
