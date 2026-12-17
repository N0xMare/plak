//! Local account identity, distinct from the vertical's model behavior.

use std::{fmt, str::FromStr};

/// A known credential route, whether or not this build can execute it.
/// Identity parsing never admits a route or resolves credentials.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Vertical {
    /// Claude subscription authentication and native model behavior.
    Claude,
    /// `ChatGPT` subscription authentication and Codex model behavior.
    Codex,
    /// Grok subscription authentication and native model behavior.
    Grok,
    /// Anthropic's direct API-key route, not a Claude subscription.
    Anthropic,
    /// `OpenAI`'s direct API-key route, not a `ChatGPT` subscription.
    OpenAi,
    /// xAI's direct API-key route, not a Grok subscription.
    XaiApi,
    /// `OpenRouter`'s catalog-backed API-key route.
    OpenRouter,
    /// Operator-configured compatible Chat endpoint with optional bearer authentication.
    OpenAiCompat,
}

impl Vertical {
    /// Every known identity, including routes omitted from this build.
    pub const ALL: [Self; 8] = [
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::Anthropic,
        Self::OpenAi,
        Self::XaiApi,
        Self::OpenRouter,
        Self::OpenAiCompat,
    ];

    /// Canonical account prefix, shared by persistence and credential lookup.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::XaiApi => "xai-api",
            Self::OpenRouter => "openrouter",
            Self::OpenAiCompat => "openai-compat",
        }
    }

    /// The Usage surfaces' label for this route's default account, absent on
    /// routes that report no allowance.
    #[must_use]
    pub const fn usage_label(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("Claude"),
            Self::Codex => Some("Codex"),
            Self::Grok => Some("SuperGrok"),
            Self::OpenRouter => Some("OpenRouter"),
            Self::Anthropic | Self::OpenAi | Self::XaiApi | Self::OpenAiCompat => None,
        }
    }

    /// Whether this identity uses an API key rather than subscription OAuth.
    #[must_use]
    pub const fn is_api(self) -> bool {
        matches!(
            self,
            Self::Anthropic | Self::OpenAi | Self::XaiApi | Self::OpenRouter | Self::OpenAiCompat
        )
    }

    /// Admit execution on this route without looking up an account's credentials.
    ///
    /// # Errors
    /// Returns a typed capability refusal if this build omits the route.
    pub fn require(self) -> Result<(), AccountAdmissionError> {
        self.as_str().parse::<AccountRef>().map(|_| ())
    }
}

/// A custodied service credential that is not a model route: a token the
/// credential gateway holds for a platform a line calls as a tool. It has
/// one default account, never a named one, and no model behavior, so it
/// stays out of [`Vertical`] and every model roster.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ServiceKey {
    /// An Amp Threads API personal access token.
    Amp,
}

impl ServiceKey {
    /// Every service key.
    pub const ALL: [Self; 1] = [Self::Amp];

    /// The account id, which is also the key file's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Amp => "amp",
        }
    }

    /// The environment variable that overrides the key file.
    #[must_use]
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::Amp => "AMP_PAT",
        }
    }

    /// The service key `account` names exactly, if any.
    #[must_use]
    pub fn parse(account: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == account)
    }
}

/// A validated named-account suffix, excluding the implicit default account.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AccountName(String);

impl AccountName {
    /// The validated suffix, without the route prefix or slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Accept 1-32 ASCII bytes beginning with a lowercase letter, followed by
    /// lowercase letters, digits or hyphens. `default` is reserved and refused.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        ((1..=32).contains(&name.len())
            && name != "default"
            && name.as_bytes()[0].is_ascii_lowercase()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'))
        .then(|| Self(name.to_owned()))
    }
}

/// Exact local credential identity: a route and an optional validated name.
/// Named accounts never fall back to the route's default credentials.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AccountRef {
    vertical: Vertical,
    name: Option<AccountName>,
    reference: String,
}

impl AccountRef {
    /// The route's implicit default account; no credentials are resolved.
    #[must_use]
    pub fn default_for(vertical: Vertical) -> Self {
        Self {
            vertical,
            name: None,
            reference: vertical.as_str().to_owned(),
        }
    }
    /// The route whose authentication rules govern this account.
    #[must_use]
    pub const fn vertical(&self) -> Vertical {
        self.vertical
    }
    /// The named suffix, or `None` for the implicit default.
    #[must_use]
    pub fn name(&self) -> Option<&AccountName> {
        self.name.as_ref()
    }
    /// Whether this identity requires an isolated named-account source.
    #[must_use]
    pub fn is_named(&self) -> bool {
        self.name.is_some()
    }

    /// Canonical `route` or `route/name`, with accepted route aliases normalized.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.reference
    }

    /// Preserve the default source's identity, or domain-separate it by the exact
    /// named account. This is an authority label, not a credential or endpoint.
    #[must_use]
    pub fn source_authority(&self, default: &str) -> String {
        if self.is_named() {
            format!("{default}/plak.account-scope.v1/{self}")
        } else {
            default.to_owned()
        }
    }

    /// Application credential reference for this exact account, never a secret.
    #[must_use]
    pub fn credential_reference(&self) -> String {
        format!("plak/{self}")
    }
}

impl FromStr for AccountRef {
    type Err = AccountAdmissionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let unknown = || AccountAdmissionError::UnknownAccount {
            account: value.to_owned(),
        };
        let (vertical, name) = value
            .split_once('/')
            .map_or((value, None), |(vertical, name)| (vertical, Some(name)));
        let vertical = match vertical {
            "claude" => Vertical::Claude,
            "codex" | "chatgpt" => Vertical::Codex,
            "grok" | "supergrok" | "xai-oauth" => Vertical::Grok,
            "anthropic" => Vertical::Anthropic,
            "openai" => Vertical::OpenAi,
            "xai-api" => Vertical::XaiApi,
            "openrouter" => Vertical::OpenRouter,
            "openai-compat" if name.is_none() => Vertical::OpenAiCompat,
            _ => return Err(unknown()),
        };
        let name = name
            .map(|name| AccountName::parse(name).ok_or_else(unknown))
            .transpose()?;
        let reference = name.as_ref().map_or_else(
            || vertical.as_str().to_owned(),
            |name| format!("{}/{}", vertical.as_str(), name.as_str()),
        );
        Ok(Self {
            vertical,
            name,
            reference,
        })
    }
}

impl fmt::Display for AccountRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.reference)
    }
}

/// An account selection that cannot be admitted by this build.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountAdmissionError {
    /// The selection does not parse as a known exact account identity.
    UnknownAccount {
        /// Refused input, not a fallback credential reference.
        account: String,
    },
    /// The account's route disagrees with the explicit target.
    AccountTargetMismatch {
        /// Exact account that failed target validation.
        account: String,
    },
    /// The selected account is not in the ready credential state.
    AccountUnavailable {
        /// Exact account whose credential state prevents admission.
        account: String,
    },
    /// An account operation holds its exclusive lifecycle slot.
    AccountBusy {
        /// Exact account whose current operation must settle before retry.
        account: String,
    },
    /// A destructive account action requires sign-out first.
    AccountSignedIn {
        /// Account whose signed-in state prevents the action.
        account: String,
    },
    /// Default account identity cannot be deleted like a named account.
    DefaultAccountNotRemovable {
        /// Default account whose identity must remain readable.
        account: String,
    },
}

impl fmt::Display for AccountAdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAccount { account } => write!(formatter, "unknown_account: `{account}`"),
            Self::AccountTargetMismatch { account } => write!(
                formatter,
                "account_target_mismatch: `{account}` disagrees with the selected target"
            ),
            Self::AccountUnavailable { account } => {
                write!(formatter, "account_unavailable: `{account}`")
            }
            Self::AccountBusy { account } => write!(
                formatter,
                "account_busy: `{account}` is busy; retry after the account operation finishes"
            ),
            Self::AccountSignedIn { account } => write!(
                formatter,
                "account_signed_in: `{account}`; log out first with `plak-gateway logout {account}`"
            ),
            Self::DefaultAccountNotRemovable { account } => write!(
                formatter,
                "default_account_not_removable: `{account}`; use logout or key clear"
            ),
        }
    }
}

impl std::error::Error for AccountAdmissionError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_scopes_preserve_default_bytes_and_distinguish_named_accounts() {
        for vertical in Vertical::ALL
            .into_iter()
            .filter(|v| *v != Vertical::OpenAiCompat)
        {
            let default = AccountRef::default_for(vertical);
            let named: AccountRef = format!("{}/work", vertical.as_str()).parse().unwrap();
            assert_eq!(
                default.source_authority("existing-authority"),
                "existing-authority"
            );
            assert_eq!(
                default.credential_reference(),
                format!("plak/{}", vertical.as_str())
            );
            assert_eq!(
                named.source_authority("existing-authority"),
                format!("existing-authority/plak.account-scope.v1/{named}")
            );
            assert_ne!(
                named.source_authority("existing-authority"),
                format!("{}/other", vertical.as_str())
                    .parse::<AccountRef>()
                    .unwrap()
                    .source_authority("existing-authority")
            );
        }
    }

    #[test]
    fn service_keys_are_exact_and_disjoint_from_model_routes() {
        assert_eq!(ServiceKey::parse("amp"), Some(ServiceKey::Amp));
        for other in ["amp/work", "AMP", " amp", "amp-api", ""] {
            assert_eq!(ServiceKey::parse(other), None, "{other}");
        }
        for key in ServiceKey::ALL {
            assert!(key.as_str().parse::<AccountRef>().is_err());
            assert!(
                Vertical::ALL
                    .iter()
                    .all(|vertical| vertical.as_str() != key.as_str())
            );
        }
    }

    #[test]
    fn names_preserve_verticals_and_canonicalize_only_explicit_aliases() {
        for vertical in Vertical::ALL
            .into_iter()
            .filter(|v| *v != Vertical::OpenAiCompat)
        {
            let default: AccountRef = vertical.as_str().parse().unwrap();
            let named: AccountRef = format!("{}/work", vertical.as_str()).parse().unwrap();
            assert_eq!(default.vertical(), named.vertical());
            assert_eq!(default.vertical().require(), named.vertical().require());
            assert_eq!(named.name().unwrap().as_str(), "work");
            assert_eq!(named.to_string(), format!("{}/work", vertical.as_str()));
        }
        for (alias, canonical) in [
            ("chatgpt/work", "codex/work"),
            ("supergrok/work", "grok/work"),
            ("xai-oauth/work", "grok/work"),
        ] {
            assert_eq!(alias.parse::<AccountRef>().unwrap().to_string(), canonical);
        }
        for invalid in [
            "openai-compat/work",
            "unknown/work",
            "xai",
            "xai/work",
            "openai/default",
            "openai/",
            "openai/a/b",
            "openai/../b",
            "openai/Work",
            "openai/a@b",
            "openai/a%2fb",
            "openai/ work",
            " openai",
            "OPENAI",
        ] {
            assert!(invalid.parse::<AccountRef>().is_err(), "{invalid}");
        }
        assert!(
            format!("openai/a{}", "b".repeat(31))
                .parse::<AccountRef>()
                .is_ok()
        );
        assert!(
            format!("openai/a{}", "b".repeat(32))
                .parse::<AccountRef>()
                .is_err()
        );
    }
}
