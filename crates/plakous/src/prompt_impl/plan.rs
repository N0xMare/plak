//! The first-turn assembler: spec 02 §6.1 order, encoded once.
//!
//! [`target_instructions`] writes the base, the Code Mode lines, the file
//! line, the identity tail and the paragraphs the compiled surface earned.
//! Enrolled `AGENTS.md` and the skills listing are separate context sources
//! the harness appends after this text, so the prefix stays cache-stable.

use plakous_tools::CompiledSurface;

use crate::prompt_impl::bases::{PLAK_BASE_INSTRUCTIONS, code_mode_lines, file_tools_line};
use crate::prompt_impl::identity::{PromptWorkspace, product_identity_tail};
use crate::prompt_impl::vocabulary::Composition;

/// The complete first-turn instruction string for one node.
///
/// `surface` is the node's compiled callable surface: the Direct catalog, or
/// in Code Mode the nested catalog its `exec` cells call.
#[must_use]
pub fn target_instructions(
    composition: Composition,
    surface: &CompiledSurface,
    workspace: PromptWorkspace<'_>,
    selected_model: &str,
    selected_effort: Option<&str>,
) -> String {
    let mut assembled = String::from(PLAK_BASE_INSTRUCTIONS);
    for line in code_mode_lines(composition)
        .map(str::to_owned)
        .into_iter()
        .chain(file_tools_line(surface.exposed_names()))
    {
        assembled.push_str("\n\n");
        assembled.push_str(&line);
    }
    assembled.push_str("\n\n");
    assembled.push_str(&product_identity_tail(
        workspace,
        selected_model,
        selected_effort,
    ));
    for contribution in surface.contributions() {
        assembled.push_str("\n\n");
        assembled.push_str(contribution.text());
    }
    assembled
}
