//! Hosted object protocol and durable timers. Network I/O and alarm
//! publication run outside the local SQL transaction.

pub mod call_detail;
pub mod gateway;
pub mod home;
pub mod ingress;
pub mod line;
mod protocol;
pub(crate) mod redelivery;
mod revision;
pub mod runner;
pub mod sql;
mod timers;
pub mod tree;

pub use protocol::{
    Acknowledgement, Delivery, Envelope, Expectations, Object, ObjectTransaction, Receipt,
    Settlement, Stream,
};
pub use revision::RevisionCodec;
pub use timers::{DueTimer, LocalTimerKind, Timer};

/// A failed protocol transaction.
#[derive(Debug)]
pub enum Error {
    /// The local SQLite operation failed.
    Sql(sql::Error),
    /// The envelope or receipt could not be decoded.
    Json(serde_json::Error),
    /// A wire revision is outside the codec's read window.
    WireRevision(u32),
    /// The generation no longer owns the object.
    StaleGeneration,
    /// The message ID is pending or in the stream's recent settlement window.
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
            Self::WireRevision(revision) => {
                write!(f, "unsupported object wire revision {revision}")
            }
            Self::StaleGeneration => f.write_str("stale object generation"),
            Self::MessageIdInUse => f.write_str("object message ID is pending or recently settled"),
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
