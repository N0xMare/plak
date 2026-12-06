//! Line construction inputs from Home's hosted settings: the template's
//! effort and tool policy, the settings prompt and the turn bounds.

use std::path::Path;

use plakd_wire_types::HostedSettings;
use plakous::agent::{
    HarnessProfileSpec, HarnessProfileSpecBuilder, ResolvedHarnessPlan, ToolExposureStrategy,
};
use plakous::model::ConfiguredLanguageModel;
use plakous::prompts::identity::PromptWorkspace;
use plakous::tools::{
    CodingPresentation, ExecutionBackendDescriptor, FrozenToolRegistry,
    PROCESS_TOOL_PROJECTION_REVISION, PassthroughPack, ProviderModelProjectionIdentityV2, ToolPack,
    WorkspacePolicy,
};

use super::LineBinding;
use super::runner::Placement;
use crate::hosted::account::AccountRef;
use crate::hosted::binding::CompositionSelection;
use crate::hosted::line_settings::{HostedSettingsError, LineSettings, resolve_line};

/// A construction failure.
pub type ConstructError = Box<dyn std::error::Error>;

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
/// without a runner names none.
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
    let names = registry
        .definitions()
        .iter()
        .map(|definition| definition.name().clone());
    let packs: [std::sync::Arc<dyn ToolPack>; 1] =
        [std::sync::Arc::new(PassthroughPack::new(names))];
    let surface = plakous::tools::compile_over(
        &packs,
        CodingPresentation::Pi,
        registry.clone(),
        target,
        None,
    )?;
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
