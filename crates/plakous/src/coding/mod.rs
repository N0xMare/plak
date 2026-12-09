//! Compiling a coding vocabulary over the packs that fill it.
//!
//! `CodingPresentation` is vocabulary: which names a model is shown. Turning
//! one into a compiled menu needs the packs that own those names, and a pack
//! lives above the core, so the compile lives here with the pack list.
//!
//! The methods are an extension trait rather than free functions because the
//! question they answer really is "what does *this vocabulary* look like" —
//! the receiver is the presentation, and only the answer needs the packs.

use std::sync::Arc;

mod candidate;
pub use candidate::*;

#[cfg(test)]
mod tests;

use crate::packs::files::{
    FilesToolPack, InMemoryPlanState, PlanState, PlanToolPack, SearchToolPack,
};
use crate::packs::process::{ProcessSessionTools, ProcessToolPack};
use plakous_model::ToolName;
use plakous_tools::{
    CodingPresentation, CompiledSurface, FrozenToolRegistry, PassthroughPack,
    ProviderModelProjectionIdentityV2, ToolPack, ToolProjectionMap, ToolRuntimeError, compile_over,
};

/// The four provider-neutral coding packs over one plan-state port and one
/// process service, in declaration order.
///
/// Each pack owns its own registrations; nothing above them registers a coding
/// executor. The order is declaration order only — the menu ordinals decide the
/// model-visible order — so adding a pack cannot silently reorder a menu.
#[must_use]
pub fn standard_coding_packs(
    plan_state: Arc<dyn PlanState>,
    process: Arc<ProcessSessionTools>,
) -> Vec<Arc<dyn ToolPack>> {
    standard_coding_packs_with_files(FilesToolPack::default(), plan_state, process)
}

/// [`standard_coding_packs`] over an explicitly configured files pack, such as
/// one whose read admits skill roots ([`FilesToolPack::with_skill_roots`]).
#[must_use]
pub fn standard_coding_packs_with_files(
    files: FilesToolPack,
    plan_state: Arc<dyn PlanState>,
    process: Arc<ProcessSessionTools>,
) -> Vec<Arc<dyn ToolPack>> {
    vec![
        Arc::new(files) as Arc<dyn ToolPack>,
        Arc::new(SearchToolPack),
        Arc::new(ProcessToolPack::new(
            process,
            plakous_tools::JobConfig::default(),
        )),
        Arc::new(PlanToolPack::new(plan_state)),
    ]
}

/// The four coding packs as menus only.
///
/// A menu-only pack presents capabilities an already frozen registry holds and
/// declares no registration of its own: it is what `compile_over` needs when
/// the session's registry already exists.
#[must_use]
pub fn standard_coding_menus(job_config: plakous_tools::JobConfig) -> Vec<Arc<dyn ToolPack>> {
    coding_menus(ProcessToolPack::menu_only(job_config))
}

fn coding_menus(process: ProcessToolPack) -> Vec<Arc<dyn ToolPack>> {
    vec![
        Arc::new(FilesToolPack::default()) as Arc<dyn ToolPack>,
        Arc::new(SearchToolPack),
        Arc::new(process),
        Arc::new(PlanToolPack::menu_only()),
    ]
}

/// The four coding packs over process-local plan state and a POSIX shell
/// process service: the default composition for a session that supplies no
/// plan-state port of its own.
///
/// # Errors
///
/// Returns a definition error when a built-in invariant cannot be frozen.
pub fn standard_coding_packs_in_memory() -> Result<Vec<Arc<dyn ToolPack>>, ToolRuntimeError> {
    Ok(standard_coding_packs(
        Arc::new(InMemoryPlanState::new()),
        Arc::new(ProcessSessionTools::posix_sh()?),
    ))
}

/// Compiling one coding vocabulary over the standard coding packs.
///
/// Every compilation receives the session's bound process budgets, including
/// when reconstructing a persisted Direct presentation.
pub trait CodingPresentationExt {
    /// Compiles the exact request-visible catalog over one frozen registry.
    ///
    /// # Errors
    ///
    /// Rejects a registry that is missing a catalog capability or an invalid projection.
    fn projection_map(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
    ) -> Result<ToolProjectionMap, ToolRuntimeError>;

    /// Compiles the enrolled OAuth menu plus an explicit product extension list.
    ///
    /// Empty extras preserve the ordinary Direct catalog. `NestedEligible` or
    /// registry membership alone never selects an extension.
    ///
    /// # Errors
    ///
    /// Rejects a registry that is missing a catalog capability, colliding
    /// extras, or an invalid projection.
    fn projection_map_with_extensions(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
        extra_nested: &[ToolName],
    ) -> Result<ToolProjectionMap, ToolRuntimeError>;

    /// The compiled surface for this vocabulary: the four coding packs plus the
    /// named extensions as one appended passthrough pack.
    ///
    /// This is the one membership computation. `CompiledSurface::exposed_names`
    /// is the Direct catalog order and the set the earned instruction
    /// fragments are judged against.
    ///
    /// # Errors
    ///
    /// Rejects a registry that is missing a catalog capability, colliding
    /// extras, an extension that is not explicitly nested-eligible, and every
    /// invalid projection.
    fn compile_surface(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
        extra_nested: &[ToolName],
    ) -> Result<CompiledSurface, ToolRuntimeError>;

    /// Compiles Direct extras while omitting named exposed tools.
    ///
    /// Used when a wire family cannot lower a catalog member (Chat cannot
    /// lower `inspect_image` image tool results).
    ///
    /// # Errors
    ///
    /// Same fail-closed cases as [`Self::projection_map_with_extensions`].
    fn projection_map_with_extensions_omitting(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
        extra_nested: &[ToolName],
        omit_exposed: &[&str],
    ) -> Result<ToolProjectionMap, ToolRuntimeError>;
}

impl CodingPresentationExt for CodingPresentation {
    fn projection_map(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
    ) -> Result<ToolProjectionMap, ToolRuntimeError> {
        self.projection_map_with_extensions(job_config, registry, target, &[])
    }

    fn projection_map_with_extensions(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
        extra_nested: &[ToolName],
    ) -> Result<ToolProjectionMap, ToolRuntimeError> {
        Ok(self
            .compile_surface(job_config, registry, target, extra_nested)?
            .into_projection())
    }

    fn compile_surface(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
        extra_nested: &[ToolName],
    ) -> Result<CompiledSurface, ToolRuntimeError> {
        let mut packs = standard_coding_menus(job_config);
        if !extra_nested.is_empty() {
            packs.push(Arc::new(PassthroughPack::new(extra_nested.iter().cloned())));
        }
        compile_over(&packs, self, registry, target)
    }

    fn projection_map_with_extensions_omitting(
        self,
        job_config: plakous_tools::JobConfig,
        registry: FrozenToolRegistry,
        target: ProviderModelProjectionIdentityV2,
        extra_nested: &[ToolName],
        omit_exposed: &[&str],
    ) -> Result<ToolProjectionMap, ToolRuntimeError> {
        let map = self.projection_map_with_extensions(
            job_config,
            registry.clone(),
            target.clone(),
            extra_nested,
        )?;
        omit_projection(map, registry, target, omit_exposed)
    }
}

fn omit_projection(
    map: ToolProjectionMap,
    registry: FrozenToolRegistry,
    target: ProviderModelProjectionIdentityV2,
    omit: &[&str],
) -> Result<ToolProjectionMap, ToolRuntimeError> {
    if omit.is_empty() {
        return Ok(map);
    }
    let entries = map
        .entries()
        .iter()
        .filter(|entry| !omit.contains(&entry.exposed_name().as_str()))
        .cloned()
        .collect::<Vec<_>>();
    plakous_tools::internal::projection_map(registry, target, entries)
}

/// The names of `projection`'s entries that are not `core`'s entry of the
/// same name, `core` being the same vocabulary compiled without extensions.
pub(crate) fn extension_names(
    projection: &ToolProjectionMap,
    core: &ToolProjectionMap,
) -> Vec<ToolName> {
    projection
        .entries()
        .iter()
        .filter(|entry| {
            core.by_exposed(entry.exposed_name())
                .is_none_or(|core| core.canonical_operations() != entry.canonical_operations())
        })
        .map(|entry| entry.exposed_name().clone())
        .collect()
}
