//! The line's tool fence and coding vocabulary: which tools a node's tier
//! may run, and which provider-native names its coding tools wear.

use std::sync::Arc;

use plakous::model::{CompiledProviderConfiguration, ToolEffect};
use plakous::tools::{
    AlwaysAllowPolicy, CodingPresentation, FrozenToolRegistry, JobConfig,
    ProjectionCandidateAdmission, ToolPolicy, ToolPolicyDecision, ToolPolicyDenial,
    ToolPolicyFuture, ToolPolicyRequest, ToolPolicyRevision, ToolProjectionMap, ToolRuntimeError,
    ToolRuntimeErrorKind,
};

use crate::hosted::account::Vertical;
use crate::hosted::binding::ResolvedProtocol;
use plakd_wire_types::topology::Tier;

/// Occupancy fence for a non-`mutate` tier: denies the workspace-mutating
/// coding tools (`apply_patch` and friends) but keeps the tree's topology
/// tools and the process tools. `read_only` and `execute` may run commands;
/// they still cannot write files through the file tools.
///
/// `ReadOnlyToolPolicy` is the wrong fence here: it denies every mutating
/// definition, the topology tools included.
#[derive(Clone, Copy, Debug)]
pub struct OccupancyReadOnlyPolicy {
    /// Distinguishes the `execute` identity from `read_only`.
    execute_copy: bool,
}

/// The process-session tools, by their canonical names.
const PROCESS_SESSION_TOOLS: [&str; 4] = [
    "process_session_start",
    "process_session_write",
    "process_session_poll",
    "process_session_terminate",
];

/// Provider-visible shell names that lower to the process-session tools.
fn is_process_presentation_tool(name: &str) -> bool {
    matches!(
        name,
        "exec_command"
            | "run_terminal_command"
            | "Bash"
            | "write_stdin"
            | "shell"
            | "TaskStop"
            | "get_command_or_subagent_output"
            | "kill_command_or_subagent"
            | "stop"
    )
}

/// The registered id prefix of the line's Code Mode cell tools. A cell has
/// no effect of its own beyond its nested calls, which the session admits
/// under this same fence, and its retained state, so every tier may run
/// one. The registered id, not the name, admits it: an MCP server may name
/// a tool `exec_js`, but its registered id is the MCP pack's.
pub const CELL_TOOL_ID_PREFIX: &str = "plak.hosted.code-mode.";

/// Whether a non-`mutate` tier may run the registered tool `id`, presented
/// as `name` with `effect`.
#[must_use]
pub fn occupancy_allows(id: &str, name: &str, effect: ToolEffect) -> bool {
    id.starts_with(CELL_TOOL_ID_PREFIX) || occupancy_read_only_allows(name, effect)
}

/// Whether a non-`mutate` tier may run the tool `name` with `effect`.
#[must_use]
pub fn occupancy_read_only_allows(name: &str, effect: ToolEffect) -> bool {
    match effect {
        ToolEffect::ReadOnly => true,
        ToolEffect::Mutating => {
            matches!(
                name,
                "update_plan"
                    | "merge_plan"
                    | "submit_result"
                    | "send_agent_message"
                    | "spawn_agent"
                    | "interrupt_agent"
                    | "close_agent"
                    | "adopt_candidate"
                    | "discard_workspace"
            ) || PROCESS_SESSION_TOOLS.contains(&name)
                || is_process_presentation_tool(name)
        }
        _ => false,
    }
}

impl ToolPolicy for OccupancyReadOnlyPolicy {
    fn revision(&self) -> ToolPolicyRevision {
        let identity = if self.execute_copy {
            "plak.occupancy.execute.v5"
        } else {
            "plak.occupancy.read-only.v8"
        };
        #[allow(
            clippy::expect_used,
            reason = "occupancy policy identity is a compile-time portable literal"
        )]
        ToolPolicyRevision::new(identity, 1).expect("occupancy policy identity is portable")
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
/// every tool, `read_only` and `execute` nodes are fenced.
#[must_use]
pub fn tier_policy(tier: Tier) -> Arc<dyn ToolPolicy> {
    match tier {
        Tier::ReadOnly => Arc::new(OccupancyReadOnlyPolicy {
            execute_copy: false,
        }),
        Tier::Execute => Arc::new(OccupancyReadOnlyPolicy { execute_copy: true }),
        Tier::Mutate => Arc::new(AlwaysAllowPolicy),
    }
}

/// The coding vocabulary a route presents, as native `plakd` chose it: the
/// Codex and `OpenAI` API routes wear Codex's names, Claude and the Anthropic
/// API Claude Code's, Grok and the xAI API grok-build's, and every custom
/// integration (`OpenRouter`, a compatible Chat endpoint) pi's.
#[must_use]
pub const fn presentation_for(vertical: Vertical) -> CodingPresentation {
    match vertical {
        Vertical::Codex | Vertical::OpenAi => CodingPresentation::Codex,
        Vertical::Claude | Vertical::Anthropic => CodingPresentation::Claude,
        Vertical::Grok | Vertical::XaiApi => CodingPresentation::Grok,
        Vertical::OpenRouter | Vertical::OpenAiCompat => CodingPresentation::Pi,
    }
}

/// Whether a line on this route registers the Codex freeform patch envelope
/// with its coding tools. Only the Codex vocabulary presents it. The xAI
/// routes and `OpenRouter`'s Responses wire refuse a request that carries a
/// freeform tool its projection does not cover, so their lines leave it out.
/// The Messages and Chat wires offer only what the projection covers, so
/// lines on them keep the envelope their sessions froze and never show it.
#[must_use]
pub const fn registers_patch_envelope(vertical: Vertical, protocol: ResolvedProtocol) -> bool {
    match vertical {
        Vertical::Grok | Vertical::XaiApi => false,
        Vertical::OpenRouter => !matches!(protocol, ResolvedProtocol::Responses),
        Vertical::Codex
        | Vertical::OpenAi
        | Vertical::Claude
        | Vertical::Anthropic
        | Vertical::OpenAiCompat => true,
    }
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
        assert!(!occupancy_read_only_allows(
            "apply_patch",
            ToolEffect::Mutating
        ));
        assert!(!occupancy_read_only_allows(
            "patch_envelope",
            ToolEffect::Mutating
        ));
        assert!(occupancy_read_only_allows(
            "process_session_start",
            ToolEffect::Mutating
        ));
        assert!(occupancy_read_only_allows(
            "spawn_agent",
            ToolEffect::Mutating
        ));
        assert!(occupancy_read_only_allows(
            "read_file",
            ToolEffect::ReadOnly
        ));
        // An MCP tool that writes is fenced like a file write.
        assert!(!occupancy_read_only_allows(
            "github__create_issue",
            ToolEffect::Mutating
        ));
    }

    #[test]
    fn every_tier_runs_cell_tools_by_registered_id_not_by_name() {
        for name in [
            "code_js", "code_py", "exec_js", "wait_js", "exec_py", "wait_py",
        ] {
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

    /// A cell's call of a presented coding name is admitted under the
    /// canonical definitions it lowers to, and only when the fence allows
    /// every one; a direct call is admitted under the one its input lowers
    /// to. For every name of every vocabulary those canonical definitions
    /// get one answer, so the cell and the direct call always agree, and
    /// the shells and plans a fenced tier runs directly run from a cell.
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
        super::super::construct::register_coding(true, FilesToolPack::default(), &mut builder)
            .unwrap();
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
        let mut runs = Vec::new();
        for presentation in [
            CodingPresentation::Codex,
            CodingPresentation::Claude,
            CodingPresentation::Grok,
            CodingPresentation::Pi,
        ] {
            let surface = plakous::tools::compile_over(
                &plakous::tools::standard_coding_menus(JobConfig::default()),
                presentation,
                registry.clone(),
                target.clone(),
            )
            .unwrap();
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
                assert!(!direct.is_empty(), "{presentation:?} {exposed}");
                let cell = direct.iter().all(|allowed| *allowed);
                assert!(
                    direct.iter().all(|allowed| *allowed == cell),
                    "{presentation:?} {exposed} lowers to operations the fence answers apart"
                );
                if cell {
                    runs.push(format!("{presentation:?} {exposed}"));
                }
            }
        }
        for allowed in [
            "Pi bash",
            "Codex exec_command",
            "Codex write_stdin",
            "Claude Bash",
            "Grok run_terminal_command",
            "Grok todo_write",
        ] {
            assert!(runs.iter().any(|run| run == allowed), "{allowed}: {runs:?}");
        }
        assert!(!runs.iter().any(|run| run == "Pi write"), "{runs:?}");
    }

    #[test]
    fn tiers_select_their_policy_identity() {
        let revision = |tier| tier_policy(tier).revision().policy_id().to_owned();
        assert_eq!(revision(Tier::ReadOnly), "plak.occupancy.read-only.v8");
        assert_eq!(revision(Tier::Execute), "plak.occupancy.execute.v5");
        assert_eq!(
            revision(Tier::Mutate),
            AlwaysAllowPolicy.revision().policy_id(),
            "mutate keeps the unfenced policy"
        );
    }

    #[test]
    fn verticals_wear_their_native_vocabulary() {
        for (vertical, presentation) in [
            (Vertical::Codex, CodingPresentation::Codex),
            (Vertical::OpenAi, CodingPresentation::Codex),
            (Vertical::Claude, CodingPresentation::Claude),
            (Vertical::Anthropic, CodingPresentation::Claude),
            (Vertical::Grok, CodingPresentation::Grok),
            (Vertical::XaiApi, CodingPresentation::Grok),
            (Vertical::OpenRouter, CodingPresentation::Pi),
            (Vertical::OpenAiCompat, CodingPresentation::Pi),
        ] {
            assert_eq!(presentation_for(vertical), presentation, "{vertical:?}");
        }
    }
}
