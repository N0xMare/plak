//! Product intents (spec 02 §2.6): what the operator or the product asked
//! for, written before submission, keyed by an identity Plakous already
//! deduplicates on or by a product-local identity, and never moved forward by
//! a runtime outcome.

use plakd_wire_types::v14::RowOrigin;
use serde::{Deserialize, Serialize};

use super::views::{Lane, RowKey, SessionViews};
use super::{ReadActor, ReadItem, ReadPart};
use crate::hosted::projection_text::split_child_mail;
use crate::hosted::sessions::TranscriptRow;
use crate::orchestration::tree::without_account_notice;

/// Which command a submission carries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionKind {
    /// A queued item started a root turn.
    RootStart,
    /// A queued item was sent now as a steer into a running turn.
    SendNowSteer,
    /// The host woke the root for settled children or processes.
    HostWake,
}

impl SubmissionKind {
    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RootStart => "root_start",
            Self::SendNowSteer => "send_now_steer",
            Self::HostWake => "host_wake",
        }
    }

    /// Parses the stored spelling.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "root_start" => Some(Self::RootStart),
            "send_now_steer" => Some(Self::SendNowSteer),
            "host_wake" => Some(Self::HostWake),
            _ => None,
        }
    }
}

/// One command submission: its exact bytes and identity, immutable once
/// written.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    /// The command id Plakous deduplicates on.
    pub command_id: String,
    /// What the command is.
    pub kind: SubmissionKind,
    /// The queue item it delivers.
    pub queue_item_id: String,
    /// The item revision it delivers.
    pub queue_item_revision: u64,
    /// The turn a steer is bound to.
    pub target_turn_id: Option<String>,
    /// The exact canonical command bytes.
    pub canonical_command: String,
    /// When the host submitted it, Unix milliseconds: the user row's send
    /// time (§2.6 row provenance, source c).
    pub submitted_at_ms: u64,
}

/// The prefix of a submission's identity claim, shared with the product SQL.
macro_rules! submission_identity_prefix {
    () => {
        "plak:submission:"
    };
}
pub(crate) use submission_identity_prefix;

impl Submission {
    /// The permanent identity claim, independent of legacy delivery receipts.
    #[must_use]
    pub fn binding_identity(&self) -> String {
        format!(
            concat!(submission_identity_prefix!(), "{}"),
            self.command_id
        )
    }

    /// Binds every immutable field, including the host's send time.
    #[must_use]
    pub fn binding_digest(&self, session_id: &str) -> String {
        crate::hosted::sessions::digest_parts(&[
            session_id,
            &self.command_id,
            self.kind.as_str(),
            &self.queue_item_id,
            &self.queue_item_revision.to_string(),
            self.target_turn_id.as_deref().unwrap_or(""),
            &self.canonical_command,
            &self.submitted_at_ms.to_string(),
        ])
    }
}

/// A host-authored transcript row no feed fact implies, in lane 1 at the
/// cursor the authoring host had applied.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorNotice {
    /// The product-local notice identity.
    pub notice_id: String,
    /// The cursor the host had applied when it wrote the notice.
    pub anchor: u64,
    /// The product-local counter within that anchor.
    pub ordinal: u32,
    /// The row.
    pub row: TranscriptRow,
    /// The message it is about, if one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RowOrigin>,
}

/// The identity prefix of a carried session's imported rows.
pub const IMPORTED_NOTICE_PREFIX: &str = "plak:import:";

impl OperatorNotice {
    /// Row `ordinal` of a carried session's imported transcript: anchor 0,
    /// lane 1, in document order. Imported rows and notices are one key space
    /// that a store numbers once, so the notices the session writes at anchor
    /// 0 take the ordinals after the imported ones.
    #[must_use]
    pub fn imported(ordinal: u32, row: TranscriptRow) -> Self {
        Self {
            notice_id: format!("{IMPORTED_NOTICE_PREFIX}{ordinal}"),
            anchor: 0,
            ordinal,
            row,
            origin: None,
        }
    }

    /// The notice's immutable ordering key.
    #[must_use]
    pub const fn key(&self) -> RowKey {
        RowKey::new(self.anchor, Lane::Product, self.ordinal)
    }
}

/// An anchored host-written intent: child-wake suppression or a pause cause
/// no fact carries.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AnchoredIntent<T> {
    /// The cursor the host had applied when it wrote the intent.
    pub anchor: u64,
    /// The product-local counter within that anchor.
    pub ordinal: u32,
    /// The intent.
    pub value: T,
}

/// A pause cause the host writes because no fact carries it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HostPauseCause {
    /// A session-wide refusal the runtime did not record.
    UnrecordedRefusal {
        /// The refusal's operator text.
        reason: String,
    },
    /// A wake failed its preflight.
    WakePreflightFailed {
        /// The failure's operator text.
        reason: String,
    },
}

impl HostPauseCause {
    // A reserved prefix in the existing refusal encoding. This is a
    // diagnostic for a command, not a new pause or continuation record kind.
    const ROOT_PREPARATION_REFUSAL: &str = "root continuation could not be prepared: ";

    /// The root continuation named by a preparation-refusal diagnostic.
    #[must_use]
    pub fn root_preparation_refusal_command(&self) -> Option<&str> {
        match self {
            Self::UnrecordedRefusal { reason } => reason
                .strip_prefix(Self::ROOT_PREPARATION_REFUSAL)
                .filter(|command| super::is_root_loss_command(command)),
            Self::WakePreflightFailed { .. } => None,
        }
    }
}

/// What a root interrupt cause or continuation decision follows: the exact
/// root turn that stopped, or, when no turn was admitted, the unfacted
/// command it settles.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RootStopAnchor {
    /// The root turn that stopped.
    Turn {
        /// Its plain turn id.
        turn_id: String,
    },
    /// The command that never reached a turn.
    Command {
        /// Its command id.
        command_id: String,
    },
}

impl RootStopAnchor {
    fn is_coherent(&self) -> bool {
        match self {
            Self::Turn { turn_id: id } | Self::Command { command_id: id } => valid_command_id(id),
        }
    }
}

/// A runtime command or turn id as an intent names it: non-empty, without
/// control characters.
fn valid_command_id(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(char::is_control)
}

/// Why the root stopped short (spec 02 §2.6), whether or not its tree has
/// rows.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootInterruptCause {
    /// The operator interrupted the root.
    Operator,
    /// The turn's owner was lost (a crash, a fence, a lease loss).
    OwnerLost,
    /// A planned handoff released the root to another host.
    Handoff,
    /// An explicit stop.
    Stopped,
}

/// A root interrupt cause intent. Decoded today; the recovery switch writes
/// it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RootInterrupt {
    /// The turn or command it stopped.
    pub anchor: RootStopAnchor,
    /// Why.
    pub cause: RootInterruptCause,
}

/// Why a root continuation turn may run after the root stopped short.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootContinuationCause {
    /// The turn's owner was lost.
    OwnerLost,
    /// A planned handoff to another host.
    Handoff,
}

/// What a root continuation decision does with the stopped work.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RootContinuationDecision {
    /// A new host-instruction turn under `command_id`, withdrawing these
    /// unfacted commands first.
    NewTurn {
        /// The continuation's runtime command id.
        command_id: String,
        /// Unfacted commands it replaces, possibly none.
        withdrawn: Vec<String>,
    },
    /// The exact resubmission of the one unfacted command.
    Resubmit {
        /// The resubmitted command's id.
        command_id: String,
    },
    /// No continuation: these unfacted commands are withdrawn.
    Withdrawn {
        /// The withdrawn command ids, at least one.
        command_ids: Vec<String>,
    },
}

/// One durable continuation decision for the root: one per cause, anchor,
/// host generation and round.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RootContinuation {
    /// The stopped turn or command this decision follows.
    pub anchor: RootStopAnchor,
    /// The host generation that decided, from 1.
    pub host_generation: u64,
    /// Why it continues.
    pub cause: RootContinuationCause,
    /// One-based round within this cause, anchor and generation.
    pub round: u32,
    /// Unix milliseconds of the decision.
    pub decided_at_ms: u64,
    /// What it does.
    pub decision: RootContinuationDecision,
}

impl RootInterrupt {
    /// The stored encoding.
    ///
    /// # Errors
    /// Refuses an empty anchor.
    pub fn encode(&self) -> Result<String, String> {
        if !self.anchor.is_coherent() {
            return Err("root interrupt intent is invalid".to_owned());
        }
        serde_json::to_string(self).map_err(|_| "root interrupt intent is invalid".to_owned())
    }

    /// Decodes [`Self::encode`]'s JSON.
    ///
    /// # Errors
    /// Refuses anything this build did not write.
    pub fn decode(text: &str) -> Result<Self, String> {
        let intent: Self = serde_json::from_str(text)
            .map_err(|_| "root interrupt intent is invalid".to_owned())?;
        intent.encode()?;
        Ok(intent)
    }
}

impl RootContinuation {
    fn is_coherent(&self) -> bool {
        let distinct = |ids: &[String]| {
            let mut sorted = ids.iter().collect::<Vec<_>>();
            sorted.sort();
            sorted.dedup();
            sorted.len() == ids.len() && ids.iter().all(|id| valid_command_id(id))
        };
        let decision = match &self.decision {
            RootContinuationDecision::NewTurn {
                command_id,
                withdrawn,
            } => {
                valid_command_id(command_id)
                    && distinct(withdrawn)
                    && !withdrawn.contains(command_id)
            }
            RootContinuationDecision::Resubmit { command_id } => valid_command_id(command_id),
            RootContinuationDecision::Withdrawn { command_ids } => {
                !command_ids.is_empty() && distinct(command_ids)
            }
        };
        decision && self.round >= 1 && self.host_generation >= 1 && self.anchor.is_coherent()
    }

    /// The stored encoding.
    ///
    /// # Errors
    /// Refuses round or generation 0, an empty anchor and a malformed
    /// decision.
    pub fn encode(&self) -> Result<String, String> {
        if !self.is_coherent() {
            return Err("root continuation intent is invalid".to_owned());
        }
        serde_json::to_string(self).map_err(|_| "root continuation intent is invalid".to_owned())
    }

    /// Decodes [`Self::encode`]'s JSON.
    ///
    /// # Errors
    /// Refuses anything this build did not write.
    pub fn decode(text: &str) -> Result<Self, String> {
        let intent: Self = serde_json::from_str(text)
            .map_err(|_| "root continuation intent is invalid".to_owned())?;
        intent.encode()?;
        Ok(intent)
    }
}

/// Every intent of one product session the projector reads.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProductIntents {
    /// Command submissions.
    pub submissions: Vec<Submission>,
    /// The applied cursor at the first durable write of each submission.
    pub submission_anchors: std::collections::BTreeMap<String, u64>,
    /// Operator notices (lane 1).
    pub notices: Vec<OperatorNotice>,
    /// Child-wake suppression intents.
    pub wake_suppressions: Vec<AnchoredIntent<()>>,
    /// Pause causes no fact carries.
    pub pause_causes: Vec<AnchoredIntent<HostPauseCause>>,
    /// The root's interrupt causes (spec 03 §14.1).
    pub root_interrupts: Vec<AnchoredIntent<RootInterrupt>>,
    /// The root's continuation decisions (spec 03 §14.1).
    pub root_continuations: Vec<AnchoredIntent<RootContinuation>>,
    /// The messages the user wrote to a sub-agent, in its own session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_messages: Vec<UserMessage>,
    /// The commands that carry mail and whose turn is open or yet to start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mail: Vec<MailCommand>,
}

/// A command that carries mail.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MailCommand {
    /// Its command id.
    pub command_id: String,
    /// Its exact text.
    pub text: String,
    /// The messages framed at the end of the text, a batch for each frame, the
    /// last one first. A prompt sent again holds the frame of the first one
    /// too, unless it only says to go on.
    pub mail: Vec<Vec<String>>,
    /// It hands one message to a running turn. An agent's is framed and is the
    /// whole text; the user's stands in their own words, whatever they hold.
    pub steer: bool,
}

/// A message the user wrote to a sub-agent, inside the command that carried
/// it.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserMessage {
    /// The exact text of that command.
    pub command: String,
    /// The user's words.
    pub words: String,
    /// When the host took the message, Unix milliseconds.
    pub sent_at_ms: u64,
}

impl UserMessage {
    /// Whether `views` have its row.
    pub(crate) fn shown(&self, views: &SessionViews) -> bool {
        views.rows.values().any(|row| {
            matches!(row, TranscriptRow::User { sent_at_ms, .. } | TranscriptRow::Steer { sent_at_ms, .. }
                if *sent_at_ms == Some(self.sent_at_ms))
        })
    }
}

impl ProductIntents {
    /// The first of the user's messages that is not in `views` yet and that
    /// an item of the user's with exactly `text` carried.
    pub(crate) fn user_message(&self, views: &SessionViews, text: &str) -> Option<&UserMessage> {
        self.user_messages
            .iter()
            .filter(|message| message.command == text)
            .min_by_key(|message| (message.shown(views), message.sent_at_ms))
    }

    /// The mail that `item` brought when it is the text of `command`: what the
    /// text says before the mail, and the rows of the mail. Without `command`
    /// the item is some steer: one that is all mail proves itself, unless the
    /// user submitted the same text.
    pub(crate) fn mail_in<'a>(
        &'a self,
        command: Option<&str>,
        item: &ReadItem,
    ) -> Option<(&'a str, Vec<String>)> {
        let (ReadActor::User, ReadPart::Text(text)) = (item.actor, item.parts.first()?) else {
            return None;
        };
        let copies = |sent: &Submission| sent.canonical_command == *text;
        let carried = self.mail.iter().find(|carried| {
            let is_it = match command {
                Some(id) => carried.command_id == id,
                None => carried.steer && !self.submissions.iter().any(copies),
            };
            // Only the text that starts a turn can end with a notice.
            let sent = if carried.steer {
                text
            } else {
                without_account_notice(text)
            };
            is_it && carried.text == sent
        })?;
        let (mut own, mut rows) = (&*carried.text, Vec::new());
        for mail in &carried.mail {
            let Some((before, more)) = split_child_mail(own, mail) else {
                break;
            };
            own = before;
            rows.splice(0..0, more);
        }
        (own.is_empty() || !carried.steer).then_some((own, rows))
    }

    pub(crate) fn latest_root_interrupt(&self) -> Option<&AnchoredIntent<RootInterrupt>> {
        self.root_interrupts
            .iter()
            .max_by_key(|intent| (intent.anchor, intent.ordinal))
    }

    /// Highest decision round for this owner loss or handoff.
    pub(crate) fn loss_continuation(&self, interrupt: &RootInterrupt) -> Option<&str> {
        let cause = match interrupt.cause {
            RootInterruptCause::OwnerLost => RootContinuationCause::OwnerLost,
            RootInterruptCause::Handoff => RootContinuationCause::Handoff,
            RootInterruptCause::Operator | RootInterruptCause::Stopped => return None,
        };
        self.root_continuations
            .iter()
            .filter(|decision| {
                decision.value.anchor == interrupt.anchor && decision.value.cause == cause
            })
            .filter_map(|decision| match &decision.value.decision {
                RootContinuationDecision::NewTurn { command_id, .. } => {
                    Some((decision, command_id.as_str()))
                }
                _ => None,
            })
            .max_by_key(|(decision, _)| (decision.value.round, decision.anchor, decision.ordinal))
            .map(|(_, command)| command)
    }

    /// Whether retention consumed a submission whose facts are no longer
    /// available. This does not imply an acceptance or derive a transcript row.
    #[must_use]
    pub fn submission_consumed(&self, command_id: &str, retained_from: Option<u64>) -> bool {
        retained_from.is_some_and(|floor| {
            self.submission_anchors
                .get(command_id)
                .is_some_and(|anchor| *anchor < floor)
        })
    }

    /// The submission a command id names.
    #[must_use]
    pub fn submission(&self, command_id: &str) -> Option<&Submission> {
        self.submissions
            .iter()
            .find(|submission| submission.command_id == command_id)
    }
}
