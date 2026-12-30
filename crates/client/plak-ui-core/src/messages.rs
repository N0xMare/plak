//! What the user sent to a session, until the host has it.
//!
//! The host names a message by the ID its sender gave it: in the queue, on its
//! row, and on the notice that refuses it. An older host names only the newest
//! prompt's row, and none in a sub-agent's transcript. There the text tells,
//! which another device can send too, so it proves nothing: it only hides a
//! message the host is known to have, or to be answering for. The host refuses
//! a message before a later one starts a turn, so with the next turn such a
//! guess is settled, and the message is let go.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use plak_client::view::{Mode, Row};
use plak_client::{Answer, View};
use plakd_wire_types::intent::{Draft, DraftImage, SessionIntent};
use plakd_wire_types::v14::{BlobRefusal, RowOrigin};
use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};
use plakd_wire_types::wire::{self, ClientDraftId};

use crate::{NoAnswer, Out, Ticket, UNEXPECTED};

/// How long the session may take to show a message it has. One that another
/// device stopped before it started, or took off the queue, never shows, and
/// the host does not say so.
const SHOWN_WITHIN: Duration = Duration::from_secs(30);
const HIDDEN: &str = "the host has it, but the session does not show it";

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

/// What the host said of having a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Has {
    Nothing,
    Taken,
    /// It did it or refused it, and did not say which.
    Bound,
}

/// The wait for the session to show a message it has.
#[derive(Debug, Default)]
enum Wait {
    #[default]
    Not,
    For(Ticket),
    Over,
}

/// A message and what is known of it.
#[derive(Debug)]
struct Held {
    message: Message,
    /// Whether to steer a root that works, as the user chose.
    steer: bool,
    /// The request that carries it, until its answer.
    ticket: Option<Ticket>,
    has: Has,
    wait: Wait,
    /// How often it left. A refusal says nothing of the times before.
    tries: u32,
    /// How it went the first time. The host takes its ID only for that.
    first: Mode,
    /// The newest stored row when it first left.
    after: Option<RowKey>,
    /// The turn that ran when it last left.
    turn: Option<String>,
    /// The row that seems to be this message.
    row: Option<RowKey>,
    /// The newest stored row when a turn after the one it steers was told.
    past: Option<RowKey>,
    /// The notice that last refused it, or that may be about it.
    notice: Option<RowKey>,
    /// Why the host refused one of its images.
    image: Option<&'static str>,
    /// Whether the host said that it will not start it.
    withdrawn: bool,
}

impl Held {
    fn sending(&self) -> bool {
        self.message.state == SendState::Sending
    }

    /// Whether its answer is still to come on this connection.
    fn asked(&self) -> bool {
        self.sending() && self.ticket.is_some()
    }

    /// Whether the host has it or can still take it.
    fn left(&self) -> bool {
        self.sending() && (self.ticket.is_some() || self.has == Has::Taken)
    }

    /// Whether it steers a turn that still runs, and so may wait for a tool.
    fn steers(&self, turn: Option<&str>) -> bool {
        self.message.mode == Mode::Steer && turn.is_some() && turn == self.turn.as_deref()
    }

    fn unsure(&mut self, reason: String) {
        self.message.state = SendState::Unsure { reason };
        self.row = None;
    }

    fn take(&mut self) {
        self.ticket = None;
        self.has = Has::Taken;
        self.message.state = SendState::Sending;
    }

    /// The host dropped it after it took it.
    fn drop(&mut self, reason: &str) {
        self.ticket = None;
        if reason.contains("outcome is unknown") {
            self.unsure(reason.into());
        } else {
            let reason = reason.into();
            self.message.state = SendState::Refused { reason };
        }
    }

    /// Gives the session time to show it, once nothing holds it up. `else` is
    /// why it is unsure after that.
    fn expect(&mut self, told: &Told<'_>, hidden: &str, out: &mut Out) {
        if told.busy.is_none() || self.steers(told.turn) {
            self.wait = Wait::Not;
        } else if self.sending() {
            match self.wait {
                Wait::Not => self.wait = Wait::For(out.wait(SHOWN_WITHIN)),
                Wait::For(_) => {}
                Wait::Over => self.unsure(hidden.into()),
            }
        }
    }

    /// Whether `row` can be this message.
    fn is(&self, row: &TranscriptRow) -> bool {
        match row {
            TranscriptRow::User { .. } => true,
            TranscriptRow::Steer { .. } => self.steer,
            _ => false,
        }
    }

    /// Where the turn of `row` ends, if that is known and the host can not
    /// refuse this message any more.
    fn window(&self, row: RowKey, told: &Told<'_>) -> (Option<RowKey>, bool) {
        let next = |key| {
            let mut rows = told.view.after(Some(key));
            rows.find(|row| starts(&row.row)).map(|row| row.key)
        };
        let end = next(row).or(self.past);
        let over = match self.message.mode {
            // A queued turn can start before the host refuses a steer of the
            // one before it. While that runs, no steer of its own is late.
            Mode::Steer => told.busy == Some(false) || end.and_then(next).is_some(),
            Mode::Prompt | Mode::FollowUp => true,
        };
        (end, end.is_some() && over)
    }

    /// The row up to `end` that says why the host dropped a message like this
    /// one after it was taken, and whether it was this one. The row names no
    /// message: of two devices' prompts one runs, and this is the other only if
    /// a prompt that is `foreign` shows. A steer can count only once its turn is
    /// over.
    fn dropped<'a>(
        &self,
        view: &'a View,
        turn: Option<&str>,
        end: Option<RowKey>,
        told: &BTreeSet<RowKey>,
        foreign: impl Fn(&Row) -> bool,
    ) -> Option<(RowKey, &'a str, bool)> {
        let mode = self.message.mode;
        let mut rows = view.after(self.after);
        let (key, reason) = rows
            .filter(|row| end.is_none_or(|end| row.key <= end))
            .filter(|row| !told.contains(&row.key))
            .find_map(|row| Some((row.key, row.refuses(mode)?)))?;
        rows = view.after(self.after);
        match mode {
            Mode::Prompt => {
                let sure = !reason.contains("another turn") || rows.any(foreign);
                Some((key, reason, sure))
            }
            Mode::Steer if self.steers(turn) => None,
            Mode::Steer | Mode::FollowUp => Some((key, reason, true)),
        }
    }
}

/// Whether a turn starts with `row`.
const fn starts(row: &TranscriptRow) -> bool {
    matches!(
        row,
        TranscriptRow::User { .. } | TranscriptRow::AutoContinue(_)
    )
}

/// What the live session tells of the messages sent to it.
pub(crate) struct Told<'a> {
    pub view: &'a View,
    /// Whether its agent works, once that is known.
    pub busy: Option<bool>,
    /// The turn it runs.
    pub turn: Option<&'a str>,
    /// Whether the session waits for its account.
    pub holds: bool,
    /// The rows whose messages the host named.
    pub names: &'a BTreeMap<RowKey, ClientDraftId>,
    /// Whether each row itself names its message.
    pub origins: bool,
    /// The messages the host said it has.
    pub taken: Vec<ClientDraftId>,
    /// Whether the prompt that had not started will not.
    pub withdrawn: bool,
}

/// The messages of one session, in the order they were sent.
#[derive(Debug, Default)]
pub(crate) struct Outbox {
    held: Vec<Held>,
    /// The rows that refused a message, or that a message which is gone was,
    /// where rows name none.
    told: BTreeSet<RowKey>,
    /// Whether the rows were last read as those of a host that names none.
    guessed: bool,
    /// Whether something was done to a message since [`Outbox::changed`].
    touched: bool,
    /// What the UI knows of [`Outbox::shown`].
    seen: Vec<(ClientDraftId, Mode, SendState)>,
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

    pub(crate) const fn touched(&self) -> bool {
        self.touched
    }

    /// Whether [`Outbox::shown`] differs from the last time.
    pub(crate) fn changed(&mut self) -> bool {
        if !std::mem::take(&mut self.touched) {
            return false;
        }
        let shown = self.shown();
        let shown = shown.map(|message| (message.id, message.mode, message.state.clone()));
        let shown: Vec<_> = shown.collect();
        let changed = shown != self.seen;
        self.seen = shown;
        changed
    }

    pub(crate) fn add(&mut self, text: String, images: Vec<DraftImage>, steer: bool) {
        self.touched = true;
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
            has: Has::Nothing,
            wait: Wait::Not,
            tries: 0,
            first: Mode::Prompt,
            after: None,
            turn: None,
            row: None,
            past: None,
            notice: None,
            image: None,
            withdrawn: false,
        });
    }

    fn find(&mut self, id: ClientDraftId) -> Option<&mut Held> {
        self.touched = true;
        self.held.iter_mut().find(|held| held.message.id == id)
    }

    pub(crate) fn again(&mut self, id: ClientDraftId) {
        if let Some(held) = self.find(id)
            && matches!(held.message.state, SendState::Unsure { .. })
        {
            held.ticket = None;
            held.has = Has::Nothing;
            held.wait = Wait::Not;
            held.image = None;
            held.withdrawn = false;
            held.message.state = SendState::Sending;
        }
    }

    pub(crate) fn discard(&mut self, id: ClientDraftId) {
        self.touched = true;
        self.held
            .retain(|held| held.message.id != id || held.left());
    }

    /// The time of a wait is over. It counts only if the session was `live`.
    pub(crate) fn waited(&mut self, ticket: Ticket, live: bool) {
        for held in &mut self.held {
            if matches!(held.wait, Wait::For(wait) if wait == ticket) {
                self.touched = true;
                held.wait = if live { Wait::Over } else { Wait::Not };
            }
        }
    }

    /// The connection is over, and with it what was asked on it.
    pub(crate) fn detach(&mut self) {
        self.touched = true;
        for held in self.held.iter_mut().filter(|held| held.asked()) {
            held.unsure("the connection ended before the host answered".into());
        }
    }

    /// The host refused the image `blob`, whose ID starts with that of its
    /// message. This can come before or after it refuses the message.
    pub(crate) fn blob_refused(&mut self, blob: &str, reason: BlobRefusal) {
        let id = blob.split_once('.').and_then(|(id, _)| id.parse().ok());
        if reason != BlobRefusal::Discarded
            && let Some(held) = id.and_then(|id| self.find(id))
        {
            let why = *held.image.get_or_insert(match reason {
                BlobRefusal::TooLarge => "an image is too large",
                _ => "the host did not take an image",
            });
            if let SendState::Refused { reason } = &mut held.message.state {
                why.clone_into(reason);
            }
        }
    }

    /// Takes the answer to a message; whether `ticket` was for one. The
    /// answer can come after its connection was given up.
    pub(crate) fn answered(&mut self, ticket: Ticket, answer: &Result<Answer, NoAnswer>) -> bool {
        let mut held = self.held.iter_mut();
        let Some(held) = held.find(|held| held.ticket == Some(ticket)) else {
            return false;
        };
        self.touched = true;
        held.ticket = None;
        match answer {
            Ok(Answer::Wire(wire::Answer::Accepted { .. })) | Err(NoAnswer::Known(_)) => {
                held.take();
            }
            Ok(_) => held.unsure(UNEXPECTED.into()),
            // It can have been done or refused. What tells it is of the way it
            // first went.
            Err(NoAnswer::Bound(_)) => {
                held.has = Has::Bound;
                held.message.mode = held.first;
                held.unsure("the host has it, but does not say what became of it".into());
            }
            Err(NoAnswer::Refused(reason)) if held.tries == 1 => {
                let reason = held.image.unwrap_or(reason).to_owned();
                held.row = None;
                held.message.state = SendState::Refused { reason };
            }
            Err(error) => held.unsure(error.to_string()),
        }
        true
    }

    /// Sends the next message that waits, once the one before is answered:
    /// how a message goes depends on those before it, and so does its order.
    pub(crate) fn send(&mut self, told: &Told<'_>, out: &mut Out) {
        let view = told.view;
        // After an attach the host tells last whether the root works.
        let Some(busy) = told.busy else {
            return;
        };
        if self.held.iter().any(Held::asked) {
            return;
        }
        let waits = |held: &Held| held.sending() && held.has == Has::Nothing;
        let Some(at) = self.held.iter().position(waits) else {
            return;
        };
        // A prompt the host took runs soon, though no row says so yet, and so
        // does the next one of the queue.
        let next = |held: &Held| held.sending() && held.row.is_none();
        let queue = view.draining() || self.held[..at].iter().any(next);
        let held = &mut self.held[at];
        // The host tells of a turn just before it tells whether the root works,
        // and steers only a turn.
        let turn = told.turn.is_some();
        let mode = match held.steer {
            // A sub-agent gets all of them the same way.
            _ if view.agent().is_some() => Mode::Steer,
            true if turn => Mode::Steer,
            _ if busy || turn || queue || told.holds => Mode::FollowUp,
            _ => Mode::Prompt,
        };
        if held.tries == 0 {
            held.after = view.committed_end();
            held.first = mode;
        }
        // Sent the same way, the host answers what it did with it the first
        // time. Without a turn it does not look a steer up.
        let idle = held.first == Mode::Steer && !turn;
        held.message.mode = if idle { mode } else { held.first };
        held.turn = told.turn.map(str::to_owned);
        held.tries += 1;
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
        // The host can still hold parts of an image from the time before.
        let blobs = format!("{}.{}", message.id, held.tries);
        let taken = wire::take_images(&mut intent, &blobs);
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

    /// Lets go of the messages that the session shows.
    pub(crate) fn settle(&mut self, told: &Told<'_>, out: &mut Out) {
        let (view, names) = (told.view, told.names);
        self.touched = true;
        self.held.retain(|held| {
            let id = held.message.id;
            let queued = id.to_string();
            let mut items = view.queue.iter().flat_map(|(items, _)| items);
            !names.values().any(|named| *named == id) && !items.any(|item| item.id == queued)
        });
        for held in &mut self.held {
            if told.taken.contains(&held.message.id) {
                held.take();
            }
            // This can come before the answer.
            held.withdrawn |= told.withdrawn && held.left() && held.message.mode == Mode::Prompt;
        }
        if told.origins {
            if self.guessed {
                // What was guessed counts no more, and could hide a refusal.
                for held in &mut self.held {
                    (held.row, held.notice) = (None, None);
                }
                self.told.clear();
            }
            self.read(told, out);
        } else {
            self.guess(told, out);
        }
        self.guessed = !told.origins;
    }

    /// Takes what each row that names a message says of it.
    fn read(&mut self, told: &Told<'_>, out: &mut Out) {
        self.held.retain_mut(|held| {
            let origin = Some(RowOrigin::Message(held.message.id));
            let rows = told.view.after(held.after);
            for row in rows.filter(|row| row.origin == origin) {
                let TranscriptRow::Notice(notice) = &row.row else {
                    return false;
                };
                // Sent again, it can still get another answer.
                if held.notice < Some(row.key) {
                    held.notice = Some(row.key);
                    held.drop(&notice.text);
                }
            }
            if held.has == Has::Taken {
                held.expect(told, HIDDEN, out);
            }
            true
        });
    }

    /// Takes what the rows can tell of the messages where they name none.
    fn guess(&mut self, told: &Told<'_>, out: &mut Out) {
        let (view, names) = (told.view, told.names);
        // A row that turned out to be another message is let go first.
        for held in &mut self.held {
            held.row = held.row.filter(|key| !names.contains_key(key));
        }
        let mut gone = Vec::new();
        let first = view.rows().next().map(|row| row.key);
        for at in 0..self.held.len() {
            let held = &mut self.held[at];
            let steer = held.message.mode == Mode::Steer;
            if steer && told.turn.is_some() && !held.steers(told.turn) {
                held.past = held.past.or_else(|| view.committed_end());
            }
            let held = &self.held[at];
            let refused = matches!(held.message.state, SendState::Refused { .. });
            if refused || held.has == Has::Nothing && !held.asked() {
                continue;
            }
            let (text, images) = (&held.message.text, held.message.images.len());
            let free = |key: &RowKey| {
                !names.contains_key(key)
                    && !self.told.contains(key)
                    && self.held.iter().all(|held| held.row != Some(*key))
            };
            let mut rows = view.after(held.after);
            let mut same =
                || rows.find(|row| held.is(&row.row) && free(&row.key) && row.shows(text, images));
            let row = held.row.or_else(|| Some(same()?.key));
            let foreign = |row: &Row| match row.row {
                TranscriptRow::User { .. } => !free(&row.key) || !row.shows(text, images),
                TranscriptRow::AutoContinue(_) => true,
                _ => false,
            };
            let (end, over) = row.map_or((None, false), |row| held.window(row, told));
            let end = end.filter(|_| over || !steer);
            let dropped = held.dropped(view, told.turn, end, &self.told, foreign);
            // Its row or its own notice can be among those that are not loaded.
            let whole = (!view.has_older() || first <= held.after)
                && held.notice.is_none_or(|key| view.row(key).is_some());
            let held = &mut self.held[at];
            if held.has == Has::Bound && row.is_some() {
                // Either this one or another device's.
                continue;
            }
            held.row = row;
            if held.has == Has::Nothing {
                continue;
            }
            match (dropped, row) {
                // One of the two is another device's, and nothing says which.
                // The refusal can come long after the row.
                (Some((key, reason, _)), Some(_)) => {
                    held.notice = Some(key);
                    held.unsure(reason.into());
                }
                // That stays so, also when the notice is not loaded any more.
                (None, Some(_)) if held.notice.is_some() => {
                    held.row = None;
                    held.expect(told, HIDDEN, out);
                }
                (None, Some(row)) if over => {
                    self.told.insert(row);
                    gone.push(held.message.id);
                }
                (None, Some(_)) => {}
                (Some((key, reason, true)), None) if whole => {
                    self.told.insert(key);
                    held.drop(reason);
                }
                _ if held.withdrawn => held.drop("it was stopped before it started"),
                _ => held.expect(told, dropped.map_or(HIDDEN, |(_, why, _)| why), out),
            }
        }
        // A sub-agent shows each message it took, so either row will do. A
        // root can still drop one, and then it is needed again.
        let agent = view.agent().is_some();
        self.held.retain(|held| {
            let row = held.row.filter(|_| agent && held.has == Has::Taken);
            !gone.contains(&held.message.id) && row.is_none_or(|row| !self.told.insert(row))
        });
        if self.held.is_empty() {
            self.told.clear();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
