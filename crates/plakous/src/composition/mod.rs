//! How a model reaches its tools when it does not call them directly.
//!
//! A *composition* replaces the presented tool menu with one or two outer
//! tools that take code, and runs the pack tools as calls inside that code.
//! Three exist: the product-owned JavaScript cell (`exec_js`/`wait_js`), the
//! Python cell (`exec_py`), and Codex's own Code Mode (`exec`/`wait`).
//!
//! Each one is a *presentation of the coding packs*: it renders their nested
//! catalog into the outer tool's description and compiles a nested projection
//! that lowers onto the same canonical capabilities the Direct menu uses. That
//! is why composition sees the packs and instruction text does not.
//!
//! What is *not* here is the durable identity of the outer markers: their
//! names, ids, revisions, schemas and definitions stay in
//! `plakous_tools::composition_markers`, because a session descriptor is
//! validated against them when it reopens.

#![forbid(unsafe_code)]
#![allow(
    clippy::doc_markdown,
    reason = "doc comments name exact tool identifiers and composition ids"
)]

mod candidate;
mod cell;
mod coding_menu;
mod sidecar;
mod text;

pub use candidate::*;
pub use cell::*;
pub use coding_menu::*;
pub use sidecar::SidecarLocator;

#[cfg(test)]
mod suites {
    mod codex_exec;
    mod integration;
    #[cfg(feature = "composition")]
    mod quickstart;
}
