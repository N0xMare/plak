//! Semantic operator remedies, without frontend commands or presentation text.

use serde::{Deserialize, Serialize};

/// A bounded, canonical named account, not a display alias or a credential path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NamedAccount {
    bytes: [u8; 43],
    len: u8,
}

impl NamedAccount {
    const VERTICALS: [&str; 7] = [
        "claude",
        "codex",
        "grok",
        "anthropic",
        "openai",
        "xai-api",
        "openrouter",
    ];

    /// Canonical `<vertical>/<name>` spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

impl std::str::FromStr for NamedAccount {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = "named account must be canonical <vertical>/<name>";
        let (vertical, name) = value.split_once('/').ok_or(invalid)?;
        if !Self::VERTICALS.contains(&vertical)
            || !(1..=32).contains(&name.len())
            || name == "default"
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(invalid);
        }
        let mut bytes = [0; 43];
        bytes[..value.len()].copy_from_slice(value.as_bytes());
        Ok(Self {
            bytes,
            len: u8::try_from(value.len()).map_err(|_| invalid)?,
        })
    }
}

impl Serialize for NamedAccount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for NamedAccount {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for NamedAccount {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NamedAccount".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let kinds = Self::VERTICALS.join("|");
        schemars::json_schema!({
            "type": "string",
            "pattern": format!("^({kinds})/[a-z][a-z0-9-]{{0,31}}$"),
            "not": {"enum": Self::VERTICALS.map(|kind| format!("{kind}/default"))},
        })
    }
}

/// Account whose native login needs attention; unspecified is an explicit placeholder.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AccountTarget {
    /// Codex native account.
    Codex,
    /// Grok native account.
    Grok,
    /// Claude native account.
    Claude,
    /// `OpenRouter` account.
    OpenRouter,
    /// No account identity was available at the failure site.
    Unspecified,
    /// Exact named slot; existing default-account strings keep their encodings.
    #[serde(untagged)]
    Named(NamedAccount),
}

impl AccountTarget {
    /// Preserve a known native account identity, otherwise an explicit unknown target.
    #[must_use]
    pub fn from_account(account: &str) -> Self {
        if let Ok(named) = account.parse() {
            return Self::Named(named);
        }
        match account {
            "codex" | "chatgpt" => Self::Codex,
            // `xai` is NativeProvider::as_str for the SuperGrok subscription.
            // `supergrok` and `xai-oauth` are that subscription's product aliases.
            "grok" | "supergrok" | "xai" | "xai-oauth" => Self::Grok,
            "claude" => Self::Claude,
            "openrouter" => Self::OpenRouter,
            _ => Self::Unspecified,
        }
    }

    /// The account's name, as the gateway knows it.
    #[must_use]
    pub fn account(&self) -> Option<&str> {
        match self {
            Self::Codex => Some("codex"),
            Self::Grok => Some("grok"),
            Self::Claude => Some("claude"),
            Self::OpenRouter => Some("openrouter"),
            Self::Unspecified => None,
            Self::Named(named) => Some(named.as_str()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod named_tests {
    use super::*;

    #[test]
    fn named_remedies_are_exact_and_default_strings_remain_identical() {
        for vertical in [
            "claude",
            "codex",
            "grok",
            "anthropic",
            "openai",
            "xai-api",
            "openrouter",
        ] {
            let account = format!("{vertical}/work");
            let target = AccountTarget::from_account(&account);
            assert!(matches!(target, AccountTarget::Named(named) if named.as_str() == account));
            let encoded = serde_json::to_string(&target).unwrap();
            assert_eq!(encoded, format!("\"{account}\""));
            assert_eq!(
                serde_json::from_str::<AccountTarget>(&encoded).unwrap(),
                target
            );
        }
        assert_eq!(
            serde_json::to_string(&AccountTarget::Codex).unwrap(),
            "\"codex\""
        );
        assert_eq!(
            serde_json::to_string(&AccountTarget::OpenRouter).unwrap(),
            "\"open_router\""
        );
        for invalid in [
            "claude/default",
            "claude/Work",
            "claude/../work",
            "claude/",
            "claude/work/other",
            "unknown/work",
            "chatgpt/work",
            "grok/work_1",
        ] {
            assert!(
                serde_json::from_str::<AccountTarget>(&format!("\"{invalid}\"")).is_err(),
                "{invalid}"
            );
        }
        let longest = format!("openrouter/{}", "x".repeat(32));
        assert!(longest.parse::<NamedAccount>().is_ok());
        assert!(
            format!("openrouter/{}", "x".repeat(33))
                .parse::<NamedAccount>()
                .is_err()
        );
    }
}

/// Why a saved credential cannot be used.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CredentialCondition {
    /// A previous profile/build wrote the login.
    OlderProfile,
    /// A newer build wrote the login.
    NewerBuild,
    /// The login was rejected or quarantined.
    Rejected,
    /// No usable login was available.
    Unavailable,
}

/// Exact saved product session identity, validated as a UUID on decode.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct ProductSessionId(uuid::Uuid);

impl std::str::FromStr for ProductSessionId {
    type Err = uuid::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

impl std::fmt::Display for ProductSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The continue an account switch published without its root-start.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccountContinuation {
    /// Full account reference the session continued on.
    pub account: String,
    /// The continue's derived root-start command id.
    pub command_id: String,
}

/// One semantic remedy; compound cases name alternatives, never arbitrary command lists.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum NoticeRemedy {
    /// Recover unresolved child sessions only.
    RecoverChildren {},
    /// Resume the agents a lost host interrupted, one from the Agents tab
    /// or every held one at once; carried only by live notices.
    ResumeAfterLoss {},
    /// Rebind or start over after the frozen binding changed.
    Rebind {},
    /// Restore a usable login for the account, then retry.
    Login {
        /// Original account identity.
        account: AccountTarget,
    },
    /// Retry once, then restore credentials if it persists.
    RetryThenLogin {
        /// Original account identity.
        account: AccountTarget,
    },
    /// Stop running processes before retrying the transition.
    StopProcesses {},
    /// Reopen the session so interrupted work can recover.
    Attach {},
    /// Resume the paused queue, retry compaction as a new paid operation, or start fresh.
    ResumeQueueOrStartFresh {},
    /// Open the exact saved target session.
    ResumeSavedSession {
        /// Exact saved target session.
        session_id: ProductSessionId,
    },
    /// Retry compaction; a retry is a new paid operation.
    RetryCompaction {},
    /// Already attached; reopening applies only when detached.
    AttachOnlyWhenDetached {},
    /// Retained spelling of the removed tree resume. Stored notice rows and
    /// previous-version exports still carry it; no frontend renders an action.
    ResumeTree {},
    /// Start a new conversation instead of replaying the failed turn.
    StartFresh {},
    /// Retry, or choose another admitted profile.
    RetryOrChooseProfile {},
    /// Retry session recovery.
    RecoverSession {},
    /// Cancel the wait or automatic continuation.
    InterruptWait {},
    /// Cancel the continuation.
    CancelContinuation {},
    /// Resume by an exact session identity.
    ResumeExactSession {},
    /// Choose an admitted profile.
    ChooseProfile {},
    /// Choose a profile whose root names an explicit effort.
    ChooseProfileEffort {},
    /// Choose a profile, or reopen after the failure is repaired.
    ChooseProfileOrAttach {},
    /// Place the JavaScript host where the product expects it, then reopen.
    RepairJavaScriptHost {},
    /// Place the Python host where the product expects it, then reopen.
    RepairPythonHost {},
    /// Carry history under the current login; the previous selection cannot be restored by logging in again.
    CarryCurrentLogin {},
    /// Restore the original account for an exact reopen, or carry history under the current login.
    RestoreAccountOrRebind {
        /// Original account identity.
        account: AccountTarget,
    },
    /// Restore the original binding, or carry the full history under the current login.
    RestoreBindingOrCarry {
        /// Original account identity.
        account: AccountTarget,
    },
    /// Restore the login, then reopen. A same-account login preserves the session only where the route attests it.
    LoginThenAttach {
        /// Original account identity.
        account: AccountTarget,
    },
    /// Repair the attach failure, then reopen. Choosing another profile is not that repair.
    RepairThenAttach {},
    /// Submit the continue prompt an account switch published without:
    /// choose the same account with `continue_failed` again.
    ContinueOnAccount {
        /// The account and the continue's derived root-start command id.
        continuation: Box<AccountContinuation>,
    },
    /// Repair the credential for its condition, or choose another profile.
    RepairCredentialOrChooseProfile {
        /// Original account identity.
        account: AccountTarget,
        /// Credential condition at refusal.
        condition: CredentialCondition,
    },
    /// Compact this checkpoint; a fit of the retained projection is not guaranteed.
    CompactWholeGroups {},
    /// Compact this checkpoint under latest-user-message protection; a fit is not guaranteed.
    CompactNative {},
    /// Reduce this session, reduce a fork, or start fresh. Those are different operations.
    CompactSegmentHistory {},
    /// Choose a larger model or start fresh. The failed turn is not replayed.
    LargerModelOrStartFresh {},
    /// Retry the fork.
    RetryFork {},
    /// Reclaim session storage, then retry recovery.
    ReclaimThenRecover {},
    /// Reclaim retained history. Clearing, compacting, or recovering does not.
    ReclaimRetainedHistory {},
    /// Free disk space. The logical reserve does not reserve disk blocks.
    FreeDiskSpace {},
}

#[cfg(test)]
mod tests {
    use super::AccountTarget;

    #[test]
    fn every_capability_alias_maps_to_its_account() {
        let cases = [
            ("codex", AccountTarget::Codex),
            ("chatgpt", AccountTarget::Codex),
            ("grok", AccountTarget::Grok),
            ("supergrok", AccountTarget::Grok),
            ("xai", AccountTarget::Grok),
            ("xai-oauth", AccountTarget::Grok),
            ("claude", AccountTarget::Claude),
            ("openrouter", AccountTarget::OpenRouter),
            ("openai", AccountTarget::Unspecified),
            ("", AccountTarget::Unspecified),
        ];
        for (alias, expected) in cases {
            assert_eq!(AccountTarget::from_account(alias), expected, "{alias}");
        }
    }
}
