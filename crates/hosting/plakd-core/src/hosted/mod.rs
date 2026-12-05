//! One hosted coding session.
//!
//! The activity and effort vocabulary is available on wasm32. The session
//! runtime, OS integration and supervision described below are native-only.
//!
//! The host loop, its bounded cancel, the session record, and the ports a
//! product supplies it with. Everything here is written against `plakous` and
//! `plakous-host-protocol`; nothing in it knows Plak's configuration schema,
//! its XDG layout, or its database.
//!
//! Products supply `runtime::HostConfig` and the persistence/credential ports;
//! `runtime` owns the host loop around Plakous' single-agent driver and
//! observes that driver's canonical terminal settlement.
//! `host_service` routes attachments and bounded observations, not execution
//! authority. Its wire handlers do not turn a reconnect or an observation into
//! a second turn admission.
//!
//! `sessions::SessionRecord` holds product intents and discardable projections.
//! The exact Plakous locator remains canonical history authority, while
//! `session_store::SessionRecordStore` owns product-record commits and their
//! compare-and-swap revisions. `runtime::RootBindingDocument` and
//! `runtime::SurfaceHandler` keep settings parsing and publication in the
//! product, outside the host loop's authority.
//!
#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::unwrap_in_result,
        reason = "unit tests"
    )
)]

/// Exact local account references and total vertical identity.
#[cfg(not(target_arch = "wasm32"))]
pub mod account;
/// How the host classifies and renders one tool call's activity.
pub mod activity;
/// Image files attached to a prompt: reading, sniffing, bounds and chips.
#[cfg(not(target_arch = "wasm32"))]
pub mod attachments;
/// The session-binding vocabulary: composition, wire, target, and the
/// `[root] agent` fact a session compares its bound tuple against.
#[cfg(not(target_arch = "wasm32"))]
pub mod binding;
/// The route identity and catalog capability registry.
#[cfg(not(target_arch = "wasm32"))]
pub mod capabilities;
/// The provider-grounded context projection a turn reports against.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod context;
/// The closed reasoning-effort vocabulary.
pub mod effort;
#[cfg(not(target_arch = "wasm32"))]
mod exchange_observation;
/// Where a hosted session writes its event log.
#[cfg(not(target_arch = "wasm32"))]
pub mod session_home;
/// The session event log.
#[cfg(not(target_arch = "wasm32"))]
pub mod session_log;
/// The port a hosted session persists its record through.
#[cfg(not(target_arch = "wasm32"))]
pub mod session_store;
/// The product session record and the rules it is committed under.
#[cfg(not(target_arch = "wasm32"))]
pub mod sessions;
/// The inert subscription-allowance projection.
#[cfg(not(target_arch = "wasm32"))]
pub mod subscription_usage;
#[cfg(not(target_arch = "wasm32"))]
mod visual_read;

#[allow(
    missing_docs,
    reason = "agent attachment and provider configuration fields await contracts"
)]
#[cfg(not(target_arch = "wasm32"))]
pub mod agent;
#[cfg(not(target_arch = "wasm32"))]
mod driver;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod jobs;
#[cfg(not(target_arch = "wasm32"))]
mod node_usage;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod off_loop;
/// Host terminal-pin admission for destructive workspace operations.
#[cfg(not(target_arch = "wasm32"))]
pub mod workspace_reclamation;
// The hosted driver composes the tree runtime through its public vocabulary.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use crate::orchestration::task_set::{TaskHandle, TaskSet};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use crate::orchestration::{
    epoch as orchestration, hub as topology_runtime, tools as agent_tree_tools, tree as agent_tree,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod coding_routes;
#[cfg(not(target_arch = "wasm32"))]
pub mod error;
/// The root's optional tools frozen into its session record at creation.
#[cfg(not(target_arch = "wasm32"))]
pub mod frozen_tools;
#[cfg(not(target_arch = "wasm32"))]
pub mod host_service;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use crate::workspace::git_redirect_fence;
#[cfg(any(test, feature = "test-support"))]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use crate::workspace::occupancy_vcs;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod intent_dispatch;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod interrupt;
#[cfg(not(target_arch = "wasm32"))]
pub mod openrouter;
#[allow(
    missing_docs,
    reason = "product observation fields and closed presentation vocabularies await contracts"
)]
#[cfg(not(target_arch = "wasm32"))]
pub mod product_observation;
#[cfg(not(target_arch = "wasm32"))]
pub mod prompt_inputs;
#[cfg(not(target_arch = "wasm32"))]
pub mod request_slots;
#[cfg(test)]
#[path = "role_table_tests.rs"]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod role_table;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtime;
#[cfg(not(target_arch = "wasm32"))]
pub mod skills;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod storage_pressure;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod surface_protocol;
#[cfg(not(target_arch = "wasm32"))]
pub mod tool_plan;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod tools;
#[cfg(any(test, feature = "test-support"))]
#[cfg(not(target_arch = "wasm32"))]
pub mod topology_extensions;
#[cfg(not(target_arch = "wasm32"))]
pub mod topology_navigator;

#[cfg(not(target_arch = "wasm32"))]
pub use error::{CliFailure, CliFailureKind, CliResult};

#[cfg(not(target_arch = "wasm32"))]
mod call_detail;
#[cfg(not(target_arch = "wasm32"))]
mod frozen_tables;
#[cfg(not(target_arch = "wasm32"))]
pub mod mcp_binding;
#[cfg(not(target_arch = "wasm32"))]
mod node;
#[cfg(not(target_arch = "wasm32"))]
mod process_environment;
#[cfg(unix)]
#[cfg(not(target_arch = "wasm32"))]
pub use process_environment::operator_launch;
#[cfg(feature = "test-support")]
#[cfg(not(target_arch = "wasm32"))]
mod test_diagnostics;
/// Without the gate's build, nothing is reported.
#[cfg(not(feature = "test-support"))]
#[cfg(not(target_arch = "wasm32"))]
mod test_diagnostics {
    pub(crate) const fn credential_wait_refused(_: bool) {}
}
#[cfg(not(target_arch = "wasm32"))]
pub mod runner_adoption;
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub mod runner_reader;
/// Host crash cuts, public only to the gate build's tests.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub mod test_support_runner;
#[cfg(not(feature = "test-support"))]
#[cfg(not(target_arch = "wasm32"))]
mod test_support_runner;

// A session release joins one in-flight store call and then commits the shutdown receipt, each
// bounded by the agent's store deadline; the host's release timeout must cover both.
#[cfg(not(target_arch = "wasm32"))]
const _: () = assert!(
    plakous_host_protocol::limits::HOST_SESSION_RELEASE_TIMEOUT.as_nanos()
        >= 2 * plakous::agent::DEFAULT_STORE_OPERATION_TIMEOUT.as_nanos()
);

#[cfg(not(target_arch = "wasm32"))]
pub mod platform;

/// Child assignment instructions and their byte-pinned renderers.
#[cfg(not(target_arch = "wasm32"))]
pub mod child_prompts;
