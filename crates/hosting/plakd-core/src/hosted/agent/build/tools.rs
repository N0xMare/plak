//! Tool registries, plans and presentation choices.

use crate::hosted::{CliFailure, CliResult};

use super::policy::SessionToolFence;
use crate::hosted::agent::ProductStateRoots;
use crate::hosted::binding::CompositionSelection;
use crate::hosted::tools::{ProductToolExtensions, product_surface_with_fence};
use plakous::model::{
    CompiledProviderConfiguration, ConfiguredLanguageModel, ConfiguredTool,
    EffectiveProviderConfiguration, ModelId, ProcessingTierDisposition,
    SelectedProviderConfiguration, ToolExecutionDisposition,
};
use plakous::subscriptions::{
    NativeProvider, NativeToolMode, ResolvedProvider, native_provider_route_selection,
};
use plakous::tools::{
    CodexNativeLocalCodeModeV1, CodingPresentation, CompiledSurface, CompositionRuntime,
    FrozenToolRegistry, InMemoryPlanState, PROCESS_TOOL_PROJECTION_REVISION, PlanStateIdentity,
    ProcessSessionTools, ProductJavaScriptCompositionV1, ProviderModelProjectionIdentityV2,
    PythonHarnessSdkV1, PythonPtcV1, ToolProjectionMap, ToolRegistryBuilder,
    process_presentation_candidate_with_extensions_v2,
};
use std::path::Path;
use std::sync::Arc;

pub(crate) fn coding_tool_registry(
    plan_state_authority: &str,
    composition: CompositionSelection,
    attach_native: bool,
) -> CliResult<FrozenToolRegistry> {
    coding_tool_registry_with_extensions(
        plan_state_authority,
        composition,
        attach_native,
        &ProductToolExtensions::empty(),
    )
}

pub(crate) fn coding_tool_registry_with_extensions(
    plan_state_authority: &str,
    composition: CompositionSelection,
    attach_native: bool,
    extensions: &ProductToolExtensions,
) -> CliResult<FrozenToolRegistry> {
    let identity = PlanStateIdentity::new(format!("plak.session.{plan_state_authority}"), 1)
        .map_err(|_| CliFailure::new("plan-state authority identity is invalid"))?;
    coding_tool_registry_for_plan(identity, composition, attach_native, extensions)
}

pub(crate) fn coding_tool_registry_for_plan(
    identity: PlanStateIdentity,
    composition: CompositionSelection,
    attach_native: bool,
    extensions: &ProductToolExtensions,
) -> CliResult<FrozenToolRegistry> {
    let process = Arc::new(
        ProcessSessionTools::posix_sh()
            .map_err(|_| CliFailure::new("process-session tools could not be initialized"))?
            .with_config(extensions.process_config()),
    );
    // Every executor is a pack's own registration: the four coding packs and
    // the product extension pack. Composition markers below are enrollment for
    // a driver, not a model-visible tool, and are not a pack.
    let mut builder = ToolRegistryBuilder::default();
    let files = match extensions.skill_runner() {
        Some(runner) => plakous::tools::FilesToolPack::with_runner_skill_roots(
            extensions.skill_roots().to_vec(),
            runner.clone(),
        ),
        None => plakous::tools::FilesToolPack::with_skill_roots(extensions.skill_roots().to_vec()),
    };
    plakous::tools::register_packs(
        &plakous::tools::standard_coding_packs_with_files(
            files,
            Arc::new(InMemoryPlanState::with_identity(identity)),
            Arc::clone(&process),
        ),
        &mut builder,
    )
    .map_err(|_| CliFailure::new("coding tools could not be initialized"))?;
    extensions.register_into(&mut builder)?;
    match composition {
        CompositionSelection::NativePtc if attach_native => {
            CodexNativeLocalCodeModeV1::register_markers_into(&mut builder)
                .map_err(|_| CliFailure::new("Code Mode markers could not be initialized"))?;
        }
        CompositionSelection::FollowCatalog if attach_native => {
            CodexNativeLocalCodeModeV1::register_markers_into(&mut builder)
                .map_err(|_| CliFailure::new("Code Mode markers could not be initialized"))?;
        }
        CompositionSelection::JsPtc => {
            ProductJavaScriptCompositionV1::register_markers_into(&mut builder).map_err(|_| {
                CliFailure::new("product JavaScript markers could not be initialized")
            })?;
        }
        CompositionSelection::PyPtc => {
            PythonPtcV1::register_markers_into(&mut builder)
                .map_err(|_| CliFailure::new("product Python markers could not be initialized"))?;
        }
        CompositionSelection::PySdk => {
            PythonHarnessSdkV1::register_into(&mut builder, process).map_err(|error| {
                CliFailure::new(format!("Python SDK registration is invalid: {error}"))
            })?;
        }
        CompositionSelection::Direct
        | CompositionSelection::FollowCatalog
        | CompositionSelection::NativePtc => {}
    }
    let live = builder.freeze();
    match extensions.frozen_presentation() {
        Some(frozen) => frozen.restore_registry(&live).map_err(|error| {
            CliFailure::new(format!("frozen tool executor binding refused: {error}"))
        }),
        None => Ok(live),
    }
}

/// The projection identity of one resolved target; `subject` names the
/// caller in the two failure messages.
pub(crate) fn projection_target(
    configuration: &CompiledProviderConfiguration,
    subject: &str,
) -> CliResult<ProviderModelProjectionIdentityV2> {
    let effective = configuration.effective();
    let descriptor = effective.descriptor();
    let family = descriptor
        .model_family()
        .ok_or_else(|| CliFailure::new(format!("{subject} has no exact model family")))?;
    ProviderModelProjectionIdentityV2::new(
        descriptor.integration_class(),
        descriptor.protocol().as_str(),
        descriptor.route().as_str(),
        descriptor.profile().as_str(),
        family.as_str(),
        descriptor.requested_model().as_str(),
        effective.effective_model().as_str(),
        configuration.effective_identity(),
        PROCESS_TOOL_PROJECTION_REVISION,
    )
    .map_err(|_| CliFailure::new(format!("{subject} identity is invalid")))
}

/// The cell an exact reopen recorded. A Codex session sealed before the 0.173
/// alignment recorded the previous process aliases; when the current cell does
/// not reproduce the recorded outer projection, the sealed recompilation is used
/// only if it does. Anything else keeps the current cell, which admission then
/// refuses as before.
pub(super) fn reopened_cell<D>(
    extensions: &ProductToolExtensions,
    registry: &FrozenToolRegistry,
    current: D,
    outer: impl Fn(&D) -> &ToolProjectionMap,
    sealed: impl FnOnce() -> Result<D, plakous::tools::ToolRuntimeError>,
) -> CliResult<D> {
    let Some(frozen) = extensions.frozen_presentation() else {
        return Ok(current);
    };
    let Some(recorded) = frozen
        .restore_projection(registry.clone())
        .map_err(|error| CliFailure::new(format!("frozen tool projection refused: {error}")))?
    else {
        return Ok(current);
    };
    if outer(&current).digest() == recorded.digest() {
        return Ok(current);
    }
    Ok(match sealed() {
        Ok(sealed) if outer(&sealed).digest() == recorded.digest() => sealed,
        _ => current,
    })
}

/// The Code Mode catalog a session sealed before the 0.173 alignment nested:
/// `view_image` was not yet a cell member.
pub(super) fn sealed_code_mode_catalog(
    catalog: &[plakous::model::ToolName],
) -> Vec<plakous::model::ToolName> {
    catalog
        .iter()
        .filter(|name| name.as_str() != "view_image")
        .cloned()
        .collect()
}

pub(super) fn fork_projection(
    extensions: &ProductToolExtensions,
    registry: &FrozenToolRegistry,
    current: &ToolProjectionMap,
) -> CliResult<Option<ToolProjectionMap>> {
    let Some(frozen) = extensions.frozen_presentation() else {
        return Ok(None);
    };
    let Some(recorded) = frozen
        .restore_projection(registry.clone())
        .map_err(|error| CliFailure::new(format!("frozen tool projection refused: {error}")))?
    else {
        return Ok(None);
    };
    // Fresh Claude roots can omit Skill without changing their canonical
    // authority. If a fork finds its first skill, enroll that already
    // configured tool so the new listing can actually call it.
    let skill =
        |name: &plakous::model::ToolName| name.as_str() == crate::hosted::skills::SKILL_TOOL_NAME;
    let adds_skill = !recorded
        .entries()
        .iter()
        .any(|entry| skill(entry.exposed_name()))
        && current
            .entries()
            .iter()
            .any(|entry| skill(entry.exposed_name()))
        && current
            .entries()
            .iter()
            .filter(|entry| !skill(entry.exposed_name()))
            .eq(recorded.entries());
    Ok(Some(if adds_skill {
        current.clone()
    } else {
        recorded
    }))
}

/// The model and provider configuration a node's session is constructed with,
/// and its callable surface compiled for exactly that configuration.
pub(in crate::hosted::agent) struct NodeSession {
    pub(in crate::hosted::agent) configured_model: ConfiguredLanguageModel,
    pub(in crate::hosted::agent) configuration: CompiledProviderConfiguration,
    pub(in crate::hosted::agent) presentation: CodingPresentation,
    pub(in crate::hosted::agent) surface: CompiledSurface,
}

/// Compiles a node's session configuration and its callable surface together.
///
/// Direct topology extras (`direct_extras`, empty when the presentation does
/// not carry them as Direct tools) are part of the session configuration's
/// effective identity, so a tier-filtered projection compiled for the
/// unextended configuration names a target the projection admission refuses.
/// Returning both from one place keeps that pairing out of the caller's hands.
pub(in crate::hosted::agent) fn node_session(
    job_config: plakous::tools::JobConfig,
    resolved: ConfiguredLanguageModel,
    registry: &FrozenToolRegistry,
    extensions: &ProductToolExtensions,
    direct_extras: &[plakous::model::ToolName],
    fence: SessionToolFence,
    runtime: Option<CompositionRuntime>,
) -> CliResult<NodeSession> {
    let configuration = compiled_configuration_with_direct_extensions(
        resolved.configuration(),
        registry,
        direct_extras,
    )?;
    let configuration = match extensions.frozen_presentation() {
        Some(frozen) => frozen
            .restore_configuration(&configuration)
            .map_err(CliFailure::from)?,
        None => configuration,
    };
    let configured_model = if configuration == *resolved.configuration() {
        resolved
    } else {
        ConfiguredLanguageModel::from_registered(
            resolved.registered().clone(),
            configuration.clone(),
            resolved.initial_authority().clone(),
        )
        .map_err(|_| CliFailure::new("extended Direct model configuration is invalid"))?
    };
    let presentation = CodingPresentation::admit(
        &configuration,
        crate::hosted::coding_routes::product_presentation_routes()?,
    )
    .map_err(|_| CliFailure::new("native provider is unsupported"))?;
    let surface = product_surface_with_fence(
        job_config,
        presentation,
        registry.clone(),
        projection_target(&configuration, "product tool surface target")?,
        extensions,
        fence,
        runtime,
    )?;
    Ok(NodeSession {
        configured_model,
        configuration,
        presentation,
        surface,
    })
}

pub(in crate::hosted::agent) fn is_codex_code_mode_candidate(
    provider: NativeProvider,
    model: &ModelId,
) -> bool {
    provider == NativeProvider::Codex
        && provider.enrolled_tool_mode(model.as_str()) == Some(NativeToolMode::CodeModeOnly)
}

/// Frozen processing tier for this child's template: a child runs on its own
/// card's tier, never its parent's. A node whose card is not in its own
/// epoch is Standard.
pub(in crate::hosted::agent) fn spawn_roster_processing_tier(
    tree_id: &str,
    agent_id: &str,
) -> ProcessingTierDisposition {
    crate::hosted::topology_runtime::lookup(tree_id)
        .and_then(|runtime| {
            runtime
                .read(|tree| {
                    let template = tree.node(agent_id).ok()?.template.clone()?;
                    Some(
                        tree.epoch_of(agent_id)?
                            .binding(&template)?
                            .processing_tier
                            .clone(),
                    )
                })
                .ok()
                .flatten()
        })
        .unwrap_or(ProcessingTierDisposition::Standard)
}

/// A spawned template carries its own composition: a template
/// that omits `composition` resolves to plakous-default for that template's
/// own account/model, never to the parent's presentation. `None` here means
/// the child has no template binding at all, not "the template said nothing".
pub(in crate::hosted::agent) fn spawn_roster_composition(
    tree_id: &str,
    agent_id: &str,
) -> Option<CompositionSelection> {
    crate::hosted::topology_runtime::lookup(tree_id).and_then(|runtime| {
        runtime
            .read(|tree| {
                let node = tree.node(agent_id).ok()?;
                let template = node.template.clone()?;
                let binding = tree.epoch_of(agent_id)?.binding(&template)?;
                Some(binding.composition.map_or(
                    CompositionSelection::FollowCatalog,
                    CompositionSelection::from,
                ))
            })
            .ok()
            .flatten()
    })
}

/// The composition `agent_id`'s spawning parent ran when it spawned it,
/// frozen on the node; `None` for a node spawned before it was recorded,
/// which reads its parent's live composition.
pub(in crate::hosted::agent) fn frozen_parent_composition(
    tree_id: &str,
    agent_id: &str,
) -> Option<CompositionSelection> {
    crate::hosted::topology_runtime::lookup(tree_id).and_then(|runtime| {
        runtime
            .read(|tree| {
                tree.node(agent_id)
                    .ok()?
                    .parent_composition
                    .map(CompositionSelection::from)
            })
            .ok()
            .flatten()
    })
}

/// Roster pin is bind authority. A child's composition comes from
/// its own template or, unpinned, from the hub. Plak js-ptc/py-ptc
/// is inherited by every unpinned child, Codex included: on a `CodeModeOnly` row
/// it replaces the explicit Direct presentation, as on spark.
/// Plakous-default and native-ptc are provider-bound: native-ptc is the
/// vertical's own PTC system and only Codex enrolls one (Code Mode), so both
/// are inherited only by a Codex child, and a native-ptc root can still spawn
/// a Claude or Grok class — it resolves its own presentation through
/// plakous-default instead of refusing.
///
/// # Errors
/// Refuses a child composition not admitted by the frozen parent/roster inputs or
/// unavailable evaluator capabilities.
pub fn spawn_child_composition(
    parent_composition: CompositionSelection,
    target_provider: NativeProvider,
    roster_composition: Option<CompositionSelection>,
) -> Result<CompositionSelection, String> {
    let child_composition = match roster_composition {
        Some(pinned) => pinned,
        None => match (parent_composition, target_provider) {
            (
                CompositionSelection::FollowCatalog | CompositionSelection::NativePtc,
                NativeProvider::Codex,
            ) => parent_composition,
            (CompositionSelection::FollowCatalog, _) => CompositionSelection::Direct,
            (CompositionSelection::NativePtc, _) => CompositionSelection::FollowCatalog,
            _ => parent_composition,
        },
    };
    if child_composition == CompositionSelection::PySdk {
        return Err("spawn child: py-sdk is root-only and has no child result channel".into());
    }
    if child_composition == CompositionSelection::NativePtc
        && target_provider != NativeProvider::Codex
    {
        return Err(format!(
            "spawn child: {}; or drop `composition = \"native-ptc\"` from its [agent] template \
             so it resolves its own presentation",
            crate::hosted::binding::native_ptc_refusal(target_provider)
        ));
    }
    Ok(child_composition)
}

pub(in crate::hosted::agent) fn is_exact_code_mode_attachment(
    provider: NativeProvider,
    model: &ModelId,
    native_tool_mode: Option<NativeToolMode>,
) -> bool {
    native_tool_mode == Some(NativeToolMode::CodeModeOnly)
        && is_codex_code_mode_candidate(provider, model)
}

/// Whether this row can carry the Direct coding pack, and therefore a Plak
/// js/py-ptc overlay on it. Codex `Direct` rows are Direct by catalog;
/// `CodeModeOnly` rows are Direct-capable through the explicit second
/// presentation. Hybrid `CodeMode` stays unenrolled.
#[must_use]
pub fn direct_composition_capable(
    provider: NativeProvider,
    native_tool_mode: Option<NativeToolMode>,
) -> bool {
    match provider {
        NativeProvider::Codex => matches!(
            native_tool_mode,
            Some(NativeToolMode::Direct | NativeToolMode::CodeModeOnly)
        ),
        NativeProvider::Xai | NativeProvider::Claude => native_tool_mode.is_none(),
        _ => false,
    }
}

pub(in crate::hosted::agent) fn exact_process_presentation_candidate(
    job_config: plakous::tools::JobConfig,
    provider: NativeProvider,
    resolved: &ResolvedProvider,
    configuration: &CompiledProviderConfiguration,
    registry: FrozenToolRegistry,
    extra_nested: &[plakous::model::ToolName],
) -> CliResult<ToolProjectionMap> {
    let route = configuration.selected().route();
    let requested = route.requested_model();
    let exact_route = native_provider_route_selection(provider, requested.clone())
        .map_err(|_| CliFailure::new("native process presentation candidate route is invalid"))?;
    if &exact_route != route || resolved.selected_model() != requested {
        return Err(CliFailure::new(
            "native process presentation candidate does not match the exact selected route",
        ));
    }
    let candidate_enrolled = provider.enrolls(requested.as_str());
    if !candidate_enrolled {
        return Err(CliFailure::new(
            "model has no exact built-in process-presentation candidate",
        ));
    }
    process_presentation_candidate_with_extensions_v2(
        job_config,
        registry,
        configuration,
        crate::hosted::coding_routes::product_presentation_routes()?,
        extra_nested,
    )
    .map_err(|error| {
        CliFailure::new(format!(
            "native process presentation candidate could not be compiled: {error}"
        ))
    })
}

/// Rebuilds selected/effective tools so Direct extras are prefix-seal covered.
///
/// Children inherit `parent.resolved` and apply grant-compiled extras at bind.
/// Topology names are never stored on the resolved provider.
pub(in crate::hosted::agent) fn compiled_configuration_with_direct_extensions(
    source: &CompiledProviderConfiguration,
    registry: &FrozenToolRegistry,
    extra_nested: &[plakous::model::ToolName],
) -> CliResult<CompiledProviderConfiguration> {
    if extra_nested.is_empty() {
        return Ok(source.clone());
    }
    let mut behavior = source.selected().behavior().clone();
    for name in extra_nested {
        if behavior
            .tools
            .iter()
            .any(|tool| tool.definition().name() == name)
        {
            return Err(CliFailure::new(
                "product Direct catalog contains a duplicate tool",
            ));
        }
        let (Some(definition), Some(registered)) =
            (registry.definition(name), registry.identity(name))
        else {
            return Err(CliFailure::new(
                "product Direct extension is not registered",
            ));
        };
        behavior.tools.push(direct_extension_tool(
            definition.clone(),
            registered.owner(),
        )?);
    }
    behavior
        .tools
        .sort_by(|left, right| left.definition().name().cmp(right.definition().name()));
    let selected =
        SelectedProviderConfiguration::new(source.selected().route().clone(), behavior.clone())
            .map_err(|_| CliFailure::new("extended Direct provider behavior is invalid"))?;
    let effective = EffectiveProviderConfiguration::compile(
        &selected,
        source.effective().descriptor().clone(),
        source.effective().model_implementation().clone(),
        source.effective().authority().clone(),
        behavior,
        source.effective().family_policy().clone(),
    )
    .map_err(|_| CliFailure::new("extended Direct provider configuration could not be compiled"))?;
    CompiledProviderConfiguration::new(selected, effective)
        .map_err(|_| CliFailure::new("extended Direct provider configuration is invalid"))
}

#[cfg(test)]
mod tests;

pub(super) async fn bind_node_tool_plan_async(
    tools: &crate::hosted::tool_plan::NodeToolSelection,
    route: Option<crate::hosted::tool_plan::ToolRoute>,
    route_label: &str,
    workspace_root: &Path,
    state_roots: &ProductStateRoots,
    mcp_binding: crate::hosted::mcp_binding::McpBinding,
) -> CliResult<crate::hosted::tool_plan::ToolPlan> {
    if mcp_binding == crate::hosted::mcp_binding::McpBinding::Lease
        && tools.selection.mcp_servers().next().is_some()
    {
        let tools = tools.clone();
        let route_label = route_label.to_owned();
        let workspace_root = workspace_root.to_owned();
        let state_roots = state_roots.clone();
        // MCP startup waits synchronously for the process pool's receipt.
        return tokio::task::spawn_blocking(move || {
            bind_node_tool_plan(
                &tools,
                route,
                &route_label,
                &workspace_root,
                &state_roots,
                mcp_binding,
            )
        })
        .await
        .map_err(|_| CliFailure::new("mcp tool binding did not finish"))?;
    }
    bind_node_tool_plan(
        tools,
        route,
        route_label,
        workspace_root,
        state_roots,
        mcp_binding,
    )
}

/// The tool plan of one node, bound before anything attaches or compiles;
/// a refusal fails the session's creation, or the spawn, with its one line.
/// MCP servers are started or leased in the node's workspace root.
pub(in crate::hosted::agent) fn bind_node_tool_plan(
    tools: &crate::hosted::tool_plan::NodeToolSelection,
    route: Option<crate::hosted::tool_plan::ToolRoute>,
    route_label: &str,
    workspace_root: &Path,
    state_roots: &ProductStateRoots,
    mcp_binding: crate::hosted::mcp_binding::McpBinding,
) -> CliResult<crate::hosted::tool_plan::ToolPlan> {
    let selection = &tools.selection;
    if selection.is_empty() {
        return Ok(crate::hosted::tool_plan::ToolPlan::default());
    }
    let route = route.ok_or_else(|| CliFailure::new("native provider is unsupported"))?;
    // Optional tools first: hosted-retrieval wrappers bind on the route's
    // deferred retrieval slot, and a refusal there starts no MCP server.
    // MCP entries then bind on the process pool.
    let plan = bind_optional_tool_plan(tools, route, route_label)?;
    let mcp = match mcp_binding {
        crate::hosted::mcp_binding::McpBinding::Lease => {
            crate::hosted::mcp_binding::bind_mcp_tools(
                selection,
                &tools.tool_sections,
                workspace_root,
                state_roots.named_secrets(),
                tools.mcp_tools.as_deref(),
                crate::hosted::mcp_binding::McpNodeServices {
                    runner: state_roots.runner_services().cloned(),
                    product_home: Some(state_roots.paths()[0].clone()),
                },
            )
        }
        crate::hosted::mcp_binding::McpBinding::Recorded => {
            crate::hosted::mcp_binding::recorded_mcp_tools(
                selection,
                &tools.tool_sections,
                &state_roots.named_secrets(),
                tools.mcp_tools.as_deref(),
                crate::hosted::mcp_binding::McpNodeServices {
                    runner: state_roots.runner_services().cloned(),
                    product_home: Some(state_roots.paths()[0].clone()),
                },
            )
        }
    }?;
    Ok(plan.with_mcp(selection, mcp))
}

pub(super) fn bind_optional_tool_plan(
    tools: &crate::hosted::tool_plan::NodeToolSelection,
    route: crate::hosted::tool_plan::ToolRoute,
    route_label: &str,
) -> CliResult<crate::hosted::tool_plan::ToolPlan> {
    if tools.selection.is_empty() {
        return Ok(crate::hosted::tool_plan::ToolPlan::default());
    }
    crate::hosted::tool_plan::bind_tool_plan(&tools.selection, route, route_label)
        .map_err(|refusal| CliFailure::new(refusal.to_string()))?
        .with_fetch_url_limits(
            crate::hosted::frozen_tables::fetch_url_limits(&tools.tool_sections)
                .map_err(CliFailure::new)?,
        )
        .with_retrieval_options(
            &tools.selection,
            route,
            route_label,
            crate::hosted::frozen_tables::retrieval_options(&tools.tool_sections)
                .map_err(CliFailure::new)?,
        )
        .map_err(|refusal| CliFailure::new(refusal.to_string()))
}

pub(super) fn composition_runtime(
    composition: CompositionSelection,
    native_code_mode: bool,
) -> Option<CompositionRuntime> {
    match composition {
        CompositionSelection::PySdk => Some(CompositionRuntime::PythonHarnessSdk),
        CompositionSelection::JsPtc => Some(CompositionRuntime::ProductJavaScript),
        CompositionSelection::PyPtc => Some(CompositionRuntime::PythonPtc),
        _ if native_code_mode => Some(CompositionRuntime::CodexNative),
        _ => None,
    }
}

/// One Direct extension as the provider configuration states it. A tool an
/// MCP server executes names that server, so every protocol decodes its calls
/// with that owner before the driver lands them.
pub(crate) fn direct_extension_tool(
    definition: plakous::model::ToolDefinition,
    owner: &plakous::tools::ToolOwnerClass,
) -> CliResult<ConfiguredTool> {
    let tool = ConfiguredTool::new(
        definition,
        ToolExecutionDisposition::Local,
        plakous::model::ToolCallerDisposition::DirectOnly,
    );
    match owner {
        plakous::tools::ToolOwnerClass::PlakLocal => Ok(tool),
        plakous::tools::ToolOwnerClass::Mcp(server) => tool
            .with_mcp_owner(server.canonical().clone())
            .map_err(|_| CliFailure::new("product Direct extension owner is invalid")),
    }
}
