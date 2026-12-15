//! The coding core over the packs that fill it: `read`, `edit`, `write`,
//! `bash`, `process_wait` and `process_stop`, one menu on every route.
//!
//! A node's compiled surface is the coding menus for its role plus the named
//! extensions. A read-only role drops the mutating file tools before the
//! surface compiles, so neither its Direct catalog nor its Code Mode stubs
//! ever name them.

use std::sync::Arc;

#[cfg(test)]
mod tests;

use crate::packs::files::FilesToolPack;
use crate::packs::process::{ProcessSessionTools, ProcessToolPack};
use plakous_model::ToolName;
use plakous_tools::{
    CompiledSurface, FrozenToolRegistry, PassthroughPack, ProviderModelProjectionIdentityV2,
    ToolPack, ToolRuntimeError, compile_over,
};

/// What a node may do to the workspace through its file tools.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CodingRole {
    /// `read`, `edit` and `write`.
    #[default]
    Mutate,
    /// `read` only. Process tools stay: a read-only node may run commands.
    ReadOnly,
}

/// The two coding packs over one process service, in declaration order.
///
/// Each pack owns its own registrations; nothing above them registers a coding
/// executor.
#[must_use]
pub fn standard_coding_packs(process: Arc<ProcessSessionTools>) -> Vec<Arc<dyn ToolPack>> {
    standard_coding_packs_with_files(FilesToolPack::default(), process)
}

/// [`standard_coding_packs`] over an explicitly configured files pack, such as
/// one whose read admits skill roots ([`FilesToolPack::with_skill_roots`]).
#[must_use]
pub fn standard_coding_packs_with_files(
    files: FilesToolPack,
    process: Arc<ProcessSessionTools>,
) -> Vec<Arc<dyn ToolPack>> {
    vec![
        Arc::new(files) as Arc<dyn ToolPack>,
        Arc::new(ProcessToolPack::new(
            process,
            plakous_tools::JobConfig::default(),
        )),
    ]
}

/// The coding packs as menus only, for `role`.
///
/// A menu-only pack presents capabilities an already frozen registry holds and
/// declares no registration of its own: it is what `compile_over` needs when
/// the session's registry already exists.
#[must_use]
pub fn standard_coding_menus(
    job_config: plakous_tools::JobConfig,
    role: CodingRole,
) -> Vec<Arc<dyn ToolPack>> {
    let files = match role {
        CodingRole::Mutate => FilesToolPack::default(),
        CodingRole::ReadOnly => FilesToolPack::default().read_only(),
    };
    vec![
        Arc::new(files) as Arc<dyn ToolPack>,
        Arc::new(ProcessToolPack::menu_only(job_config)),
    ]
}

/// The coding packs over a POSIX shell process service.
///
/// # Errors
///
/// Returns a definition error when a built-in invariant cannot be frozen.
pub fn standard_coding_packs_in_memory() -> Result<Vec<Arc<dyn ToolPack>>, ToolRuntimeError> {
    Ok(standard_coding_packs(Arc::new(
        ProcessSessionTools::posix_sh()?,
    )))
}

/// The compiled surface for one node: the coding menus for `role` plus the
/// named extensions as one appended passthrough pack.
///
/// This is the one membership computation. `CompiledSurface::exposed_names`
/// is the Direct catalog order, the Code Mode nested catalog, and the set the
/// earned instruction fragments are judged against. `extra_nested` must
/// already be filtered for `role`.
///
/// # Errors
///
/// Rejects a registry that is missing a catalog capability, colliding
/// extras, an extension that is not explicitly nested-eligible, and every
/// invalid projection.
pub fn compile_surface(
    job_config: plakous_tools::JobConfig,
    role: CodingRole,
    registry: FrozenToolRegistry,
    target: ProviderModelProjectionIdentityV2,
    extra_nested: &[ToolName],
) -> Result<CompiledSurface, ToolRuntimeError> {
    let mut packs = standard_coding_menus(job_config, role);
    if !extra_nested.is_empty() {
        packs.push(Arc::new(PassthroughPack::new(extra_nested.iter().cloned())));
    }
    compile_over(&packs, registry, target)
}
