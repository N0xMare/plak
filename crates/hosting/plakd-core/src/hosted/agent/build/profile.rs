//! Harness profiles and instruction enrollment.

use crate::hosted::binding::CompositionSelection;
use crate::hosted::{CliFailure, CliResult};
use plakous::agent::{
    ContextSourceCatalog, ContextSourceResolver, ContextSourceSelector,
    HarnessProfileSpec, HarnessProfileSpecBuilder, InstructionCompositionStrategy, ReasoningEffort,
    RegisteredContextSource, ResolvedContextSourceFact,
};
use plakous::model::ModelId;
use plakous::subscriptions::NativeProvider;
use plakous::tools::{CodexMinimalLocalCodeModeV1, CompiledSurface};
use std::path::Path;

#[cfg(test)]
pub(in crate::hosted::agent) use crate::hosted::line_profile::product_identity_profile;

#[cfg(test)]
pub(crate) fn subagent_catalog_profile_id(
    base: &str,
    subagents: bool,
) -> CliResult<plakous::agent::HarnessProfileId> {
    Ok(crate::hosted::line_profile::subagent_catalog_profile_id(base, subagents)?)
}

/// `pub(crate)` so rendered prompt/wire goldens can compile the same harness
/// spec offline. Production behaviour is unchanged.
pub(crate) fn selected_harness_profile(
    provider: NativeProvider,
    selected_model: &ModelId,
    effort: impl Into<Option<ReasoningEffort>>,
    opening_durable_session: bool,
    code_mode: bool,
    extra_nested: &[plakous::model::ToolName],
    subagents: bool,
    composition: CompositionSelection,
    surface: &CompiledSurface,
    workspace: plakous::prompts::identity::PromptWorkspace<'_>,
) -> CliResult<Option<HarnessProfileSpec>> {
    if opening_durable_session {
        return Ok(None);
    }
    let nested = code_mode.then(|| {
        let mut names = CodexMinimalLocalCodeModeV1::nested_names().to_vec();
        names.push("view_image");
        names.retain(|name| {
            surface.exposed_names().iter().any(|exposed| exposed.as_str() == *name)
        });
        names.extend(extra_nested.iter().map(plakous::model::ToolName::as_str));
        names
    });
    Ok(Some(crate::hosted::line_profile::subscription_profile(
        provider, selected_model, effort.into(), nested.as_deref(), subagents,
        composition, surface, workspace, product_prompt_variant(),
    )?))
}

/// Resolve the prompt variant for native execution. Hosted lines instead
/// receive the variant captured when settings were exported.
pub(crate) fn product_prompt_variant() -> plakous::prompts::bases::PromptVariant {
    plakous::prompts::bases::PromptVariant::from_env()
}

/// Enrolls the discovered `AGENTS.md` files, then the node's skills listing
/// when it has one, as the profile's instruction sources (spec 02 §6.1).
pub(crate) fn enroll_product_instructions(
    profile: &HarnessProfileSpec,
    product_home: Option<&Path>,
    workspace_root: &Path,
    cwd: &Path,
    skills_listing: Option<&RegisteredContextSource>,
    runner: Option<&plakous::runner::RunnerServices>,
) -> CliResult<(HarnessProfileSpec, Vec<ResolvedContextSourceFact>)> {
    let reader = crate::hosted::runner_reader::instruction_reader(runner);
    let discovery = plakous::prompts::instructions::discover_instruction_sources_on(
        reader.as_ref(),
        &plakous::prompts::instructions::LocalInstructionSourceReader,
        product_home,
        workspace_root,
        cwd,
    )
    .map_err(|error| CliFailure::new(format!("product instructions are invalid: {error}")))?;
    let mut sources = Vec::with_capacity(discovery.sources().len() + 1);
    for source in discovery.sources() {
        sources.push(source.registered_source().map_err(|error| {
            CliFailure::new(format!(
                "instruction source {} could not be registered: {error}",
                source.source_id()
            ))
        })?);
    }
    sources.extend(skills_listing.cloned());
    if sources.is_empty() {
        return Ok((profile.clone(), Vec::new()));
    }

    let mut catalog = ContextSourceCatalog::new();
    let mut selectors = Vec::with_capacity(sources.len());
    for registered in sources {
        selectors.push(
            ContextSourceSelector::new(registered.source_id()).map_err(|error| {
                CliFailure::new(format!(
                    "instruction source {} has an invalid selector: {error}",
                    registered.source_id()
                ))
            })?,
        );
        catalog.insert(registered).map_err(|error| {
            CliFailure::new(format!("instruction source catalog is invalid: {error}"))
        })?;
    }
    let resolved = ContextSourceResolver::new(catalog)
        .resolve(&selectors)
        .map_err(|error| {
            CliFailure::new(format!("instruction sources could not resolve: {error}"))
        })?;

    let mut builder = HarnessProfileSpecBuilder::new()
        .id(profile.id().clone())
        .semantic_version(profile.semantic_version())
        .provenance(profile.provenance())
        .base_instructions(profile.base_instructions())
        .instruction_strategy(InstructionCompositionStrategy::BaseThenSources)
        .instruction_sources(selectors)
        .tool_exposure_strategy(profile.tool_exposure_strategy())
        .tool_overrides(profile.tool_overrides().to_vec())
        .reasoning_strategy(profile.reasoning_strategy())
        .preferred_reasoning_effort(profile.preferred_reasoning_effort())
        .continuation_strategy(profile.continuation_strategy())
        .cache_strategy(profile.cache_strategy());
    if let Some(display_name) = profile.display_name() {
        builder = builder.display_name(display_name);
    }
    let enrolled = builder
        .build()
        .map_err(|error| CliFailure::new(format!("instruction profile is invalid: {error}")))?;
    Ok((enrolled, resolved))
}
