//! Agent workspaces over `git` and `jj`.
//!
//! One copy per agent: detect the launch checkout's VCS, mint a worktree or
//! workspace over a named base, seal what it changed as a candidate, land a
//! candidate three-way onto a target, and unmint what is discarded. The
//! runner drives the `jj` CLI where `.jj/` exists and the Git CLI otherwise.
//!
//! This crate is the product's VCS security surface: every `sh`, `git`, and
//! `jj` step and model-facing fence is here, and
//! [`git_redirect_fence`] is what keeps a minted copy's tooling from
//! reaching the launch checkout behind the copy's back. It runs no agent, owns
//! no tree, and knows nothing about topology beyond the copy shape it is asked
//! for.

pub mod git_redirect_fence;
pub mod occupancy_vcs;
