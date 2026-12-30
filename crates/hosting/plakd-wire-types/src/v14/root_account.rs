use serde::{Deserialize, Serialize};

/// The capability a client names in `Hello.caps` to receive
/// [`RootAccountView`], and a host in `Welcome.caps` when it serves it with
/// `ContinueAtReset`, `CancelContinue` and `MoveRootAccount`.
pub const ROOT_ACCOUNT_CAP: &str = "root_account";

/// The account a session's root runs on, and the usage limit it is under.
/// Times are whole Unix seconds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RootAccountView {
    /// Provider kind, spelled as in `SessionOptions.accounts`.
    pub kind: String,
    /// Full account reference the root's next turn uses.
    pub account: String,
    /// The account an accepted move is still taking the root to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving_to: Option<String>,
    /// Absent once the limit is over: a turn got an answer, the user sent a
    /// prompt, or the root has moved. It stays while a turn the host started
    /// itself runs, and when that turn fails or is cancelled. Absent also when
    /// an older host stored the limit and nothing proves which turn it stopped:
    /// the session list then names the limit alone, and no turn is sent again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<RootLimit>,
}

/// A usage limit of the root's account that stopped one of its turns.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RootLimit {
    /// The root turn the limit stopped, which the three requests name. A turn
    /// the host starts later does not replace it.
    pub turn_id: String,
    /// When the account reached its limit.
    pub since: u64,
    /// When the limit resets, if the provider said so. Without it the host
    /// refuses `ContinueAtReset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// Other ready accounts of the same kind.
    pub alternatives: Vec<String>,
    /// When the host resubmits the failed turn, if the user asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_at: Option<u64>,
}
