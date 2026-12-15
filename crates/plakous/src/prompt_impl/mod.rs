//! Every sentence Plakous shows a model that is not a tool's own description.
//!
//! Tool descriptions live with their tool (spec 02 §6.3): the pack that owns a
//! capability owns the text that explains it. What is left is *instruction*
//! text — who the agent is, how it works, how an assignment starts — and the
//! one assembler that writes it in spec 02 §6.1 order.
//!
//! - [`bases`] — the one Plak base instruction and the derived runtime lines.
//! - [`profiles`] — the recommended harness profile that carries it.
//! - [`identity`] — the identity tail and the agreement paragraphs a surface
//!   earns.
//! - [`plan`] — the one assembly site.
//! - [`vocabulary`] — the facts the text names, and nothing else.
//! - `instructions` — bounded `AGENTS.md` discovery (native).
//! - `skills` — bounded Agent Skills discovery and its listing (native).

#![forbid(unsafe_code)]
#![allow(
    clippy::doc_markdown,
    reason = "doc comments name exact tool identifiers, account names, and composition ids"
)]

pub mod bases;
pub mod content_filter;
pub mod identity;
pub mod instructions;
pub mod plan;
pub mod profiles;
pub mod skills;
pub mod vocabulary;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test fixture")]
mod test_readers;
