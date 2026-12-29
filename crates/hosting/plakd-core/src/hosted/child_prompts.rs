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

/// Where a child works, as its Start names it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChildWorkspace<'a> {
    /// Its parent's live checkout at this path, shared.
    Shared(&'a str),
    /// Its own fork of its parent's state at this path.
    Fork(&'a str),
    /// A directory the spawn named, on another paired runner when `machine`
    /// names one.
    Directory {
        /// The paired runner, when it is not the parent's.
        machine: Option<&'a str>,
        /// The directory.
        path: &'a str,
    },
}

/// Child Start; `{template}`, `{tier}`, `{workspace_line}`, `{description}`,
/// `{prompt}`, `{result}` and `{tier_line}`.
pub const PLAK_CHILD_ASSIGNMENT_START_TEMPLATE: &str = "Template: {template}\nTier: {tier}\n{workspace_line}Description: {description}\nPrompt: {prompt}\n\n{result}\n\n{tier_line}";

/// The result section of a child with no output schema: its final message
/// is what its parent receives.
pub const PLAK_CHILD_RESULT_FREEFORM: &str = "When the assignment is done, end your turn with a final message that states the result: that message is what your parent receives. Wait for any child you started before you finish; children still running when you finish are closed.";

/// The result section of a Direct child with an output schema; `{schema}`.
pub const PLAK_CHILD_RESULT_SCHEMA_DIRECT: &str = "Result schema:\n{schema}\n\nWhen the assignment is done, call submit_result with the result object as its arguments, then end your turn. If it refuses the result, fix the object and call it again. Wait for any child you started before you finish; children still running when you finish are closed.";

/// The result section of a JavaScript Code Mode child with an output
/// schema; `{schema}`.
pub const PLAK_CHILD_RESULT_SCHEMA_CODE_MODE_JS: &str = "Result schema:\n{schema}\n\nWhen the assignment is done, run await tools.submit_result({...}) in a cell with the result object as its argument, then end your turn. If it refuses the result, fix the object and call it again. Wait for any child you started before you finish; children still running when you finish are closed.";

/// The result section of a Python Code Mode child with an output schema:
/// nested tools take keyword arguments; `{schema}`.
pub const PLAK_CHILD_RESULT_SCHEMA_CODE_MODE_PY: &str = "Result schema:\n{schema}\n\nWhen the assignment is done, run await submit_result(field=value, ...) in a cell with the result object's fields as keyword arguments, then end your turn. If it refuses the result, fix the fields and call it again. Wait for any child you started before you finish; children still running when you finish are closed.";

/// The workspace line of a child sharing its parent's checkout; `{path}`.
pub const PLAK_CHILD_WORKSPACE_SHARED: &str =
    "Workspace: {path} (your parent's checkout, shared)\n";

/// The workspace line of a forked child; `{path}`.
pub const PLAK_CHILD_WORKSPACE_FORK: &str = "Workspace: {path} (your own fork)\n";

/// The workspace line of a child in a named directory; `{path}`.
pub const PLAK_CHILD_WORKSPACE_DIRECTORY: &str = "Workspace: {path}\n";

/// The machine line of a child on another paired runner; `{machine}`.
pub const PLAK_CHILD_MACHINE_LINE: &str = "Machine: {machine}\n";

/// `read_only` closer in the parent's checkout.
pub const PLAK_CHILD_TIER_LINE_READ_ONLY: &str = "Your tier is read_only: you share the parent's live checkout. Process tools are allowed. File-writing tools are not presented; report rather than edit. Other agents may be working in this checkout; treat concurrent changes as owned by their authors and do not overwrite them. Use message_agent to coordinate.";

/// `read_only` closer in its own fork.
pub const PLAK_CHILD_TIER_LINE_READ_ONLY_FORK: &str = "Your tier is read_only: the workspace above is your own snapshot copy of the parent's state. Process tools are allowed. File-writing tools are not presented; report rather than edit. The copy is thrown away unless the parent adopts work from it.";

/// `read_only` closer in a named directory.
pub const PLAK_CHILD_TIER_LINE_READ_ONLY_DIRECTORY: &str = "Your tier is read_only: you work in the directory above, not in your parent's checkout. Process tools are allowed. File-writing tools are not presented; report rather than edit.";

/// `mutate` closer in the parent's checkout.
pub const PLAK_CHILD_TIER_LINE_MUTATE: &str = "Your tier is mutate: you share the parent's live checkout. File and process tools are allowed. Other agents may be working here; give them file-disjoint work or run writers in sequence. Treat concurrent changes as owned by their authors and do not overwrite them.";

/// `mutate` closer in its own fork.
pub const PLAK_CHILD_TIER_LINE_MUTATE_FORK: &str = "Your tier is mutate: the workspace above is your own fork of the parent's state. File and process tools are allowed, and nothing you write reaches the parent until it adopts your work from this fork.";

/// `mutate` closer in a named directory.
pub const PLAK_CHILD_TIER_LINE_MUTATE_DIRECTORY: &str = "Your tier is mutate: you work in the directory above, not in your parent's checkout. File and process tools are allowed; what you write stays there for your parent to inspect.";

/// The one tier line a child's Start prompt closes with.
#[must_use]
pub const fn child_tier_line(tier: AgentTier, workspace: ChildWorkspace<'_>) -> &'static str {
    match (tier, workspace) {
        (AgentTier::Mutate, ChildWorkspace::Shared(_)) => PLAK_CHILD_TIER_LINE_MUTATE,
        (AgentTier::Mutate, ChildWorkspace::Fork(_)) => PLAK_CHILD_TIER_LINE_MUTATE_FORK,
        (AgentTier::Mutate, ChildWorkspace::Directory { .. }) => {
            PLAK_CHILD_TIER_LINE_MUTATE_DIRECTORY
        }
        // The vocabulary's `execute` has no spawn tier of its own any more;
        // it reads as `read_only`.
        (_, ChildWorkspace::Shared(_)) => PLAK_CHILD_TIER_LINE_READ_ONLY,
        (_, ChildWorkspace::Fork(_)) => PLAK_CHILD_TIER_LINE_READ_ONLY_FORK,
        (_, ChildWorkspace::Directory { .. }) => PLAK_CHILD_TIER_LINE_READ_ONLY_DIRECTORY,
    }
}

/// Prefix appended when a Start prompt includes a mail body after the assignment brief.
pub const PLAK_CHILD_ASSIGNMENT_MESSAGE_PREFIX: &str = "\n\nMessage:\n";

/// Opens a message the user wrote to a sub-agent; their words follow.
pub const PLAK_USER_MESSAGE_LEAD: &str =
    "The user wrote to you directly, not through the agent that started you:\n\n";

/// The most characters of the user's message its notice includes whole.
const USER_MESSAGE_WHOLE: usize = 500;
/// The first and last characters the notice keeps of a longer one.
const USER_MESSAGE_ENDS: (usize, usize) = (300, 150);

/// The user's message as its notice quotes it: whole, or its two ends and
/// how many characters were left out between them.
#[must_use]
pub fn cut_user_message(words: &str) -> String {
    let count = words.chars().count();
    if count <= USER_MESSAGE_WHOLE {
        return words.to_owned();
    }
    let (first, last) = USER_MESSAGE_ENDS;
    let head: String = words.chars().take(first).collect();
    let tail: String = words.chars().skip(count - last).collect();
    format!(
        "{head} [… {} characters left out …] {tail}",
        count - first - last
    )
}

/// What the agent that started `agent` reads after the user wrote to it.
#[must_use]
pub fn user_message_notice(agent: &str, quoted: &str) -> String {
    format!(
        "The user wrote this to your sub-agent {agent}. {agent} has it already. It is for your \
         information only: do not answer it, pass it on or act on it.\n\n{quoted}"
    )
}

/// First submit harness nudge to a schema-bound child that ended its turn
/// without `submit_result`; `{schema}`.
pub const PLAK_CHILD_SUBMIT_NUDGE_REMINDER_TEMPLATE: &str = "Your previous turn ended without calling submit_result, so your parent has no result yet. Call submit_result once (directly if it is a top-level tool; otherwise inside a cell) with a result object matching this schema, then end your turn.\n\nResult schema:\n{schema}";

/// The corrective round for a child that ended its turn while its own
/// subagents still run; `{agents}`.
pub const PLAK_CHILD_LIVE_SUBAGENTS_NUDGE_TEMPLATE: &str = "Your previous turn ended while your subagents {agents} are still working, so your assignment is not finished. Wait for them with wait_agents and use their results, or stop the ones you no longer need with stop_agent, then finish your assignment. If you keep ending your turn with subagents still working, they are closed.";

/// The host's note on a re-task of a child whose previous attempt ended
/// needing recovery.
pub const PLAK_CHILD_REOPENED_AFTER_RECOVERY_NOTE: &str = "Host note: your previous attempt stopped needing recovery. The outcome of its last tool call is unknown and the host did not run it again. Inspect whatever that call may have changed before you continue.";

/// Second submit harness nudge; `{schema}`.
pub const PLAK_CHILD_SUBMIT_NUDGE_FORCE_TEMPLATE: &str = "Required: call submit_result now (top-level tool, or inside a cell when that is the only callable path) with a schema-valid result object. Ending this turn without it ends the assignment as completed_without_submission.\n\nResult schema:\n{schema}";

/// The result section a composition renders; `None` schema is freeform.
#[must_use]
pub fn child_result_section(kind: ChildAssignmentStartKind, schema: Option<&str>) -> String {
    let Some(schema) = schema else {
        return PLAK_CHILD_RESULT_FREEFORM.to_owned();
    };
    match kind {
        ChildAssignmentStartKind::Direct => PLAK_CHILD_RESULT_SCHEMA_DIRECT,
        ChildAssignmentStartKind::CodeModeJs => PLAK_CHILD_RESULT_SCHEMA_CODE_MODE_JS,
        ChildAssignmentStartKind::CodeModePy => PLAK_CHILD_RESULT_SCHEMA_CODE_MODE_PY,
    }
    .replace("{schema}", schema)
}

/// One child's Start prompt, rendered from its parts.
#[derive(Clone, Copy, Debug)]
pub struct ChildAssignmentStart<'a> {
    /// The composition the child's tools are presented in.
    pub kind: ChildAssignmentStartKind,
    /// The template card name the child was spawned from.
    pub template: &'a str,
    /// The child's tier.
    pub tier: AgentTier,
    /// The spawn description; the template name stands in when it is empty.
    pub description: &'a str,
    /// The assignment prompt.
    pub prompt: &'a str,
    /// The result schema; `None` when the child's final message is its
    /// result.
    pub schema: Option<&'a str>,
    /// Where the child works.
    pub workspace: ChildWorkspace<'a>,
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
        let workspace_line = match self.workspace {
            ChildWorkspace::Shared(path) => PLAK_CHILD_WORKSPACE_SHARED.replace("{path}", path),
            ChildWorkspace::Fork(path) => PLAK_CHILD_WORKSPACE_FORK.replace("{path}", path),
            ChildWorkspace::Directory { machine, path } => {
                let machine = machine.map_or_default(|machine| {
                    PLAK_CHILD_MACHINE_LINE.replace("{machine}", machine)
                });
                machine + &PLAK_CHILD_WORKSPACE_DIRECTORY.replace("{path}", path)
            }
        };
        let mut body = PLAK_CHILD_ASSIGNMENT_START_TEMPLATE
            .replace("{template}", self.template)
            .replace("{tier}", self.tier.as_str())
            .replace("{workspace_line}", &workspace_line)
            .replace("{tier_line}", child_tier_line(self.tier, self.workspace))
            .replace("{description}", description)
            .replace("{prompt}", self.prompt)
            .replace("{result}", &child_result_section(self.kind, self.schema));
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
    /// First nudge after a turn that ended without `submit_result`.
    Reminder,
    /// Second nudge: submit now.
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

    /// Renders the nudge for one result schema.
    #[must_use]
    pub fn render(self, schema: &str) -> String {
        self.template().replace("{schema}", schema)
    }
}

#[cfg(test)]
mod tests;
