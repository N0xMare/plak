//! The product's extension set over the registrations a tree grants.
//!
//! Product orchestration compiles the caller's grant into
//! `ToolRegistration`s and stops there: what an "extension set" is — nested
//! eligibility, duplicate-name refusal, the agreement pack it carries — is the
//! host's vocabulary, and the tree has no opinion about it.

use std::sync::{Arc, Mutex};

use crate::hosted::agent_tree::ProductAgentTree;
use crate::hosted::agent_tree_tools::topology_tool_registrations;
use crate::hosted::error::CliResult;
use crate::hosted::tools::ProductToolExtensions;

/// Grant-compiled topology tools for one caller on one tree. The production
/// attach path builds its set from `topology_tool_registrations_on` with the
/// runtime's own ports (`agent/build.rs`); this is the bare-tree convenience
/// the prompt goldens and unit tests drive.
///
/// # Errors
/// Refuses an invalid caller/grant or a noneligible/duplicate compiled registration
/// before returning the extension set.
pub fn topology_tool_extensions(
    tree: Arc<Mutex<ProductAgentTree>>,
    caller_id: impl Into<String>,
) -> CliResult<ProductToolExtensions> {
    ProductToolExtensions::from_nested_registrations(topology_tool_registrations(tree, caller_id)?)
}

/// [`topology_tool_extensions`] with the await and interrupt slots spelled in
/// `vocabulary` (Grok's output and kill tools on a Grok node).
///
/// # Errors
/// Refuses caller/grant compilation or extension registration failures under the exact
/// supplied tool vocabulary.
pub fn topology_tool_extensions_in(
    tree: Arc<Mutex<ProductAgentTree>>,
    caller_id: impl Into<String>,
    vocabulary: crate::hosted::agent_tree_tools::TopologyVocabulary,
) -> CliResult<ProductToolExtensions> {
    ProductToolExtensions::from_nested_registrations(
        crate::hosted::agent_tree_tools::topology_tool_registrations_in(
            tree, caller_id, vocabulary,
        )?,
    )
}
