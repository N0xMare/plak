//! The hosted actor host shared by the Cloudflare and self-hosted `workerd`
//! deployments: object protocol, Home, Tree and Line actors, and the tree store.
//!
//! This published-internal crate has no supported Rust API.

#![allow(
    clippy::doc_markdown,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::if_same_then_else,
    clippy::map_unwrap_or,
    clippy::format_push_string,
    clippy::uninlined_format_args,
    reason = "shared product lint conventions"
)]
#![allow(
    clippy::assigning_clones,
    clippy::unnested_or_patterns,
    clippy::cast_possible_truncation,
    clippy::collapsible_if,
    clippy::struct_excessive_bools,
    clippy::format_collect,
    reason = "existing product lint allowances"
)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        reason = "unit tests"
    )
)]

pub mod hosted;
pub mod orchestration;
