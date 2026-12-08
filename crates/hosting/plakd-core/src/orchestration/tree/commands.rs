//! Runtime command intents and the tree projector's feed cursors (spec 03
//! §14, §14.3).
//!
//! Every runtime command the tree prepares is written here before it is
//! submitted: a root admission's result-mail batch, or a child Start, wake,
//! mail Start, followup or corrective round. The intent fields never change.
//! What became of the command is a view the tree projector derives from the
//! recipient's change feed (`CommandAccepted`, `CommandRejected`, a withheld
//! `TurnTerminal`); withdrawal is the tree's own decision for a command that
//! has no fact.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{ProductAgentTree, TopologyError, TopologyErrorCode};
use crate::orchestration::protocol::AttemptId;

/// The most command intents one tree holds; exhaustion refuses admission
/// rather than evicting an unresolved command (spec 03 §8).
pub const MAX_TREE_COMMANDS: usize = 4096;

/// Which runtime command an intent prepared.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCommandKind {
    /// A root admission's result-mail batch, keyed by the product's command id.
    RootBatch,
    /// A child's first Start.
    Start,
    /// A parked or reopened child's wake.
    Wake,
    /// A Start a mail delivery admitted.
    MailStart,
    /// A followup's Start.
    Followup,
    /// A submit-harness corrective round.
    Corrective,
    /// A new turn continuing after a committed transient model failure.
    Resume,
}

/// What the recipient's feed recorded for a command: a view.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandFact {
    /// `CommandAccepted`: its batch was acknowledged.
    Accepted,
    /// `CommandRejected`: nothing was consumed.
    Rejected,
    /// Accepted, then its turn withheld it before dispatch: the batch went
    /// back to unread.
    Returned,
}

/// One `agent_commands` row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCommand {
    /// The runtime command id.
    pub command_id: String,
    /// The agent whose session the command was submitted to.
    pub recipient: String,
    /// The attempt a child command serves; `None` for a root batch.
    pub attempt_id: Option<AttemptId>,
    /// Which command it is.
    pub kind: AgentCommandKind,
    /// The exact canonical text submitted under the command id.
    pub text: String,
    /// The mail the command's batch carries, in mailbox order.
    pub message_ids: Vec<String>,
    /// The tree withdrew the command before any fact named it (intent).
    pub withdrawn: bool,
    /// What the recipient's feed recorded for it (view).
    pub fact: Option<CommandFact>,
    /// The turn a `CommandAccepted` bound it to (view).
    pub turn_id: Option<String>,
    /// Exact feed sequence of the acceptance, retained in the fact view.
    pub accepted_seq: Option<u64>,
}

impl AgentCommand {
    /// A fresh intent with no fact.
    #[must_use]
    pub fn intent(
        command_id: impl Into<String>,
        recipient: impl Into<String>,
        attempt_id: Option<AttemptId>,
        kind: AgentCommandKind,
        text: impl Into<String>,
        message_ids: Vec<String>,
    ) -> Self {
        Self {
            command_id: command_id.into(),
            recipient: recipient.into(),
            attempt_id,
            kind,
            text: text.into(),
            message_ids,
            withdrawn: false,
            fact: None,
            turn_id: None,
            accepted_seq: None,
        }
    }

    /// The intent fields alone: what a resubmission must match exactly.
    fn same_intent(&self, other: &Self) -> bool {
        self.command_id == other.command_id
            && self.recipient == other.recipient
            && self.attempt_id == other.attempt_id
            && self.kind == other.kind
            && self.text == other.text
            && self.message_ids == other.message_ids
    }

    /// Neither a fact nor a withdrawal has settled it.
    #[must_use]
    pub const fn unresolved(&self) -> bool {
        self.fact.is_none() && !self.withdrawn
    }
}

impl ProductAgentTree {
    pub(crate) fn remove_command_retention_marker(&mut self, command_id: &str) {
        self.operations
            .remove(&format!("plak:behind-retention:{command_id}"));
    }

    /// Writes a command intent before its submission. Writing the same intent
    /// again is a no-op, so a resubmission reuses the stored batch and bytes.
    ///
    /// # Errors
    ///
    /// Refuses a different intent under an existing command id
    /// (`operation_recovery_required`), mail addressed to another agent, and
    /// a tree already holding [`MAX_TREE_COMMANDS`] intents (`capacity`).
    pub fn record_command(&mut self, command: AgentCommand) -> Result<(), TopologyError> {
        if let Some(stored) = self.commands.get(&command.command_id) {
            if stored.same_intent(&command) {
                return Ok(());
            }
            return Err(TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "command id conflicts with a different stored command",
            ));
        }
        if self.commands.len() >= MAX_TREE_COMMANDS {
            return Err(TopologyError::new(
                TopologyErrorCode::Capacity,
                "the tree holds its maximum number of runtime commands",
            ));
        }
        if command
            .message_ids
            .iter()
            .filter_map(|id| self.messages.get(id))
            .any(|mail| mail.to != command.recipient)
        {
            return Err(TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "command batch mail is addressed to another agent",
            ));
        }
        let fresh = AgentCommand {
            withdrawn: false,
            fact: None,
            turn_id: None,
            accepted_seq: None,
            ..command
        };
        self.commands.insert(fresh.command_id.clone(), fresh);
        self.bump();
        Ok(())
    }

    /// One command intent.
    #[must_use]
    pub fn command(&self, command_id: &str) -> Option<&AgentCommand> {
        self.commands.get(command_id)
    }

    /// Every command intent, by command id.
    #[must_use]
    pub const fn commands(&self) -> &BTreeMap<String, AgentCommand> {
        &self.commands
    }

    /// Withdraws a command no fact has settled: its mail stays unread and it
    /// is never submitted again. Returns whether this call withdrew it.
    pub fn withdraw_command(&mut self, command_id: &str) -> bool {
        let Some(command) = self.commands.get_mut(command_id) else {
            return false;
        };
        if !command.unresolved() {
            return false;
        }
        command.withdrawn = true;
        self.remove_command_retention_marker(command_id);
        self.bump();
        true
    }

    /// The tree side of the product-to-tree join at open (spec 03 §14.3):
    /// after open applied the root's feed to its tail, the product names the
    /// command ids of its pending root submissions, and every root batch that
    /// is neither named nor recorded is withdrawn with its mail unread. A
    /// discarded host-wake submission is never named, so its batch goes.
    /// Returns the withdrawn command ids.
    pub fn join_pending_root_commands(&mut self, pending_command_ids: &[String]) -> Vec<String> {
        let root = self.root_agent_id.clone();
        let stale: Vec<String> = self
            .commands
            .values()
            .filter(|command| {
                command.kind == AgentCommandKind::RootBatch
                    && command.recipient == root
                    && command.unresolved()
                    && !pending_command_ids.contains(&command.command_id)
            })
            .map(|command| command.command_id.clone())
            .collect();
        for id in &stale {
            self.withdraw_command(id);
        }
        stale
    }

    /// The last feed sequence the tree projector applied for a runtime
    /// session; 0 before any.
    #[must_use]
    pub fn feed_cursor(&self, session_id: &str) -> u64 {
        self.feed_cursors.get(session_id).copied().unwrap_or(0)
    }

    /// Every feed cursor, by runtime session id.
    #[must_use]
    pub const fn feed_cursors(&self) -> &BTreeMap<String, u64> {
        &self.feed_cursors
    }

    /// Places a session's cursor just below its retained feed, for a tree
    /// that must rebuild from a feed behind its retention (spec 03 §14.1).
    /// Never moves a cursor backwards.
    pub fn seed_feed_cursor(&mut self, session_id: &str, below_retained: u64) {
        let cursor = self.feed_cursors.entry(session_id.to_owned()).or_default();
        if below_retained > *cursor {
            *cursor = below_retained;
            self.bump();
        }
    }
}
