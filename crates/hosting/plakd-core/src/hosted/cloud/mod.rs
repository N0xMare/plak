//! Hosted object protocol and durable timers. Network I/O and alarm
//! publication run outside the local SQL transaction.

mod protocol;
mod revision;
pub mod sql;
mod timers;

pub use protocol::{
    Delivery, Envelope, Expectations, Object, ObjectTransaction, Receipt, Settlement, Stream,
};
pub use revision::{RevisionCodec, WritePhase};
pub use timers::{DueTimer, LocalTimerKind, Timer};

/// A failed protocol transaction.
#[derive(Debug)]
pub enum Error {
    /// The local SQLite operation failed.
    Sql(sql::Error),
    /// The envelope or receipt could not be decoded.
    Json(serde_json::Error),
    /// The installed storage revision cannot be opened by this build.
    StorageRevision(i64),
    /// A wire revision is outside the codec's read window.
    WireRevision(u32),
    /// The generation no longer owns the object.
    StaleGeneration,
    /// The message ID is pending or has already been fenced on this stream.
    MessageIdInUse,
    /// A counter would exceed the SQLite integer range.
    CounterExhausted,
    /// A frame or local state violated a protocol invariant.
    Protocol(&'static str),
    /// The local transition or reconciliation failed.
    Operation(Box<dyn std::error::Error + Send + Sync>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(error) => write!(f, "object SQL: {error}"),
            Self::Json(error) => write!(f, "object frame: {error}"),
            Self::StorageRevision(revision) => write!(f, "unsupported stored revision {revision}"),
            Self::WireRevision(revision) => {
                write!(f, "unsupported object wire revision {revision}")
            }
            Self::StaleGeneration => f.write_str("stale object generation"),
            Self::MessageIdInUse => f.write_str("object message ID is pending or fenced"),
            Self::CounterExhausted => f.write_str("object counter exhausted"),
            Self::Protocol(reason) => f.write_str(reason),
            Self::Operation(error) => write!(f, "object operation: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Operation(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<sql::Error> for Error {
    fn from(error: sql::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// A protocol operation's result.
pub type Result<T> = std::result::Result<T, Error>;

/// Install a projection only when its incoming revision is strictly newer.
/// Equal revisions are duplicates; a missed update is repaired by snapshot.
#[must_use]
pub fn apply_latest<T>(slot: &mut Option<(u64, T)>, revision: u64, value: T) -> bool {
    if slot
        .as_ref()
        .is_some_and(|(current, _)| *current >= revision)
    {
        return false;
    }
    *slot = Some((revision, value));
    true
}
