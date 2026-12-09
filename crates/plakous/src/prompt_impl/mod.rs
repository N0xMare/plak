//! Every sentence Plakous shows a model that is not a tool's own description.
//!
//! Tool descriptions live with their tool (spec 02 §6.3): the pack that owns a
//! capability owns the text that explains it. What is left is *instruction*
//! text — who the agent is, how it works, how an assignment starts — and the
//! one assembler that writes it in spec 02 §6.1 order.
//!
//! - [`bases`] — the per-family Direct base instruction each recommended
//!   profile carries, and the Code Mode template.
//! - [`profiles`] — the recommended harness profiles that name those bases.
//! - [`identity`] — the identity tail, the always-on working agreements, and
//!   the agreement paragraphs a surface earns.
//! - [`ptc`] — the harness-PTC base instructions and the OpenRouter Direct base.
//! - [`plan`] — [`plan::PromptPlan`], the one assembly and base-selection site.
//! - [`vocabulary`] — the three facts the text names, and nothing else.
//! - `instructions` — bounded `AGENTS.md` discovery (native).
//! - `skills` — bounded Agent Skills discovery and the per-family listing (native).
//!
//! The pin tables live with their text; the test-only `pins` walker is the
//! only thing that hashes them.

#![forbid(unsafe_code)]
#![allow(
    clippy::doc_markdown,
    reason = "doc comments name exact tool identifiers, account names, and composition ids"
)]

pub mod bases;
#[cfg(not(target_arch = "wasm32"))]
pub mod content_filter;
pub mod identity;
#[cfg(not(target_arch = "wasm32"))]
pub mod instructions;
#[cfg(test)]
mod pins;
pub mod plan;
pub mod profiles;
pub mod ptc;
#[cfg(not(target_arch = "wasm32"))]
pub mod skills;
pub mod vocabulary;

#[cfg(all(test, feature = "coding-tools"))]
#[path = "surface_fixture_tests.rs"]
mod surface_fixture;
#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test fixture")]
mod test_readers;
