//! One hosted coding session.
//!
//! Line settings, profile and prompt construction, and tool planning are
//! available on wasm32. Native execution and local custody stay target-gated.
#![cfg_attr(
    not(target_arch = "wasm32"),
    doc = r"
The host loop, its bounded cancel, the session record, and the ports a
product supplies it with. Everything here is written against `plakous` and
`plakous-host-protocol`; nothing in it knows Plak's configuration schema,
its XDG layout, or its database.

Products supply [`runtime::HostConfig`] and the persistence/credential ports;
[`runtime`] owns the host loop around Plakous' single-agent driver and
observes that driver's canonical terminal settlement.
[`host_service`] routes attachments and bounded observations, not execution
authority. Its wire handlers do not turn a reconnect or an observation into
a second turn admission.

[`sessions::SessionRecord`] holds product intents and discardable projections.
The exact Plakous locator remains canonical history authority, while
[`session_store::SessionRecordStore`] owns product-record commits and their
compare-and-swap revisions. [`runtime::RootBindingDocument`] and
[`runtime::SurfaceHandler`] keep settings parsing and publication in the
product, outside the host loop's authority.
"
)]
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

/// Exact account identities, without credentials.
pub mod account;
/// How the host classifies and renders one tool call's activity.
pub mod activity;
/// Portable session-binding vocabulary.
pub mod binding;
/// The route identity and capability registry.
pub mod capabilities;
/// Child assignment instructions and their byte-pinned renderers.
pub mod child_prompts;
/// Shared storage and coordination for hosted objects.
pub mod cloud;
/// The closed reasoning-effort vocabulary.
pub mod effort;
mod line_profile;
pub mod line_settings;
/// Portable product rows and a tree coordinator's product transactions.
pub mod product;
mod projection_rows;
mod projection_text;
mod projection_tool_rows;
mod projection_tools;
mod projection_wait;
pub mod prompt_inputs;
/// Product session records, intent and view codecs.
pub mod sessions;
pub(crate) mod storage_pressure;
pub mod tool_plan;

macro_rules! native_only {
    ($($item:item)*) => {
        $(#[cfg(not(target_arch = "wasm32"))] $item)*
    };
}

native_only! {
    /// Image files attached to a prompt: reading, sniffing, bounds and chips.
    pub mod attachments;
    /// The provider-grounded context projection a turn reports against.
    pub(crate) mod context;
    mod exchange_observation;
    /// Where a hosted session writes its event log.
    pub mod session_home;
    /// The session event log.
    pub mod session_log;
    /// The port a hosted session persists its record through.
    pub mod session_store;

    /// The inert subscription-allowance projection.
    pub mod subscription_usage;
    mod visual_read;

    #[allow(
        missing_docs,
        reason = "agent attachment and provider configuration fields await contracts"
    )]
    pub mod agent;
    mod driver;
    pub(crate) mod jobs;
    mod node_usage;
    pub(crate) mod off_loop;
    /// Host terminal-pin admission for destructive workspace operations.
    pub mod workspace_reclamation;
    // The hosted driver composes the tree runtime through its public vocabulary.
    pub(crate) use crate::orchestration::task_set::{TaskHandle, TaskSet};
    pub(crate) use crate::orchestration::{
        epoch as orchestration, hub as topology_runtime, tools as agent_tree_tools, tree as agent_tree,
    };
    pub(crate) mod coding_routes;
    pub mod error;
    /// The root's optional tools frozen into its session record at creation.
    pub mod frozen_tools;
    pub mod host_service;
    pub(crate) use crate::workspace::git_redirect_fence;
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) use crate::workspace::occupancy_vcs;
    pub(crate) mod intent_dispatch;
    pub(crate) mod interrupt;
    pub mod openrouter;
    #[allow(
        missing_docs,
        reason = "product observation fields and closed presentation vocabularies await contracts"
    )]
    pub mod product_observation;
    pub mod request_slots;
    #[cfg(test)]
    #[path = "role_table_tests.rs"]
    pub(crate) mod role_table;
    pub mod runtime;
    pub mod skills;
    pub(crate) mod surface_protocol;
    pub(crate) mod tools;
    #[cfg(any(test, feature = "test-support"))]
    pub mod topology_extensions;
    pub mod topology_navigator;

    pub use error::{CliFailure, CliFailureKind, CliResult};

    mod call_detail;
    mod frozen_tables;
    pub mod mcp_binding;
    mod node;
    mod process_environment;
    #[cfg(unix)]
    pub use process_environment::operator_launch;
    #[cfg(feature = "test-support")]
    mod test_diagnostics;
    /// Without the gate's build, nothing is reported.
    #[cfg(not(feature = "test-support"))]
    mod test_diagnostics {
        pub(crate) const fn credential_wait_refused(_: bool) {}
    }
    pub mod runner_adoption;
    #[doc(hidden)]
    pub mod runner_reader;
    /// Host crash cuts, public only to the gate build's tests.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub mod test_support_runner;
    #[cfg(not(feature = "test-support"))]
    mod test_support_runner;

    // A session release joins one in-flight store call and then commits the shutdown receipt, each
    // bounded by the agent's store deadline; the host's release timeout must cover both.
    const _: () = assert!(
        plakous_host_protocol::limits::HOST_SESSION_RELEASE_TIMEOUT.as_nanos()
            >= 2 * plakous::agent::DEFAULT_STORE_OPERATION_TIMEOUT.as_nanos()
    );

    pub mod platform;

}
