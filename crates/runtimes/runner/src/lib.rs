//! Portable [runner protocol](protocol) framing and wire types (spec 01 §8.4).
//!
//! With the `native` feature, `RunnerService` is the runner end: it answers
//! requests from a local execution environment and each line's process sessions,
//! fences them by line owner, runs each effect-call and owner-control key at
//! most once, and carries services' stdio as credit-paced streams.

pub mod protocol;

#[cfg(feature = "native")]
mod connection;
#[cfg(all(feature = "native", unix))]
pub mod daemon;
#[cfg(feature = "native")]
mod floors;
#[cfg(feature = "native")]
mod machine;
#[cfg(all(feature = "native", unix))]
mod retention;
#[cfg(feature = "native")]
mod wire;

#[cfg(feature = "native")]
pub use plakous_tools::internal::runner::RunnerServices;
#[cfg(feature = "native")]
mod service;
#[cfg(feature = "native")]
mod state;
#[cfg(feature = "native")]
mod streams;
#[cfg(feature = "native")]
mod workspace;

#[cfg(feature = "native")]
pub use machine::machine_id;

#[cfg(feature = "native")]
pub use workspace::{
    DirectoryListing, DirectoryRequest, DiscoveredWorkspace, ListedDirectory, RepositoryHead,
    RepositoryMetadata, WorkspaceCatalog, WorkspaceDiscovery, WorkspaceOptions, WorkspaceRefusal,
};

#[cfg(feature = "native")]
pub use floors::{FileOwnerFloors, Floor, OwnerFloors};
#[cfg(feature = "native")]
pub use service::{
    HostAllowlist, RunnerIdentity, RunnerLeaseClock, RunnerLimits, RunnerOptions, RunnerService,
    WorkspaceFactory,
};

#[cfg(all(feature = "native", not(test)))]
mod fixture;
#[cfg(all(feature = "native", not(test)))]
#[doc(hidden)]
pub use fixture::{ClientWindows, Loopback};

// The fault-injection host needs access to both sides of a link. Compile it
// once with the daemon tests, never into a native runner or a portable build.
#[cfg(all(feature = "native", test))]
extern crate self as plakous_runner;
#[cfg(all(feature = "native", test))]
#[path = "../tests/common/client/mod.rs"]
mod client;
#[cfg(all(feature = "native", test))]
#[path = "../tests/common/journal.rs"]
mod journal;
#[cfg(all(feature = "native", test))]
#[path = "../tests/common/loopback.rs"]
mod loopback;
#[cfg(all(feature = "native", test))]
pub use client::{ClientWindows, ConnectError, RecoveredCall, RunnerClient};
#[cfg(all(feature = "native", test))]
pub use journal::{CallJournal, FileCallJournal, JournalEntry};
#[cfg(all(feature = "native", test))]
pub use loopback::{Loopback, LoopbackError};
#[cfg(all(feature = "native", test))]
#[path = "../tests/conformance.rs"]
mod conformance;
#[cfg(all(feature = "native", test))]
#[path = "../tests/foreground_authority.rs"]
mod foreground_authority;
#[cfg(all(feature = "native", test))]
#[path = "../tests/link_faults.rs"]
mod link_faults;
#[cfg(all(feature = "native", test))]
#[path = "../tests/sessions.rs"]
mod sessions;

#[cfg(all(feature = "native", test))]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
