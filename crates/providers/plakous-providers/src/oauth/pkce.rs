//! One authorization URL, redirect, verifier and correlation binding per attempt.
use super::{Grant, OAuthError, OAuthProvider, SecretString, claude, grok};
use crate::auth::oauth_workflow::{
    CallbackQueryPolicy, OAuthCallbackOutcome, parse_remote_authorization_input,
};
use crate::auth::{CallbackBinding, PkceS256};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq as _;

pub(super) fn matches(expected: &str, actual: &str) -> bool {
    !expected.is_empty() && bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
}
fn bare(code: &str) -> bool {
    (16..=2048).contains(&code.len())
        && code.bytes().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~' | b'/' | b'+' | b'=')
        })
}

/// A pasted bare code is still bound by PKCE. Never discard a present state.
#[must_use]
pub fn parse_claude_oauth_authorization_input(
    input: &str,
    expected_state: &str,
) -> Option<SecretString> {
    let input = input.trim();
    if expected_state.is_empty() || input.len() > 8192 {
        return None;
    }
    let (code, state) = if !input.contains("code=") && !input.contains("://") {
        let (code, state) = input
            .split_once('#')
            .map_or((input, None), |(c, s)| (c, Some(s)));
        if !bare(code) {
            return None;
        }
        (code.into(), state.map(str::to_owned))
    } else {
        claude_query(input)?
    };
    if let Some(state) = state
        && !bool::from(state.as_bytes().ct_eq(expected_state.as_bytes()))
    {
        return None;
    }
    Some(code)
}

fn claude_query(input: &str) -> Option<(SecretString, Option<String>)> {
    let query = if let Some((prefix, query)) = input.split_once('?') {
        if !matches!(
            prefix,
            claude::REDIRECT | "https://console.anthropic.com/oauth/code/callback"
        ) {
            return None;
        }
        query
    } else {
        input
    };
    if query.contains(['#', ' '])
        || query.split('&').any(|s| !s.contains('='))
        || query.split('%').skip(1).any(|tail| {
            !tail
                .as_bytes()
                .get(..2)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
        })
    {
        return None;
    }
    let mut code = None;
    let mut state = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if value.is_empty() || !value.bytes().all(|b| (32..=126).contains(&b)) {
            return None;
        }
        match key.as_ref() {
            "code" if code.is_none() => code = Some(value.into_owned().into()),
            "state" if state.is_none() && value.len() <= 128 => state = Some(value.into_owned()),
            "scope" => (),
            _ => return None,
        }
    }
    Some((code?, state))
}

pub struct Attempt {
    provider: &'static dyn OAuthProvider,
    pub(super) redirect: String,
    binding: CallbackBinding,
    pkce: PkceS256,
    pub(super) deadline: Instant,
}
impl Attempt {
    pub fn paste(provider: &'static dyn OAuthProvider) -> Result<Self, OAuthError> {
        let redirect = match provider.kind() {
            "grok" => grok::REDIRECT,
            "claude" => claude::REDIRECT,
            _ => return Err(OAuthError::UnsupportedMode),
        };
        Self::new(provider, redirect.into())
    }
    pub(super) fn new(
        provider: &'static dyn OAuthProvider,
        redirect: String,
    ) -> Result<Self, OAuthError> {
        Ok(Self {
            provider,
            redirect,
            binding: CallbackBinding::generate().map_err(|_| OAuthError::Identity)?,
            pkce: PkceS256::generate().map_err(|_| OAuthError::Identity)?,
            deadline: Instant::now() + Duration::from_secs(600),
        })
    }
    #[must_use]
    pub fn authorization_url(&self) -> SecretString {
        let pins = self.provider.endpoints();
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        if self.provider.kind() == "claude" {
            query
                .append_pair("code", "true")
                .append_pair("client_id", pins.client_id)
                .append_pair("response_type", "code");
        } else {
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", pins.client_id);
        }
        query
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("scope", &pins.scopes.join(" "))
            .append_pair("code_challenge", self.pkce.challenge().as_str())
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", self.binding.expose_state());
        match self.provider.kind() {
            "codex" => {
                query
                    .append_pair("id_token_add_organizations", "true")
                    .append_pair("codex_cli_simplified_flow", "true")
                    .append_pair("originator", "plak");
            }
            "grok" => {
                query
                    .append_pair("nonce", self.binding.expose_nonce())
                    .append_pair("plan", "generic")
                    .append_pair("referrer", "plak");
            }
            _ => (),
        }
        let mut query = query.finish();
        if self.provider.kind() == "claude" {
            query = query.replace('+', "%20");
        }
        format!("{}?{query}", pins.authorize).into()
    }
    pub fn pasted(self, input: &str) -> Result<Authorization, OAuthError> {
        let code = self.code(input)?;
        self.authorize(code)
    }
    /// Checks a paste without consuming this attempt.
    pub fn check(&self, input: &str) -> Result<(), OAuthError> {
        if Instant::now() >= self.deadline {
            return Err(OAuthError::Expired);
        }
        self.code(input).map(drop)
    }
    fn code(&self, input: &str) -> Result<SecretString, OAuthError> {
        let state = self.binding.expose_state();
        match self.provider.kind() {
            "claude" => {
                parse_claude_oauth_authorization_input(input, state).ok_or(OAuthError::Malformed)
            }
            "grok" => self.correlate(
                parse_remote_authorization_input(
                    input,
                    state,
                    &self.redirect,
                    CallbackQueryPolicy::xai(
                        "openid profile email offline_access grok-cli:access api:access",
                    ),
                )
                .map_err(|_| OAuthError::Malformed)?,
            ),
            _ => Err(OAuthError::UnsupportedMode),
        }
    }
    pub(super) fn correlate(
        &self,
        callback: OAuthCallbackOutcome,
    ) -> Result<SecretString, OAuthError> {
        let expected = self.binding.expose_state();
        match callback {
            OAuthCallbackOutcome::AuthorizationCode { mut code, state }
                if matches(expected, &state) =>
            {
                Ok(std::mem::take(&mut *code).into())
            }
            OAuthCallbackOutcome::ProviderError { state } if matches(expected, &state) => {
                Err(OAuthError::Refused {
                    code: "access_denied".into(),
                })
            }
            _ => Err(OAuthError::Identity),
        }
    }
    pub(super) fn authorize(self, code: SecretString) -> Result<Authorization, OAuthError> {
        if Instant::now() >= self.deadline {
            return Err(OAuthError::Expired);
        }
        let kind = self.provider.kind();
        Ok(Authorization {
            kind,
            code,
            verifier: self.pkce.verifier().expose_secret().into(),
            redirect: self.redirect,
            state: (kind == "claude").then(|| self.binding.expose_state().into()),
            nonce: (kind == "grok").then(|| self.binding.expose_nonce().into()),
            deadline: self.deadline,
        })
    }
}

pub struct Authorization {
    pub(super) kind: &'static str,
    pub(super) code: SecretString,
    pub(super) verifier: SecretString,
    pub(super) redirect: String,
    pub(super) state: Option<SecretString>,
    pub(super) nonce: Option<SecretString>,
    pub(super) deadline: Instant,
}
impl Authorization {
    pub fn grant(&self) -> Grant<'_> {
        Grant::AuthorizationCode {
            code: &self.code,
            verifier: &self.verifier,
            redirect_uri: &self.redirect,
            state: self.state.as_ref().map(SecretString::expose_secret),
        }
    }
}
