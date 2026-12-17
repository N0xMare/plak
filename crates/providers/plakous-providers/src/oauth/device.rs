//! Codex's two device endpoints return a PKCE grant, not bearer tokens.
use super::{
    Login, OAuthError, Secret, SecretString, TokenRequest,
    pkce::{self, Authorization},
};
use crate::auth::PkceVerifier;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::time::timeout_at;

#[derive(Deserialize)]
struct Challenge {
    device_auth_id: Secret,
    #[serde(alias = "usercode")]
    user_code: Secret,
    interval: String,
}
#[derive(Deserialize)]
struct Approval {
    authorization_code: Secret,
    code_challenge: Secret,
    code_verifier: Secret,
}
#[derive(Serialize)]
struct Poll<'a> {
    device_auth_id: &'a str,
    user_code: &'a str,
}

pub struct Device {
    login: Login,
    user_code: SecretString,
    auth_id: SecretString,
    interval: Duration,
    deadline: Instant,
}
impl Login {
    pub async fn device(self) -> Result<Device, OAuthError> {
        let provider = self.core.provider();
        if provider.kind() != "codex" {
            return Err(OAuthError::UnsupportedMode);
        }
        let pins = provider.endpoints();
        let body = TokenRequest::json(&serde_json::json!({"client_id":pins.client_id}));
        let reply = self
            .core
            .http
            .post(pins.device.ok_or(OAuthError::UnsupportedMode)?, body)
            .await?;
        if reply.status == 404 {
            return Err(OAuthError::UnsupportedMode);
        }
        let challenge: Challenge =
            serde_json::from_slice(reply.json()?).map_err(|_| OAuthError::Malformed)?;
        let user_code = challenge.user_code.checked(64)?;
        if !user_code
            .expose_secret()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(OAuthError::Malformed);
        }
        let seconds = challenge
            .interval
            .trim()
            .parse::<u64>()
            .map_err(|_| OAuthError::Malformed)?;
        if seconds > 30 {
            return Err(OAuthError::Malformed);
        }
        Ok(Device {
            login: self,
            user_code,
            auth_id: challenge.device_auth_id.checked(16384)?,
            interval: Duration::from_secs(seconds.max(1)),
            deadline: Instant::now() + Duration::from_secs(900),
        })
    }
}
impl Device {
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }
    pub const VERIFICATION_URL: &'static str = "https://auth.openai.com/codex/device";
    #[must_use]
    pub fn user_code(&self) -> &str {
        self.user_code.expose_secret()
    }
    pub async fn poll(self) -> Result<(Login, Authorization), OAuthError> {
        while Instant::now() < self.deadline {
            let request = TokenRequest::json(&Poll {
                device_auth_id: self.auth_id.expose_secret(),
                user_code: self.user_code(),
            });
            let post = self.login.core.http.post(
                "https://auth.openai.com/api/accounts/deviceauth/token",
                request,
            );
            let reply = timeout_at(self.deadline.into(), post)
                .await
                .map_err(|_| OAuthError::Expired)??;
            if matches!(reply.status, 403 | 404) {
                tokio::time::sleep(
                    self.interval
                        .min(self.deadline.saturating_duration_since(Instant::now())),
                )
                .await;
                continue;
            }
            let approved: Approval =
                serde_json::from_slice(reply.json()?).map_err(|_| OAuthError::Malformed)?;
            let verifier =
                PkceVerifier::new(approved.code_verifier.0).map_err(|_| OAuthError::Malformed)?;
            if !pkce::matches(
                verifier.challenge().as_str(),
                approved.code_challenge.0.expose_secret(),
            ) {
                return Err(OAuthError::Identity);
            }
            return Ok((
                self.login,
                Authorization {
                    kind: "codex",
                    code: approved.authorization_code.checked(16384)?,
                    verifier: verifier.expose_secret().into(),
                    redirect: "https://auth.openai.com/deviceauth/callback".into(),
                    state: None,
                    nonce: None,
                    deadline: self.deadline,
                },
            ));
        }
        Err(OAuthError::Expired)
    }
}
