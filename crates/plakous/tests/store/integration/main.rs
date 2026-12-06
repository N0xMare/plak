//! Store integration contracts.

mod commit_trace;
mod conformance;
mod feed;
mod lines;
mod metadata;
mod named_state;
mod sqlite;
mod sqlite_feed;
#[cfg(unix)]
mod sqlite_power_loss;
