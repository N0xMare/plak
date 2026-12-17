//! Store integration contracts.

mod commit_trace;
mod conformance;
mod feed;
mod lines;
mod metadata;
mod named_state;
#[path = "../rows_conformance.rs"]
mod rows_conformance;
mod sqlite;
mod sqlite_feed;
#[cfg(unix)]
mod sqlite_power_loss;
