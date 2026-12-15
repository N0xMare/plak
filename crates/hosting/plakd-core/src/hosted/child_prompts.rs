//! Child assignment Start prompts and submit harness nudges.

use plakous::prompts::vocabulary::{AgentTier, Composition};

/// Which child Start template to use from a resolved composition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChildAssignmentStartKind {
    /// `submit_result` is a presented tool the child calls directly.
    Direct,
    /// `submit_result` is reached as `tools.submit_result` inside a
    /// JavaScript cell.
    CodeModeJs,
    /// `submit_result` is reached as a keyword call inside a Python cell.
    CodeModePy,
}

impl ChildAssignmentStartKind {
    /// The Start template one composition's children are given.
    #[must_use]
    pub const fn from_composition(composition: Composition) -> Self {
        match composition {
            Composition::Direct => Self::Direct,
            Composition::CodeModeJs => Self::CodeModeJs,
            Composition::CodeModePy => Self::CodeModePy,
        }
    }
}

/// Direct child genesis Start; `{template}`, `{tier}`, `{description}`, `{prompt}`, `{turn_token}`, `{schema}`, `{workspace_line}`, `{tier_line}`.
pub const PLAK_CHILD_ASSIGNMENT_START_TEMPLATE_DIRECT: &str = "Template: {template}\nTier: {tier}\n{workspace_line}Description: {description}\nPrompt: {prompt}\nTurn token: {turn_token}\n\nAssignment output schema:\n{schema}\n\nCall submit_result with this turn_token and schema-valid output_json, then stop; retry only if the tool result says the draft was rejected; after a committed receipt, do not submit another result. Do not answer the assignment in assistant text. Ending a turn without submit_result while nothing you started is running ends as completed_without_submission after reminders, not a successful assignment; do not treat the last assistant text as a result. {tier_line}";

/// JavaScript Code Mode child genesis Start.
pub const PLAK_CHILD_ASSIGNMENT_START_TEMPLATE_CODE_MODE_JS: &str = "The only success path is await tools.submit_result({turn_token: {turn_token}, output_json: \"<JSON string>\"}) matching the schema below; do not answer in assistant text.\n\nTemplate: {template}\nTier: {tier}\n{workspace_line}Description: {description}\nPrompt: {prompt}\nTurn token: {turn_token}\n\nAssignment output schema:\n{schema}\n\nEnding a turn without submit_result while nothing you started is running ends as completed_without_submission after reminders; do not treat assistant text as a result. {tier_line}";

/// Python Code Mode child genesis Start: nested tools take keyword
/// arguments.
pub const PLAK_CHILD_ASSIGNMENT_START_TEMPLATE_CODE_MODE_PY: &str = "The only success path is await submit_result(turn_token={turn_token}, output_json=\"<JSON string>\") matching the schema below; do not answer in assistant text.\n\nTemplate: {template}\nTier: {tier}\n{workspace_line}Description: {description}\nPrompt: {prompt}\nTurn token: {turn_token}\n\nAssignment output schema:\n{schema}\n\nEnding a turn without submit_result while nothing you started is running ends as completed_without_submission after reminders; do not treat assistant text as a result. {tier_line}";

/// Prefix for the workspace line when the child owns its own copy (snapshot or fork); `{path}` is the POSIX path.
pub const PLAK_CHILD_ASSIGNMENT_WORKSPACE_LINE_TEMPLATE: &str = "Workspace: {path}\n";

/// `read_only` inherit closer: shared checkout, shell allowed, no file writes.
pub const PLAK_CHILD_TIER_LINE_READ_ONLY: &str = "Your tier is read_only: you share the parent's live checkout. Process tools are allowed. File-writing tools are not presented; report rather than edit. Other agents may be working in this checkout; treat concurrent changes as owned by their authors and do not overwrite them. Use list_agents and send_agent_message to coordinate. adopt_candidate and discard_workspace stay valid when presented.";

/// `read_only` isolated closer: own snapshot copy.
pub const PLAK_CHILD_TIER_LINE_READ_ONLY_ISOLATED: &str = "Your tier is read_only: the workspace above is your own snapshot copy of the parent's state. Process tools are allowed. File-writing tools are not presented; report rather than edit. The copy is thrown away unless the parent adopts a candidate sealed from it.";

/// `execute` inherit closer.
pub const PLAK_CHILD_TIER_LINE_EXECUTE: &str = "Your tier is execute: you share the parent's live checkout. Process tools are allowed. File-writing tools are not presented. Other agents may be working here; treat concurrent changes as owned by their authors and do not overwrite them.";

/// `mutate` inherit closer.
pub const PLAK_CHILD_TIER_LINE_MUTATE: &str = "Your tier is mutate: you share the parent's live checkout. File and process tools are allowed. Other agents may be working here; give them file-disjoint work or run writers in sequence. Treat concurrent changes as owned by their authors and do not overwrite them.";

/// `execute` isolated closer: own snapshot copy.
pub const PLAK_CHILD_TIER_LINE_EXECUTE_ISOLATED: &str = "Your tier is execute: the workspace above is your own snapshot copy of the parent's state. Process tools are allowed. File-writing tools are not presented. The copy is thrown away unless the parent adopts a candidate sealed from it.";

/// `mutate` isolated closer: own fork.
pub const PLAK_CHILD_TIER_LINE_MUTATE_ISOLATED: &str = "Your tier is mutate: the workspace above is your own fork of the parent's state. File and process tools are allowed, and nothing you write reaches the parent until it adopts a candidate sealed from this fork.";

/// The one tier line a child's Start prompt closes with.
#[must_use]
pub const fn child_tier_line(tier: AgentTier, isolated: bool) -> &'static str {
    match (tier, isolated) {
        (AgentTier::ReadOnly, false) => PLAK_CHILD_TIER_LINE_READ_ONLY,
        (AgentTier::ReadOnly, true) => PLAK_CHILD_TIER_LINE_READ_ONLY_ISOLATED,
        (AgentTier::Execute, false) => PLAK_CHILD_TIER_LINE_EXECUTE,
        (AgentTier::Execute, true) => PLAK_CHILD_TIER_LINE_EXECUTE_ISOLATED,
        (AgentTier::Mutate, false) => PLAK_CHILD_TIER_LINE_MUTATE,
        (AgentTier::Mutate, true) => PLAK_CHILD_TIER_LINE_MUTATE_ISOLATED,
    }
}

/// Prefix appended when a Start prompt includes a mail body after the assignment brief.
pub const PLAK_CHILD_ASSIGNMENT_MESSAGE_PREFIX: &str = "\n\nMessage:\n";

/// First submit harness nudge after `completed_without_submission`; `{turn_token}`, `{schema}`.
pub const PLAK_CHILD_SUBMIT_NUDGE_REMINDER_TEMPLATE: &str = "Your previous turn completed without calling submit_result. Assignment output is not the last assistant text. Call submit_result exactly once (directly if it is a top-level tool; otherwise as a nested call inside a cell, the only callable path for nested tools) with turn_token={turn_token} and output_json matching this schema, then stop.\n\nAssignment output schema:\n{schema}";

/// Second submit harness nudge forcing `submit_result`; `{turn_token}`, `{schema}`.
pub const PLAK_CHILD_SUBMIT_NUDGE_FORCE_TEMPLATE: &str = "Required: call submit_result now (top-level tool, or nested inside a cell when that is the only callable path) with turn_token={turn_token} and schema-valid output_json. Do not write a final assistant answer. Ending the turn without submit_result while nothing you started is running is completed_without_submission.\n\nAssignment output schema:\n{schema}";

/// The fixed instruction of a host wake turn on a parked child. Process
/// notices and the coalesced mail batch follow it.
pub const PLAK_CHILD_WAKE_PROMPT: &str = "Work you were waiting on changed while you were idle. Continue the assignment; call submit_result when it is done, or end the turn if only waiting remains.";

/// The Start template for one child composition.
#[must_use]
pub fn child_assignment_start_template(kind: ChildAssignmentStartKind) -> &'static str {
    match kind {
        ChildAssignmentStartKind::Direct => PLAK_CHILD_ASSIGNMENT_START_TEMPLATE_DIRECT,
        ChildAssignmentStartKind::CodeModeJs => PLAK_CHILD_ASSIGNMENT_START_TEMPLATE_CODE_MODE_JS,
        ChildAssignmentStartKind::CodeModePy => PLAK_CHILD_ASSIGNMENT_START_TEMPLATE_CODE_MODE_PY,
    }
}

/// One child's genesis Start prompt, rendered from its parts.
///
/// The substitution list used to live at the assembly site as an eight-call
/// `replace` chain, so a missing field was a `{placeholder}` in a model-visible
/// prompt. Naming the parts makes the template's contract checkable.
#[derive(Clone, Copy, Debug)]
pub struct ChildAssignmentStart<'a> {
    /// Which composition's Start template to render.
    pub kind: ChildAssignmentStartKind,
    /// The template card name the child was spawned from.
    pub template: &'a str,
    /// Capability ceiling for the closer; isolation comes from `workspace_path`.
    pub tier: AgentTier,
    /// The spawn description; the template name stands in when it is empty.
    pub description: &'a str,
    /// The assignment prompt.
    pub prompt: &'a str,
    /// The assignment output schema, rendered verbatim.
    pub schema: &'a str,
    /// The token `submit_result` must echo.
    pub turn_token: u64,
    /// The child's own workspace copy, when it has one.
    pub workspace_path: Option<&'a str>,
    /// A mail body delivered with the assignment.
    pub message: Option<&'a str>,
}

impl ChildAssignmentStart<'_> {
    /// Renders the Start prompt.
    #[must_use]
    pub fn render(&self) -> String {
        let description = if self.description.is_empty() {
            self.template
        } else {
            self.description
        };
        let workspace_line = self.workspace_path.map_or_default(|path| {
            PLAK_CHILD_ASSIGNMENT_WORKSPACE_LINE_TEMPLATE.replace("{path}", path)
        });
        let mut body = child_assignment_start_template(self.kind)
            .replace("{template}", self.template)
            .replace("{tier}", self.tier.as_str())
            .replace("{workspace_line}", &workspace_line)
            .replace(
                "{tier_line}",
                child_tier_line(self.tier, self.workspace_path.is_some()),
            )
            .replace("{description}", description)
            .replace("{prompt}", self.prompt)
            .replace("{turn_token}", &self.turn_token.to_string())
            .replace("{schema}", self.schema);
        if let Some(mail) = self.message {
            body.push_str(PLAK_CHILD_ASSIGNMENT_MESSAGE_PREFIX);
            body.push_str(mail);
        }
        body
    }
}

/// The two submit nudges, in escalation order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitNudge {
    /// First nudge after a turn that completed without `submit_result`.
    Reminder,
    /// Second nudge: no final assistant answer, submit now.
    Force,
}

impl SubmitNudge {
    /// The nudge for one escalation count; anything past the first forces.
    #[must_use]
    pub const fn after(nudge: u8) -> Self {
        if nudge <= 1 {
            Self::Reminder
        } else {
            Self::Force
        }
    }

    /// The template this nudge renders.
    #[must_use]
    pub const fn template(self) -> &'static str {
        match self {
            Self::Reminder => PLAK_CHILD_SUBMIT_NUDGE_REMINDER_TEMPLATE,
            Self::Force => PLAK_CHILD_SUBMIT_NUDGE_FORCE_TEMPLATE,
        }
    }

    /// Renders the nudge for one turn token and assignment schema.
    #[must_use]
    pub fn render(self, turn_token: u64, schema: &str) -> String {
        self.template()
            .replace("{turn_token}", &turn_token.to_string())
            .replace("{schema}", schema)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit tests may assert with expect")]
mod tests;

/// A new instruction turn on the same assignment after a committed transient failure.
#[derive(Clone, Copy, Debug)]
pub struct TransientResume<'a> {
    /// Sanitized canonical failure text, not a reconstructed provider request.
    pub failure: &'a str,
}

impl TransientResume<'_> {
    /// Continues completed work without replaying actions or changing the result token.
    #[must_use]
    pub fn render(self) -> String {
        PLAK_CHILD_TRANSIENT_RESUME_TEMPLATE.replace("{failure}", self.failure)
    }
}

/// The instruction of a continuation turn after the host running the
/// child was lost, mid-turn or while it waited between turns (an owner-lost interrupt the operator resumed, or
/// one `resume_after_loss = "continue"` resumes).
pub const PLAK_CHILD_LOSS_RESUME_TEMPLATE: &str = "The host running this assignment was lost, which interrupted your work: a turn in progress, or your wait between turns. Continue the same assignment from the last completed step: check what already happened before you act, and do not repeat completed actions. This is a new turn, not a replay of anything that was lost. Keep the same turn_token and result schema; call submit_result when the assignment is done.\nSome tool effects may be uncertain; verify them before repeating any action.";

/// The instruction of a continuation turn after a planned handoff (a
/// reload, a host restart or an upgrade) interrupted the child, mid-turn or
/// while it waited between turns; the new host runs it once by itself.
pub const PLAK_CHILD_HANDOFF_RESUME_TEMPLATE: &str = "The host running this assignment handed it over to a new host, which interrupted your work: a turn in progress, or your wait between turns. Continue the same assignment from the last completed step: check what already happened before you act, and do not repeat completed actions. This is a new turn, not a replay of anything that was interrupted. Keep the same turn_token and result schema; call submit_result when the assignment is done.";

/// Transient continuation instruction; `{failure}` is sanitized canonical text.
pub const PLAK_CHILD_TRANSIENT_RESUME_TEMPLATE: &str = "The previous turn failed: {failure}\n\nContinue the same assignment from the last completed step. Do not repeat completed actions. This is a new turn, not a replay of the failed request. Keep the same turn_token and result schema; call submit_result when the assignment is done.";
