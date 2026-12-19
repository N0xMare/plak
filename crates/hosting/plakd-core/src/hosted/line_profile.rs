//! Portable harness-profile resolution and prompt composition.
//!
//! Every route carries the one Plak base, assembled by
//! `prompts::plan::target_instructions` from the compiled surface and the
//! composition. Routes differ only mechanically: a subscription route keeps
//! its provider's default effort, native continuation and, on Claude, the
//! stable-prefix cache; an API route replays canonical history, and on
//! Anthropic keeps the stable-prefix cache too.

use super::account::{AccountRef, Vertical};
use super::binding::ResolvedProtocol;
use crate::hosted::account::VerticalRoute as _;
use plakd_wire_types::CompositionSelection;
use plakous::agent::{
    CachePreferenceStrategy, ContinuationPreferenceStrategy, HarnessProfileId,
    HarnessProfileProvenance, HarnessProfileSpec, HarnessProfileSpecBuilder,
    InstructionCompositionStrategy, ProfileSemanticVersion, ReasoningEffort,
    ReasoningPreferenceStrategy, ToolExposureStrategy,
};
use plakous::prompts::{identity::PromptWorkspace, plan::target_instructions};
use plakous::subscriptions::NativeProvider;
use plakous::tools::CompiledSurface;

/// The line's first-turn profile: the Plak base, the lines the composition
/// and `surface` earn, and the identity tail.
///
/// # Errors
/// Refuses an unsupported native provider or a profile that does not
/// validate.
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is one independent line fact"
)]
pub(crate) fn line_profile(
    account: &AccountRef,
    composition: CompositionSelection,
    effort: Option<ReasoningEffort>,
    wire: ResolvedProtocol,
    literal_model: &str,
    subagents: bool,
    workspace: PromptWorkspace<'_>,
    surface: &CompiledSurface,
) -> Result<HarnessProfileSpec, String> {
    let vertical = account.vertical();
    let composition_name = match composition {
        CompositionSelection::Direct | CompositionSelection::FollowCatalog => "direct",
        CompositionSelection::CodeModeJs => "code-mode-js",
        CompositionSelection::CodeModePy => "code-mode-py",
    };
    let (base_id, defaults) = if let Some(provider) = vertical.capability().native_provider() {
        let (default_effort, cache) = match provider {
            NativeProvider::Codex => (ReasoningEffort::High, CachePreferenceStrategy::Disabled),
            NativeProvider::Xai => (ReasoningEffort::Low, CachePreferenceStrategy::Disabled),
            NativeProvider::Claude => (
                ReasoningEffort::Low,
                CachePreferenceStrategy::PreferStablePrefix,
            ),
            _ => return Err("native provider is unsupported".to_owned()),
        };
        (
            format!("plakous.plak.{}.{composition_name}.v1", provider.as_str()),
            Some((default_effort, cache)),
        )
    } else {
        let wire_name = match wire {
            ResolvedProtocol::Chat => "chat",
            ResolvedProtocol::Responses => "responses",
            ResolvedProtocol::Messages => "messages",
        };
        (
            format!(
                "plak.{}.{wire_name}.{composition_name}.v1",
                vertical.as_str()
            ),
            None,
        )
    };
    let id = if subagents {
        format!("{base_id}.subagents.v1")
    } else {
        base_id
    };
    let effort = effort.or(defaults.map(|(effort, _)| effort));
    let selected_effort = effort.map(plakous::prompts::identity::product_effort_label);
    let instructions = target_instructions(
        crate::hosted::prompt_inputs::prompt_composition(composition),
        surface,
        workspace,
        literal_model,
        selected_effort.as_deref(),
    );
    let (provenance, continuation, cache) = match defaults {
        Some((_, cache)) => (
            HarnessProfileProvenance::Recommended,
            ContinuationPreferenceStrategy::PreferNative,
            cache,
        ),
        None => (
            HarnessProfileProvenance::Operator,
            ContinuationPreferenceStrategy::CanonicalReplayOnly,
            if vertical == Vertical::Anthropic {
                CachePreferenceStrategy::PreferStablePrefix
            } else {
                CachePreferenceStrategy::Disabled
            },
        ),
    };
    HarnessProfileSpecBuilder::new()
        .id(HarnessProfileId::new(id).map_err(|_| "line profile id is invalid".to_owned())?)
        .semantic_version(ProfileSemanticVersion::new(0, 7, 0))
        .provenance(provenance)
        .base_instructions(instructions)
        .instruction_strategy(InstructionCompositionStrategy::BaseOnly)
        .tool_exposure_strategy(ToolExposureStrategy::None)
        .reasoning_strategy(if effort.is_some() {
            ReasoningPreferenceStrategy::PreferEffort
        } else {
            ReasoningPreferenceStrategy::Disabled
        })
        .preferred_reasoning_effort(effort)
        .continuation_strategy(continuation)
        .cache_strategy(cache)
        .build()
        .map_err(|error| format!("line profile is invalid: {error}"))
}
