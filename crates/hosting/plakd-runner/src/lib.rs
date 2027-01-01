//! The runner-machine side of plakd (spec 02 §2.1, spec 01 §8.4).
//!
//! A runner machine keeps a runner home under its product home, serves the
//! native runner daemon over its private socket, bridges a host's ssh to it,
//! and dials the outbound edge relay. The daemon's workspaces are `git` and
//! `jj` copies driven by [`workspace`], read through [`remote_vcs`] and
//! [`runner_reader`]. Nothing here holds a provider credential, runs a model
//! or Code Mode, or owns an agent tree: both `plakd` and the standalone
//! `plak-runner` build on this crate.

#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")
)]

mod catalog;
mod connection;
mod daemon;
mod floors;
mod machine_id;
use plakous::runner::protocol;
#[cfg(any(test, feature = "test-support"))]
mod fixture;
mod service;
mod state;
mod streams;
#[cfg(any(test, feature = "test-support"))]
mod wire;
#[cfg(any(test, feature = "test-support"))]
pub use catalog::WorkspaceCatalog;
#[cfg(not(any(test, feature = "test-support")))]
use catalog::WorkspaceCatalog;
#[cfg(all(not(test), feature = "test-support"))]
pub use fixture::{ClientWindows, Loopback};
#[cfg(any(test, feature = "test-support"))]
pub use fixture::{RunnerLeaseClock, RunnerOptions};
#[cfg(any(test, feature = "test-support"))]
pub use floors::{FileOwnerFloors, Floor};
use machine_id::machine_id;
#[cfg(test)]
use plakous::tools::runner::RunnerServices;
#[cfg(any(test, feature = "test-support"))]
pub use service::{RunnerIdentity, RunnerLimits, RunnerService};

pub mod edge;
mod environment;
mod failure;
pub mod home;
pub mod machine;
pub mod remote_vcs;
mod runner_reader;
pub mod telemetry;
mod workspace;

pub use environment::{
    inherited_home, inherited_path, inherited_user, login_shell, tokio_worker_threads,
};
pub use failure::{Failure, Result};
pub use plakd_accounts::{
    application_state_home, private_read, product_home, resolve_product_home, user_home,
};
#[cfg(test)]
#[path = "../tests/common/client/mod.rs"]
mod client;
#[cfg(test)]
#[path = "../tests/common/journal.rs"]
mod journal;
#[cfg(test)]
#[path = "../tests/common/loopback.rs"]
mod loopback;
#[cfg(test)]
#[path = "../tests/runner_reads.rs"]
mod runner_reads;
#[cfg(test)]
pub use client::{ClientWindows, ConnectError, RecoveredCall, RunnerClient};
#[cfg(test)]
pub use journal::{CallJournal, FileCallJournal, JournalEntry};
#[cfg(test)]
pub use loopback::{Loopback, LoopbackError};
#[cfg(test)]
#[path = "../tests/conformance.rs"]
mod conformance;
#[cfg(test)]
#[path = "../tests/foreground_authority.rs"]
mod foreground_authority;
#[cfg(test)]
#[path = "../tests/link_faults.rs"]
mod link_faults;
#[cfg(test)]
#[path = "../tests/sessions.rs"]
mod sessions;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
