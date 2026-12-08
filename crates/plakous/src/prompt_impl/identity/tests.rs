use super::*;
use crate::prompt_impl::surface_fixture::earned_contributions;
use plakous_tools::CodingPresentation;
use std::path::Path;

#[test]
fn product_environment_template_is_stable() {
    assert!(PLAK_PRODUCT_ENVIRONMENT_TEMPLATE.starts_with("Workspace root:"));
}

#[test]
fn product_environment_sentence_uses_paths_and_os() {
    let sentence = product_environment_sentence(PromptWorkspace::new(
        Path::new("/repo"),
        Path::new("/repo/src"),
        std::env::consts::OS,
    ));
    assert!(sentence.contains("Workspace root: /repo"));
    assert!(sentence.contains("cwd: /repo/src"));
    assert!(sentence.contains(&format!("OS: {}.", std::env::consts::OS)));
    assert!(!sentence.starts_with(' '));
}

/// A node whose tools run on a remote runner names the runner's OS, whatever
/// OS renders the prompt.
#[test]
fn product_environment_sentence_names_the_backend_os() {
    for os in ["linux", "macos"] {
        let workspace = PromptWorkspace::new(Path::new("/repo"), Path::new("/repo"), os);
        assert_eq!(
            product_environment_sentence(workspace),
            format!("Workspace root: /repo. cwd: /repo. OS: {os}.")
        );
        let tail = product_identity_tail(workspace, "gpt-5", None);
        assert!(tail.starts_with(&format!("Workspace root: /repo. cwd: /repo. OS: {os}.\n")));
    }
}

#[test]
fn product_model_identity_template_is_stable() {
    assert!(PLAK_PRODUCT_MODEL_IDENTITY_TEMPLATE.starts_with("You are {model}"));
}

#[test]
fn product_target_identity_block_joins_environment_model_and_vcs() {
    let leaf = product_target_identity_block(
        PromptWorkspace::new(
            Path::new("/repo"),
            Path::new("/repo/src"),
            std::env::consts::OS,
        ),
        "gpt-5",
        Some("high"),
        &earned_contributions(CodingPresentation::Codex, &["submit_result"]),
    );
    assert!(leaf.starts_with("Workspace root: /repo"));
    assert!(leaf.contains("\nYou are gpt-5."));
    assert!(leaf.contains("This turn's prompts/instructions identify you"));
    assert!(leaf.contains(PLAK_PRODUCT_VCS_POLICY));
    assert!(leaf.contains(PLAK_PRODUCT_WORKING_AGREEMENTS));
    assert_eq!(leaf.matches(PLAK_PRODUCT_VCS_POLICY).count(), 1);
    assert!(!PLAK_PRODUCT_WORKING_AGREEMENTS.contains("Workspace root:"));
    assert!(!PLAK_PRODUCT_WORKING_AGREEMENTS.contains("Commit or push"));
    assert!(!PLAK_PRODUCT_WORKING_AGREEMENTS.contains("task_apply"));
    assert!(!PLAK_PRODUCT_WORKING_AGREEMENTS.contains("lead with the answer"));
    assert!(
        PLAK_PRODUCT_WORKING_AGREEMENTS
            .contains("You may call independent presented tools together")
    );
}

#[test]
fn product_working_agreements_are_stable() {
    assert!(PLAK_PRODUCT_WORKING_AGREEMENTS.starts_with("Work from tool results:"));
    assert!(
        PLAK_PRODUCT_WORKING_AGREEMENTS
            .contains("Do not retry a deterministic invalid call with the same arguments")
    );
    for retired in [
        "merge_workspace",
        "write_effect",
        "workspace_mode",
        "immediately",
        "until it settles",
        "does not merge worktrees",
        "rejects mail",
    ] {
        assert!(
            !PLAK_PRODUCT_WORKING_AGREEMENTS.contains(retired),
            "{retired} in the working agreements"
        );
    }
}
