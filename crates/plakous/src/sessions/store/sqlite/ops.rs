//! Session mutations.

#![allow(
    clippy::wildcard_imports,
    reason = "a split of the sqlite module that shares its vocabulary"
)]

#[cfg(not(target_arch = "wasm32"))]
mod archive_delete;
mod commit;
mod create;
#[cfg(not(target_arch = "wasm32"))]
mod fork;
mod lease;
#[cfg(not(target_arch = "wasm32"))]
mod prune;

#[cfg(not(target_arch = "wasm32"))]
pub(super) use archive_delete::*;
pub(super) use commit::*;
pub(super) use create::*;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use fork::*;
pub(super) use lease::*;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use prune::*;
