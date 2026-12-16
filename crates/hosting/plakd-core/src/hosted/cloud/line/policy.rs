//! The line's tool fence: which tools a node's tier may run, and the one
//! projection a line admits.

use std::sync::Arc;

use plakous::model::{CompiledProviderConfiguration, ToolEffect};
use plakous::tools::{
    AlwaysAllowPolicy, FrozenToolRegistry, JobConfig, ProjectionCandidateAdmission, ToolPolicy,
    ToolPolicyDecision, ToolPolicyDenial, ToolPolicyFuture, ToolPolicyRequest, ToolPolicyRevision,
    ToolProjectionMap, ToolRuntimeError, ToolRuntimeErrorKind,
};

use plakd_wire_types::topology::Tier;

use crate::hosted::account::Vertical;

/// Occupancy fence for a non-`mutate` tier: denies the workspace-mutating
/// coding tools (`edit` and `write`) but keeps the tree's topology
/// tools and the process tools. `read_only` may run commands; it still
/// cannot write files through the file tools.
///
/// `ReadOnlyToolPolicy` is the wrong fence here: it denies every mutating
/// definition, the topology tools included.
#[derive(Clone, Copy, Debug)]
pub struct OccupancyReadOnlyPolicy;

/// The process-session tools, by their canonical names.
const PROCESS_SESSION_TOOLS: [&str; 4] = [
    "process_session_start",
    "process_session_write",
    "process_session_poll",
    "process_session_terminate",
];

/// The model-visible process tools that lower to the process-session tools.
fn is_process_presentation_tool(name: &str) -> bool {
    matches!(name, "bash" | "process_wait" | "process_stop")
}

/// The registered id prefix of the line's Code Mode cell tools. A cell has
/// no effect of its own beyond its nested calls, which the session admits
/// under this same fence, and its retained state, so every tier may run
/// one. The registered id, not the name, admits it: an MCP server may name
/// a tool `exec_js`, but its registered id is the MCP pack's.
pub const CELL_TOOL_ID_PREFIX: &str = "plak.hosted.code-mode.";

/// Whether a non-`mutate` tier may run the registered tool `id`, presented
/// as `name` with `effect`. The deferred catalog's `tool_call` runs: its
/// catalog holds only the node's read-only tools and admits each inner call
/// under this same fence.
#[must_use]
pub fn occupancy_allows(id: &str, name: &str, effect: ToolEffect) -> bool {
    id.starts_with(CELL_TOOL_ID_PREFIX)
        || plakous::tools::deferred::is_tool_call(id, name)
        || occupancy_read_only_allows(name, effect)
}

/// Whether a non-`mutate` tier may run the tool `name` with `effect`.
#[must_use]
pub fn occupancy_read_only_allows(name: &str, effect: ToolEffect) -> bool {
    match effect {
        ToolEffect::ReadOnly => true,
        ToolEffect::Mutating => {
            matches!(
                name,
                "submit_result"
                    | "message_agent"
                    | "spawn_agent"
                    | "stop_agent"
                    | "apply_agent_changes"
            ) || PROCESS_SESSION_TOOLS.contains(&name)
                || is_process_presentation_tool(name)
        }
        _ => false,
    }
}

impl ToolPolicy for OccupancyReadOnlyPolicy {
    fn revision(&self) -> ToolPolicyRevision {
        #[allow(
            clippy::expect_used,
            reason = "occupancy policy identity is a compile-time portable literal"
        )]
        ToolPolicyRevision::new("plak.occupancy.read-only.v8", 1)
            .expect("occupancy policy identity is portable")
    }

    fn evaluate(&self, request: ToolPolicyRequest) -> ToolPolicyFuture {
        let allowed = occupancy_allows(
            request.invocation().identity().tool_id().as_str(),
            request.definition().name().as_str(),
            request.definition().effect(),
        );
        let decision = if allowed {
            ToolPolicyDecision::Allowed
        } else {
            ToolPolicyDecision::Denied(ToolPolicyDenial::new(
                "occupancy fence denies workspace-mutating coding tools on this tier",
            ))
        };
        Box::pin(async move { Ok(decision) })
    }
}

/// The tool policy of a node at `tier`: the root and `mutate` nodes allow
/// every tool, `read_only` nodes are fenced.
#[must_use]
pub fn tier_policy(tier: Tier) -> Arc<dyn ToolPolicy> {
    match tier {
        Tier::ReadOnly => Arc::new(OccupancyReadOnlyPolicy),
        Tier::Mutate => Arc::new(AlwaysAllowPolicy),
    }
}

/// The coding surface a spawned node at `tier` compiles: only a `mutate`
/// node is shown `edit` and `write`. The occupancy fence still denies them
/// on the other tiers; leaving them off the surface keeps the model from
/// being offered a call it is refused.
#[must_use]
pub const fn coding_role(tier: Tier) -> plakous::tools::CodingRole {
    match tier {
        Tier::Mutate => plakous::tools::CodingRole::Mutate,
        Tier::ReadOnly => plakous::tools::CodingRole::ReadOnly,
    }
}

/// Whether a Code Mode line's `exec` takes raw source as a custom tool. Only
/// the Codex and `OpenAI` API Responses wires carry custom tools; every other
/// route sends `exec` a JSON object with a `code` field. This is a wire
/// switch, not a different presentation: the cells and their catalog are
/// the same.
#[must_use]
pub const fn custom_exec(vertical: Vertical) -> bool {
    matches!(vertical, Vertical::Codex | Vertical::OpenAi)
}

/// Admits exactly the projection the line compiled for its configuration:
/// the composition root that chose the vocabulary vouches for it, so any
/// other projection is refused.
#[derive(Clone, Debug)]
pub struct LineProjectionAdmission {
    expected: ToolProjectionMap,
}

impl LineProjectionAdmission {
    /// Admits only `expected`.
    #[must_use]
    pub const fn new(expected: ToolProjectionMap) -> Self {
        Self { expected }
    }
}

impl ProjectionCandidateAdmission for LineProjectionAdmission {
    fn admit(
        &self,
        _job_config: JobConfig,
        projection: &ToolProjectionMap,
        registry: &FrozenToolRegistry,
        _configuration: &CompiledProviderConfiguration,
    ) -> Result<(), ToolRuntimeError> {
        if projection.digest() == self.expected.digest() && projection.is_for_registry(registry) {
            return Ok(());
        }
        Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Registration,
            "projection is not the line's compiled coding catalog",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupancy_fence_denies_file_writes_and_keeps_shell_and_topology() {
        assert!(!occupancy_read_only_allows("edit", ToolEffect::Mutating));
        assert!(!occupancy_read_only_allows("write", ToolEffect::Mutating));
        assert!(occupancy_read_only_allows(
            "process_session_start",
            ToolEffect::Mutating
        ));
        assert!(occupancy_read_only_allows(
            "spawn_agent",
            ToolEffect::Mutating
        ));
        assert!(occupancy_read_only_allows("read", ToolEffect::ReadOnly));
        // An MCP tool that writes is fenced like a file write.
        assert!(!occupancy_read_only_allows(
            "github__create_issue",
            ToolEffect::Mutating
        ));
    }

    #[test]
    fn every_tier_runs_cell_tools_by_registered_id_not_by_name() {
        for name in ["exec", "wait", "exec_js", "wait_js", "exec_py", "wait_py"] {
            assert!(occupancy_allows(
                &format!("plak.hosted.code-mode.{name}.v1"),
                name,
                ToolEffect::Mutating
            ));
            // An MCP tool of the same name keeps the MCP fence.
            assert!(!occupancy_allows(
                &format!("plakous.mcp.lebop.{name}"),
                name,
                ToolEffect::Mutating
            ));
        }
        assert!(!occupancy_allows(
            "plak.hosted.code-modes.exec_js.v1",
            "exec_js",
            ToolEffect::Mutating
        ));
    }

    /// A fenced tier runs the deferred catalog's `tool_call`, from its
    /// registry or a cell, by registered id: the catalog fences each inner
    /// call. A tool of another owner named `tool_call` keeps the fence.
    #[test]
    fn every_tier_runs_tool_call_by_registered_id_not_by_name() {
        use plakous::tools::deferred::{NESTED_CALL_ID, TOOL_CALL_ID};
        for id in [TOOL_CALL_ID, NESTED_CALL_ID] {
            assert!(occupancy_allows(id, "tool_call", ToolEffect::Mutating));
            assert!(!occupancy_allows(id, "write", ToolEffect::Mutating));
        }
        assert!(!occupancy_allows(
            "plakous.mcp.lebop.tool_call",
            "tool_call",
            ToolEffect::Mutating
        ));
    }

    /// A cell's call of a presented coding name is admitted under the
    /// canonical definitions it lowers to, and only when the fence allows
    /// every one; a direct call is admitted under the one its input lowers
    /// to. For every presented name those canonical definitions get one
    /// answer, so the cell and the direct call always agree, and the
    /// process tools a fenced tier runs directly run from a cell.
    #[test]
    fn a_cell_and_a_direct_call_of_every_presented_name_get_one_fence_answer() {
        use plakous::model::{
            Digest, DigestDomain, EffectiveProviderConfigurationId, IntegrationClass,
        };
        use plakous::tools::{
            FilesToolPack, PROCESS_TOOL_PROJECTION_REVISION, ProviderModelProjectionIdentityV2,
            ToolRegistryBuilder,
        };

        let mut builder = ToolRegistryBuilder::default();
        super::super::construct::register_coding(FilesToolPack::default(), &mut builder).unwrap();
        let registry = builder.freeze();
        let effective: EffectiveProviderConfigurationId = serde_json::from_value(
            serde_json::to_value(
                Digest::sha256(
                    DigestDomain::EffectiveProviderConfiguration,
                    5,
                    &[b"plakd-core-line-policy"],
                )
                .unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        let target = ProviderModelProjectionIdentityV2::new(
            IntegrationClass::Standard,
            "test.responses",
            "test.oauth",
            "test.line-policy.v1",
            "test-family",
            "test-model",
            "test-model",
            effective,
            PROCESS_TOOL_PROJECTION_REVISION,
        )
        .unwrap();
        let surface = plakous::tools::compile_over(
            &plakous::tools::standard_coding_menus(
                JobConfig::default(),
                plakous::tools::CodingRole::Mutate,
            ),
            registry.clone(),
            target,
        )
        .unwrap();
        let mut runs = Vec::new();
        for exposed in surface.exposed_names() {
            let Some(entry) = surface.projection().by_exposed(exposed) else {
                continue;
            };
            // Each canonical operation's answer, as a direct call whose
            // input lowers to it is admitted.
            let direct = entry
                .canonical_operations()
                .values()
                .map(|identity| {
                    let definition = registry.definition(identity.name()).unwrap();
                    occupancy_allows(
                        identity.tool_id().as_str(),
                        definition.name().as_str(),
                        definition.effect(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(!direct.is_empty(), "{exposed}");
            let cell = direct.iter().all(|allowed| *allowed);
            assert!(
                direct.iter().all(|allowed| *allowed == cell),
                "{exposed} lowers to operations the fence answers apart"
            );
            if cell {
                runs.push(exposed.to_string());
            }
        }
        assert_eq!(runs, ["bash", "process_stop", "process_wait", "read"]);
    }

    #[test]
    fn tiers_select_their_policy_identity() {
        let revision = |tier| tier_policy(tier).revision().policy_id().to_owned();
        assert_eq!(revision(Tier::ReadOnly), "plak.occupancy.read-only.v8");
        assert_eq!(
            revision(Tier::Mutate),
            AlwaysAllowPolicy.revision().policy_id(),
            "mutate keeps the unfenced policy"
        );
    }
}
