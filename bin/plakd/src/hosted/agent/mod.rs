//! Shared coding-agent construction for `plakd run` and the client host.

//!
//! Split by responsibility: `build` constructs and opens sessions,
//! `children` runs a topology's child lifecycle, and `roots` holds the
//! state one hosted session shares. Every name the rest of the host used
//! from `crate::hosted::agent` is re-exported here.

mod binding_inspection;
pub mod build;
#[doc(hidden)]
pub use binding_inspection::{check_frozen_binding, check_frozen_child_binding};
pub mod children;
pub(crate) mod feed_projection;
mod ledger;
pub(crate) use ledger::project_running_children;
pub mod live;
mod park;
pub(crate) mod placement;
mod recovery;
mod reresolve;
#[cfg(test)]
pub(crate) mod role_table_tests;
pub mod roots;

// The test modules below reach these through `use super::*`, as they did when
// the module was one file.
#[cfg(test)]
use crate::hosted::binding::{CompositionSelection, ResolvedProtocol};
#[cfg(test)]
use crate::hosted::child_prompts::ChildAssignmentStartKind;
#[cfg(test)]
use crate::hosted::tools::ProductToolExtensions;
#[cfg(test)]
use plakous::agent::{
    AgentErrorKind, CapabilityRequirement, ContextSourceSelector, InstructionCompositionStrategy,
    ReasoningEffort, ResolvedContextSourceFact, TurnResult,
};
#[cfg(test)]
use plakous::model::{
    CachePolicy, LocalDurabilityDisposition, ModelId, OutputBoundDisposition,
    ParallelToolDisposition, ProcessingTierDisposition, ReasoningEffortDisposition,
    ToolPresentationMode, TurnId,
};
#[cfg(test)]
use plakous::prompts::identity::PLAK_PRODUCT_IDENTITY_ENVIRONMENT_MARKER;
#[cfg(test)]
use plakous::subscriptions::{NativeProvider, NativeToolMode};
#[cfg(test)]
use plakous::tools::{
    CodexMinimalLocalCodeModeV1, CodingPresentation, PROCESS_TOOL_PROJECTION_REVISION,
    ProductJavaScriptCompositionV1, ProviderModelProjectionIdentityV2, PythonPtcPresentationV1,
    PythonPtcV1, ToolProjectionMap, WorkspacePolicy,
};
#[cfg(test)]
use std::num::NonZeroU32;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::str::FromStr;
#[cfg(test)]
use std::sync::Arc;

// Kept as unit modules so golden fixtures can exercise private constructors
// without adding test-only helpers to the hosted public API.
#[cfg(test)]
#[path = "../../../tests/hosted/common/rendered_prompts.rs"]
pub(crate) mod rendered_prompts; // test-only; `pub(crate)` so rendered_wire reuses the route matrix

#[cfg(test)]
#[path = "../../../tests/hosted/common/rendered_wire.rs"]
pub(crate) mod rendered_wire; // test-only; `pub(crate)` so Markdown goldens reuse the kernel body

#[cfg(test)]
#[path = "../../../tests/hosted/common/rendered_lifecycle.rs"]
mod rendered_lifecycle;

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "product configuration fixtures fail fast"
)]
mod product_gate_tests;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::frozen_presentation::frozen_native_fixture_runtime;
#[cfg(test)]
pub(crate) use tests::frozen_presentation::previous_send_extensions;
#[cfg(test)]
pub(crate) use tests::native_fixture_spec;

#[cfg(test)]
pub(crate) use build::coding_tool_registry_with_extensions;
pub use build::direct_composition_capable;
pub use build::{
    ApiTopologyParent, AttachedCodingSession, AttachedReleaseError, CodingSessionOpenFailure,
    NATIVE_RUN_MAX_MODEL_ROUNDS, NATIVE_RUN_MAX_MODEL_ROUNDS_CEILING, NATIVE_RUN_MAX_OUTPUT_TOKENS,
    NATIVE_RUN_MODEL_CLEANUP_TIMEOUT, NATIVE_RUN_MODEL_OPERATION_TIMEOUT,
    NATIVE_RUN_TURN_INFERENCE_ALLOWANCE, NATIVE_RUN_TURN_INPUT_LIABILITY_BUDGET,
    NATIVE_RUN_TURN_RETRY_RESERVE, ProductAgentSpec, SpawnParent, api_topology_parent,
    build_api_root_coding_session, build_coding_session, build_runtime_session,
    coding_session_runtime_binding, coding_session_runtime_binding_attaching_root,
    coding_session_target_binding, compaction_session_runtime_binding,
    effective_presentation_label, open_api_root_coding_session, open_coding_session,
    product_effect_policy, product_subscription_request_limits,
    selected_coding_provider_configuration,
    selected_coding_provider_configuration_with_processing_tier,
};
pub(crate) use build::{
    SessionToolFence, api_session_runtime_binding, build_api_coding_session_seed,
    build_coding_session_seed, coding_fork_runtime_binding,
    coding_session_runtime_binding_with_attach, invoke_topology_tool_on_hub,
    node_coding_presentation, occupancy_session_fence, open_api_coding_session_with_fence,
    verify_api_coding_session, verify_coding_session, vocabulary_for_presentation,
};
pub use build::{TemplateTool, template_tools};
#[cfg(any(test, feature = "test-support"))]
pub use build::{
    build_or_open_bound_session, injected_root_tool_registrations, verify_bound_session,
};
use build::{
    coding_session_runtime_binding_for, frozen_parent_composition,
    require_reconstructed_coding_projection, spawn_child_composition, spawn_parent_tree_id,
    spawn_roster_composition, spawn_roster_processing_tier,
};
#[cfg(test)]
pub(crate) use build::{
    direct_extension_tool, enroll_product_instructions, product_prompt_variant, projection_target,
    session_tool_policy, stamped_workspace_policy, subagent_catalog_profile_id,
};
use children::{
    ProductChildSessionBinder, ProductLiveCanceller, ProductMailDeliverer,
    format_session_reopen_error, incompatible_session_message, recover_owed_children,
};
#[cfg(test)]
pub(crate) use recovery::TREE_FEED_READ_FAILED;
#[cfg(test)]
pub(crate) use recovery::resume_race_hook;
#[cfg(test)]
pub(crate) use recovery::tests::Fixture as RecoveryFixture;
pub(crate) use recovery::{
    TerminalExchange, TreeRecoveryStart, operator_child_recover, read_tree_feed,
    read_tree_feed_from, start_tree_recovery, wait_evidence_in,
};
pub use roots::TelemetryHealth;
pub use roots::{ProcessJobs, ProductStateRoots};
pub use roots::{
    ProductTelemetry, RosterSource, SpawnAccountRead, TelemetrySinkFactory, TreeStoreFactory,
};

// Test-only reach into the submodules' private items (`use super::*`).
#[cfg(test)]
use crate::hosted::agent_tree::turn_outcome::{
    RATE_LIMIT_BLOCK_THRESHOLD, TurnOutcome, TurnRefusal, classify_provider_refusal,
};
#[cfg(test)]
use build::{
    NATIVE_RUN_ROUND_INPUT_LIABILITY_CEILING, PROCESS_SESSION_TOOLS,
    ensure_workspace_excludes_product_state, is_codex_code_mode_candidate,
    is_exact_code_mode_attachment, node_session, product_identity_profile,
    spawn_parent_root_account, stamp_root_account, topology_grant_caller_id,
};
#[cfg(test)]
pub(crate) use build::{coding_tool_registry, selected_harness_profile};
pub(crate) use build::{occupancy_read_only_allows, seed_genesis_tree};
#[cfg(test)]
pub(crate) use children::assignment_start_prompt;
#[cfg(test)]
use children::{
    SESSION_LEASE_HOLD_HINT, child_plan_state_authority, child_session_workspace_root,
    child_turn_was_cancelled, finalize_topology_child_turn, frozen_child_tool_selection,
    frozen_openrouter_child_pin, openrouter_child_runtime_binding, openrouter_frozen_pin,
    spawn_child_operation_id, submit_harness_prompt,
};

pub use build::{SeededHistory, SeededLine};
