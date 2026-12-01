//! Unpublished deterministic fixtures and conformance helpers for Plakous tests.
//!
//! Production crates must not depend on this package. Repository tests and
//! examples use it through dev-dependencies so test doubles do not become part
//! of the supported component or facade surface.

mod conformance;
mod model;
mod store;
mod tool;

/// Scripted credential gateway over the shared relay server core.
pub mod gateway;

pub use conformance::{recover_model_operation, run_model_operation};
pub use model::{
    ExpectedRequest, ModelScenario, ScenarioBarrier, ScenarioStart, ScenarioStep, ScriptedModel,
    ScriptedRecoverySnapshotError, ScriptedRecoveryState, semantic_history_tokens,
    single_block_events, single_block_stream,
};
pub use tool::{CapturedToolInvocation, ScriptedTool, ScriptedToolStep};
