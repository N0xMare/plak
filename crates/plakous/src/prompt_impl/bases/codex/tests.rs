use super::*;

#[test]
fn gpt6_source_and_approved_bases_are_pinned() {
    use plakous_tools::{PromptPin, drifted_pins};
    let pins = [
        PromptPin::new(
            "codex.gpt6.source",
            include_str!("../../../../vendor/codex-prompt/gpt6/instructions-template.md"),
            "59e6d976cf9ad414965bdc7d0cde3f21526605fec94a45a04d6277d269776ed4",
        ),
        PromptPin::new(
            "codex.gpt6.native",
            GPT6_NATIVE,
            "b1797ae380fa15c4509fdce2f20bef5dd05b2c20d4088ffe2375559d0ad2c609",
        ),
        PromptPin::new(
            "codex.gpt6.direct",
            GPT6_DIRECT,
            "4e08de394aaedf67449cd5a240c008e555f5d1892b60b7c3f2f96c7e6abbbaca",
        ),
    ];
    assert_eq!(drifted_pins(&pins), []);
    assert!(GPT6_NATIVE.contains(GPT6_EDIT_BULLET));
    assert!(GPT6_DIRECT.contains(GPT6_EDIT_BULLET));
}

#[test]
fn gpt63_source_derivation_and_rendered_bases_are_pinned() {
    use crate::prompt_impl::vocabulary::Composition;
    use plakous_tools::{PromptDigest, PromptPin, drifted_pins};
    let names = ["exec_command", "write_stdin", "apply_patch", "update_plan"]
        .map(|name| plakous_model::ToolName::new(name).expect("name"));
    let direct = model_base(
        codex_direct_base_instructions_for(PromptVariant::Parity),
        "gpt-6.3-astra",
        Composition::Direct,
        &names,
    );
    let native = model_base(
        codex_code_mode_base_instructions_template_for(PromptVariant::Parity),
        "gpt-6.3-astra",
        Composition::NativeCell,
        &names,
    );
    let pins = [
        PromptPin::new(
            "codex.gpt63.source",
            include_str!("../../../../vendor/codex-prompt/gpt6.3/instructions-template.md"),
            "42a82a7542d1c53dd43cb4abc0ad614c31758adc16f10cca6cd0cd1c548004e4",
        ),
        PromptPin::new(
            "codex.gpt63.base",
            GPT63,
            "9b214d44c4e9a1b9eddd38c57e32ca8b7e9c64cd450ad6b5b5c81451c55b794c",
        ),
    ];
    assert_eq!(drifted_pins(&pins), []);
    assert_eq!(
        [PromptDigest::of(&direct), PromptDigest::of(&native)],
        [
            PromptDigest::from_hex(
                "f4648ce0c0c87609884955230649d6c875bb29f9d6e08ed52bfb6594d15069d5"
            ),
            PromptDigest::from_hex(
                "ebc2325696941d57ea45ff479b2078ed62bab67deadb1c98b7d724c18cf19dad"
            ),
        ]
    );
    assert_eq!(
        direct,
        format!(
            "{}\n\n{}",
            GPT63.trim_end(),
            legacy::codex_direct_tool_paragraph()
        )
    );
    assert!(native.starts_with(GPT63.trim_end()));
    assert!(native.ends_with(
        "Use exec with raw JavaScript to compose the nested tools on its tools object: \
         exec_command, write_stdin, apply_patch, update_plan. Prefer apply_patch for edits \
         when the assignment may mutate. Use wait only to resume a yielded exec cell. \
         Resident store/load state may coordinate sequential exec calls. Direct calls to \
         nested tool names are unavailable. Never claim a nested effect succeeded unless its \
         returned result proves success. Use only the tools provided; do not invent tools \
         that are not presented."
    ));
}

#[test]
fn codex_prompt_base_reports_the_base_model_base_selects() {
    use crate::prompt_impl::vocabulary::Composition;
    let cases = [
        // The ten reviewed models.
        ("gpt-6.3-astra", "gpt-6.3", true),
        ("gpt-6.2-sol", "gpt-6", true),
        ("gpt-6.2-astra", "gpt-6", true),
        ("gpt-6-astra", "gpt-6", true),
        ("gpt-6.1-sol", "gpt-6", true),
        ("gpt-6-sol", "gpt-6", true),
        ("gpt-6-luna", "gpt-6", true),
        ("gpt-5.6-sol", "codex", true),
        ("gpt-5.6-terra", "codex", true),
        ("gpt-5.6-luna", "codex", true),
        // Reviewed families, unreviewed models.
        ("gpt-6.3-sol", "gpt-6.3", false),
        ("gpt-6.1-terra", "gpt-6", false),
        ("gpt-6", "gpt-6", false),
        ("gpt-5.6-nova", "codex", false),
        // No reviewed family: the newest family's base.
        ("gpt-7-x", "gpt-6.3", false),
        ("gpt-6.4-sol", "gpt-6.3", false),
        ("gpt-60-x", "gpt-6.3", false),
        ("other", "gpt-6.3", false),
    ];
    let names = [plakous_model::ToolName::new("exec_command").expect("name")];
    for composition in [Composition::Direct, Composition::NativeCell] {
        let base = match composition {
            Composition::Direct => codex_direct_base_instructions_for(PromptVariant::Parity),
            _ => codex_code_mode_base_instructions_template_for(PromptVariant::Parity),
        };
        let expected = |label| match (composition, label) {
            (Composition::Direct, "gpt-6.3") => format!(
                "{}\n\n{}",
                GPT63.trim_end(),
                legacy::codex_direct_tool_paragraph()
            ),
            (_, "gpt-6.3") => format!(
                "{}\n\n{}",
                GPT63.trim_end(),
                legacy::codex_code_mode_tool_paragraph().replace("{names}", "exec_command")
            ),
            (Composition::Direct, "gpt-6") => GPT6_DIRECT.trim_end().to_owned(),
            (_, "gpt-6") => GPT6_NATIVE.trim_end().replace("{names}", "exec_command"),
            _ => base.to_owned(),
        };
        for (model, label, reviewed) in cases {
            assert_eq!(
                codex_prompt_base(model),
                CodexPromptBase { label, reviewed },
                "{model}"
            );
            assert_eq!(
                model_base(base, model, composition, &names),
                expected(label),
                "{model}"
            );
        }
        let legacy = codex_direct_base_instructions_for(PromptVariant::Legacy);
        for model in ["gpt-6.1-sol", "gpt-6.3-astra", "gpt-7-x"] {
            assert_eq!(
                model_base("operator base", model, composition, &names),
                "operator base"
            );
            assert_eq!(model_base(legacy, model, composition, &names), legacy);
        }
    }
}

/// The parity base is the vendored copy plus the Plakous paragraph, with
/// nothing between them and nothing removed from either.
#[test]
fn the_parity_bases_are_the_vendored_copy_plus_the_plakous_paragraph() {
    let direct = codex_direct_base_instructions_for(PromptVariant::Parity);
    assert!(direct.starts_with("You are Codex, a coding agent based on GPT-5."));
    assert!(direct.contains(CODEX_VENDOR_BASE.trim_end()));
    assert!(direct.ends_with(legacy::codex_direct_tool_paragraph()));
    assert!(direct.contains("Use exec_command to inspect the workspace"));
    // One identity claim, from the vendored copy; the tail names the
    // model, and the tool paragraph no longer opens with a third. ("You
    // are producing plain text" in the copied formatting rules is not an
    // identity claim, so the assertion names the claim, not the words.)
    assert_eq!(direct.matches("You are Codex").count(), 1);
    assert!(!direct.contains("You are a precise and proficient coding agent"));
    assert!(direct.contains("**NEVER** use destructive commands"));
    assert!(direct.contains("do not invent tools that are not presented"));
    assert_eq!(
        direct.len(),
        CODEX_VENDOR_BASE.trim_end().len() + 2 + legacy::codex_direct_tool_paragraph().len()
    );
    assert_eq!(direct.len(), 7022);

    let template = codex_code_mode_base_instructions_template_for(PromptVariant::Parity);
    assert!(template.contains(CODEX_VENDOR_BASE.trim_end()));
    assert!(template.contains("{names}"));
    assert!(template.contains(legacy::codex_code_mode_tool_paragraph()));
    assert!(template.ends_with(legacy::codex_code_mode_tool_paragraph()));
    assert!(template.contains("The complete provider-visible tool set is exec and wait."));
    assert!(!template.contains("JSON.parse"));
    assert_eq!(template.matches("You are Codex").count(), 1);
    assert!(!template.contains("You are a precise and proficient coding agent"));
}

/// The legacy variant is the text that shipped, unchanged.
#[test]
fn the_legacy_variant_is_the_short_base() {
    assert_eq!(
        codex_direct_base_instructions_for(PromptVariant::Legacy),
        legacy::PLAKOUS_CODEX_DIRECT_BASE_INSTRUCTIONS
    );
    assert_eq!(
        codex_code_mode_base_instructions_template_for(PromptVariant::Legacy),
        legacy::PLAKOUS_CODEX_CODE_MODE_BASE_INSTRUCTIONS_TEMPLATE
    );
    assert!(
        !codex_direct_base_instructions_for(PromptVariant::Legacy)
            .contains("Working with the user")
    );
}

/// The nested catalog is rendered into whichever variant is selected.
#[test]
fn both_variants_render_the_nested_catalog() {
    let nested = ["exec_command", "write_stdin", "apply_patch", "update_plan"];
    for variant in [PromptVariant::Parity, PromptVariant::Legacy] {
        let rendered = render_codex_code_mode_base_instructions_for(variant, &nested);
        assert!(rendered.contains(
            "nested tools on its tools object: exec_command, write_stdin, apply_patch, update_plan."
        ));
        assert!(!rendered.contains("{names}"));
        assert!(!rendered.contains("read_file"));
    }
    let parity = render_codex_code_mode_base_instructions_for(PromptVariant::Parity, &nested);
    let legacy_render =
        render_codex_code_mode_base_instructions_for(PromptVariant::Legacy, &nested);
    assert!(!parity.contains("JSON.parse(await tools.exec_command"));
    assert!(!legacy_render.contains("JSON.parse(await tools.exec_command"));
    assert!(parity.len() > legacy_render.len());
    // The parity render preserves the legacy tool paragraph after dropping
    // its opening identity sentence, without an observation parsing example.
    assert!(
        parity.contains(
            legacy_render
                .split_once(". ")
                .expect("the legacy paragraph opens with a sentence")
                .1
        )
    );
}
