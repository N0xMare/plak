//! The runner-machine side of plakd (spec 02 §2.1, spec 01 §8.4).
//!
//! A runner machine keeps a runner home under its product home, serves the
//! native runner daemon over its private socket, bridges a host's ssh to it,
//! and dials the outbound edge relay. The daemon's workspaces are `git` and
//! `jj` copies driven by [`workspace`], read through [`remote_vcs`] and
//! [`runner_reader`]. Nothing here holds a provider credential, runs a model
//! or Code Mode, or owns an agent tree: both `plakd` and the standalone
//! `plak-runner` build on this crate.

#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::unwrap_in_result,
        reason = "unit tests"
    )
)]

pub mod edge;
mod environment;
mod failure;
pub mod home;
pub mod machine;
pub mod operator;
pub mod remote_vcs;
#[doc(hidden)]
pub mod runner_reader;
pub mod workspace;

pub use environment::{inherited_home, inherited_path, inherited_user, login_shell};
pub use failure::{Failure, Result};
pub use plakd_accounts::{
    application_state_home, private_read, product_home, resolve_product_home, user_home,
};
