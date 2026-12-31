//! Command effects carried by the object protocol's outbox. These are not
//! a second dispatch queue: the immutable tree intent is the source of the
//! body, and the transport owns sequencing, redelivery and receipt order.

use serde::{Deserialize, Serialize};

use crate::hosted::sessions::{RunnerDisplay, SessionNode, projector::SubmissionKind};
use crate::orchestration::tree::{AgentCommand, NodeLineId};
use plakd_wire_types::CompositionSelection;
use plakous::sessions::SessionLocator;

/// Root metadata used by Tree. Home owns later title and archive overrides.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRow {
    pub(crate) id: String,
    pub(crate) revision: u64,
    pub(crate) create_operation_id: String,
    pub(crate) workspace_root: String,
    pub(crate) workspace_identity: String,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    pub(crate) title: Option<String>,
    pub(crate) locator: Option<SessionLocator>,
    pub(crate) composition: CompositionSelection,
    pub(crate) node: SessionNode,
    pub(crate) runner: Option<RunnerDisplay>,
    pub(crate) archived: bool,
}

/// Most characters of the first message a listed title keeps.
const TITLE_CHARS: usize = 80;

/// The title of a session without a user's own: the start of its first
/// message on one line, cut at a word, with credentials redacted. `None` for
/// a blank message.
pub(crate) fn listed_title(message: &str) -> Option<String> {
    // Whole, since a cut can leave the start of a credential that no rule knows.
    let message = plakous::tools::preview_redaction::text(message);
    let mut title = String::new();
    let mut room = TITLE_CHARS;
    for word in message
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
    {
        let size = word.chars().count() + usize::from(!title.is_empty());
        if size > room {
            if title.is_empty() {
                title.extend(word.chars().take(TITLE_CHARS));
            }
            title.push('…');
            break;
        }
        if !title.is_empty() {
            title.push(' ');
        }
        title.push_str(word);
        room -= size;
    }
    (!title.is_empty()).then_some(title)
}

/// The exact command body for a coordinator-to-line effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEffect {
    /// The bound line; never re-resolve it to the node's current head on replay.
    pub line_id: NodeLineId,
    /// The exact line checkpoint known when the command was staged.
    pub expected_locator: Option<String>,
    /// The recipient attempt, as a receiver expectation. Roots have none.
    pub expected_attempt: Option<crate::orchestration::protocol::AttemptId>,
    /// The immutable tree command, before its feed records any disposition.
    pub command: AgentCommand,
    /// The root submission, if this is a product root batch.
    pub root: Option<RootCommandSubmission>,
}

/// The product-side identity of a root command effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootCommandSubmission {
    /// The product session that admitted the submission.
    pub session_id: String,
    /// The runtime command the submission carries.
    pub kind: SubmissionKind,
    /// The exact turn targeted by a steer, if any.
    pub target_turn_id: Option<String>,
    /// What the command does to the line's paused queue, when not the usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueStep>,
}

/// How a root command treats the follow-ups a paused queue holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueStep {
    /// Joins the held follow-ups, also as the first of them.
    Hold,
    /// Runs ahead of the held follow-ups, which then run after it.
    Resume,
}

/// Results of dispatch distinct from the eventual terminal turn result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectOutcome {
    /// The line admitted the command, including an exact duplicate.
    Accepted,
    /// The line definitively did not admit the command.
    Rejected,
    /// The outcome is unresolved; another identity must not retry it. The
    /// receipt is terminal: a later outcome for the same effect is refused.
    OutcomeUnknown,
}

/// The protocol identity of the line object an effect is addressed to.
#[must_use]
pub fn line_object(line: &NodeLineId) -> String {
    format!("line:{}", line.as_str())
}
