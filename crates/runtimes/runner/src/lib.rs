//! Portable [runner protocol](protocol) framing and wire types (spec 01 §8.4).
//!
//! With the `native` feature, `RunnerService` is the runner end: it answers
//! requests from a local execution environment and each line's process sessions,
//! fences them by line owner, runs each effect-call and owner-control key at
//! most once, and carries services' stdio as credit-paced streams.
//! `RunnerClient` is the host end: a runner link that frames, keys and
//! fences each call, forwards yields and cancellations, pings the runner, and
//! replays by key after a reconnection. `Loopback` wires both over
//! in-memory streams for conformance; nothing here selects a runner for a
//! session.

pub mod protocol;

#[cfg(feature = "native")]
mod client;
#[cfg(feature = "native")]
mod connection;
#[cfg(all(feature = "native", unix))]
pub mod daemon;
#[cfg(feature = "native")]
mod floors;
#[cfg(feature = "native")]
mod journal;
#[cfg(feature = "native")]
mod loopback;
#[cfg(feature = "native")]
mod machine;
#[cfg(feature = "native")]
pub mod operator;
#[cfg(feature = "native")]
mod overlap;
#[cfg(feature = "native")]
mod registry;
#[cfg(all(feature = "native", unix))]
mod retention;

#[cfg(feature = "native")]
pub use overlap::{AdmissionSnapshot, MachineOverlapGuard, RunnerPin};

#[cfg(feature = "native")]
pub use plakous_tools::internal::runner::RunnerServices;
#[cfg(feature = "native")]
pub use registry::{
    BoundWorkspace, ConfiguredRunner, PlacementFailure, ProbePhase, RunnerCatalog, RunnerProbe,
    RunnerProbeFuture, RunnerProgress, RunnerRegistry, RunnerRow, RunnerStatus,
};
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
    DiscoveredWorkspace, RepositoryHead, RepositoryMetadata, WorkspaceCatalog, WorkspaceDiscovery,
    WorkspaceOptions, WorkspaceRefusal,
};

#[cfg(feature = "native")]
pub use client::{
    ClientWindows, ConnectError, OperatorReclamationGuard, OperatorTerminalStream, RecoveredCall,
    RunnerClient, RunnerConnectionRevision,
};
#[cfg(feature = "native")]
pub use floors::{FileOwnerFloors, Floor, OwnerFloors};
#[cfg(feature = "native")]
pub use journal::{CallJournal, FileCallJournal, JournalEntry};
#[cfg(feature = "native")]
pub use loopback::{Loopback, LoopbackError};
#[cfg(feature = "native")]
pub use service::{
    HostAllowlist, RunnerIdentity, RunnerLeaseClock, RunnerLimits, RunnerOptions, RunnerService,
    WorkspaceFactory,
};

#[cfg(all(feature = "native", test))]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
