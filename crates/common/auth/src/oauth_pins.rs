//! Generic OAuth and compatibility pin values for subscription dialects.
//!
//! These tables are credential-free immutable facts only. They deliberately
//! contain no OAuth workflow, HTTP client, secret material, or manager logic.
//! Provider crates own every concrete pin table. This module owns only the
//! closed value shapes and provider-neutral validation laws consumed by the
//! shared auth workflow.

/// Seconds in one UTC day.
pub const DAY_SECONDS: u64 = 86_400;

/// Hard window of every subscription compatibility profile: a profile
/// is due for re-review this long after its review.
pub const SUBSCRIPTION_REVIEW_WINDOW_SECONDS: u64 = 90 * DAY_SECONDS;

/// Pure OAuth client, endpoint, and loopback pins for a subscription dialect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubscriptionOAuthPins {
    /// Public OAuth client identifier (not a secret).
    pub client_id: &'static str,
    /// Authentication origin / issuer base URL in the dialect's exact form.
    pub auth_origin: &'static str,
    /// Optional OIDC discovery document URL when the dialect pins one.
    pub oidc_discovery_url: Option<&'static str>,
    /// Exact space-delimited scope string in pinned wire order.
    pub scopes: &'static str,
    /// Authorization endpoint path.
    pub authorize_path: &'static str,
    /// Token endpoint path.
    pub token_path: &'static str,
    /// Token revocation endpoint path.
    pub revoke_path: &'static str,
    /// JWKS endpoint path relative to the auth origin.
    pub jwks_path: &'static str,
    /// Userinfo endpoint path.
    pub userinfo_path: &'static str,
    /// Device authorization (or user-code) endpoint path.
    pub device_authorization_path: &'static str,
    /// Optional second device token path (Codex-style dual endpoints).
    pub device_token_path: Option<&'static str>,
    /// Optional device verification UI path when distinct from authorization.
    pub device_verification_path: Option<&'static str>,
    /// Optional device redirect path when distinct from the browser callback.
    pub device_redirect_path: Option<&'static str>,
    /// Browser callback path component.
    pub browser_callback_path: &'static str,
    /// Exact primary loopback redirect URI registered for the public client.
    pub loopback_redirect_uri: &'static str,
    /// Host:port authority of the primary loopback redirect (no scheme/path).
    pub loopback_authority: &'static str,
    /// Loopback ports the dialect may bind, in preference order.
    pub loopback_ports: &'static [u16],
}

impl SubscriptionOAuthPins {
    /// Returns the primary loopback port from the pin table.
    #[must_use]
    pub const fn primary_loopback_port(self) -> u16 {
        self.loopback_ports[0]
    }

    /// Canonical encoding of every consent-bearing fact in this table: one
    /// `name=value` line per field in declaration order, `-` for an absent
    /// value. Provider fingerprint tests hash it so that a pin edit without a
    /// contract-revision bump fails (spec 01 §7.2).
    #[must_use]
    pub fn consent_fact_lines(self) -> String {
        let Self {
            client_id,
            auth_origin,
            oidc_discovery_url,
            scopes,
            authorize_path,
            token_path,
            revoke_path,
            jwks_path,
            userinfo_path,
            device_authorization_path,
            device_token_path,
            device_verification_path,
            device_redirect_path,
            browser_callback_path,
            loopback_redirect_uri,
            loopback_authority,
            loopback_ports,
        } = self;
        let ports = loopback_ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let lines: [(&str, &str); 17] = [
            ("client_id", client_id),
            ("auth_origin", auth_origin),
            ("oidc_discovery_url", oidc_discovery_url.unwrap_or("-")),
            ("scopes", scopes),
            ("authorize_path", authorize_path),
            ("token_path", token_path),
            ("revoke_path", revoke_path),
            ("jwks_path", jwks_path),
            ("userinfo_path", userinfo_path),
            ("device_authorization_path", device_authorization_path),
            ("device_token_path", device_token_path.unwrap_or("-")),
            (
                "device_verification_path",
                device_verification_path.unwrap_or("-"),
            ),
            ("device_redirect_path", device_redirect_path.unwrap_or("-")),
            ("browser_callback_path", browser_callback_path),
            ("loopback_redirect_uri", loopback_redirect_uri),
            ("loopback_authority", loopback_authority),
            ("loopback_ports", &ports),
        ];
        let mut encoded = String::new();
        for (name, value) in lines {
            encoded.push_str(name);
            encoded.push('=');
            encoded.push_str(value);
            encoded.push('\n');
        }
        encoded
    }
}

#[cfg(test)]
pub(crate) const fn browser_test_pins() -> SubscriptionOAuthPins {
    SubscriptionOAuthPins {
        client_id: "browser-test-client",
        auth_origin: "https://browser.example/",
        oidc_discovery_url: None,
        scopes: "openid offline_access",
        authorize_path: "/oauth/authorize",
        token_path: "/oauth/token",
        revoke_path: "/oauth/revoke",
        jwks_path: "/.well-known/jwks.json",
        userinfo_path: "/oauth/userinfo",
        device_authorization_path: "/oauth/device/code",
        device_token_path: Some("/oauth/device/token"),
        device_verification_path: Some("/device"),
        device_redirect_path: Some("/device/callback"),
        browser_callback_path: "/callback",
        loopback_redirect_uri: "http://localhost:1455/callback",
        loopback_authority: "localhost:1455",
        loopback_ports: &[1455, 1457],
    }
}

#[cfg(test)]
pub(crate) const fn oidc_test_pins() -> SubscriptionOAuthPins {
    SubscriptionOAuthPins {
        client_id: "oidc-test-client",
        auth_origin: "https://oidc.example",
        oidc_discovery_url: Some("https://oidc.example/.well-known/openid-configuration"),
        scopes: "openid profile offline_access",
        authorize_path: "/oauth2/authorize",
        token_path: "/oauth2/token",
        revoke_path: "/oauth2/revoke",
        jwks_path: "/.well-known/jwks.json",
        userinfo_path: "/oauth2/userinfo",
        device_authorization_path: "/oauth2/device/code",
        device_token_path: None,
        device_verification_path: None,
        device_redirect_path: None,
        browser_callback_path: "/callback",
        loopback_redirect_uri: "http://127.0.0.1:56121/callback",
        loopback_authority: "127.0.0.1:56121",
        loopback_ports: &[56121],
    }
}

/// Pure compatibility-profile identity and lifecycle pins.
///
/// Consent binds the contract revision (profile, source, notice and
/// kill-switch revisions), never the review or review-due dates: a re-review that
/// changes no contract keeps every earlier acceptance current.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompatibilityProfilePins {
    /// Immutable subscription-integration profile identifier.
    pub profile_id: &'static str,
    /// Immutable reviewed source revision the profile was pinned from.
    pub source_revision: &'static str,
    /// Optional human-readable source locator (URL or path).
    pub source_locator: Option<&'static str>,
    /// Exact operator notice revision required for acceptance.
    pub notice_revision: &'static str,
    /// Locally reviewable kill-switch revision bound into acceptance.
    pub kill_switch_revision: &'static str,
    /// UTC review timestamp (Unix seconds).
    pub reviewed_at_unix: u64,
    /// Advisory compatibility review due date (Unix seconds).
    pub review_due_at_unix: u64,
    /// Compiled local kill-switch state.
    pub killed: bool,
}

impl CompatibilityProfilePins {
    /// Returns whether an acceptance is current against this profile.
    ///
    /// The review date is advisory. A withdrawn profile or an acceptance
    /// from the future is not current.
    #[must_use]
    pub const fn is_acceptance_current_at(
        self,
        accepted_at_unix: u64,
        now_unix: u64,
        killed: bool,
    ) -> bool {
        !self.killed && !killed && accepted_at_unix <= now_unix
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests {
    use super::CompatibilityProfilePins;

    const fn profile_pins() -> CompatibilityProfilePins {
        CompatibilityProfilePins {
            profile_id: "test.compat.r1",
            source_revision: "test-source-r1",
            source_locator: None,
            notice_revision: "test-notice-r1",
            kill_switch_revision: "test-kill-r1",
            reviewed_at_unix: 100,
            review_due_at_unix: 200,
            killed: false,
        }
    }

    #[test]
    fn review_date_does_not_fence_consent_but_kill_and_future_acceptance_do() {
        let pins = profile_pins();
        let accepted_at = pins.reviewed_at_unix;
        let now = pins.review_due_at_unix + 1;
        assert!(pins.is_acceptance_current_at(accepted_at, now, false));
        assert!(!pins.is_acceptance_current_at(now + 1, now, false));
        assert!(!pins.is_acceptance_current_at(accepted_at, now, true));
    }

    #[test]
    fn consent_fact_lines_encode_every_field_in_order() {
        let lines = super::browser_test_pins().consent_fact_lines();
        assert_eq!(lines.lines().count(), 17);
        assert!(
            lines.starts_with(
                "client_id=browser-test-client\nauth_origin=https://browser.example/\n"
            )
        );
        assert!(lines.contains("\noidc_discovery_url=-\n"));
        assert!(lines.ends_with("loopback_authority=localhost:1455\nloopback_ports=1455,1457\n"));
        assert_ne!(lines, super::oidc_test_pins().consent_fact_lines());
    }

    #[test]
    fn subscription_window_is_ninety_days() {
        assert_eq!(super::SUBSCRIPTION_REVIEW_WINDOW_SECONDS, 90 * 86_400);
        assert_eq!(super::DAY_SECONDS, 86_400);
    }
}
