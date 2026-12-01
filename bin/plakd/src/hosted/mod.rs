//! One hosted coding session.
//!
//! The host loop, its bounded cancel, the session record, and the ports a
//! product supplies it with. Everything here is written against `plakous` and
//! `plakous-host-protocol`; nothing in it knows Plak's configuration schema,
//! its XDG layout, or its database.
//!
//! Products supply [`runtime::HostConfig`] and the persistence/credential ports;
//! [`runtime`] owns the host loop around Plakous' single-agent driver and
//! observes that driver's canonical terminal settlement.
//! [`host_service`] routes attachments and bounded observations, not execution
//! authority. Its wire handlers do not turn a reconnect or an observation into
//! a second turn admission.
//!
//! [`sessions::SessionRecord`] holds product intents and discardable projections.
//! The exact Plakous locator remains canonical history authority, while
//! [`session_store::SessionRecordStore`] owns product-record commits and their
//! compare-and-swap revisions. [`runtime::RootBindingDocument`] and
//! [`runtime::SurfaceHandler`] keep settings parsing and publication in the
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
pub(crate) mod account;
/// How the host classifies and renders one tool call's activity.
pub(crate) mod activity;
/// Image files attached to a prompt: reading, sniffing, bounds and chips.
pub(crate) mod attachments;
/// The session-binding vocabulary: composition, wire, target, and the
/// `[root] agent` fact a session compares its bound tuple against.
pub(crate) mod binding;
/// The route identity and catalog capability registry.
pub(crate) mod capabilities;
/// The provider-grounded context projection a turn reports against.
pub(crate) mod context;
/// The closed reasoning-effort vocabulary.
pub(crate) mod effort;
mod exchange_observation;
/// Where a hosted session writes its event log.
pub(crate) mod session_home;
/// The session event log.
pub(crate) mod session_log;
/// The port a hosted session persists its record through.
pub(crate) mod session_store;
/// The product session record and the rules it is committed under.
pub(crate) mod sessions;
/// The inert subscription-allowance projection.
pub(crate) mod subscription_usage;
mod visual_read;

#[allow(
    missing_docs,
    reason = "agent attachment and provider configuration fields await contracts"
)]
pub(crate) mod agent;
pub(crate) mod agent_tree_protocol;
mod driver;
pub(crate) mod jobs;
mod node_usage;
pub(crate) mod off_loop;
/// Host terminal-pin admission for destructive workspace operations.
pub(crate) mod workspace_reclamation;
// The hosted driver composes the tree runtime through its public vocabulary.
pub(crate) use crate::orchestration::task_set::{TaskHandle, TaskSet};
pub(crate) use crate::orchestration::{
    cell_budget, epoch as orchestration, hub as topology_runtime, tools as agent_tree_tools,
    tree as agent_tree,
};
pub(crate) mod coding_routes;
pub(crate) mod error;
/// The root's optional tools frozen into its session record at creation.
pub(crate) mod frozen_tools;
pub(crate) mod host_service;
pub(crate) use crate::workspace::git_redirect_fence;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use crate::workspace::occupancy_vcs;
/// Whether this build may run the git CLI for workspace VCS reads.
pub(crate) use crate::workspace::occupancy_vcs::git_cli_enabled;
pub(crate) use crate::workspace::occupancy_vcs::maintenance as workspace_maintenance;
pub(crate) use crate::workspace::{JJ_CLI_SUPPORTED, JJ_LIB_VERSION, built_jj_library_version};
pub(crate) mod intent_dispatch;
pub(crate) mod interrupt;
pub(crate) mod openrouter;
#[allow(
    missing_docs,
    reason = "product observation fields and closed presentation vocabularies await contracts"
)]
pub(crate) mod product_observation;
pub(crate) mod prompt_inputs;
pub(crate) mod request_slots;
#[cfg(test)]
#[path = "role_table_tests.rs"]
pub(crate) mod role_table;
pub(crate) mod runtime;
pub(crate) mod skills;
pub(crate) mod storage_pressure;
pub(crate) mod surface_protocol;
pub(crate) mod tool_plan;
pub(crate) mod tools;
pub(crate) mod topology_extensions;
pub(crate) mod topology_navigator;
pub(crate) use crate::workspace::workspace;

pub(crate) use error::{CliFailure, CliFailureKind, CliResult, ProcessOutcome};

mod call_detail;
mod frozen_tables;
pub(crate) mod mcp_binding;
mod node;
mod process_environment;
#[cfg(unix)]
pub(crate) use process_environment::operator_launch;
#[cfg(feature = "test-support")]
mod test_diagnostics;
/// Without the gate's build, nothing is reported.
#[cfg(not(feature = "test-support"))]
mod test_diagnostics {
    pub(crate) const fn credential_wait_refused(_: bool) {}
}
pub(crate) mod runner_adoption;
#[doc(hidden)]
pub(crate) mod runner_reader;
/// Host crash cuts, public only to the gate build's tests.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub(crate) mod test_support_runner;
#[cfg(not(feature = "test-support"))]
mod test_support_runner;

// A session release joins one in-flight store call and then commits the shutdown receipt, each
// bounded by the agent's store deadline; the host's release timeout must cover both.
const _: () = assert!(
    plakous_host_protocol::limits::HOST_SESSION_RELEASE_TIMEOUT.as_nanos()
        >= 2 * plakous::agent::DEFAULT_STORE_OPERATION_TIMEOUT.as_nanos()
);

pub(crate) mod platform;

/// Child assignment instructions and their byte-pinned renderers.
pub(crate) mod child_prompts;
