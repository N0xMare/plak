//! The recommended harness profile.
//!
//! A profile is data: an id, a base instruction, and the strategies that say
//! how a turn is composed. Every route carries the one Plak base; the only
//! per-route inputs are mechanical: the preferred reasoning effort and
//! whether the provider caches a stable prefix.

pub use plakous_agent::recommended_neutral_coding_profile as neutral_coding;

/// The Plak coding profile.
pub mod plak {
    use plakous_agent::{
        CachePreferenceStrategy, ContinuationPreferenceStrategy, HarnessProfileId,
        HarnessProfileProvenance, HarnessProfileSpec, HarnessProfileSpecBuilder,
        InstructionCompositionStrategy, ProfileError, ProfileSemanticVersion, ReasoningEffort,
        ReasoningPreferenceStrategy, ToolExposureStrategy,
    };

    /// Returns the Plak coding profile preferring `effort`, with `cache` as
    /// the route's prefix-cache preference.
    ///
    /// # Errors
    ///
    /// Returns a profile error when the reviewed constants fail validation.
    pub fn recommended(
        effort: ReasoningEffort,
        cache: CachePreferenceStrategy,
    ) -> Result<HarnessProfileSpec, ProfileError> {
        HarnessProfileSpecBuilder::new()
            .id(HarnessProfileId::new("plakous.plak.coding.v1")?)
            .semantic_version(ProfileSemanticVersion::new(0, 7, 0))
            .provenance(HarnessProfileProvenance::Recommended)
            .display_name("Plak coding")
            .base_instructions(crate::prompt_impl::bases::PLAK_BASE_INSTRUCTIONS)
            .instruction_strategy(InstructionCompositionStrategy::BaseOnly)
            .tool_exposure_strategy(ToolExposureStrategy::None)
            .reasoning_strategy(ReasoningPreferenceStrategy::PreferEffort)
            .preferred_reasoning_effort(Some(effort))
            .continuation_strategy(ContinuationPreferenceStrategy::PreferNative)
            .cache_strategy(cache)
            .build()
    }
}
