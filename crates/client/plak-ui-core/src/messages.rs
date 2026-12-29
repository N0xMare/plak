//! What the user sent to a session, until the host has it.
//!
//! The host names a message by the ID its sender gave it, in the queue and
//! beside the newest prompt's row. It names no steer's row, and no prompt's
//! once another follows. There only the text tells, which another device can
//! send too, so it proves nothing: it only hides a message the host is known
//! to have, or to be answering for.

use std::collections::{BTreeMap, BTreeSet};

use plak_client::view::Mode;
use plak_client::{Answer, View};
use plakd_wire_types::intent::{Draft, DraftImage, SessionIntent};
use plakd_wire_types::v14::BlobRefusal;
use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};
use plakd_wire_types::wire::{self, ClientDraftId};

use crate::{NoAnswer, Out, Ticket, UNEXPECTED};

/// A message the transcript and the queue do not show yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Message {
    pub id: ClientDraftId,
    pub text: String,
    pub images: Vec<DraftImage>,
    /// How it goes to the root agent. Until it leaves, the root's state can
    /// still change this. One to a sub-agent is always a steer, which also
    /// starts one that finished.
    pub mode: Mode,
    pub state: SendState,
}

/// How far a [`Message`] has come.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SendState {
    /// It waits for the session to be [`Load::Live`], is on its way, or the
    /// host has it and is about to show it.
    ///
    /// [`Load::Live`]: crate::Load::Live
    Sending,
    /// It may have been sent. The host can still turn out to have it, and then
    /// it goes; [`Action::SendAgain`] is safe.
    ///
    /// [`Action::SendAgain`]: crate::Action::SendAgain
    Unsure { reason: String },
    /// The host did not take it. It stays until [`Action::Discard`].
    ///
    /// [`Action::Discard`]: crate::Action::Discard
    Refused { reason: String },
}

/// A message and what is known of it.
#[derive(Debug)]
struct Held {
    message: Message,
    /// Whether to steer a root that works, as the user chose.
    steer: bool,
    /// The request that carries it, until its answer.
    ticket: Option<Ticket>,
    /// Whether the host said that it has it.
    taken: bool,
    /// Whether it was sent before, so a refusal says nothing of that time.
    again: bool,
    /// The newest stored row and the running turn when it first left.
    after: Option<RowKey>,
    turn: Option<String>,
    /// The row that seems to be this message.
    row: Option<RowKey>,
    /// Why the host refused one of its images.
    image: Option<BlobRefusal>,
}

impl Held {
    fn sending(&self) -> bool {
        self.message.state == SendState::Sending
    }

    /// Whether its answer is still to come on this connection.
    fn asked(&self) -> bool {
        self.sending() && self.ticket.is_some()
    }

    fn unsure(&mut self, reason: String) {
        self.message.state = SendState::Unsure { reason };
        self.row = None;
    }

    fn take(&mut self) {
        self.ticket = None;
        self.taken = true;
        self.message.state = SendState::Sending;
    }

    /// Whether `row` can be this message.
    fn is(&self, row: &TranscriptRow) -> bool {
        match row {
            TranscriptRow::User { .. } => true,
            TranscriptRow::Steer { .. } => self.message.mode == Mode::Steer,
            _ => false,
        }
    }

    /// Why the host dropped it after it was taken, and the row that says so.
    /// That row names no message, so it counts only once this one could no
    /// longer be on its way.
    fn dropped(&self, view: &View, told: &BTreeSet<RowKey>) -> Option<(RowKey, String)> {
        let mode = self.message.mode;
        let mut rows = view.after(self.after);
        let (key, reason) = rows
            .filter(|row| !told.contains(&row.key))
            .find_map(|row| Some((row.key, row.refuses(mode)?.to_owned())))?;
        rows = view.after(self.after);
        let over = match mode {
            // Of two devices' prompts one runs, and this can be that one.
            Mode::Prompt => {
                view.busy == Some(true)
                    || !reason.contains("another turn")
                    || rows.any(|row| matches!(row.row, TranscriptRow::User { .. }))
            }
            Mode::Steer => view.running_turn() != self.turn.as_deref(),
            Mode::FollowUp => true,
        };
        over.then_some((key, reason))
    }
}

/// The messages of one session, in the order they were sent.
#[derive(Debug, Default)]
pub(crate) struct Outbox {
    held: Vec<Held>,
    /// The rows that a message which is gone was, or was refused by.
    told: BTreeSet<RowKey>,
}

impl Outbox {
    /// Those that no row and no queued message shows.
    pub(crate) fn shown(&self) -> impl Iterator<Item = &Message> {
        let held = self.held.iter().filter(|held| held.row.is_none());
        held.map(|held| &held.message)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub(crate) fn add(&mut self, text: String, images: Vec<DraftImage>, steer: bool) {
        self.held.push(Held {
            message: Message {
                id: ClientDraftId::new(),
                text,
                images,
                mode: Mode::Prompt,
                state: SendState::Sending,
            },
            steer,
            ticket: None,
            taken: false,
            again: false,
            after: None,
            turn: None,
            row: None,
            image: None,
        });
    }

    fn find(&mut self, id: ClientDraftId) -> Option<&mut Held> {
        self.held.iter_mut().find(|held| held.message.id == id)
    }

    pub(crate) fn again(&mut self, id: ClientDraftId) {
        if let Some(held) = self.find(id)
            && matches!(held.message.state, SendState::Unsure { .. })
        {
            held.again = true;
            held.ticket = None;
            held.image = None;
            held.message.state = SendState::Sending;
        }
    }

    pub(crate) fn discard(&mut self, id: ClientDraftId) {
        self.held
            .retain(|held| held.message.id != id || held.asked());
    }

    /// The connection is over, and with it what was asked on it.
    pub(crate) fn detach(&mut self) {
        for held in self.held.iter_mut().filter(|held| held.asked()) {
            held.unsure("the connection ended before the host answered".into());
        }
    }

    /// The host refused the image `blob`, named by its message and position.
    pub(crate) fn blob_refused(&mut self, blob: &str, reason: BlobRefusal) {
        let id = blob.split_once('.').and_then(|(id, _)| id.parse().ok());
        if reason != BlobRefusal::Discarded
            && let Some(held) = id.and_then(|id| self.find(id))
        {
            held.image.get_or_insert(reason);
        }
    }

    /// Takes the answer to a message; whether `ticket` was for one. The
    /// answer can come after its connection was given up.
    pub(crate) fn answered(&mut self, ticket: Ticket, answer: &Result<Answer, NoAnswer>) -> bool {
        let mut held = self.held.iter_mut();
        let Some(held) = held.find(|held| held.ticket == Some(ticket)) else {
            return false;
        };
        held.ticket = None;
        match answer {
            Ok(Answer::Wire(wire::Answer::Accepted { .. })) => held.take(),
            Ok(_) => held.unsure(UNEXPECTED.into()),
            Err(NoAnswer::Refused(reason)) if !held.again => {
                let reason = match held.image {
                    Some(BlobRefusal::TooLarge) => "an image is too large".into(),
                    Some(_) => "the host did not take an image".into(),
                    None => reason.clone(),
                };
                held.row = None;
                held.message.state = SendState::Refused { reason };
            }
            Err(error) => held.unsure(error.to_string()),
        }
        true
    }

    /// Sends the next message that waits, once the one before is answered:
    /// how a message goes depends on those before it, and so does its order.
    pub(crate) fn send(&mut self, view: &View, out: &mut Out) {
        if self.held.iter().any(Held::asked) {
            return;
        }
        let waits = |held: &Held| held.sending() && !held.taken;
        let Some(at) = self.held.iter().position(waits) else {
            return;
        };
        // A prompt the host took runs soon, though no row says so yet.
        let queue = self.held[..at].iter().any(Held::sending);
        let busy = view.busy == Some(true);
        let held = &mut self.held[at];
        // The host answers for the same message, so it goes as it did before,
        // unless that is impossible now.
        if view.agent().is_some() {
            held.message.mode = Mode::Steer;
        } else if !held.again || held.message.mode == Mode::Steer && !busy {
            held.message.mode = match (busy, held.steer) {
                (true, true) => Mode::Steer,
                (true, false) => Mode::FollowUp,
                (false, _) if queue => Mode::FollowUp,
                (false, _) => Mode::Prompt,
            };
        }
        if !held.again {
            held.after = view.committed_end();
            held.turn = view.running_turn().map(str::to_owned);
        }
        let message = &held.message;
        let draft = Draft::new(message.text.clone(), message.images.clone());
        let mut intent = match (view.agent(), message.mode) {
            (Some(agent), _) => SessionIntent::MailTopologyNode {
                agent_id: agent.to_owned(),
                message: message.text.clone(),
                urgent: true,
            },
            (None, Mode::Prompt) => SessionIntent::Prompt(draft),
            (None, Mode::FollowUp) => SessionIntent::FollowUp(draft),
            (None, Mode::Steer) => SessionIntent::Steer(draft),
        };
        let taken = wire::take_images(&mut intent, &message.id.to_string());
        let op = plak_client::wire::op(wire::Op::Intent {
            attachment: view.attachment,
            intent,
            client_id: Some(message.id),
            blobs: taken.ids,
        });
        match op {
            Ok(op) => held.ticket = Some(out.request_with(op, taken.chunks)),
            Err(error) => {
                held.message.state = SendState::Refused {
                    reason: error.to_string(),
                };
            }
        }
    }

    /// Lets go of the messages that `view` shows. `names` are the rows whose
    /// messages the host named, and `taken` the messages it said it has.
    pub(crate) fn settle(
        &mut self,
        view: &View,
        names: &BTreeMap<RowKey, ClientDraftId>,
        taken: &[ClientDraftId],
    ) {
        let queued = view.queue.iter().flat_map(|(items, _)| items);
        let queued: BTreeSet<_> = queued.filter_map(|item| item.id.parse().ok()).collect();
        let known: BTreeSet<_> = names.values().chain(&queued).copied().collect();
        self.held.retain(|held| !known.contains(&held.message.id));
        for held in &mut self.held {
            if taken.contains(&held.message.id) {
                held.take();
            }
        }
        // A row that turned out to be another message is let go first.
        for held in &mut self.held {
            held.row = held.row.filter(|key| !names.contains_key(key));
        }
        for at in 0..self.held.len() {
            let held = &self.held[at];
            if held.row.is_some() || !(held.taken || held.asked()) || !held.sending() {
                continue;
            }
            let (text, images) = (&held.message.text, held.message.images.len());
            let free = |key: &RowKey| {
                !names.contains_key(key)
                    && !self.told.contains(key)
                    && self.held.iter().all(|held| held.row != Some(*key))
            };
            let mut rows = view.after(held.after);
            let row =
                rows.find(|row| held.is(&row.row) && free(&row.key) && row.shows(text, images));
            let row = row.map(|row| row.key);
            let dropped = held.dropped(view, &self.told).filter(|_| held.taken);
            let held = &mut self.held[at];
            held.row = row;
            if row.is_none()
                && let Some((key, reason)) = dropped
            {
                held.message.state = SendState::Refused { reason };
                self.told.insert(key);
            }
        }
        // The host still names the newest prompt, so its message waits for
        // that; no other row will be named.
        let newest = view.last_prompt();
        self.held.retain(|held| {
            let row = held.row.filter(|row| held.taken && Some(*row) != newest);
            row.is_none_or(|row| !self.told.insert(row))
        });
        if self.held.is_empty() {
            self.told.clear();
        }
    }
}
