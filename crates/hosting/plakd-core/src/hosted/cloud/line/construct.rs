//! Line construction inputs from Home's hosted settings: the template's
//! effort and tool policy, the settings prompt and the turn bounds.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use plakd_wire_types::HostedSettings;
use plakous::agent::{
    AgentConfig, ContextSourceCatalog, ContextSourceResolver, ContextSourceSelector,
    HarnessProfileSpec, HarnessProfileSpecBuilder, InstructionCompositionStrategy,
    RegisteredContextSource, ResolvedContextSourceFact, ResolvedHarnessPlan, ToolExposureStrategy,
};
use plakous::model::{
    ConfiguredLanguageModel, ReasoningEffort, ReplayDisposition, ToolConcurrency, ToolDefinition,
    ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
};
use plakous::prompts::identity::{ProductAgreementPack, PromptWorkspace};
use plakous::prompts::skills::{SkillsPresentation, presented_source};
use plakous::subscriptions::SubscriptionRequestLimits;
use plakous::tools::{
    CodingRole, CompiledSurface, DeferredCatalog, ExecutionBackendDescriptor, FilesToolPack,
    FrozenToolRegistry, JobConfig, PassthroughPack, ProviderModelProjectionIdentityV2,
    RegisteredToolId, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId, ToolOwnerClass,
    ToolPack, ToolProjectionMap, ToolRegistration, ToolRegistryBuilder, ToolRuntimeError,
    ToolRuntimeErrorKind, WorkspacePolicy, compile_over, standard_coding_menus,
};
use serde_json::Value;

use super::LineBinding;
use super::runner::Placement;
use crate::hosted::account::AccountRef;
use crate::hosted::binding::ResolvedProtocol;
use crate::hosted::line_settings::{
    Followed, HostedSettingsError, LineSettings, MAX_MODEL_ROUNDS_CEILING, resolve_line,
};
use plakd_wire_types::CompositionSelection;

/// A construction failure.
pub type ConstructError = Box<dyn std::error::Error>;

/// Start bound for one model call, as native `plakd` ran its sessions.
const MODEL_OPERATION_TIMEOUT: Duration = Duration::from_secs(300);
/// Joined cleanup bound after cancelling one model operation.
const MODEL_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Live events one coding turn retains before a subscriber lags: a
/// multi-step coding turn emits more than the runtime default.
const EVENT_CAPACITY: usize = 4_096;
/// Live-event bytes one coding turn retains.
const EVENT_BYTE_CAPACITY: usize = 16 * 1024 * 1024;
/// Replay headroom in a root turn's inference allowance.
const TURN_RETRY_RESERVE: u32 = 64;
/// Largest byte-derived input liability one admitted round can carry: a full
/// 2M-token envelope serialized at up to four bytes per token.
const ROUND_INPUT_LIABILITY_CEILING: u64 = 8_000_000;
/// Auth refreshes the gate admits at construction, and within each turn.
const AUTH_REFRESH_ALLOWANCE: u32 = 8;
/// Catalog reads the gate admits at construction, and within each turn.
const CATALOG_ALLOWANCE: u32 = 16;

/// The agent bounds native `plakd` ran every coding session under: the
/// home's round cap and automatic compaction (which also evicts resident
/// images that no longer fit), the native model timeouts and the coding
/// turn's live-event capacity. A subscription route also caps each turn's
/// observation budget from its admitted input ceiling, as native
/// subscription sessions did; API routes pass `None`.
#[must_use]
pub fn agent_config(
    settings: &HostedSettings,
    subscription_input_ceiling: Option<u64>,
) -> AgentConfig {
    let config = AgentConfig::default()
        .with_max_model_rounds(usize::from(settings.max_model_rounds))
        .with_model_cleanup_timeout(MODEL_CLEANUP_TIMEOUT)
        .with_model_operation_timeout(MODEL_OPERATION_TIMEOUT)
        .with_event_capacity(EVENT_CAPACITY)
        .with_event_byte_capacity(EVENT_BYTE_CAPACITY)
        .with_scheduled_compaction_enabled(settings.compaction_enabled);
    match subscription_input_ceiling {
        // The window cap is in text-byte units; the agent still charges one
        // token per byte against its actual headroom.
        Some(ceiling) => config.with_observation_budget_cap_bytes(Some(
            usize::try_from(ceiling.saturating_mul(32) / 100)
                .unwrap_or(usize::MAX)
                .clamp(32 * 1024, 256 * 1024),
        )),
        None => config,
    }
}

/// The subscription request allowances of one line construction's gate, as
/// native `plakd` sized each session's. Each root turn and session workflow
/// claims its own inference scope: the round cap at the runtime ceiling, the
/// tool-free wrap-up round and the replay reserve, each round at most one
/// full envelope of input. A turn's auth and catalog reads are charged to
/// its scope; the construction's own reads draw on the gate.
///
/// # Errors
/// Fails only if the gate rejects these constants.
pub fn subscription_request_limits() -> Result<SubscriptionRequestLimits, ConstructError> {
    let inference = u32::try_from(MAX_MODEL_ROUNDS_CEILING)?
        .saturating_add(1)
        .saturating_add(TURN_RETRY_RESERVE);
    Ok(SubscriptionRequestLimits::new(
        AUTH_REFRESH_ALLOWANCE,
        CATALOG_ALLOWANCE,
        inference,
        u64::from(inference) * ROUND_INPUT_LIABILITY_CEILING,
        None,
        TURN_RETRY_RESERVE,
    )?)
}

/// The `OpenRouter` wire facts a line configures beside its wire: its
/// retention contract and its reasoning replay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenRouterWire {
    /// Retention contract profile.
    pub profile: &'static str,
    /// Retention contract revision.
    pub revision: &'static str,
    /// Reasoning replay across turns.
    pub replay: ReplayDisposition,
}

/// The `OpenRouter` wire facts for `protocol`, as native `plakd` configured
/// them under OpenRouter's gateway-default retention: Messages replays no
/// reasoning, Chat replays it only with an effort.
#[must_use]
pub fn openrouter_wire(protocol: ResolvedProtocol, reasoning: bool) -> OpenRouterWire {
    match protocol {
        ResolvedProtocol::Chat => OpenRouterWire {
            profile: "openrouter.chat.dynamic-v1",
            revision: "openrouter-chat-gateway-retention-v1",
            replay: if reasoning {
                ReplayDisposition::DropUnreplayableReasoning
            } else {
                ReplayDisposition::Disabled
            },
        },
        ResolvedProtocol::Responses => OpenRouterWire {
            profile: "openrouter.responses.dynamic-custom-v1",
            revision: "openrouter-responses-integration-v1",
            replay: ReplayDisposition::DropUnreplayableReasoning,
        },
        ResolvedProtocol::Messages => OpenRouterWire {
            profile: "openrouter.messages.dynamic-custom-v1",
            revision: "openrouter-messages-integration-v1",
            replay: ReplayDisposition::Disabled,
        },
    }
}

/// Admits a template effort on an `OpenRouter` model as native `plakd` did:
/// one of the efforts the model's discovery enumerates, or `low`, `medium`
/// or `high` on a model that takes only a reasoning token budget, which the
/// gateway maps onto that budget. No effort is always admitted.
///
/// # Errors
/// Names the effort and what the model attests.
pub fn openrouter_effort(
    effort: Option<ReasoningEffort>,
    enumerated: Option<&[String]>,
    budget: bool,
) -> Result<(), String> {
    let Some(effort) = effort else {
        return Ok(());
    };
    let spelling = match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max => "max",
        ReasoningEffort::Ultra => "ultra",
        _ => {
            return Err(
                "OpenRouter reasoning effort is outside the admitted selector set".to_owned(),
            );
        }
    };
    let budget_mapped = ["low", "medium", "high"].map(str::to_owned);
    let Some(enumerated) = enumerated.or_else(|| budget.then_some(&budget_mapped[..])) else {
        return Err("the OpenRouter model attests no reasoning effort enumeration".to_owned());
    };
    if enumerated.iter().any(|attested| attested == spelling) {
        return Ok(());
    }
    Err(format!(
        "the OpenRouter model does not enumerate reasoning effort \"{spelling}\" \
         (attested: [{}])",
        enumerated.join(", ")
    ))
}

/// Resolves the line's template from the exact settings revision its tree
/// was created under, with `plakous-default` following `followed`. The node's
/// bound model must be the template's.
///
/// # Errors
/// Refuses a missing template, a model that is not the template's, and every
/// refusal of [`resolve_line`].
pub fn resolve(
    settings: &HostedSettings,
    binding: &LineBinding,
    account: AccountRef,
    followed: Followed,
) -> Result<LineSettings, HostedSettingsError> {
    let name = binding.template.as_deref().ok_or_else(|| {
        HostedSettingsError::InvalidInput("a hosted line requires a settings template".into())
    })?;
    let template = settings
        .templates
        .get(name)
        .ok_or_else(|| HostedSettingsError::UnknownTemplate(name.to_owned()))?;
    if template.model != binding.model {
        return Err(HostedSettingsError::InvalidInput(
            "the line's model is not its template's".into(),
        ));
    }
    resolve_line(
        settings,
        template,
        account,
        binding.runner.as_deref().unwrap_or_default(),
        binding.composition,
        binding.spawned_child,
        followed,
    )
}

/// What a line placed on a runner presents beyond its registry: the coding
/// vocabulary its route wears and the prompt sources frozen with it.
#[derive(Clone, Copy, Debug)]
pub struct Coding<'a> {
    /// Whether the line's coding tools include `edit` and `write`: a
    /// fenced tier compiles without them.
    pub role: CodingRole,
    /// The workspace's `AGENTS.md` files and skills listing, in order.
    pub sources: &'a [RegisteredContextSource],
    /// The process budgets the agent binds.
    pub job_config: JobConfig,
}

/// A PTC line's cells: the registry of the tools they nest, and how the
/// line binds them once that registry's surface compiles.
#[derive(Clone, Copy)]
pub struct Cells<'a> {
    /// The tools the cells call, apart from the line's own registry.
    pub registry: &'a FrozenToolRegistry,
    /// Binds the cells over their compiled surface, whose exposed names are
    /// the catalog a cell calls, and returns the pack that presents the
    /// line's cell tools with that catalog.
    pub bind: &'a BindCells<'a>,
}

/// Binds a PTC line's cells over their compiled surface; see [`Cells`].
pub type BindCells<'a> =
    dyn Fn(&CompiledSurface) -> Result<Arc<dyn ToolPack>, ToolRuntimeError> + 'a;

/// A compiled plan and, for a line with coding tools, the projection that
/// shows them under the route's names.
pub struct LinePlan {
    /// The agent's harness plan.
    pub plan: ResolvedHarnessPlan,
    /// The exact V2 projection the agent presents, when the line has coding
    /// tools or cells; without them every tool is presented under its
    /// canonical name.
    pub projection: Option<ToolProjectionMap>,
}

/// Compiles the settings prompt against the line's exact tool registry. A
/// line on a runner presents its coding tools in its route's vocabulary and
/// every other registered tool under its canonical name; a line without one
/// presents every tool under its canonical name. The prompt names the
/// runner workspace the line's tools run in, and the runner's OS when the
/// deployment records it, and enrolls the workspace's instructions and
/// skills after the base. `host_wakes` is whether the tree host starts a
/// turn on this line's tracked work: an idle root's child results and
/// questions, never a spawned child's. A non-empty `deferred` catalog adds
/// its inventory line; a Direct line's registry holds its `tool_search` and
/// `tool_call`, and a Code Mode line's cells nest `tools.search` and
/// `tools.call`.
///
/// # Errors
/// Refuses a route without an exact model family, or a profile that does
/// not compile.
#[allow(
    clippy::too_many_arguments,
    reason = "each input is one distinct fact of the line's construction"
)]
pub fn harness_plan(
    line: &LineSettings,
    subagents: bool,
    configured: &ConfiguredLanguageModel,
    registry: &FrozenToolRegistry,
    workspace: &WorkspacePolicy,
    backend: &ExecutionBackendDescriptor,
    placement: Option<&Placement>,
    os: Option<&str>,
    host_wakes: bool,
    coding: Option<Coding<'_>>,
    cells: Option<Cells<'_>>,
    deferred: &DeferredCatalog,
) -> Result<LinePlan, ConstructError> {
    let configuration = configured.configuration();
    let target = plakous::construction::provider_model_projection_identity(configuration)?;
    // A PTC line's prompt names its cells' catalog; the model sees only
    // the cell tools, presented by the pack the bound cells return.
    let surface = prompt_surface(
        cells.map_or(registry, |cells| cells.registry),
        target.clone(),
        host_wakes,
        coding,
        deferred,
        cells.is_some(),
    )?;
    let presented = cells
        .map(|cells| {
            let pack = (cells.bind)(&surface)?;
            compile_over(&[pack], registry.clone(), target).map(CompiledSurface::into_projection)
        })
        .transpose()?;
    let (root, cwd) = placement.map_or((Path::new("/"), Path::new("/")), |placement| {
        (Path::new(&placement.root), Path::new(&placement.cwd))
    });
    let product = line.prompt_profile(
        subagents,
        &surface,
        PromptWorkspace::new(root, cwd, os.unwrap_or("unknown")),
    )?;
    let (profile, sources) = runtime_profile(
        &product,
        line.composition,
        coding.map_or(&[][..], |coding| coding.sources),
    )?;
    let plan = plakous::agent::compile_explicit_runtime_profile(
        &profile,
        configured.model().as_ref(),
        configuration,
        registry,
        workspace,
        backend,
        sources,
    )?;
    Ok(LinePlan {
        plan,
        projection: presented.or_else(|| coding.map(|_| surface.into_projection())),
    })
}

/// The standard coding packs a line registers on its runner: the files
/// pack and process sessions over `/bin/sh`.
///
/// # Errors
/// Refuses only if the fixed shell profile cannot be built.
pub fn coding_packs(files: FilesToolPack) -> Result<Vec<Arc<dyn ToolPack>>, ToolRuntimeError> {
    let process = Arc::new(plakous::tools::ProcessSessionTools::posix_sh()?);
    Ok(plakous::tools::standard_coding_packs_with_files(
        files, process,
    ))
}

/// Registers the coding packs' tools on a line and returns what it
/// registered.
///
/// # Errors
/// Refuses what [`coding_packs`] or the registry refuses.
pub fn register_coding(
    files: FilesToolPack,
    builder: &mut ToolRegistryBuilder,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    let mut registered = Vec::new();
    for pack in coding_packs(files)? {
        for registration in pack.registrations()? {
            builder.register(registration.clone())?;
            registered.push(registration);
        }
    }
    Ok(registered)
}

/// History and topology calls share the line's serial, nested-eligible
/// registration contract. The family and name also key the durable binding.
pub(super) fn actor_registration(
    family: &'static str,
    name: &str,
    description: String,
    schema: Value,
    effect: ToolEffect,
    executor: Arc<dyn ToolExecutor>,
) -> Result<ToolRegistration, ToolRuntimeError> {
    let invalid = |field: &str| {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::InvalidDefinition,
            format!("{family} {field} is invalid"),
        )
    };
    let definition = ToolDefinition::new(
        ToolName::new(name).map_err(|_| invalid("tool name"))?,
        format!("plak.{family}.v1"),
        description,
        ToolInputContract::structured(schema).map_err(|_| invalid("tool schema"))?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        effect,
    )
    .map_err(|_| invalid("tool definition"))?;
    let prefix = format!("plak.hosted-{family}");
    Ok(ToolRegistration::new(
        RegisteredToolId::new(format!("{prefix}.{name}.v1")).map_err(|_| invalid("tool id"))?,
        ToolExecutorId::new(format!("{prefix}.{name}.executor.v1"))
            .map_err(|_| invalid("executor id"))?,
        ToolExecutorBindingIdentity::new(1, &[format!("{prefix}.v1").as_bytes(), name.as_bytes()])
            .map_err(|_| invalid("binding identity"))?,
        definition,
        executor,
    )
    .nested_eligible())
}

/// The line's callable surface: the coding tools in the route's vocabulary
/// when the line has them, every other registered tool under its canonical
/// name, the working agreements those tools earn, and the deferred
/// catalog's inventory.
fn prompt_surface(
    registry: &FrozenToolRegistry,
    target: ProviderModelProjectionIdentityV2,
    host_wakes: bool,
    coding: Option<Coding<'_>>,
    deferred: &DeferredCatalog,
    code_mode: bool,
) -> Result<CompiledSurface, ConstructError> {
    // Never pass through a canonical coding operation, even one omitted
    // from the menu (read-only edit/write and process_session_write).
    let names = registry
        .definitions()
        .iter()
        .map(ToolDefinition::name)
        .filter(|name| {
            coding.is_none()
                || !(matches!(name.as_str(), "read" | "edit" | "write")
                    || super::policy::PROCESS_SESSION_TOOLS.contains(&name.as_str()))
        })
        .cloned();
    let mut packs = coding.map_or_else(Vec::new, |coding| {
        standard_coding_menus(coding.job_config, coding.role)
    });
    packs.push(Arc::new(PassthroughPack::new(names)));
    packs.push(Arc::new(agreements(registry, deferred, host_wakes)));
    packs.push(deferred.prompt_pack(code_mode));
    Ok(compile_over(&packs, registry.clone(), target)?)
}

/// Expose the registry canonically and enroll the workspace instructions
/// followed by the skills listing in the line's reader vocabulary.
fn runtime_profile(
    profile: &HarnessProfileSpec,
    composition: CompositionSelection,
    sources: &[RegisteredContextSource],
) -> Result<(HarnessProfileSpec, Vec<ResolvedContextSourceFact>), ConstructError> {
    let skills = match composition {
        CompositionSelection::CodeModeJs => SkillsPresentation::CodeModeJs,
        CompositionSelection::CodeModePy => SkillsPresentation::CodeModePy,
        CompositionSelection::Direct | CompositionSelection::FollowCatalog => {
            SkillsPresentation::Direct
        }
    };
    let mut catalog = ContextSourceCatalog::new();
    let mut selectors = Vec::with_capacity(sources.len());
    for source in sources {
        let source = presented_source(source, skills)?;
        selectors.push(ContextSourceSelector::new(source.source_id())?);
        catalog.insert(source)?;
    }
    let resolved = ContextSourceResolver::new(catalog).resolve(&selectors)?;
    let (strategy, selectors) = if sources.is_empty() {
        (
            profile.instruction_strategy(),
            profile.instruction_sources().to_vec(),
        )
    } else {
        (InstructionCompositionStrategy::BaseThenSources, selectors)
    };
    let mut builder = HarnessProfileSpecBuilder::new()
        .id(profile.id().clone())
        .semantic_version(profile.semantic_version())
        .provenance(profile.provenance())
        .base_instructions(profile.base_instructions())
        .instruction_strategy(strategy)
        .instruction_sources(selectors)
        .tool_exposure_strategy(ToolExposureStrategy::CanonicalAll)
        .tool_overrides(profile.tool_overrides().to_vec())
        .reasoning_strategy(profile.reasoning_strategy())
        .preferred_reasoning_effort(profile.preferred_reasoning_effort())
        .continuation_strategy(profile.continuation_strategy())
        .cache_strategy(profile.cache_strategy());
    if let Some(name) = profile.display_name() {
        builder = builder.display_name(name);
    }
    Ok((builder.build()?, resolved))
}

/// The working-agreement paragraphs the line's tools earn: topology, wait
/// and assignment for the granted tree tools, and the untrusted-data
/// paragraph when an MCP server or an external agent platform answers one
/// of its tools (whether presented directly or deferred behind `tool_call`
/// / `tools.call`). The tree host
/// wakes an idle root on a child's result or question, so a root gets the
/// wording for a host that wakes it; a child gets the wording for one that
/// does not.
fn agreements(
    registry: &FrozenToolRegistry,
    deferred: &DeferredCatalog,
    host_wakes: bool,
) -> ProductAgreementPack {
    let untrusted = |name: &ToolName, owner: &ToolOwnerClass| {
        matches!(owner, ToolOwnerClass::Mcp(_)) || name.as_str().starts_with("external_agent_")
    };
    let pack = ProductAgreementPack::with_host_wake(host_wakes);
    for definition in registry.definitions() {
        let name = definition.name();
        if registry
            .identity(name)
            .is_some_and(|id| untrusted(name, id.owner()))
        {
            return pack.with_untrusted_tool_data(name.clone());
        }
    }
    if deferred.tools().iter().any(|tool| {
        let registration = tool.registration();
        untrusted(registration.name(), registration.owner())
    }) {
        pack.with_untrusted_tool_data_always()
    } else {
        pack
    }
}

#[cfg(test)]
mod tests;
