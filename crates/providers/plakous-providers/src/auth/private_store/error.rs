use super::PrivateCredentialStore;
use std::fmt;
use thiserror::Error;

impl fmt::Debug for PrivateCredentialStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrivateCredentialStore")
            .field("path", &self.path)
            .field("scope", &"<redacted opaque scope>")
            .finish_non_exhaustive()
    }
}

/// Which provider account a login into a signed-in selected slot may leave.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum LoginReplacement {
    /// Any account may replace the signed-in one.
    #[default]
    AnyAccount,
    /// The slot keeps the provider account its current record names, in any
    /// lifecycle state: a login that would bind another account is refused
    /// under the store lock, before it is written. The caller chooses this
    /// only for a slot that was signed in when its login started.
    SameAccount,
}

/// Fail-closed private credential store error.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum PrivateStoreError {
    /// The target lacks the required Unix filesystem guarantees.
    #[error("private credential storage is unsupported on this platform")]
    UnsupportedPlatform,
    /// The explicit record path is not an absolute bounded file path.
    #[error("invalid explicit credential store path")]
    InvalidPath,
    /// The private directory is missing, replaced, linked, or not a directory.
    #[error("unsafe private credential directory")]
    UnsafeDirectory,
    /// A directory or record is not owned by the effective user.
    #[error("unsafe credential store ownership")]
    UnsafeOwnership,
    /// A directory or record has permissions broader than allowed.
    #[error("unsafe credential store permissions")]
    UnsafePermissions,
    /// The record is a symlink, hard link, or non-regular filesystem object.
    #[error("unsafe credential record")]
    UnsafeRecord,
    #[error("credential store locking failed")]
    LockFailed,
    /// A writer, claim, reader or Ready lease contends with this attempt.
    /// Nothing was written. A local contention fact, never a provider outcome.
    #[error("credential store is busy")]
    StoreBusy,
    /// A bounded filesystem operation failed.
    #[error("credential store I/O failed")]
    Io,
    /// Secure randomness for an exclusive temporary name was unavailable.
    #[error("secure temporary-name randomness is unavailable")]
    RandomnessUnavailable,
    /// No current record exists.
    #[error("credential record is missing")]
    RecordMissing,
    /// Initialization was attempted over an existing record.
    #[error("credential record is already initialized")]
    AlreadyInitialized,
    /// The on-disk document is syntactically or structurally malformed.
    #[error("malformed credential record")]
    MalformedRecord,
    /// The on-disk format version is older than this build reads.
    #[error("unsupported credential record version")]
    UnsupportedVersion,
    /// A newer build wrote the record (a newer envelope format or a newer
    /// compatibility profile). This build reads nothing else from it and
    /// writes nothing over it except an explicit local retirement.
    #[error("credential record was written by a newer build")]
    WrittenByNewerBuild,
    /// The encoded record exceeds its fixed input bound.
    #[error("credential record exceeds the storage bound")]
    RecordTooLarge,
    /// The decoded provider payload exceeds its fixed bound.
    #[error("credential payload exceeds the storage bound")]
    PayloadTooLarge,
    /// The stored or proposed profile does not match this handle.
    #[error("foreign credential profile")]
    ForeignProfile,
    /// A generic replacement tried to change the stored actual account.
    #[error("foreign credential account")]
    ForeignAccount,
    /// A login under [`LoginReplacement::SameAccount`] would have replaced
    /// the signed-in provider account with another one; nothing was written.
    #[error("the login would replace the signed-in provider account")]
    AccountReplacementRefused,
    /// The stored selected-account slot does not match this handle.
    #[error("foreign credential slot")]
    ForeignSlot,
    /// The exact credential fence no longer matches stored state.
    #[error("credential fence mismatch")]
    FenceMismatch,
    /// A Ready-only operation encountered another lifecycle state.
    #[error("credential is not ready")]
    CredentialNotReady,
    /// A refresh claim is stale, altered, or belongs to another store.
    #[error("refresh claim mismatch")]
    RefreshClaimMismatch,
    /// The current generation differs from the caller's CAS expectation.
    #[error("stale credential writer")]
    StaleWriter,
    /// The replacement generation did not strictly advance.
    #[error("credential generation rollback rejected")]
    GenerationRollback,
    /// A selected login replacement did not advance by exactly one.
    #[error("credential generation must advance by exactly one")]
    GenerationNotSequential,
    /// The generation cannot advance beyond `u64::MAX`.
    #[error("credential generation exhausted")]
    GenerationExhausted,
    /// Refresh was attempted for a revoked record.
    #[error("credential is revoked")]
    CredentialRevoked,
    /// An unresolved refresh claim cannot be claimed again.
    #[error("credential refresh outcome is quarantined")]
    CredentialQuarantined,
    /// A proposed record violates credential lifecycle invariants.
    #[error("invalid credential record")]
    InvalidRecord,
    /// A claimed HTTP response body did not reach clean end-of-stream.
    #[cfg(feature = "auth-refresh")]
    #[error("claimed HTTP response body is not complete")]
    HttpResponseBodyNotComplete,
}
