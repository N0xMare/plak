//! Session account choice DTOs (protocol 12, spec 02 §4.4.1). A kind is a
//! provider vertical; a choice is the full account reference the session
//! uses for it. The neutral envelope carries the same shape with a string
//! kind (`crate::wire::AccountChoice`).

use crate::wire::KindAccounts;
use serde::{Deserialize, Serialize};

/// One session's account for a provider kind.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AccountChoice {
    /// Provider kind.
    pub kind: Vertical,
    /// Full account reference of that kind.
    pub account: String,
}

/// Why the host did not apply an account choice. Nothing changed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "refusal", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccountChoiceRefusal {
    /// These kinds have no explicit choice, no Ready default slot and not
    /// exactly one Ready account.
    AccountChoiceRequired {
        /// The kinds, each with its accounts and their readiness.
        kinds: Vec<KindAccounts>,
    },
    /// A choice does not name a Ready account of its kind.
    AccountChoiceInvalid {
        kind: String,
        account: String,
        reason: String,
    },
    /// The root is running a turn; a root-kind choice waits for idle.
    RootBusy,
    /// A continue needs the line head's last root turn to have failed.
    NoFailedTurn,
    /// That continue is already queued or submitted.
    AlreadyContinued,
    /// The provider did not say when the limit resets.
    NoResetTime,
    /// The host could not apply it; the reason is operator-facing.
    Failed { reason: String },
}

/// A provider kind an account belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Vertical {
    Claude,
    Codex,
    Grok,
    Anthropic,
    Openai,
    #[serde(rename = "xai-api")]
    XaiApi,
    Openrouter,
}

/// Whether `name` is one that a gateway gives an account, as in `claude/work`.
/// It becomes part of a route, and of a command that the user runs.
#[must_use]
pub fn valid_account(name: &str) -> bool {
    let part = |part: &str| {
        part.len() <= 32
            && part.starts_with(|first: char| first.is_ascii_lowercase())
            && (part.bytes()).all(|at| matches!(at, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    };
    let (provider, own) = name.split_once('/').unwrap_or((name, "own"));
    part(provider) && part(own)
}
