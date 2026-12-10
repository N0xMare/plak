//! Line construction inputs from Home's hosted settings: the template's
//! effort and tool policy, the settings prompt and the turn bounds.

use std::path::Path;
use std::time::Duration;

use plakd_wire_types::HostedSettings;
use plakous::agent::{
    AgentConfig, HarnessProfileSpec, HarnessProfileSpecBuilder, ResolvedHarnessPlan,
    ToolExposureStrategy,
};
use plakous::model::{ConfiguredLanguageModel, ReasoningEffort, ReplayDisposition};
use plakous::prompts::identity::{ProductAgreementPack, PromptWorkspace};
use plakous::subscriptions::SubscriptionRequestLimits;
use plakous::tools::{
    CodingPresentation, CompiledSurface, ExecutionBackendDescriptor, FrozenToolRegistry,
    PROCESS_TOOL_PROJECTION_REVISION, PassthroughPack, ProviderModelProjectionIdentityV2,
    ToolOwnerClass, ToolPack, WorkspacePolicy,
};

use super::LineBinding;
use super::runner::Placement;
use crate::hosted::account::AccountRef;
use crate::hosted::binding::{CompositionSelection, ResolvedProtocol};
use crate::hosted::line_settings::{
    HostedSettingsError, LineSettings, MAX_MODEL_ROUNDS_CEILING, resolve_line,
};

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
    let (profile, revision) = match protocol {
        ResolvedProtocol::Chat => (
            "openrouter.chat.dynamic-v1",
            "openrouter-chat-gateway-retention-v1",
        ),
        ResolvedProtocol::Responses => (
            "openrouter.responses.dynamic-custom-v1",
            "openrouter-responses-integration-v1",
        ),
        ResolvedProtocol::Messages => (
            "openrouter.messages.dynamic-custom-v1",
            "openrouter-messages-integration-v1",
        ),
    };
    let replay = match protocol {
        ResolvedProtocol::Chat if !reasoning => ReplayDisposition::Disabled,
        ResolvedProtocol::Chat | ResolvedProtocol::Responses => {
            ReplayDisposition::DropUnreplayableReasoning
        }
        ResolvedProtocol::Messages => ReplayDisposition::Disabled,
    };
    OpenRouterWire {
        profile,
        revision,
        replay,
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
/// was created under. The node's bound model must be the template's.
///
/// # Errors
/// Refuses a missing template, a model that is not the template's, and every
/// refusal of [`resolve_line`].
pub fn resolve<'a>(
    settings: &'a HostedSettings,
    binding: &LineBinding,
    account: AccountRef,
) -> Result<LineSettings<'a>, HostedSettingsError> {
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
        None,
        binding.spawned_child,
        CompositionSelection::Direct,
        &[],
    )
}

/// Compiles the settings prompt against the line's exact tool registry. The
/// line has no coding packs, so every registered tool is presented under its
/// canonical name. The prompt names the runner workspace the line's tools
/// run in, and the runner's OS when the deployment records it; a line
/// without a runner names none. `host_wakes` is whether the tree host starts
/// a turn on this line's tracked work: an idle root's child results and
/// questions, never a spawned child's.
///
/// # Errors
/// Refuses a route without an exact model family, or a profile that does
/// not compile.
pub fn harness_plan(
    line: &LineSettings<'_>,
    subagents: bool,
    configured: &ConfiguredLanguageModel,
    registry: &FrozenToolRegistry,
    workspace: &WorkspacePolicy,
    backend: &ExecutionBackendDescriptor,
    placement: Option<&Placement>,
    os: Option<&str>,
    host_wakes: bool,
) -> Result<ResolvedHarnessPlan, ConstructError> {
    let configuration = configured.configuration();
    let effective = configuration.effective();
    let descriptor = effective.descriptor();
    let family = descriptor
        .model_family()
        .ok_or("the line's route has no exact model family")?;
    let target = ProviderModelProjectionIdentityV2::new(
        descriptor.integration_class(),
        descriptor.protocol().as_str(),
        descriptor.route().as_str(),
        descriptor.profile().as_str(),
        family.as_str(),
        descriptor.requested_model().as_str(),
        effective.effective_model().as_str(),
        configuration.effective_identity(),
        PROCESS_TOOL_PROJECTION_REVISION,
    )?;
    let surface = prompt_surface(registry, target, host_wakes)?;
    let (root, cwd) = placement.map_or((Path::new("/"), Path::new("/")), |placement| {
        (Path::new(&placement.root), Path::new(&placement.cwd))
    });
    let product = line.prompt_profile(
        subagents,
        &surface,
        PromptWorkspace::new(root, cwd, os.unwrap_or("unknown")),
    )?;
    let profile = with_canonical_exposure(&product)?;
    let plan = plakous::agent::compile_explicit_runtime_profile(
        &profile,
        configured.model().as_ref(),
        configuration,
        registry,
        workspace,
        backend,
        Vec::new(),
    )?;
    Ok(plan)
}

/// The line's callable surface: every registered tool under its canonical
/// name, and the working agreements those tools earn.
fn prompt_surface(
    registry: &FrozenToolRegistry,
    target: ProviderModelProjectionIdentityV2,
    host_wakes: bool,
) -> Result<CompiledSurface, ConstructError> {
    let names = registry
        .definitions()
        .iter()
        .map(|definition| definition.name().clone());
    let packs: [std::sync::Arc<dyn ToolPack>; 2] = [
        std::sync::Arc::new(PassthroughPack::new(names)),
        std::sync::Arc::new(agreements(registry, host_wakes)),
    ];
    Ok(plakous::tools::compile_over(
        &packs,
        CodingPresentation::Pi,
        registry.clone(),
        target,
    )?)
}

/// The working-agreement paragraphs the line's tools earn: topology, wait
/// and assignment for the granted tree tools, and the untrusted-data
/// paragraph when an MCP server executes one of its tools. The tree host
/// wakes an idle root on a child's result or question, so a root gets the
/// wording for a host that wakes it; a child gets the wording for one that
/// does not.
fn agreements(registry: &FrozenToolRegistry, host_wakes: bool) -> ProductAgreementPack {
    let mcp = registry.definitions().iter().find_map(|definition| {
        registry
            .identity(definition.name())
            .filter(|identity| matches!(identity.owner(), ToolOwnerClass::Mcp(_)))
            .map(|_| definition.name().clone())
    });
    let pack = ProductAgreementPack::with_host_wake(host_wakes);
    match mcp {
        Some(name) => pack.with_untrusted_tool_data(name),
        None => pack,
    }
}

/// The same profile with only its tool exposure strategy set to
/// `CanonicalAll`.
fn with_canonical_exposure(
    profile: &HarnessProfileSpec,
) -> Result<HarnessProfileSpec, plakous::agent::ProfileError> {
    let builder = HarnessProfileSpecBuilder::new()
        .id(profile.id().clone())
        .semantic_version(profile.semantic_version())
        .provenance(profile.provenance())
        .base_instructions(profile.base_instructions())
        .instruction_strategy(profile.instruction_strategy())
        .instruction_sources(profile.instruction_sources().to_vec())
        .tool_exposure_strategy(ToolExposureStrategy::CanonicalAll)
        .tool_overrides(profile.tool_overrides().to_vec())
        .reasoning_strategy(profile.reasoning_strategy())
        .preferred_reasoning_effort(profile.preferred_reasoning_effort())
        .continuation_strategy(profile.continuation_strategy())
        .cache_strategy(profile.cache_strategy());
    match profile.display_name() {
        Some(name) => builder.display_name(name),
        None => builder,
    }
    .build()
}

#[cfg(test)]
mod tests;
