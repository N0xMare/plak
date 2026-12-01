//! Store integration contracts.

#[cfg(feature = "sessions-sqlite")]
mod commit_trace;
mod conformance;
mod feed;
mod lines;
mod metadata;
mod named_state;
#[cfg(feature = "sessions-sqlite")]
mod sqlite;
#[cfg(feature = "sessions-sqlite")]
mod sqlite_feed;
#[cfg(all(feature = "sessions-sqlite", unix))]
mod sqlite_power_loss;
