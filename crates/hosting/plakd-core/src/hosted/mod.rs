//! One hosted coding session.
//!
//! Line settings, profile and prompt construction, and tool planning are
//! available on wasm32. Native execution and local custody stay target-gated.
#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]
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

/// Exact account identities, without credentials.
pub mod account;
/// How the host classifies and renders one tool call's activity.
pub mod activity;
/// Portable session-binding vocabulary.
pub mod binding;
/// The route identity and capability registry.
pub mod capabilities;
/// Child assignment instructions and their byte-pinned renderers.
pub mod child_prompts;
/// Shared storage and coordination for hosted objects.
pub mod cloud;
/// The closed reasoning-effort vocabulary.
pub mod effort;
mod line_profile;
pub mod line_settings;
/// Portable product rows and a tree coordinator's product transactions.
pub mod product;
mod projection_rows;
mod projection_text;
mod projection_tool_rows;
mod projection_tools;
mod projection_wait;
pub mod prompt_inputs;
/// Product session records, intent and view codecs.
pub mod sessions;
pub(crate) mod storage_pressure;
pub mod tool_plan;
