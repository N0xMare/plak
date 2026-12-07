//! Portable harness-profile resolution and prompt composition.

use super::account::{AccountRef, Vertical};
use super::binding::{CompositionSelection, ResolvedProtocol};
use crate::hosted::account::VerticalRoute as _;
use plakous::agent::{
    CachePreferenceStrategy, ContinuationPreferenceStrategy, HarnessProfileId,
    HarnessProfileProvenance, HarnessProfileSpec, HarnessProfileSpecBuilder,
    InstructionCompositionStrategy, ProfileSemanticVersion, ReasoningEffort,
    ReasoningPreferenceStrategy, ToolExposureStrategy,
};
use plakous::model::ModelId;
use plakous::prompts::{
    bases::PromptVariant, identity::PromptWorkspace, plan::target_instructions,
};
use plakous::subscriptions::NativeProvider;
use plakous::tools::{CodingPresentation, CompiledSurface};

/// Select and compose the profile for a subscription route.
/// A supplied nested catalog selects Codex Code Mode; `None` uses the
/// reviewed Direct family profile.
///
/// # Errors
/// Refuses a non-Codex nested catalog or invalid profile or effort.
pub(crate) fn subscription_profile(
    provider: NativeProvider,
    selected_model: &ModelId,
    effort: Option<ReasoningEffort>,
    nested: Option<&[&str]>,
    subagents: bool,
    composition: CompositionSelection,
    surface: &CompiledSurface,
    workspace: PromptWorkspace<'_>,
    variant: PromptVariant,
) -> Result<HarnessProfileSpec, String> {
    let profile = match (provider, nested) {
        (NativeProvider::Codex, Some(names)) => {
            plakous::profiles::codex::code_mode_for(variant, names)
                .map_err(|_| "Codex Code Mode harness profile is invalid")?
        }
        (_, Some(_)) => return Err("Code Mode harness profile is valid only for Codex".to_owned()),
        (NativeProvider::Xai, None) => plakous::profiles::grok::recommended_for(variant)
            .map_err(|_| "grok harness profile is invalid")?,
        (NativeProvider::Codex, None) => plakous::profiles::codex::recommended_for(variant)
            .map_err(|_| "Codex harness profile is invalid")?,
        (NativeProvider::Claude, None) => plakous::profiles::claude::recommended_for(variant)
            .map_err(|_| "claude harness profile is invalid")?,
        _ => return Err("native provider is unsupported".to_owned()),
    };
    let profile = match effort {
        Some(effort) => profile
            .with_preferred_reasoning_effort(effort)
            .map_err(|_| "harness profile effort override is invalid")?,
        None => profile,
    };
    product_identity_profile(
        &profile,
        provider,
        selected_model,
        subagents,
        composition,
        surface,
        workspace,
    )
}

fn composition_profile_id(
    base: &HarnessProfileId,
    suffix: &str,
) -> Result<HarnessProfileId, String> {
    HarnessProfileId::new(format!("{}{suffix}", base.as_str()))
        .map_err(|_| "product composition profile id is invalid".to_owned())
}

pub(crate) fn subagent_catalog_profile_id(
    base: &str,
    subagents: bool,
) -> Result<HarnessProfileId, String> {
    let id = if subagents {
        format!("{base}.subagents.v1")
    } else {
        base.to_owned()
    };
    HarnessProfileId::new(id).map_err(|_| "subagent catalog profile id is invalid".to_owned())
}

pub(crate) fn product_identity_profile(
    profile: &HarnessProfileSpec,
    provider: NativeProvider,
    selected_model: &ModelId,
    subagents: bool,
    composition: CompositionSelection,
    surface: &CompiledSurface,
    workspace: PromptWorkspace<'_>,
) -> Result<HarnessProfileSpec, String> {
    match provider {
        NativeProvider::Codex | NativeProvider::Xai | NativeProvider::Claude => {}
        _ => return Err("native provider is unsupported".to_owned()),
    }
    product_target_identity_profile(
        profile,
        selected_model.as_str(),
        subagents,
        composition,
        surface,
        workspace,
    )
}

/// The product's first-turn instruction profile for one target: the family
/// base (or the PTC composition's replacement of it) with the identity tail
/// and the paragraphs the compiled surface earned, assembled once by
/// `prompts::plan::target_instructions`. A PTC composition also suffixes the
/// profile id (`.js-ptc.v1` / `.py-ptc.v1`) so the checkpoint plan names the
/// composition it was compiled for.
fn product_target_identity_profile(
    profile: &HarnessProfileSpec,
    selected_model: &str,
    subagents: bool,
    composition: CompositionSelection,
    surface: &CompiledSurface,
    workspace: PromptWorkspace<'_>,
) -> Result<HarnessProfileSpec, String> {
    let profile_id = subagent_catalog_profile_id(profile.id().as_str(), subagents)?;
    let profile_id = match composition {
        CompositionSelection::JsPtc => composition_profile_id(&profile_id, ".js-ptc.v1")?,
        CompositionSelection::PyPtc => composition_profile_id(&profile_id, ".py-ptc.v1")?,
        CompositionSelection::PySdk => composition_profile_id(&profile_id, ".py-sdk.v1")?,
        CompositionSelection::Direct
        | CompositionSelection::FollowCatalog
        | CompositionSelection::NativePtc => profile_id,
    };
    // The environment block states the effort the profile asked for, the way
    // Codex states it in its turn context. The label is the prompt module's
    // word, not this crate's.
    let selected_effort = profile
        .preferred_reasoning_effort()
        .map(plakous::prompts::identity::product_effort_label);
    let base_instructions = target_instructions(
        profile.base_instructions(),
        crate::hosted::prompt_inputs::prompt_composition(composition),
        surface,
        workspace,
        selected_model,
        selected_effort.as_deref(),
    );
    let mut builder = HarnessProfileSpecBuilder::new()
        .id(profile_id)
        .semantic_version(profile.semantic_version())
        .provenance(profile.provenance())
        .base_instructions(base_instructions)
        .instruction_strategy(profile.instruction_strategy())
        .instruction_sources(profile.instruction_sources().to_vec())
        .tool_exposure_strategy(profile.tool_exposure_strategy())
        .tool_overrides(profile.tool_overrides().to_vec())
        .reasoning_strategy(profile.reasoning_strategy())
        .preferred_reasoning_effort(profile.preferred_reasoning_effort())
        .continuation_strategy(profile.continuation_strategy())
        .cache_strategy(profile.cache_strategy());
    if let Some(display_name) = profile.display_name() {
        builder = builder.display_name(display_name);
    }
    builder
        .build()
        .map_err(|error| format!("product identity profile is invalid: {error}"))
}

/// Session-open API harness profile: the Direct base or the PTC harness
/// base, the identity tail, and the paragraphs the surface earned.
///
/// Base selection has one site — `target_instructions` — so API picks
/// no base of its own; it names the composition in the profile id and hands
/// the Direct base down as the family base.
///
/// # Errors
/// Refuses an incompatible route, nested catalog or invalid harness profile.
pub(crate) fn api_product_profile(
    account: &AccountRef,
    composition: CompositionSelection,
    effort: Option<ReasoningEffort>,
    wire: ResolvedProtocol,
    literal_model: &str,
    subagents: bool,
    workspace: PromptWorkspace<'_>,
    surface: &CompiledSurface,
    variant: PromptVariant,
    code_mode_nested: &[&str],
) -> Result<HarnessProfileSpec, String> {
    let vertical = account.vertical();
    let account = vertical.as_str();
    let wire_name = match wire {
        ResolvedProtocol::Chat => "chat",
        ResolvedProtocol::Responses => "responses",
        ResolvedProtocol::Messages => "messages",
    };
    let composition_name = match composition {
        CompositionSelection::Direct | CompositionSelection::FollowCatalog => "direct",
        CompositionSelection::JsPtc => "js-ptc",
        CompositionSelection::PyPtc => "py-ptc",
        CompositionSelection::PySdk => "py-sdk",
        CompositionSelection::NativePtc => "native-ptc",
    };
    let id = subagent_catalog_profile_id(
        &format!("plak.{account}.{wire_name}.{composition_name}.v1"),
        subagents,
    )?;
    let selected_effort = effort.map(plakous::prompts::identity::product_effort_label);
    let instructions = target_instructions(
        &api_base_instructions(vertical, composition, surface, variant, code_mode_nested)?,
        crate::hosted::prompt_inputs::prompt_composition(composition),
        surface,
        workspace,
        literal_model,
        selected_effort.as_deref(),
    );
    HarnessProfileSpecBuilder::new()
        .id(id)
        .semantic_version(ProfileSemanticVersion::new(0, 1, 0))
        .provenance(HarnessProfileProvenance::Operator)
        .base_instructions(instructions)
        .instruction_strategy(InstructionCompositionStrategy::BaseOnly)
        .tool_exposure_strategy(ToolExposureStrategy::None)
        .reasoning_strategy(if effort.is_some() {
            ReasoningPreferenceStrategy::PreferEffort
        } else {
            ReasoningPreferenceStrategy::Disabled
        })
        .preferred_reasoning_effort(effort)
        .continuation_strategy(ContinuationPreferenceStrategy::CanonicalReplayOnly)
        .cache_strategy(CachePreferenceStrategy::Disabled)
        .build()
        .map_err(|error| format!("API product profile is invalid: {error}"))
}

/// The family base an API session starts from: the base of the OAuth pack the
/// route wears (Codex, its Code Mode variant, Grok or Claude), or the pi base
/// over the surface's pi tools.
pub(super) fn api_base_instructions(
    vertical: Vertical,
    composition: CompositionSelection,
    surface: &CompiledSurface,
    variant: PromptVariant,
    code_mode_nested: &[&str],
) -> Result<String, String> {
    if !vertical.is_api() {
        return Err("API profile requires an API account".to_owned());
    }
    let pack = match (vertical.capability().presentation, composition) {
        (CodingPresentation::Codex, CompositionSelection::NativePtc) => {
            plakous::profiles::codex::code_mode_for(variant, code_mode_nested)
        }
        (_, CompositionSelection::NativePtc) => {
            return Err("API native-ptc composition is unavailable".to_owned());
        }
        (CodingPresentation::Codex, _) => plakous::profiles::codex::recommended_for(variant),
        (CodingPresentation::Grok, _) => plakous::profiles::grok::recommended_for(variant),
        (CodingPresentation::Claude, _) => plakous::profiles::claude::recommended_for(variant),
        _ => {
            return Ok(plakous::prompts::bases::pi_base_instructions(
                surface.exposed_names(),
            ));
        }
    };
    let pack = pack.map_err(|_| "API pack harness profile is invalid".to_owned())?;
    Ok(pack.base_instructions().to_owned())
}
