//! Unavailable native JJ operations for builds without the backend.
pub(super) const ENABLED: bool = false;

use super::occupancy_vcs::{
    AdoptFailure, AdoptLanding, AdoptRequest, MintedCopy, VcsError, VcsSnapshot,
};
use std::path::Path;
fn unavailable() -> VcsError {
    VcsError::mint_unavailable("this build has no jj support; use a build with the jj feature")
}
pub(super) fn snapshot(_: &Path) -> Result<VcsSnapshot, VcsError> {
    Err(unavailable())
}
pub(super) fn mint(_: &super::occupancy_vcs::MintRequest<'_>) -> Result<MintedCopy, VcsError> {
    Err(unavailable())
}
pub(super) fn adopt_with_pins(
    _: &Path,
    _: &Path,
    _: &str,
    _: &VcsSnapshot,
    _: Option<&str>,
    _: Option<&AdoptRequest<'_>>,
) -> Result<AdoptLanding, AdoptFailure> {
    Err(AdoptFailure::Unavailable(unavailable().detail))
}
pub(super) fn diverged(_: &Path, _: &str) -> Result<bool, VcsError> {
    Err(unavailable())
}
pub(super) fn forget(_: &Path, _: &Path, _: &str) -> Result<(), VcsError> {
    Err(unavailable())
}
pub(super) fn over(_: &Path, _: &str, _: &VcsSnapshot) -> Result<bool, VcsError> {
    Err(unavailable())
}
pub(super) fn dirty(_: &Path) -> bool {
    true
}
pub(super) fn ahead_behind(_: &Path, _: &Path, _: Option<&str>) -> Option<(u64, u64)> {
    None
}
#[cfg(test)]
pub(super) fn resolve(_: &Path, _: &str) -> Option<String> {
    None
}

pub(super) fn pin_references(
    _: &Path,
    _: &str,
    _: &[(String, Option<&str>)],
    _: bool,
) -> Result<(), VcsError> {
    Err(unavailable())
}

pub(super) fn validate_copy_base(_: &Path, _: &str) -> Result<(), VcsError> {
    Err(unavailable())
}
pub(super) const BUILT_LIBRARY_VERSION: Option<&str> = None;

pub(super) fn history_left_base(_: &Path, _: &str, _: &str) -> Result<bool, VcsError> {
    Err(unavailable())
}

pub(super) fn seal(_: &Path, _: &str, _: &str, _: &str) -> Result<VcsSnapshot, VcsError> {
    Err(unavailable())
}
