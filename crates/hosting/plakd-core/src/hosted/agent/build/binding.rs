//! Runtime bindings and provider configuration.

use crate::hosted::process_environment::probe_unavailable;
use crate::hosted::tools::ProductToolExtensions;
use crate::hosted::{CliFailure, CliResult};
use plakous_host_protocol::status::AttachFailure;

use super::policy::{
    NATIVE_RUN_MODEL_CLEANUP_TIMEOUT, NATIVE_RUN_MODEL_OPERATION_TIMEOUT, RESPONSE_OUTPUT_CEILING,
    SessionToolFence, attach_codex_minimal, composition_is_js_ptc, composition_is_py_ptc,
    composition_requests_native_ptc, install_occupancy_fence, node_backend_descriptor,
    observation_budget_cap_bytes, product_javascript_candidate_attachment,
    product_python_attachment, session_tool_policy, stamped_workspace_policy,
};
use super::profile::{enroll_product_instructions, selected_harness_profile};
use super::tools::{
    NodeSession, coding_tool_registry, direct_composition_capable,
    exact_process_presentation_candidate, is_codex_code_mode_candidate,
    is_exact_code_mode_attachment, node_session, projection_target,
};
use super::topology::{
    ApiTopologyParent, ProductAgentSpec, SpawnParent, topology_extensions_if_enabled,
    topology_extensions_if_enabled_with_owner,
};
use crate::hosted::binding::CompositionSelection;
use plakous::agent::{
    AgentBuilder, AgentConfig, AgentRequestPolicy, CapabilityRequirement, GenerationLimits,
    ReasoningEffort, ReasoningPolicy, compile_explicit_runtime_profile,
};
use plakous::model::{
    CachePolicy, ConfiguredTool, ContextAdmissionRequirement, LocalDurabilityDisposition, ModelId,
    OutputBoundDisposition, OutputPolicy, ParallelToolDisposition, ProcessingTierDisposition,
    ProviderBehaviorConfiguration, ProviderStorageDisposition, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningSummaryDisposition, ReplayDisposition,
    ResponseStateDisposition, RetentionDisposition, SelectedProviderConfiguration, ToolChoice,
    ToolExecutionDisposition, ToolPresentationMode,
};
use plakous::sessions::{SessionRuntimeBinding, SessionTargetBinding, isolated_tool_scheduler};
use plakous::subscriptions::{
    NativeProvider, NativeToolMode, ResolvedProvider, native_provider_route_selection,
};
use plakous::tools::{
    CodexMinimalLocalCodeModeV1, ProductJavaScriptCompositionV1, PythonPtcPresentationV1,
    PythonPtcV1, plan_restoration_note,
};
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Materializes Plak's complete explicit provider selection before any live
/// model resolution occurs.
///
/// # Errors
/// Refuses an unavailable route or an invalid provider/model configuration; no alternate
/// account or model is selected.
#[cfg(test)]
pub fn selected_coding_provider_configuration(
    provider: NativeProvider,
    model: ModelId,
    effort: impl Into<Option<ReasoningEffort>>,
    native_tool_mode: Option<NativeToolMode>,
    composition: CompositionSelection,
) -> CliResult<SelectedProviderConfiguration> {
    selected_coding_provider_configuration_with_processing_tier(
        provider,
        model,
        effort.into(),
        native_tool_mode,
        composition,
        ProcessingTierDisposition::Standard,
    )
}

/// Materializes an exact provider selection with an independently selected
/// processing tier. This constructs a candidate, not admission evidence;
/// provider resolution must validate named tiers against its authenticated row.
#[allow(
    clippy::needless_pass_by_value,
    reason = "the public selection boundary owns its model identity; changing it to a borrow would change the API contract"
)]
///
/// # Errors
/// Refuses an unavailable route, unsupported processing tier, or invalid provider/model
/// configuration. The selected tier is never silently downgraded.
#[allow(
    clippy::match_same_arms,
    reason = "the alternate Direct presentation of a CodeModeOnly row is distinct from ordinary Direct and non-Codex routes"
)]
pub fn selected_coding_provider_configuration_with_processing_tier(
    provider: NativeProvider,
    model: ModelId,
    effort: Option<ReasoningEffort>,
    native_tool_mode: Option<NativeToolMode>,
    composition: CompositionSelection,
    processing_tier: ProcessingTierDisposition,
) -> CliResult<SelectedProviderConfiguration> {
    crate::hosted::capabilities::require_native(provider)?;
    if provider == NativeProvider::Codex && effort == Some(ReasoningEffort::Ultra) {
        return Err(CliFailure::new(
            "Codex Ultra is a multi-agent orchestration mode, not a single-agent reasoning effort",
        ));
    }
    let candidate_enrolled = provider.enrolls(model.as_str());
    if !candidate_enrolled {
        return Err(CliFailure::new(
            "model has no exact built-in process-presentation candidate",
        ));
    }
    let route = native_provider_route_selection(provider, model.clone())
        .map_err(|_| CliFailure::new("native provider route is invalid"))?;
    let code_mode_candidate = match (provider, native_tool_mode, composition) {
        (_, _, CompositionSelection::NativePtc)
            if !matches!(
                (provider, native_tool_mode),
                (NativeProvider::Codex, Some(NativeToolMode::CodeModeOnly))
            ) =>
        {
            return Err(CliFailure::new(crate::hosted::binding::native_ptc_refusal(
                provider,
            )));
        }
        (
            NativeProvider::Codex,
            Some(NativeToolMode::CodeModeOnly),
            CompositionSelection::NativePtc | CompositionSelection::FollowCatalog,
        ) => {
            if !is_codex_code_mode_candidate(provider, route.requested_model()) {
                return Err(CliFailure::new(
                    "Codex model requires CodeModeOnly but has no exact enrolled local composition presentation",
                ));
            }
            true
        }
        (NativeProvider::Codex, Some(NativeToolMode::CodeMode), _) => {
            return Err(CliFailure::new(
                "Codex hybrid CodeMode is catalog-admitted but has no exact enrolled product presentation",
            ));
        }
        (NativeProvider::Codex, None, _) => {
            return Err(CliFailure::new(
                "Codex model has no recognized authenticated tool-mode authority",
            ));
        }
        // Explicit Direct on a CodeModeOnly row is a second enrolled
        // presentation (no `exec`/`wait`), and Plak js/py-ptc may replace that
        // Direct presentation exactly as on a catalog-Direct row. Plak PTC never
        // attaches *beside* Code Mode because this arm compiles no Code Mode.
        (
            NativeProvider::Codex,
            Some(NativeToolMode::CodeModeOnly),
            CompositionSelection::Direct
            | CompositionSelection::JsPtc
            | CompositionSelection::PyPtc
            | CompositionSelection::PySdk,
        ) => false,
        (NativeProvider::Codex, Some(NativeToolMode::Direct), _) | (_, None, _) => false,
        (_, Some(_), _) => {
            return Err(CliFailure::new(
                "native tool-mode evidence belongs to a different provider family",
            ));
        }
    };
    let product_javascript = composition_is_js_ptc(composition);
    let product_python = composition_is_py_ptc(composition);
    let product_sdk = composition == CompositionSelection::PySdk;
    if (product_javascript || product_python || product_sdk)
        && !direct_composition_capable(provider, native_tool_mode)
    {
        return Err(CliFailure::new(
            "Plak-owned custom composition requires exact Direct-capable catalog authority",
        ));
    }
    let registry = coding_tool_registry("provider-selection", composition, code_mode_candidate)?;
    let catalog =
        crate::hosted::coding_routes::selected_route_presentation(provider, model.as_str())?;
    let outer_selection = if product_javascript || product_python || product_sdk {
        composition
    } else if code_mode_candidate {
        CompositionSelection::NativePtc
    } else {
        CompositionSelection::Direct
    };
    let selected_names = outer_selection
        .outer_marker_names()
        .unwrap_or_else(|| catalog.configured_canonical_names());
    let mut tools = selected_names
        .iter()
        .map(|name| {
            let definition = registry
                .definitions()
                .iter()
                .find(|definition| definition.name().as_str() == *name)
                .cloned()
                .ok_or_else(|| CliFailure::new("coding catalog capability is not registered"))?;
            Ok(ConfiguredTool::new(
                definition,
                ToolExecutionDisposition::Local,
                plakous::model::ToolCallerDisposition::DirectOnly,
            ))
        })
        .collect::<CliResult<Vec<_>>>()?;
    tools.sort_by(|left, right| left.definition().name().cmp(right.definition().name()));
    let (reasoning_summary, reasoning_include, replay, parallel_tools, output_bound, storage) =
        match provider {
            // Codex asks for `reasoning.summary: "auto"` like the official
            // client whenever an effort is on the wire; without an effort the
            // request carries no reasoning object and so no summary either
            // (the dialect's behaviour check expects exactly that pairing).
            NativeProvider::Codex => (
                if effort.is_some() {
                    ReasoningSummaryDisposition::Auto
                } else {
                    ReasoningSummaryDisposition::Omit
                },
                ReasoningIncludeDisposition::EncryptedContent,
                ReplayDisposition::StrictEncrypted,
                // Every release-enrolled CodeModeOnly row in the reviewed
                // 0.173.0 reference catalog uses Responses Lite, whose descriptor does
                // not advertise ParallelTools. A future catalog change may
                // expose it, but disabling parallel calls remains safe.
                if native_tool_mode == Some(NativeToolMode::CodeModeOnly) {
                    ParallelToolDisposition::Disabled
                } else {
                    ParallelToolDisposition::Enabled
                },
                OutputBoundDisposition::NoRequestBound,
                ProviderStorageDisposition::DisabledOnWire,
            ),
            NativeProvider::Xai => (
                ReasoningSummaryDisposition::Concise,
                ReasoningIncludeDisposition::EncryptedContent,
                ReplayDisposition::StrictEncrypted,
                ParallelToolDisposition::Disabled,
                OutputBoundDisposition::Enforced(
                    NativeProvider::Xai
                        .maximum_output_tokens(model.as_str())
                        .map(|ceiling| ceiling.min(RESPONSE_OUTPUT_CEILING))
                        .and_then(NonZeroU32::new)
                        .ok_or(CliFailure::new("Grok model has no enrolled output ceiling"))?,
                ),
                ProviderStorageDisposition::DisabledOnWire,
            ),
            NativeProvider::Claude => (
                ReasoningSummaryDisposition::Omit,
                ReasoningIncludeDisposition::Omit,
                ReplayDisposition::StrictEncrypted,
                ParallelToolDisposition::Enabled,
                OutputBoundDisposition::Enforced(
                    NativeProvider::Claude
                        .maximum_output_tokens(model.as_str())
                        .and_then(NonZeroU32::new)
                        .ok_or(CliFailure::new("Claude output limit is invalid"))?,
                ),
                ProviderStorageDisposition::OmittedRouteContract,
            ),
            _ => return Err(CliFailure::new("native coding provider is unsupported")),
        };
    let retention = RetentionDisposition::RouteContract {
        profile: route.integration_profile().clone(),
        revision: route.integration_revision().clone(),
    };
    SelectedProviderConfiguration::new(
        route,
        ProviderBehaviorConfiguration {
            processing_tier,
            // Provider projection and harness-local composition are separate
            // axes. Native Codex Code Mode is a free-form outer composition
            // surface; Plak-owned JavaScript/Python projections are ordinary
            // structured function tools on a Direct-capable provider route.
            tool_mode: if code_mode_candidate {
                ToolPresentationMode::LocalCompositionOnly
            } else {
                ToolPresentationMode::Direct
            },
            reasoning_effort: effort.map_or(
                ReasoningEffortDisposition::Disabled,
                ReasoningEffortDisposition::Enabled,
            ),
            reasoning_summary,
            reasoning_include,
            replay,
            cache: match provider {
                NativeProvider::Claude => CachePolicy::Enabled {
                    requirement: CapabilityRequirement::Required,
                },
                NativeProvider::Codex | NativeProvider::Xai | _ => CachePolicy::Disabled,
            },
            hosted_tools: Vec::new(),
            tools,
            tool_choice: ToolChoice::Auto,
            parallel_tools,
            output: OutputPolicy::default(),
            output_bound,
            storage,
            retention,
            response_state: ResponseStateDisposition::Stateless,
            context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
            local_durability: LocalDurabilityDisposition::DurableRequired,
        },
    )
    .map_err(|_| CliFailure::new("native provider behavior is invalid"))
}

pub(crate) struct PreparedApiRuntime {
    pub runtime: SessionRuntimeBinding,
    pub evidence: Option<crate::hosted::openrouter::OpenRouterChatModelEvidence>,
    /// Set when this reopen kept a budget the route has since moved.
    pub output_bound_rederived: Option<crate::hosted::openrouter::OutputBoundRederived>,
}

/// Compiles against an attached hub without acquiring session ownership.
pub(crate) async fn api_session_runtime_binding(
    parent: &ApiTopologyParent,
    opening_durable_session: bool,
    tool_fence: SessionToolFence,
    cached_evidence: Option<crate::hosted::openrouter::OpenRouterChatModelEvidence>,
) -> CliResult<PreparedApiRuntime> {
    api_session_runtime_binding_with_owner(
        parent,
        opening_durable_session,
        tool_fence,
        crate::hosted::topology_runtime::TopologyHubAttach::LookupOnly,
        cached_evidence,
        &mut None,
    )
    .await
}

/// An API runtime whose topology hub is looked up, or attached when a
/// profile fork's own tree has none yet. The caller drops an attached lease.
pub(crate) async fn api_session_runtime_binding_for(
    parent: &ApiTopologyParent,
    opening_durable_session: bool,
    topology_attach: crate::hosted::topology_runtime::TopologyHubAttach,
    acquired_owner: &mut Option<String>,
) -> CliResult<PreparedApiRuntime> {
    debug_assert!(opening_durable_session || parent.state_roots.frozen_presentation().is_none());
    api_session_runtime_binding_with_owner(
        parent,
        opening_durable_session,
        SessionToolFence::Full,
        topology_attach,
        None,
        acquired_owner,
    )
    .await
}

pub(crate) async fn api_session_runtime_binding_with_owner(
    parent: &ApiTopologyParent,
    opening_durable_session: bool,
    tool_fence: SessionToolFence,
    topology_attach: crate::hosted::topology_runtime::TopologyHubAttach,
    cached_evidence: Option<crate::hosted::openrouter::OpenRouterChatModelEvidence>,
    acquired_owner: &mut Option<String>,
) -> CliResult<PreparedApiRuntime> {
    parent
        .composition
        .admit_role(parent.topology_caller_id.is_some())?;
    parent
        .tool_selection
        .admit_composition(parent.composition)?;
    let tool_plan = super::tools::bind_node_tool_plan_async(
        &parent.tool_selection,
        Some(crate::hosted::tool_plan::ToolRoute::api(&parent.target)),
        parent.target.account(),
        &parent.workspace_root,
        &parent.state_roots,
        crate::hosted::mcp_binding::McpBinding::for_attach(topology_attach),
    )
    .await?;
    let spawn_parent = SpawnParent::Api(parent.clone());
    let topology_extensions = if parent.composition == CompositionSelection::PySdk {
        ProductToolExtensions::empty().with_host_facts(parent.prompt_host_facts)
    } else {
        topology_extensions_if_enabled_with_owner(
            &spawn_parent,
            &parent.model,
            topology_attach,
            opening_durable_session,
            acquired_owner,
        )
        .await?
    }
    .with_frozen_presentation(parent.state_roots.frozen_presentation())
    .with_plan(&tool_plan)?
    .with_skills(
        &node_skills(
            &parent.state_roots,
            &parent.workspace_root,
            api_skills_presentation(&parent.target, parent.composition),
        )?
        .with_cell_menu(parent.composition.runtime().is_some()),
    )?;
    install_occupancy_fence(&parent.cwd, parent.state_roots.runner_services())?;
    match &parent.target {
        crate::hosted::binding::ApiTarget::OpenRouter { wire, .. } => {
            let prepared = Box::pin(
                crate::hosted::openrouter::construct_openrouter_runtime_with_fence(
                    crate::hosted::openrouter::ProductOpenRouterSpec {
                        runner_services: parent.state_roots.runner_services().cloned(),
                        account: parent.target.selection().clone(),
                        job_config: parent.state_roots.job_config(),
                        exchange_observer: parent.state_roots.exchange_observer(),
                        credentials: parent.state_roots.openrouter_credentials(),
                        sidecars: Arc::clone(parent.state_roots.sidecars()),
                        product_home: parent.product_home.clone(),
                        literal_model: parent.model.clone(),
                        effort: parent.effort,
                        composition: parent.composition,
                        wire: *wire,
                        workspace_root: parent.workspace_root.clone(),
                        cwd: parent.cwd.clone(),
                        plan_state_authority: parent.plan_state_authority.clone(),
                        opening_durable_session,
                        scheduled_compaction: parent.scheduled_compaction,
                        max_model_rounds: parent.max_model_rounds,
                        topology_extensions,
                        cached_evidence,
                        telemetry: parent.state_roots.telemetry_emitter(),
                        spawned_child: parent.topology_caller_id.is_some(),
                        created_output_bound: parent.created_output_bound,
                    },
                    tool_fence,
                ),
            )
            .await?;
            Ok(PreparedApiRuntime {
                runtime: parent
                    .state_roots
                    .bind_process_transport(prepared.runtime)
                    .with_compaction_trigger_percent(spawn_parent.compaction_trigger_policy())
                    .with_job_host(
                        parent.state_roots.job_registry().for_agent(
                            parent
                                .topology_caller_id
                                .clone()
                                .unwrap_or_else(|| "root".to_owned()),
                            parent
                                .topology_tree_id
                                .as_deref()
                                .unwrap_or(parent.plan_state_authority.as_str()),
                        ),
                    ),
                output_bound_rederived: prepared.output_bound_rederived,
                evidence: Some(prepared.evidence),
            })
        }
        crate::hosted::binding::ApiTarget::Platform { provider, .. } => {
            let runtime = crate::hosted::platform::build_runtime(
                *provider,
                parent,
                opening_durable_session,
                tool_fence,
                &topology_extensions,
            )
            .await?;
            Ok(PreparedApiRuntime {
                output_bound_rederived: None,
                runtime: parent
                    .state_roots
                    .bind_process_transport(runtime)
                    .with_compaction_trigger_percent(spawn_parent.compaction_trigger_policy())
                    .with_job_host(
                        parent.state_roots.job_registry().for_agent(
                            parent
                                .topology_caller_id
                                .clone()
                                .unwrap_or_else(|| "root".to_owned()),
                            parent
                                .topology_tree_id
                                .as_deref()
                                .unwrap_or(parent.plan_state_authority.as_str()),
                        ),
                    ),
                evidence: None,
            })
        }
    }
}

/// Constructs the exact sealed runtime authority used by create, open, and
/// driver-owned session workflows.
///
/// # Errors
/// Refuses credential, model, composition, tool or topology admission failures while
/// compiling the exact selected binding.
pub async fn coding_session_runtime_binding(
    spec: ProductAgentSpec,
    stderr: &mut (dyn Write + Send),
) -> CliResult<SessionRuntimeBinding> {
    Box::pin(coding_session_runtime_binding_for(
        spec,
        stderr,
        false,
        SessionToolFence::Full,
        crate::hosted::topology_runtime::TopologyHubAttach::LookupOnly,
        &mut None,
    ))
    .await
}

/// Fresh conversation create (`/new`) must attach a new root tree, not look
/// up the previous hub lease.
///
/// # Errors
/// Refuses exact-route construction or topology attachment failures. Failure does not
/// authorize a different root or a second runtime owner.
pub async fn coding_session_runtime_binding_attaching_root(
    mut spec: ProductAgentSpec,
    stderr: &mut (dyn Write + Send),
) -> CliResult<SessionRuntimeBinding> {
    spec.state_roots = spec.state_roots.without_frozen_presentation();
    Box::pin(coding_session_runtime_binding_for(
        spec,
        stderr,
        false,
        SessionToolFence::Full,
        crate::hosted::topology_runtime::TopologyHubAttach::AttachRoot,
        &mut None,
    ))
    .await
}

/// Builds a native runtime with the caller's attach choice and reports the
/// tree id when that build took an `AttachRoot` lease.
pub(crate) async fn coding_session_runtime_binding_with_attach(
    spec: ProductAgentSpec,
    stderr: &mut (dyn Write + Send),
    attach: crate::hosted::topology_runtime::TopologyHubAttach,
    attached_tree: &mut Option<String>,
) -> CliResult<SessionRuntimeBinding> {
    debug_assert!(spec.state_roots.frozen_presentation().is_none());
    build_native_successor(spec, stderr, attach, attached_tree).await
}

pub(crate) async fn coding_fork_runtime_binding(
    spec: ProductAgentSpec,
    stderr: &mut (dyn Write + Send),
) -> CliResult<SessionRuntimeBinding> {
    build_native_successor(
        spec,
        stderr,
        crate::hosted::topology_runtime::TopologyHubAttach::Inspect,
        &mut None,
    )
    .await
}

async fn build_native_successor(
    spec: ProductAgentSpec,
    stderr: &mut (dyn Write + Send),
    attach: crate::hosted::topology_runtime::TopologyHubAttach,
    attached_tree: &mut Option<String>,
) -> CliResult<SessionRuntimeBinding> {
    Box::pin(coding_session_runtime_binding_for(
        spec,
        stderr,
        false,
        SessionToolFence::Full,
        attach,
        attached_tree,
    ))
    .await
}

pub(in crate::hosted::agent) const fn native_provider_kind(
    provider: NativeProvider,
) -> &'static str {
    match provider {
        NativeProvider::Codex => "codex",
        NativeProvider::Xai => "xai",
        NativeProvider::Claude => "claude",
        _ => "native",
    }
}

pub(in crate::hosted::agent) async fn coding_session_runtime_binding_for(
    spec: ProductAgentSpec,
    stderr: &mut (dyn Write + Send),
    opening_durable_session: bool,
    fence: SessionToolFence,
    topology_attach: crate::hosted::topology_runtime::TopologyHubAttach,
    attached_tree: &mut Option<String>,
) -> CliResult<SessionRuntimeBinding> {
    let topology_spec = spec.clone();
    crate::hosted::capabilities::require(spec.account.as_str())?;
    if spec.account.vertical().capability().native_provider() != Some(spec.provider) {
        return Err(
            crate::hosted::capabilities::AccountAdmissionError::AccountTargetMismatch {
                account: spec.account.to_string(),
            }
            .into(),
        );
    }
    spec.composition
        .admit_role(spec.topology_caller_id.is_some())?;
    spec.tool_selection.admit_composition(spec.composition)?;
    let ProductAgentSpec {
        root_profile: _,
        product_home,
        prompt_host_facts: _,
        provider,
        account,
        resolved,
        effort,
        effort_explicit,
        workspace_root,
        cwd,
        plan_state_authority,
        composition,
        topology_tree_id: _,
        topology_caller_id: _,
        state_roots,
        scheduled_compaction,
        max_model_rounds,
        topology_enabled: _,
        continue_after_loss: _,
        tool_selection,
    } = spec;
    let binding_span = tracing::info_span!(
        "session_runtime_binding",
        provider = native_provider_kind(provider),
        account = %account,
        model = resolved.selected_model().as_str(),
        composition = composition.as_str(),
        session_id = plan_state_authority.as_str(),
    );
    Box::pin(tracing::Instrument::instrument(async move {
    let model = resolved.model();

    let resolved_tool_mode = resolved.native_tool_mode();
    let code_mode_candidate = composition_requests_native_ptc(composition)
        && is_exact_code_mode_attachment(provider, resolved.selected_model(), resolved_tool_mode);
    let product_javascript = composition_is_js_ptc(composition);
    let product_python = composition_is_py_ptc(composition);
    let product_sdk = composition == CompositionSelection::PySdk;
    if composition == CompositionSelection::NativePtc && !code_mode_candidate {
        return Err(CliFailure::new(crate::hosted::binding::native_ptc_refusal(
            provider,
        )));
    }
    if (product_javascript || product_python || product_sdk)
        && !direct_composition_capable(provider, resolved_tool_mode)
    {
        return Err(CliFailure::new(
            "Plak-owned custom composition requires exact Direct-capable catalog authority; no inference was dispatched",
        ));
    }
    if product_javascript || product_python || product_sdk {
        if resolved.configuration().selected().behavior().tool_mode != ToolPresentationMode::Direct
            || resolved.configuration().effective().behavior().tool_mode
                != ToolPresentationMode::Direct
        {
            return Err(CliFailure::new(
                "product composition provider projection is not Direct-capable",
            ));
        }
    } else if code_mode_candidate {
        resolved
            .require_native_tool_mode(NativeToolMode::CodeModeOnly)
            .map_err(|error| {
                CliFailure::new(format!(
                    "Codex Code Mode requires exact CodeModeOnly catalog authority: {error}"
                ))
            })?;
        if resolved.configuration().selected().behavior().tool_mode
            != ToolPresentationMode::LocalCompositionOnly
            || resolved.configuration().effective().behavior().tool_mode
                != ToolPresentationMode::LocalCompositionOnly
        {
            return Err(CliFailure::new(
                "Codex Code Mode provider configuration has the wrong exact tool mode",
            ));
        }
    } else if provider == NativeProvider::Codex {
        match resolved_tool_mode {
            Some(NativeToolMode::Direct | NativeToolMode::CodeModeOnly)
                if resolved.configuration().effective().behavior().tool_mode
                    == ToolPresentationMode::Direct => {}
            Some(NativeToolMode::CodeModeOnly) => {
                return Err(CliFailure::new(
                    "Codex catalog requires CodeModeOnly for a model without the exact V1 presentation",
                ));
            }
            Some(NativeToolMode::CodeMode) => {
                return Err(CliFailure::new(
                    "Codex hybrid CodeMode has no exact enrolled product presentation",
                ));
            }
            Some(NativeToolMode::Direct) => {
                return Err(CliFailure::new(
                    "Codex Direct catalog authority resolved to a non-Direct presentation",
                ));
            }
            None => {
                return Err(CliFailure::new(
                    "Codex model has no recognized authenticated tool-mode authority",
                ));
            }
        }
    }

    let tool_plan = super::tools::bind_node_tool_plan_async(
        &tool_selection,
        crate::hosted::tool_plan::ToolRoute::native(provider),
        account.as_str(),
        &workspace_root,
        &state_roots,
        crate::hosted::mcp_binding::McpBinding::for_attach(topology_attach),
    )
    .await?;
    let product_extensions = if product_sdk {
        ProductToolExtensions::empty().with_host_facts(topology_spec.prompt_host_facts)
    } else {
        topology_extensions_if_enabled(
            &SpawnParent::from_native(topology_spec.clone()),
            resolved.selected_model().as_str(),
            topology_attach,
            opening_durable_session,
            attached_tree,
        )
        .await?
    }
    .with_frozen_presentation(state_roots.frozen_presentation())
    .with_plan(&tool_plan)?
    .with_skills(&native_node_skills(
        &state_roots,
        &workspace_root,
        provider,
        product_sdk,
    )?.with_cell_menu(product_javascript || product_python))?;
    install_occupancy_fence(&cwd, state_roots.runner_services())?;
    product_extensions.connect_retrieval(resolved.retrieval_port())?;
    product_extensions.connect_image_gen(resolved.image_gen_port())?;
    let frozen_tools = super::coding_tool_registry_with_extensions(
        &plan_state_authority,
        composition,
        code_mode_candidate,
        &product_extensions,
    )?;
    let extra_nested = product_extensions.names().cloned().collect::<Vec<_>>();
    let direct = !product_javascript && !product_python && !product_sdk && !code_mode_candidate;
    let configured_extras = if direct {
        product_extensions.configured_names().cloned().collect()
    } else {
        Vec::new()
    };
    // One callable surface for this node, compiled once with the session's
    // own configuration: the presentation's core menu plus every extension.
    // It is the nested catalog the PTC descriptors list, the names the PTC
    // base instruction names, and the set the earned agreement paragraphs are
    // judged against.
    let runtime = super::tools::composition_runtime(composition, code_mode_candidate);
    let NodeSession {
        configured_model,
        configuration: session_configuration,
        presentation: presentation_kind,
        surface,
    } = node_session(
        state_roots.job_config(),
        resolved.configured_model(),
        &frozen_tools,
        &product_extensions,
        &configured_extras,
        fence,
        runtime,
    )?;
    // A fresh resolution past the admitted window is compiled for this node
    // exactly as the construction above compiled the current one.
    let model_reresolver = {
        let (job_config, registry, extensions) = (
            state_roots.job_config(),
            frozen_tools.clone(),
            product_extensions.clone(),
        );
        let extras = configured_extras;
        crate::hosted::agent::reresolve::NativeModelReresolver::for_resolution(
            provider,
            &resolved,
            Box::new(move |configured| {
                node_session(
                    job_config,
                    configured,
                    &registry,
                    &extensions,
                    &extras,
                    fence,
                    runtime,
                )
                .map(|session| session.configured_model)
            }),
        )
    };
    let effective_tools = &session_configuration.effective().behavior().tools;
    if effective_tools.iter().any(|configured| {
        frozen_tools
            .definitions()
            .iter()
            .all(|actual| configured.definition() != actual)
    }) {
        return Err(CliFailure::new(
            "resolved provider tool configuration does not match the product registry",
        ));
    }
    let probe = state_roots.workspace_probe();
    let probe = probe.as_ref();
    let physical_root = probe
        .canonicalize(&workspace_root)
        .map_err(probe_unavailable)?
        .ok_or_else(|| CliFailure::new("recorded workspace root could not be resolved"))?;
    if state_roots.runner_services().is_none() {
        ensure_workspace_excludes_product_state(&physical_root, state_roots.paths())?;
    }
    let physical_cwd = probe
        .canonicalize(&cwd)
        .map_err(probe_unavailable)?
        .ok_or_else(|| CliFailure::new("workspace current directory could not be resolved"))?;
    let relative_cwd = physical_cwd.strip_prefix(&physical_root).map_err(|_| {
        CliFailure::new("workspace current directory is outside the recorded workspace root")
    })?;
    let workspace = Arc::new(stamped_workspace_policy(&physical_root, relative_cwd, state_roots.runner_services())?);
    let request_output_bound = resolved
        .configuration()
        .effective()
        .behavior()
        .output_bound
        .bound();
    let generation_limits = GenerationLimits::new(request_output_bound, Vec::new())
        .map_err(|_| CliFailure::new("native run generation policy is invalid"))?;
    // Required-or-omit: harness plan PreferEffort omits reasoning
    // when the model does not admit it; when enabled, require it honestly.
    let reasoning = match effort {
        Some(effort) => ReasoningPolicy::Enabled {
            effort: Some(effort),
            requirement: CapabilityRequirement::Required,
        },
        None => ReasoningPolicy::Disabled,
    };
    let request_policy = AgentRequestPolicy::new(generation_limits, reasoning);
    let config = AgentConfig::default()
        .with_observation_budget_cap_bytes(observation_budget_cap_bytes(
            resolved
                .configuration()
                .effective()
                .descriptor()
                .context_contract()
                .map_or(0, |contract| contract.capacity().rule().input_ceiling()),
        ))
        .with_max_model_rounds(max_model_rounds)
        .with_model_cleanup_timeout(NATIVE_RUN_MODEL_CLEANUP_TIMEOUT)
        .with_model_operation_timeout(NATIVE_RUN_MODEL_OPERATION_TIMEOUT)
        // Full-tool multi-step coding emits more live events than smoke.
        .with_event_capacity(4_096)
        .with_event_byte_capacity(16 * 1024 * 1024)
        .with_scheduled_compaction_enabled(scheduled_compaction);

    let builder = AgentBuilder::new(
        configured_model,
        frozen_tools.clone(),
        Arc::clone(&workspace),
    )
    // The product compiled the projection below from its own pack list and
    // route catalog, so the product is what admits it at construction.
    .projection_admission(Arc::new(crate::hosted::coding_routes::ProductProjectionAdmission))
    .post_compaction_note(Arc::new(plan_restoration_note))
    .compaction_trigger_percent(Some(SpawnParent::Native(topology_spec.clone()).compaction_trigger_policy()))
    .host_process_options(crate::hosted::process_environment::options_on(&physical_root, probe)?)
    .job_config(state_roots.job_config())
    .job_host(
        state_roots.job_registry().for_agent(
            topology_spec
                .topology_caller_id
                .clone()
                .unwrap_or_else(|| "root".to_owned()),
            topology_spec
                .topology_tree_id
                .as_deref()
                .unwrap_or(topology_spec.plan_state_authority.as_str()),
        ),
    );
    let frozen = product_extensions.frozen_presentation();
    let legacy_tools = frozen.as_ref().and_then(|frozen| frozen.legacy_tool_plan());
    let mut builder = builder
        .tool_policy(session_tool_policy(fence))
        .request_slots(crate::hosted::request_slots::for_account(
            account.as_str(),
        ));
    if let Some((reresolver, admitted_until)) = model_reresolver {
        builder = builder.model_reresolver(reresolver, admitted_until);
    }
    if let Some(telemetry) = state_roots.telemetry_emitter() {
        builder = builder.telemetry(telemetry);
    }

    if product_sdk {
        let target = projection_target(resolved.configuration(), "Python SDK target")?;
        let descriptor = plakous::tools::PythonHarnessSdkV1::compile(
            state_roots.job_config(),
            frozen_tools.clone(),
            target,
        )
        .map_err(|error| {
            CliFailure::new(format!(
                "Python SDK descriptor is invalid: {error}; no inference was dispatched"
            ))
        })?;
        let host = state_roots.sidecars().python_host().map_err(|error| {
            CliFailure::new(format!(
                "Python SDK host is unavailable: {error}; no inference was dispatched"
            ))
        })?;
        let attachment =
            super::policy::product_sdk_attachment(&descriptor, &host, resolved.configuration())?;
        builder = crate::hosted::agent::build::policy::attach_local_composition(builder, Some(attachment))
            .map_err(|error| {
                CliFailure::new(format!("Python SDK attachment is invalid: {error}"))
            })?;
    } else if product_javascript {
        let target = projection_target(resolved.configuration(), "product JavaScript target")?;
        let descriptor = ProductJavaScriptCompositionV1::compile_for_kind(
            state_roots.job_config(),
            frozen_tools.clone(),
            target.clone(),
            presentation_kind,
            surface.exposed_names().iter().cloned(),
        )
        .map_err(|error| CliFailure::new(format!(
            "product JavaScript descriptor could not be compiled: {error}; no inference was dispatched"
        )))?;
        let descriptor = super::tools::reopened_cell(
            &product_extensions,
            &frozen_tools,
            descriptor,
            plakous::tools::ProductJavaScriptCompositionDescriptorV1::outer_projection,
            || {
                ProductJavaScriptCompositionV1::compile_sealed_for_kind(
                    state_roots.job_config(),
                    frozen_tools.clone(),
                    target,
                    presentation_kind,
                    surface.exposed_names().iter().cloned(),
                )
            },
        )?;
        let host_path = state_roots.sidecars().javascript_host().map_err(|error| {
            CliFailure::new(format!(
                "product JavaScript host is unavailable: {error}; no inference was dispatched"
            ))
            .with_attach_failure(AttachFailure::JavaScriptHostUnavailable)
            .with_remedy(
                plakous_host_protocol::notice_remedy::NoticeRemedy::RepairJavaScriptHost {},
            )
        })?;
        let attachment = product_javascript_candidate_attachment(
            &descriptor,
            &host_path,
            resolved.configuration(),
            presentation_kind,
        )
        .ok_or_else(|| {
            CliFailure::new(
                "product JavaScript artifact or evidence is unavailable; no inference was dispatched",
            )
        })?;
        builder = crate::hosted::agent::build::policy::attach_local_composition(builder, Some(attachment)).map_err(
            |error| {
                CliFailure::new(format!(
                    "product JavaScript artifact or evidence is unavailable: {error}; no inference was dispatched"
                ))
            },
        )?;
    } else if product_python {
        let target = projection_target(resolved.configuration(), "product Python target")?;
        let descriptor = PythonPtcV1::compile_for_kind(
            state_roots.job_config(),
            frozen_tools.clone(),
            target.clone(),
            PythonPtcPresentationV1::StructuredFunctions,
            presentation_kind,
            surface.exposed_names().iter().cloned(),
        )
        .map_err(|error| {
            CliFailure::new(format!(
                "product Python descriptor could not be compiled: {error}; no inference was dispatched"
            ))
        })?;
        let descriptor = super::tools::reopened_cell(
            &product_extensions,
            &frozen_tools,
            descriptor,
            plakous::tools::PythonPtcDescriptorV1::outer_projection,
            || {
                PythonPtcV1::compile_sealed_for_kind(
                    state_roots.job_config(),
                    frozen_tools.clone(),
                    target,
                    PythonPtcPresentationV1::StructuredFunctions,
                    presentation_kind,
                    surface.exposed_names().iter().cloned(),
                )
            },
        )?;
        let host_path = state_roots.sidecars().python_host().map_err(|error| {
            CliFailure::new(format!(
                "product Python host is unavailable: {error}; no inference was dispatched"
            ))
            .with_attach_failure(AttachFailure::PythonHostUnavailable)
            .with_remedy(plakous_host_protocol::notice_remedy::NoticeRemedy::RepairPythonHost {})
        })?;
        let attachment = product_python_attachment(
            &descriptor,
            &host_path,
            resolved.configuration(),
            presentation_kind,
        )?;
        builder = crate::hosted::agent::build::policy::attach_local_composition(builder, Some(attachment)).map_err(
            |error| {
                CliFailure::new(format!(
                    "product Python artifact or evidence is unavailable: {error}; no inference was dispatched"
                ))
            },
        )?;
    } else if code_mode_candidate {
        let target = projection_target(resolved.configuration(), "Code Mode resolved target")?;
        let catalog = surface
            .exposed_names()
            .iter()
            .filter(|name| name.as_str() != "inspect_image")
            .cloned()
            .collect::<Vec<_>>();
        let descriptor = CodexMinimalLocalCodeModeV1::compile_for_catalog(
            state_roots.job_config(),
            frozen_tools.clone(),
            target.clone(),
            &catalog,
        )
        .map_err(|error| {
            CliFailure::new(format!(
                "Code Mode descriptor could not be compiled: {error}"
            ))
        })?;
        let descriptor = super::tools::reopened_cell(
            &product_extensions,
            &frozen_tools,
            descriptor,
            plakous::tools::CodexMinimalLocalCodeModeDescriptorV1::outer_projection,
            || {
                CodexMinimalLocalCodeModeV1::compile_sealed_for_catalog(
                    state_roots.job_config(),
                    frozen_tools.clone(),
                    target,
                    &super::tools::sealed_code_mode_catalog(&catalog),
                )
            },
        )?;
        let host_path = state_roots.sidecars().javascript_host().map_err(|error| {
            CliFailure::new(format!("Codex Code Mode sidecar is unavailable: {error}"))
                .with_attach_failure(AttachFailure::JavaScriptHostUnavailable)
                .with_remedy(
                    plakous_host_protocol::notice_remedy::NoticeRemedy::RepairJavaScriptHost {},
                )
        })?;
        builder = attach_codex_minimal(builder, &descriptor, &host_path).map_err(|error| {
            CliFailure::new(format!(
                "Codex Code Mode (rquickjs sidecar) could not attach: {error}"
            ))
        })?;
    } else if !opening_durable_session && legacy_tools.is_none() {
        let projection = if let Some(frozen) =
            super::tools::fork_projection(&product_extensions, &frozen_tools, surface.projection())?
        {
            frozen
        } else if fence == SessionToolFence::Full {
            exact_process_presentation_candidate(
                state_roots.job_config(),
                provider,
                resolved.as_ref(),
                &session_configuration,
                frozen_tools.clone(),
                if direct { &extra_nested } else { &[] },
            )?
        } else {
            surface.projection().clone()
        };
        builder = builder.tool_projection(projection);
    }

    // The prompt names this backend's OS and the explicit plan binds it.
    let backend = node_backend_descriptor(state_roots.runner_services());
    // Exact reopen must not offer a freshly compiled product default as a
    // replacement for the reconstruction-complete plan in the checkpoint.
    // Plakous rehydrates that plan and still validates its model, tools,
    // workspace, provider configuration, and fresh runtime authority.
    // Rotate `.subagents.v1` only when topology extras actually compiled
    // (Direct extras or Code Mode nested names), not merely because the
    // product flag is on.
    let profile = if opening_durable_session {
        None
    } else {
        selected_harness_profile(
            provider,
            resolved.selected_model(),
            effort,
            opening_durable_session,
            code_mode_candidate,
            extra_nested.as_slice(),
            product_extensions.extends_beyond_skills(),
            composition,
            &surface,
            plakous::prompts::identity::PromptWorkspace::new(
                workspace.root(),
                workspace.cwd(),
                backend.operating_system(),
            ),
        )?
    };
    if let Some(profile) = profile {
        let profile = match legacy_tools {
            Some(tools) => profile.with_recorded_tool_exposure(tools),
            None => profile,
        };
        let (profile, context_sources) = enroll_product_instructions(
            &profile,
            product_home.as_deref(),
            workspace.root(),
            workspace.cwd(),
            product_extensions.skills_listing(),
            state_roots.runner_services(),
        )?;
        // Explicit harness plans own reasoning at agent construction and would
        // otherwise overwrite CLI `--effort` with the profile default (Codex
        // High / Grok Low). Pin operator effort into the plan before compile.
        let plan = compile_explicit_runtime_profile(
            &profile,
            model.as_ref(),
            &session_configuration,
            &frozen_tools,
            workspace.as_ref(),
            &backend,
            context_sources,
        )
        .map_err(|error| CliFailure::new(format!("harness plan could not be compiled: {error}")))?;
        // Effort / preferred-feature downgrades must not stay silent when
        // the operator chose `--effort`, and should at least warn otherwise.
        let effort_downgraded = profile.reasoning_strategy()
            == plakous::agent::ReasoningPreferenceStrategy::PreferEffort
            && !plan.reasoning().enabled();
        if effort_downgraded {
            for diagnostic in plan.diagnostics() {
                let _ = writeln!(stderr, "plan diagnostic: {}", diagnostic.as_str());
            }
            if effort_explicit {
                return Err(CliFailure::new(
                    "requested reasoning effort was downgraded by the harness plan; refusing to run",
                ).with_advice(plakous_host_protocol::refusal::RefusalAdvice::EffortDowngraded));
            }
        }
        builder = builder.harness_plan(plan);
    }

    if topology_spec.topology_caller_id.is_some() {
        builder = isolated_tool_scheduler(builder).map_err(|error| {
            CliFailure::new(format!(
                "spawn child tool scheduler is invalid ({:?}): {error}",
                error.kind()
            ))
        })?;
    }

    Ok(state_roots.bind_process_transport(SessionRuntimeBinding::new(
        builder
            .config(config)
            .request_policy(request_policy)
            .tool_result_images(product_extensions.tool_result_images())
            .image_normalizer(crate::hosted::visual_read::normalizer()),
    )))
    }, binding_span))
    .await
}

pub(in crate::hosted::agent) fn ensure_workspace_excludes_product_state(
    workspace: &Path,
    protected: impl IntoIterator<Item = PathBuf>,
) -> CliResult<()> {
    if protected
        .into_iter()
        .any(|path| path.starts_with(workspace) || workspace.starts_with(&path))
    {
        return Err(CliFailure::new(
            "workspace overlaps Plak credential or product state authority",
        ));
    }
    Ok(())
}

#[must_use]
pub fn coding_session_target_binding(resolved: &ResolvedProvider) -> SessionTargetBinding {
    let route = resolved.configuration().selected().route();
    SessionTargetBinding::new(
        route.protocol().clone(),
        route.route().clone(),
        route.requested_model().clone(),
        resolved.configuration().selected_identity(),
        resolved.configuration().effective_identity(),
        resolved.initial_authority().account_binding(),
    )
}

/// The skills one native node discovers, in its family's listing.
fn native_node_skills(
    state_roots: &crate::hosted::agent::ProductStateRoots,
    workspace_root: &Path,
    provider: NativeProvider,
    product_sdk: bool,
) -> CliResult<crate::hosted::skills::NodeSkills> {
    use plakous::prompts::skills::SkillsPresentation;
    let presentation = match provider {
        _ if product_sdk => SkillsPresentation::Neutral,
        NativeProvider::Codex => SkillsPresentation::Codex,
        NativeProvider::Claude => SkillsPresentation::Claude,
        NativeProvider::Xai => SkillsPresentation::Grok,
        _ => SkillsPresentation::Neutral,
    };
    node_skills(state_roots, workspace_root, presentation)
}

/// One node's skills: frozen on an exact reopen or compaction, inherited on a
/// rebind successor, live otherwise. A new construction queues its one notice
/// for the host to show.
fn node_skills(
    state_roots: &crate::hosted::agent::ProductStateRoots,
    workspace_root: &Path,
    presentation: plakous::prompts::skills::SkillsPresentation,
) -> CliResult<crate::hosted::skills::NodeSkills> {
    let skills = crate::hosted::skills::NodeSkills::discover(
        state_roots.skills(),
        state_roots.skills_mode(),
        workspace_root,
        presentation,
        state_roots.runner_services(),
    )?;
    if let Some(notice) = skills.notice() {
        state_roots.push_skill_notice(notice);
    }
    Ok(skills)
}

/// The skills listing family of one API target: the pack its route wears.
fn api_skills_presentation(
    target: &crate::hosted::binding::ApiTarget,
    composition: CompositionSelection,
) -> plakous::prompts::skills::SkillsPresentation {
    use crate::hosted::binding::{ApiTarget, PlatformProvider};
    use plakous::prompts::skills::SkillsPresentation;
    match target {
        _ if composition == CompositionSelection::PySdk => SkillsPresentation::Neutral,
        ApiTarget::OpenRouter { .. }
        | ApiTarget::Platform {
            provider: PlatformProvider::OpenAiCompat,
            ..
        } => SkillsPresentation::Pi,
        ApiTarget::Platform {
            provider: PlatformProvider::OpenAi,
            ..
        } => SkillsPresentation::Codex,
        ApiTarget::Platform {
            provider: PlatformProvider::Anthropic,
            ..
        } => SkillsPresentation::Claude,
        ApiTarget::Platform {
            provider: PlatformProvider::Xai,
            ..
        } => SkillsPresentation::Grok,
    }
}
