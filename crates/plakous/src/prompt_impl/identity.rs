//! Product identity lines appended to harness base instructions.

use std::path::Path;

use plakous_model::ReasoningEffort;
#[cfg(test)]
use plakous_tools::{PromptContribution, PromptPin};

/// Genesis environment sentence template; `{root}`, `{cwd}`, `{os}`.
pub const PLAK_PRODUCT_ENVIRONMENT_TEMPLATE: &str = "Workspace root: {root}. cwd: {cwd}. OS: {os}.";

/// Model identity sentence template; `{model}` is the selected model id string.
pub const PLAK_PRODUCT_MODEL_IDENTITY_TEMPLATE: &str = "You are {model}. This turn's prompts/instructions identify you; earlier messages show session/agent history.";

/// Selected reasoning effort sentence template; `{effort}`.
///
/// Codex states the effort it is running at in its turn context. Plakous does
/// the same when the resolved profile names one, and says nothing when it does
/// not, rather than guessing a default the provider may not honour.
pub const PLAK_PRODUCT_EFFORT_TEMPLATE: &str = "Selected reasoning effort: {effort}.";

/// The execution truth, in Plakous's own words.
///
/// The vendored Codex sections (`vendor/codex-prompt`) were written for a
/// harness with a sandbox and an approval flow, and they are copied without
/// edit. This is the sentence that corrects them: it is part of the
/// environment block, so it is stated once, after the base, wherever the base
/// came from. It names no product: §6.2's law is that the product's own
/// identity is chrome for the operator, not a claim made to the model.
///
/// It says only what is true on every route, on every host, at every moment of
/// a session, because it is rendered unconditionally and a model that believes
/// a false containment claim errs in the unsafe direction:
///
/// - It does not promise containment. Process tools carry the operator's full
///   host authority on every supported platform (spec 04 §2.3); the
///   `ProcessContainment` descriptor, not a prompt sentence, is the authority.
/// - It says *by default* nothing pauses a call. A coordination effect raises
///   `EffectDecisionRequired` with an `approval` event the operator answers.
///   Spec 02 §3.2 carries the same qualifier for the same reason.
pub const PLAK_PRODUCT_EXECUTION_POLICY: &str = "This harness runs the tools you call directly against this workspace. By default nothing pauses a call to ask the user first, so read a command before you run it.";

/// Cross-vertical VCS policy; not git/jj/`gh`-specific and not a shell-tool recipe.
pub const PLAK_PRODUCT_VCS_POLICY: &str = "Commit or push only when the user asks.";

/// Always-on working agreements. Topology protocol is not here: the delegation contract
/// retires the topology paragraph on nodes that cannot spawn, so the spawner
/// and assignee paragraphs below are appended only when the node's compiled
/// tools earn them. Do not name tools that are not on the current surface.
pub const PLAK_PRODUCT_WORKING_AGREEMENTS: &str = "Work from tool results: do not claim an effect finished unless the returned result shows it. Do not narrate tool calls; human-facing text is the outcome. Stay inside the asked scope; do not add drive-by features or comments. Follow enrolled project instruction files and in-repo conventions when they exist. You may call independent presented tools together. Do not retry a deterministic invalid call with the same arguments; bounded retries of transient failures and supported polling are different (polling is not a repeated invalid call); after an ambiguous mutating failure, inspect the affected state before retrying. Local reversible work may proceed; hard-to-reverse or shared effects (force-push, history rewrite, broad deletes, dropping data) need an explicit user ask.";

/// Codex-family agreements; the base owns commentary and parallel-call guidance.
pub(crate) const CODEX_WORKING_AGREEMENTS: &str = "Work from tool results: do not claim an effect finished unless the returned result shows it. Stay inside the asked scope; do not add drive-by features or comments. Follow enrolled project instruction files and in-repo conventions when they exist. Do not retry a deterministic invalid call with the same arguments; bounded retries of transient failures and supported polling are different (polling is not a repeated invalid call); after an ambiguous mutating failure, inspect the affected state before retrying. Local reversible work may proceed; hard-to-reverse or shared effects (force-push, history rewrite, broad deletes, dropping data) need an explicit user ask.";

/// The workspace facts the environment sentence states: the resolved root
/// and cwd, and the OS of the execution backend the node's tools run on.
///
/// The OS is the backend's, not this process's: a node whose tools run on a
/// remote runner names the runner's OS (spec 02 §6.2).
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct PromptWorkspace<'a> {
    root: &'a Path,
    cwd: &'a Path,
    operating_system: &'a str,
}

impl<'a> PromptWorkspace<'a> {
    /// Facts for a workspace on a backend whose OS tag is `operating_system`:
    /// the descriptor OS of the backend the node's tools run on.
    #[must_use]
    pub const fn new(root: &'a Path, cwd: &'a Path, operating_system: &'a str) -> Self {
        Self {
            root,
            cwd,
            operating_system,
        }
    }
}

impl std::fmt::Debug for PromptWorkspace<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PromptWorkspace")
            .field("root", &"<redacted>")
            .field("cwd", &"<redacted>")
            .field("operating_system", &self.operating_system)
            .finish()
    }
}

/// One genesis environment sentence from resolved workspace facts.
#[must_use]
pub fn product_environment_sentence(workspace: PromptWorkspace<'_>) -> String {
    PLAK_PRODUCT_ENVIRONMENT_TEMPLATE
        .replace("{root}", &workspace.root.display().to_string())
        .replace("{cwd}", &workspace.cwd.display().to_string())
        .replace("{os}", workspace.operating_system)
}

/// The word the environment block uses for a resolved reasoning effort.
///
/// One site, in the crate that owns model-visible wording, so the effort
/// sentence reads the same on every route. A token budget is spelled out
/// rather than reduced to a level it does not correspond to.
#[must_use]
pub fn product_effort_label(effort: ReasoningEffort) -> String {
    match effort {
        ReasoningEffort::Low => "low".to_owned(),
        ReasoningEffort::Medium => "medium".to_owned(),
        ReasoningEffort::High => "high".to_owned(),
        ReasoningEffort::XHigh => "xhigh".to_owned(),
        ReasoningEffort::Max => "max".to_owned(),
        ReasoningEffort::Ultra => "ultra".to_owned(),
        ReasoningEffort::None => "none".to_owned(),
        ReasoningEffort::TokenBudget(budget) => format!("a {budget}-token budget"),
        _ => "unspecified".to_owned(),
    }
}

/// The identity tail, spec 02 §6.2: environment, model, effort, containment,
/// and the commit rule.
///
/// `selected_effort` is the reasoning effort the resolved profile asked for,
/// rendered as its own sentence when there is one. This is Plakous's answer to
/// Codex's turn context: the same facts, in Plakous's words, written once.
#[must_use]
pub fn product_identity_tail(
    workspace: PromptWorkspace<'_>,
    selected_model: &str,
    selected_effort: Option<&str>,
) -> String {
    let mut tail = product_environment_sentence(workspace);
    tail.push('\n');
    tail.push_str(&PLAK_PRODUCT_MODEL_IDENTITY_TEMPLATE.replace("{model}", selected_model));
    if let Some(effort) = selected_effort {
        tail.push('\n');
        tail.push_str(&PLAK_PRODUCT_EFFORT_TEMPLATE.replace("{effort}", effort));
    }
    tail.push('\n');
    tail.push_str(PLAK_PRODUCT_EXECUTION_POLICY);
    tail.push('\n');
    tail.push_str(PLAK_PRODUCT_VCS_POLICY);
    tail
}

/// Environment plus model identity block appended after the family/PTC base.
///
/// The retired two-step order; the pins compare `PromptPlan::assemble` against
/// it so the one-step assembly is proven to write the same bytes.
#[cfg(test)]
#[must_use]
pub fn product_target_identity_block(
    workspace: PromptWorkspace<'_>,
    selected_model: &str,
    selected_effort: Option<&str>,
    contributions: &[PromptContribution],
) -> String {
    let mut block = format!(
        "{}\n\n{}",
        product_identity_tail(workspace, selected_model, selected_effort),
        PLAK_PRODUCT_WORKING_AGREEMENTS
    );
    for contribution in contributions {
        block.push_str("\n\n");
        block.push_str(contribution.text());
    }
    block
}

/// Every model-visible string this module owns.
#[cfg(test)]
pub static IDENTITY_PROMPT_PINS: &[PromptPin] = &[
    PromptPin::new(
        "identity.product_environment_template",
        PLAK_PRODUCT_ENVIRONMENT_TEMPLATE,
        "3d61e11cfdf329f296b0d4f5f852839f83475c6952d497f83ccbb328567e6679",
    ),
    PromptPin::new(
        "identity.product_model_identity_template",
        PLAK_PRODUCT_MODEL_IDENTITY_TEMPLATE,
        "4a939b1689cbe31ac72cb4b876217eacb4c418add8974d29134dfce0c848155a",
    ),
    PromptPin::new(
        "identity.product_effort_template",
        PLAK_PRODUCT_EFFORT_TEMPLATE,
        "dab64b2dd79b437e84d76942281dc36617a59d31989dc53443f7e0d2577eab88",
    ),
    PromptPin::new(
        "identity.product_execution_policy",
        PLAK_PRODUCT_EXECUTION_POLICY,
        "bf98ce0dacbd179be05381ca734fcfd6465fefcab9e2504ac373055d352bcd34",
    ),
    PromptPin::new(
        "identity.product_vcs_policy",
        PLAK_PRODUCT_VCS_POLICY,
        "c15e58dceddec14657265bc5e4dd1da3e83851e2140e8885b768107c99acc2b1",
    ),
    PromptPin::new(
        "identity.codex_working_agreements",
        CODEX_WORKING_AGREEMENTS,
        "1f45e05ce98c7a4cc9cb042f7e2c011ec3cebae17b0b5d50e4b790b91577ed75",
    ),
    PromptPin::new(
        "identity.product_working_agreements",
        PLAK_PRODUCT_WORKING_AGREEMENTS,
        "76efc1fa953e4b4115e756bf19a581de31a2006f9c3711271450804faa8df212",
    ),
];

#[cfg(all(test, feature = "coding-tools"))]
#[allow(clippy::expect_used, reason = "unit tests may assert with expect")]
mod tests;
