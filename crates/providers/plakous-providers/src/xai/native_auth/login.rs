//! The remote browser login: the operator pastes the pinned redirect.

use super::{
    Arc, CallbackBinding, CallbackQueryPolicy, CredentialFence, Instant, ManagerCore,
    OAuthCallbackOutcome, PkceS256, XAI_OAUTH_SCOPE, XaiNativeAuthError, XaiSubscriptionStatus,
    Zeroizing, fmt, map_oauth_workflow_error, parse_remote_authorization_input, until_deadline,
};

pub(super) struct BrowserLoginFlow {
    pub(super) core: Arc<ManagerCore>,
    pub(super) baseline: Option<CredentialFence>,
    /// The redirect this attempt sent; callbacks and the code exchange use it.
    pub(super) redirect_uri: String,
    pub(super) pkce: PkceS256,
    pub(super) binding: CallbackBinding,
    pub(super) authorization_url: Zeroizing<String>,
    pub(super) deadline: Instant,
    pub(super) replacement: crate::auth::LoginReplacement,
}

impl BrowserLoginFlow {
    pub(super) fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    pub(super) fn ensure_active(&self) -> Result<(), XaiNativeAuthError> {
        self.core.ensure_flow_active(self.deadline)
    }

    pub(super) async fn complete_callback(
        self,
        callback: OAuthCallbackOutcome,
    ) -> Result<XaiSubscriptionStatus, XaiNativeAuthError> {
        self.ensure_active()?;
        let code = match callback {
            OAuthCallbackOutcome::AuthorizationCode { code, state } => {
                self.binding
                    .verify(&state, self.binding.expose_nonce())
                    .map_err(|_| XaiNativeAuthError::InvalidCallback)?;
                code
            }
            OAuthCallbackOutcome::ProviderError { state } => {
                self.binding
                    .verify(&state, self.binding.expose_nonce())
                    .map_err(|_| XaiNativeAuthError::InvalidCallback)?;
                return Err(XaiNativeAuthError::AuthorizationDenied);
            }
        };
        until_deadline(
            self.deadline,
            || XaiNativeAuthError::LoginExpired,
            self.core.exchange_code(
                code,
                &self.redirect_uri,
                &self.pkce,
                Some(self.binding.expose_nonce()),
                super::manager_core::LoginCommit {
                    baseline: self.baseline.as_ref(),
                    replacement: self.replacement,
                },
                self.deadline,
            ),
        )
        .await
    }
}

/// Non-cloneable redacted browser-login capability for pasted callbacks.
///
/// This handle owns the PKCE verifier, state, nonce, selected-slot baseline
/// and deadline of one attempt, and no socket.
pub struct XaiRemoteBrowserLogin {
    pub(super) flow: BrowserLoginFlow,
}

impl XaiRemoteBrowserLogin {
    /// Returns the exact xAI authorization URL the app should open.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        self.flow.authorization_url()
    }

    /// Which provider account this login may replace in a signed-in slot.
    /// The default admits any account.
    pub fn set_replacement(&mut self, replacement: crate::auth::LoginReplacement) {
        self.flow.replacement = replacement;
    }

    /// Checks a paste without consuming this attempt or starting an exchange.
    ///
    /// # Errors
    /// Returns a redacted deadline, profile, callback or denial refusal.
    pub fn validate_authorization_input(&self, input: &str) -> Result<(), XaiNativeAuthError> {
        self.flow.ensure_active()?;
        match parse_remote_authorization_input(
            input,
            self.flow.binding.expose_state(),
            &self.flow.redirect_uri,
            xai_callback_policy(),
        )
        .map_err(map_oauth_workflow_error)?
        {
            OAuthCallbackOutcome::AuthorizationCode { state, .. } => self
                .flow
                .binding
                .verify(&state, self.flow.binding.expose_nonce())
                .map_err(|_| XaiNativeAuthError::InvalidCallback),
            OAuthCallbackOutcome::ProviderError { state } => {
                self.flow
                    .binding
                    .verify(&state, self.flow.binding.expose_nonce())
                    .map_err(|_| XaiNativeAuthError::InvalidCallback)?;
                Err(XaiNativeAuthError::AuthorizationDenied)
            }
        }
    }

    /// Validates and consumes one pasted authorization input, then performs the
    /// shared token, identity, and selected-slot installation.
    ///
    /// Accepts either:
    /// - the complete loopback redirect URL (`http://127.0.0.1:<port>/callback?code=…&state=…`), or
    /// - a bare authorization `code` (paired with this attempt's owned `state`).
    ///
    /// The input is never included in an error or response. Full redirect URLs
    /// must still match the pinned callback grammar and attempt-owned state.
    /// Bare codes are validated as URL-safe tokens and bound to this attempt's
    /// stored state (same CSRF protection as a state-bearing redirect).
    ///
    /// # Errors
    ///
    /// Fails closed for callback, correlation, deadline, token, identity,
    /// scope, account, or storage errors.
    pub async fn complete(
        self,
        authorization_input: &str,
    ) -> Result<XaiSubscriptionStatus, XaiNativeAuthError> {
        self.flow.ensure_active()?;
        let callback = parse_remote_authorization_input(
            authorization_input,
            self.flow.binding.expose_state(),
            &self.flow.redirect_uri,
            xai_callback_policy(),
        )
        .map_err(map_oauth_workflow_error)?;
        self.flow.complete_callback(callback).await
    }
}

impl fmt::Debug for XaiRemoteBrowserLogin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("XaiRemoteBrowserLogin(<redacted non-cloneable login>)")
    }
}

pub(super) fn xai_callback_policy() -> CallbackQueryPolicy {
    CallbackQueryPolicy::xai(XAI_OAUTH_SCOPE)
}
