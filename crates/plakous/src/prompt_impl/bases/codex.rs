//! Codex OAuth recommended profile base instructions.
//!
//! The parity base is the kept Codex sections, copied at
//! `vendor/codex-prompt` and joined by [`super::codex_vendor`], followed by
//! the Plakous paragraph that names the tools this composition actually
//! presents. The GPT-6 family uses the separately pinned 0.173.0 template
//! with the recorded edits in its provenance; GPT-6.3 uses the 0.177.3
//! template with recorded removals only, followed by the same tool
//! paragraph. [`codex_prompt_base`] picks among them by model family, and a
//! model outside every reviewed family gets the newest family's base.
//! Source snapshots are unchanged;
//! the final assembler omits
//! the tool-specific editing bullet when `apply_patch` is absent. The
//! environment block that corrects the copied
//! text's sandbox and approval assumptions is written after the base by
//! [`crate::prompt_impl::plan::PromptPlan`].
//!
//! Every entry here takes the variant explicitly. Prompt assembly does not read
//! the environment to decide what a model is told: the product reads
//! [`super::PromptVariant::from_env`] once and passes the answer down.

use std::sync::LazyLock;

use super::codex_vendor::CODEX_VENDOR_BASE;
use super::legacy;
use super::variant::PromptVariant;

/// GPT-6 family instructions from Codex `rust-v0.173.0`, commit
/// `fcff6f6317b59220fa4a928b10c8f75cc706960d`, `gpt-6.2-sol` instructions_template.
/// Source sha256: `aa47d2dee261594c4944241b646088730d74d87afa4da8d2da0554540a5e7623`.
/// The approved edits and omissions are recorded in the vendor provenance.
pub(crate) const GPT6_NATIVE: &str =
    include_str!("../../../vendor/codex-prompt/gpt6/native-ptc.md");
pub(crate) const GPT6_DIRECT: &str = include_str!("../../../vendor/codex-prompt/gpt6/direct.md");

/// GPT-6.3 instructions from Codex `rust-v0.177.3`, `gpt-6.3-astra`
/// instructions_template, source sha256
/// `6e6fec53f844610a8e2283eb363f6796ac96ae04a6ac9cdbaab04edc1b968655`, with
/// only the removals recorded in the vendor provenance. It is shared by both
/// compositions; the Plakous tool paragraph follows it, as on the earlier base.
pub(crate) const GPT63: &str = include_str!("../../../vendor/codex-prompt/gpt6.3/instructions.md");

pub(crate) const GPT6_EDIT_BULLET: &str = "- Edit files with apply_patch. Do not use it for generated changes (lockfiles, formatter output) or for a search-and-replace across many files; script those.\n";

/// Recognizes only this pack's parity Codex bases, which own commentary and
/// parallel-call guidance. Legacy bases omit that guidance and keep the full
/// product working agreements.
pub(crate) fn is_codex_parity_base(base: &str) -> bool {
    base.starts_with(CODEX_VENDOR_BASE.trim_end())
}

/// Whether `instructions` open with the GPT-6.3 base. That base carries
/// Codex's own skills usage rules and no parallel-call guidance, so the
/// skills listing and the working agreements that follow it differ.
pub(crate) fn is_gpt63_base(instructions: &str) -> bool {
    instructions.starts_with(GPT63.trim_end())
}

/// The Codex models Plakous has a prompt decision for, each with the label of
/// the base it runs under. A model's family is its version token, the part
/// between `gpt-` and the next `-`, so the families are the versions listed
/// here. The first row's label is the newest family.
const REVIEWED_CODEX_PROMPT_MODELS: &[(&str, &str)] = &[
    ("gpt-6.3-astra", "gpt-6.3"),
    ("gpt-6.2-sol", "gpt-6"),
    ("gpt-6.2-astra", "gpt-6"),
    ("gpt-6-astra", "gpt-6"),
    ("gpt-6.1-sol", "gpt-6"),
    ("gpt-6-sol", "gpt-6"),
    ("gpt-6-luna", "gpt-6"),
    ("gpt-5.6-sol", "codex"),
    ("gpt-5.6-terra", "codex"),
    ("gpt-5.6-luna", "codex"),
];

/// The Codex parity base a model runs under, and whether Plakous reviewed it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodexPromptBase {
    /// `gpt-6.3`, `gpt-6` or `codex` (the earlier parity base).
    pub label: &'static str,
    /// Plakous has a prompt decision for this exact model id.
    pub reviewed: bool,
}

/// Picks the parity base for `model`: its family's base when its version
/// matches a reviewed model, otherwise the newest family's.
#[must_use]
pub fn codex_prompt_base(model: &str) -> CodexPromptBase {
    fn version(id: &str) -> Option<&str> {
        id.strip_prefix("gpt-")?.split('-').next()
    }
    let family = version(model).and_then(|wanted| {
        REVIEWED_CODEX_PROMPT_MODELS
            .iter()
            .find(|(reviewed, _)| version(reviewed) == Some(wanted))
    });
    CodexPromptBase {
        label: family.map_or(REVIEWED_CODEX_PROMPT_MODELS[0].1, |(_, label)| label),
        reviewed: REVIEWED_CODEX_PROMPT_MODELS
            .iter()
            .any(|(reviewed, _)| *reviewed == model),
    }
}

pub(crate) fn model_base(
    base: &str,
    model: &str,
    composition: crate::prompt_impl::vocabulary::Composition,
    names: &[plakous_model::ToolName],
) -> String {
    use crate::prompt_impl::vocabulary::Composition;
    if !base.starts_with(CODEX_VENDOR_BASE.trim_end()) {
        return base.to_owned();
    }
    let names = names
        .iter()
        .map(plakous_model::ToolName::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match (composition, codex_prompt_base(model).label) {
        (Composition::Direct, "gpt-6.3") => format!(
            "{}\n\n{}",
            GPT63.trim_end(),
            legacy::codex_direct_tool_paragraph()
        ),
        (Composition::Direct, "gpt-6") => GPT6_DIRECT.trim_end().to_owned(),
        (Composition::NativeCell, "gpt-6.3") => format!(
            "{}\n\n{}",
            GPT63.trim_end(),
            legacy::codex_code_mode_tool_paragraph().replace("{names}", &names)
        ),
        (Composition::NativeCell, "gpt-6") => GPT6_NATIVE.trim_end().replace("{names}", &names),
        _ => base.to_owned(),
    }
}

/// The vendored sections, then the Plakous Direct tool paragraph.
///
/// The tool paragraph's own opening sentence is dropped here. On the legacy
/// variant it was the only identity the model got; on the parity variant the
/// copied identity line already opened the base and the identity tail names
/// the model after it, so keeping it would state an identity three times.
/// What the paragraph is kept for — which tool does what, and the
/// no-invented-tools guardrail — is untouched.
static CODEX_PARITY_DIRECT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}\n\n{}",
        CODEX_VENDOR_BASE.trim_end(),
        legacy::codex_direct_tool_paragraph()
    )
});

/// The vendored sections, then the Plakous Code Mode paragraph; `{names}` is
/// still the compiled nested catalog. Its opening sentence is dropped for the
/// same reason, and the sentence that follows it names the composition.
static CODEX_PARITY_CODE_MODE_TEMPLATE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}\n\n{}",
        CODEX_VENDOR_BASE.trim_end(),
        legacy::codex_code_mode_tool_paragraph()
    )
});

/// Codex OAuth Direct coding profile base, for one variant.
#[must_use]
pub fn codex_direct_base_instructions_for(variant: PromptVariant) -> &'static str {
    match variant {
        PromptVariant::Parity => CODEX_PARITY_DIRECT.as_str(),
        PromptVariant::Legacy => legacy::PLAKOUS_CODEX_DIRECT_BASE_INSTRUCTIONS,
    }
}

/// Codex OAuth Code Mode base template, for one variant.
#[must_use]
pub fn codex_code_mode_base_instructions_template_for(variant: PromptVariant) -> &'static str {
    match variant {
        PromptVariant::Parity => CODEX_PARITY_CODE_MODE_TEMPLATE.as_str(),
        PromptVariant::Legacy => legacy::PLAKOUS_CODEX_CODE_MODE_BASE_INSTRUCTIONS_TEMPLATE,
    }
}

/// Renders Code Mode base instructions from the compiled nested catalog names,
/// for one variant.
#[must_use]
pub fn render_codex_code_mode_base_instructions_for(
    variant: PromptVariant,
    nested_names: &[&str],
) -> String {
    codex_code_mode_base_instructions_template_for(variant)
        .replace("{names}", &nested_names.join(", "))
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit tests may assert with expect")]
mod tests;
