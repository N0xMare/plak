//! The paste-complete Claude OAuth login.

use super::{
    Arc, CLAUDE_OAUTH_REDIRECT_URI, ClaudeNativeAuthError, ClaudeSubscriptionStatus,
    CredentialFence, Instant, ManagerCore, PkceS256, claude_token_code_body, fmt,
    parse_claude_oauth_authorization_input, parse_claude_oauth_token_grant, until_flow_deadline,
};

/// Non-cloneable paste-complete Claude OAuth login.
pub struct ClaudeOAuthLogin {
    pub(super) core: Arc<ManagerCore>,
    pub(super) baseline: Option<CredentialFence>,
    pub(super) pkce: PkceS256,
    pub(super) state: crate::auth::SecretString,
    pub(super) authorization_url: String,
    pub(super) deadline: Instant,
    pub(super) replacement: crate::auth::LoginReplacement,
}

impl ClaudeOAuthLogin {
    /// Returns the exact authorization URL the app should open.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// Which provider account this login may replace in a signed-in slot.
    /// The default admits any account.
    pub fn set_replacement(&mut self, replacement: crate::auth::LoginReplacement) {
        self.replacement = replacement;
    }

    /// Checks a paste without consuming this attempt or starting an exchange.
    ///
    /// # Errors
    /// Returns a redacted deadline, profile or callback refusal.
    pub fn validate_authorization_input(&self, input: &str) -> Result<(), ClaudeNativeAuthError> {
        self.core.ensure_flow_active(self.deadline)?;
        parse_claude_oauth_authorization_input(input, self.state.expose_secret())
            .map(zeroize::Zeroizing::new)
            .map(|_| ())
            .ok_or(ClaudeNativeAuthError::InvalidCallback)
    }

    /// Validates pasted authorization input and exchanges the code for tokens.
    ///
    /// # Errors
    ///
    /// Fails closed for callback, deadline, token, scope, or storage errors.
    pub async fn complete(
        self,
        authorization_input: &str,
    ) -> Result<ClaudeSubscriptionStatus, ClaudeNativeAuthError> {
        self.core.ensure_flow_active(self.deadline)?;
        let verifier = self.pkce.verifier().expose_secret();
        let state = self.state.expose_secret();
        let code = parse_claude_oauth_authorization_input(authorization_input, state)
            .ok_or(ClaudeNativeAuthError::InvalidCallback)?;
        let body = claude_token_code_body(&code, CLAUDE_OAUTH_REDIRECT_URI, verifier, state);
        let response = until_flow_deadline(self.deadline, self.core.post_json(body)).await?;
        let grant = parse_claude_oauth_token_grant(&response)
            .map_err(|_| ClaudeNativeAuthError::LoginTokenExchange)?;
        let scope = grant
            .scope()
            .ok_or(ClaudeNativeAuthError::CompatibilityDrift(
                crate::auth::CompatibilityDrift::GrantedScope,
            ))?;
        crate::auth::oauth_workflow::validate_granted_scope(
            Some(scope),
            crate::anthropic::oauth::CLAUDE_OAUTH_INFERENCE_SCOPE,
        )
        .map_err(ClaudeNativeAuthError::CompatibilityDrift)?;
        if grant.refresh_token().is_none() {
            return Err(ClaudeNativeAuthError::LoginTokenExchange);
        }
        self.core.ensure_flow_active(self.deadline)?;
        self.core
            .persist_grant(self.baseline.as_ref(), &grant, self.replacement)
    }
}

impl fmt::Debug for ClaudeOAuthLogin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ClaudeOAuthLogin(<redacted non-cloneable login>)")
    }
}
