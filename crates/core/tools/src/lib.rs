//! Tool execution, registration, policy, and scheduling for Plakous.
//!
//! Canonical model-facing definitions and result content remain owned by
//! `plakous-model`. This crate freezes executable registrations, validates strict
//! invocations, applies provider-neutral policy, and supplies owned execution
//! contexts to tools.

#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]
#![forbid(unsafe_code)]

#[cfg(not(any(unix, all(target_arch = "wasm32", target_os = "unknown"))))]
compile_error!(
    "plakous-tools requires a unix target or wasm32-unknown-unknown (spec 06 supported platforms)"
);

mod jobs;
pub use jobs::{
    JobConfig, JobHost, JobHostCapacity, JobOwner, JobStatus, JobStopReason, JobView,
    JoinedSessionsPort, LocalJobHost,
};

mod admission;
mod capabilities;
mod composition_markers;
mod context;
pub mod deferred;
mod durable;
mod environment;
mod error;
mod execution_value;
mod exposure;
mod image;
pub mod internal;
mod invocation;
mod namespace;
mod outcome;
mod pack;
mod pack_support;
mod policy;
mod prompt_digest;
mod registry;
mod retrieval;
mod schema;
mod standard_identity;
mod visual_read;
mod workspace_probe;

pub use admission::*;
pub use capabilities::*;
pub use composition_markers::*;
pub use context::*;
pub use deferred::{
    DeferredCatalog, DeferredReturns, DeferredTool, TOOL_CALL_NAME, TOOL_SEARCH_NAME,
    mcp_namespace, partition_by_exposure,
};
pub use durable::*;
pub use environment::*;
pub use error::*;
pub use execution_value::*;
pub use exposure::*;
pub use image::*;
pub use invocation::*;
pub use namespace::*;
pub use outcome::*;
pub use pack::*;
pub use pack_support::*;
pub use policy::*;
pub use prompt_digest::*;
pub use registry::*;
pub use retrieval::*;
pub use schema::*;
pub use standard_identity::*;
pub use workspace_probe::{LocalWorkspaceProbe, ProbeError, WorkspaceProbe};

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use crate::{ToolContext, ToolExecutor, ToolFuture, ToolInvocation, ToolOutcome};

    pub(crate) struct FixedTool {
        outcome: ToolOutcome,
    }

    impl FixedTool {
        pub(crate) const fn new(outcome: ToolOutcome) -> Self {
            Self { outcome }
        }
    }

    impl ToolExecutor for FixedTool {
        fn execute(
            self: Arc<Self>,
            _invocation: ToolInvocation,
            _context: ToolContext,
        ) -> ToolFuture {
            let outcome = self.outcome.clone();
            Box::pin(async move { Ok(outcome) })
        }
    }
}
