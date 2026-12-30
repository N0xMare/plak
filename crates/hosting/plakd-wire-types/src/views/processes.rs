//! Observational background-process rows; identifiers are not process authority.

/// A live or recently finished background process.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProcessView {
    /// Host-local opaque identity, stable across same-branch reopen.
    pub id: String,
    /// The command as it was given, line breaks included, cut at 1 KiB,
    /// where `…` ends it. An older runner cuts it without that.
    pub command: String,
    /// Owning agent identifier (`root` or a child id).
    pub owner: String,
    /// UTC start in Unix seconds.
    pub started_at: u64,
    /// Elapsed milliseconds, fixed after completion.
    pub elapsed_ms: u64,
    /// Current process state.
    pub status: ProcessStatus,
    /// Bounded terminal-text output tail.
    pub output: String,
}

/// Process-local outcome, never durable runtime authority.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProcessStatus {
    /// Still running.
    Running,
    /// A user stop is underway: SIGTERM sent, SIGKILL after its grace.
    Stopping,
    /// Natural exit; no code when the platform did not provide one.
    Exited(Option<i32>),
    /// Explicitly stopped.
    Stopped,
    /// Ownership explicitly relinquished without proof of process exit.
    Released,
    /// Exact outcome unavailable.
    OutcomeUnknown,
}

impl ProcessStatus {
    /// Whether the process may still be alive: running or being stopped.
    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }
}
