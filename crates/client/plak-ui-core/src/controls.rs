//! What a UI asks the host to do at once, apart from sending messages.

use std::time::Duration;

use plak_client::Answer;
use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::v14::{self, AnswerV14, HostFrame, HostFrameV14, OpV14};
use plakd_wire_types::wire;

use crate::{Change, NoAnswer, Open, Out, Ticket, UNEXPECTED, intent_op};

/// Something to do for the open session or, where it names one, for any
/// session. Success shows in what it changes, and that of an edit is told by
/// [`Change::Edited`]; [`Change::Failed`] tells the rest. Nothing is asked for
/// twice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Control {
    /// Read the whole text of a queued message that is truncated. This ends the
    /// read of an earlier revision, of which nothing more is told.
    ReadQueued {
        id: String,
    },
    /// Replace the text of a queued message. The host refuses this and the
    /// next three when the message has another revision by now.
    EditQueued {
        id: String,
        revision: u64,
        text: String,
    },
    DeleteQueued {
        id: String,
        revision: u64,
    },
    /// Move a queued message to this place, counted from zero.
    MoveQueued {
        id: String,
        revision: u64,
        to: usize,
    },
    /// Make a queued message the next one to run.
    SendQueuedNow {
        id: String,
        revision: u64,
    },
    /// Let a paused queue go on.
    ResumeQueue,
    /// Read [`Open::refreshes`] again.
    ReadDelivery,
    /// Stop the root agent's turn. Its background processes go on.
    Stop,
    /// Try to start the message of [`Open::waiting`] now. The host tries again
    /// by itself, but rarely while nobody signs in through it.
    TryNow,
    /// Stop every background process of the session. Its turn goes on.
    StopProcesses,
    /// Stop one background process of the agent that owns it, as
    /// [`Client::processes`](crate::Client::processes) names both.
    StopProcess {
        id: String,
        owner: String,
    },
    /// Take a session off the list, or put it back. What runs in it goes on,
    /// which [`Action::Archive`](crate::Action::Archive) looks at first, and it
    /// takes no messages.
    Archive {
        session: String,
        archived: bool,
    },
    /// Give a session this title, or its own again.
    Rename {
        session: String,
        title: Option<String>,
    },
}

impl Control {
    /// The queued message it changes, and the revision it changes: the host
    /// tells later whether it did.
    fn changes(&self) -> Option<(&str, u64)> {
        match self {
            Self::EditQueued { id, revision, .. }
            | Self::DeleteQueued { id, revision }
            | Self::MoveQueued { id, revision, .. }
            | Self::SendQueuedNow { id, revision } => Some((id, *revision)),
            _ => None,
        }
    }

    /// The request for it, given the open session while that is live.
    fn op(&self, open: Option<&Open>) -> Result<v14::Op, String> {
        let live = || {
            let view = open.and_then(Open::live);
            view.ok_or_else(|| "the session is not loaded".to_owned())
        };
        let intent = match self.clone() {
            Self::Archive { session, archived } => {
                return op(wire::Op::ArchiveSession { session, archived });
            }
            Self::Rename { session, title } => {
                return op(wire::Op::RenameSession { session, title });
            }
            Self::ReadQueued { id } => {
                let items = open.and_then(Open::queue).map(|queue| &queue.items);
                let item = items.and_then(|items| items.iter().find(|item| item.id == id));
                return Ok(v14::Op::Draft(OpV14::QueueItemRead {
                    attachment: live()?.attachment,
                    revision: item.ok_or(CHANGED)?.revision,
                    id,
                    offset: 0,
                }));
            }
            Self::ReadDelivery => {
                let attachment = live()?.attachment;
                return Ok(v14::Op::Draft(OpV14::AttachmentStatus { attachment }));
            }
            Self::EditQueued { id, revision, text } => {
                let items = open.and_then(Open::queue).map(|queue| &queue.items);
                if items
                    .is_some_and(|items| items.iter().any(|item| item.id == id && item.truncated))
                {
                    return Err("only a part of the message is loaded".into());
                }
                SessionIntent::EditQueued { id, revision, text }
            }
            Self::DeleteQueued { id, revision } => SessionIntent::DeleteQueued { id, revision },
            Self::MoveQueued { id, revision, to } => SessionIntent::MoveQueued {
                id,
                revision,
                new_index: to,
            },
            Self::SendQueuedNow { id, revision } => SessionIntent::SendQueuedNow { id, revision },
            Self::ResumeQueue => SessionIntent::ResumeQueueDrain,
            Self::Stop => SessionIntent::Interrupt,
            Self::TryNow => SessionIntent::Recover,
            Self::StopProcesses => SessionIntent::StopProcesses {
                id: None,
                interrupt: false,
            },
            Self::StopProcess { id, owner } if owner == ROOT => SessionIntent::StopProcesses {
                id: Some(id),
                interrupt: false,
            },
            Self::StopProcess { id, owner } => SessionIntent::StopTopologyNodeProcesses {
                agent_id: owner,
                id: Some(id),
            },
        };
        intent_op(live()?.attachment, intent)
    }
}

/// What the host calls the root agent where it names the owner of a process.
const ROOT: &str = "root";

fn op(op: wire::Op) -> Result<v14::Op, String> {
    plak_client::wire::op(op).map_err(|error| error.to_string())
}

/// A control the host has not settled.
#[derive(Debug)]
struct Asked {
    control: Control,
    /// The session that was open.
    session: Option<String>,
    ticket: Ticket,
    /// The attachment that will hear whether a queued message was changed.
    attachment: Option<u64>,
    /// The revision of the queued message that is read, the requested byte
    /// offset, and the text so far.
    revision: Option<u64>,
    offset: u64,
    text: String,
    /// The wait for the host's word on whether a queued message was changed.
    wait: Option<Ticket>,
}

impl Asked {
    /// Tells that the host did it, where nothing else does.
    fn done(self, out: &mut Out) {
        let change = match (self.control, self.session) {
            (
                Control::Archive {
                    session,
                    archived: true,
                },
                _,
            ) => Change::Archived { session },
            (Control::EditQueued { id, .. }, Some(session)) => Change::Edited { session, id },
            _ => return,
        };
        out.changes.push(change);
    }
}

/// The controls asked for on this connection.
#[derive(Debug, Default)]
pub(crate) struct Controls {
    asked: Vec<Asked>,
    /// Whether the host answers a change of a queued message with what became
    /// of it. One that does not says that later, and names only the message.
    pub answers: bool,
}

impl Controls {
    pub(crate) fn ask(&mut self, control: Control, open: Option<&Open>, out: &mut Out) {
        let mut revision = None;
        if let Control::ReadQueued { id } = &control {
            let mut items = open
                .and_then(Open::queue)
                .into_iter()
                .flat_map(|queue| &queue.items);
            revision = items.find(|item| item.id == *id).map(|item| item.revision);
            let reads = |asked: &Asked| asked.control == control;
            if let Some(at) = self.asked.iter().position(reads) {
                if self.asked[at].revision == revision {
                    return;
                }
                self.asked.remove(at);
            }
        }
        let changes = control.changes().filter(|_| !self.answers);
        let twice = changes.is_some_and(|(id, _)| {
            let mut asked = self
                .asked
                .iter()
                .filter_map(|asked| asked.control.changes());
            asked.any(|(other, _)| other == id)
        });
        let op = if twice {
            Err("another change of the message is not over".into())
        } else {
            control.op(open)
        };
        let session = open.map(|open| open.session().to_owned());
        match op {
            Ok(op) => self.asked.push(Asked {
                session,
                ticket: out.request(op),
                attachment: open.and_then(Open::live).map(|view| view.attachment),
                control,
                revision,
                offset: 0,
                text: String::new(),
                wait: None,
            }),
            Err(reason) => out.fail(session, control, reason, true),
        }
    }

    /// The connection is over, and with it what was asked on it.
    pub(crate) fn detach(&mut self, out: &mut Out) {
        for asked in self.asked.drain(..) {
            let reason = "the connection ended before the host answered; it may be done";
            out.fail(asked.session, asked.control, reason.into(), false);
        }
    }

    /// Only `attachment` still hears whether a queued message was changed, and
    /// reads one.
    pub(crate) fn leave(&mut self, attachment: Option<u64>, out: &mut Out) {
        let left = |asked: &mut Asked| {
            let reads = matches!(asked.control, Control::ReadQueued { .. });
            let waits = !self.answers && asked.control.changes().is_some();
            (reads || waits) && asked.attachment != attachment
        };
        for asked in self.asked.extract_if(.., left) {
            out.fail(asked.session, asked.control, LEFT.into(), false);
        }
    }

    /// Takes the answer to a control; whether `ticket` was for one.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Answer, NoAnswer>,
        open: Option<&mut Open>,
        out: &mut Out,
    ) -> bool {
        let Some(at) = self.asked.iter().position(|asked| asked.ticket == ticket) else {
            return false;
        };
        let asked = &mut self.asked[at];
        let waits = !self.answers && asked.control.changes().is_some();
        let error = match answer {
            Ok(Answer::Wire(
                wire::Answer::Accepted { .. }
                | wire::Answer::Stopped { .. }
                | wire::Answer::ArchiveUpdated { .. }
                | wire::Answer::Renamed { .. },
            )) => {
                if waits {
                    asked.wait = Some(out.wait(VERDICT_WITHIN));
                    return true;
                }
                None
            }
            Ok(Answer::V14(AnswerV14::AttachmentStatusRequested)) => None,
            Ok(Answer::V14(AnswerV14::QueueItem {
                id,
                revision,
                offset,
                end,
                text,
                last,
            })) => {
                let expected_end = u64::try_from(text.len())
                    .ok()
                    .and_then(|len| asked.offset.checked_add(len));
                let matches = matches!(&asked.control, Control::ReadQueued { id: expected } if expected == id)
                    && asked.revision == Some(*revision)
                    && *offset == asked.offset
                    && expected_end == Some(*end)
                    && (*last || *end > asked.offset);
                if matches {
                    asked.text.push_str(text);
                    if *last {
                        let text = std::mem::take(&mut asked.text);
                        if let Some(open) = open {
                            open.queued_text(id, *revision, text, out);
                        }
                        None
                    } else if let Some(attachment) = asked.attachment {
                        asked.offset = *end;
                        asked.ticket = out.request(v14::Op::Draft(OpV14::QueueItemRead {
                            attachment,
                            id: id.clone(),
                            revision: *revision,
                            offset: *end,
                        }));
                        return true;
                    } else {
                        Some(UNEXPECTED.into())
                    }
                } else {
                    Some(UNEXPECTED.into())
                }
            }
            Ok(_) => Some(UNEXPECTED.into()),
            Err(NoAnswer::Unknown(reason)) if waits => {
                self.give_up(at, reason.clone(), open, out);
                return true;
            }
            Err(NoAnswer::Outdated(_)) => Some(CHANGED.into()),
            Err(error) => Some(error.to_string()),
        };
        let asked = self.asked.remove(at);
        if let Some(reason) = error {
            let known = !matches!(answer, Ok(_) | Err(NoAnswer::Unknown(_)));
            out.fail(asked.session, asked.control, reason, known);
        } else {
            asked.done(out);
        }
        true
    }

    /// The time for the host's word on a change of a queued message is over.
    pub(crate) fn waited(&mut self, ticket: Ticket, open: Option<&mut Open>, out: &mut Out) {
        let mut asked = self.asked.iter();
        if let Some(at) = asked.position(|asked| asked.wait == Some(ticket)) {
            self.give_up(at, UNTOLD.into(), open, out);
        }
    }

    /// Tells that nobody knows whether the queued message was changed. The
    /// host's word can still come and names only the message, so the session
    /// is attached again: a later change then does not hear it.
    fn give_up(&mut self, at: usize, reason: String, open: Option<&mut Open>, out: &mut Out) {
        let asked = self.asked.remove(at);
        out.fail(asked.session, asked.control, reason, false);
        if let Some(open) = open {
            open.detach();
        }
    }

    /// Takes the host's word on whether a queued message was changed, which
    /// can come before the answer.
    pub(crate) fn event(&mut self, frame: &HostFrame, open: Option<&Open>, out: &mut Out) {
        let HostFrame::Draft(frame) = frame else {
            return;
        };
        let HostFrameV14::Event {
            attachment,
            observation,
            ..
        } = &**frame
        else {
            return;
        };
        let v14::Observation::Shared(observed) = &**observation else {
            return;
        };
        let (id, applied) = match &observed.as_inner().0 {
            SessionObservation::QueueEditApplied { id } => (id, true),
            SessionObservation::QueueEditRefused { id } => (id, false),
            _ => return,
        };
        let found = self.asked.iter().enumerate().find_map(|(at, asked)| {
            let (changed, revision) = asked.control.changes()?;
            (asked.attachment == Some(*attachment) && changed == id).then_some((at, revision))
        });
        let Some((at, revision)) = found else {
            return;
        };
        let asked = self.asked.remove(at);
        if applied {
            asked.done(out);
        } else {
            // The host sends the queue as it is before it refuses.
            let mut items = open
                .and_then(Open::queue)
                .into_iter()
                .flat_map(|queue| &queue.items);
            let same = items.any(|item| item.id == *id && item.revision == revision);
            let reason = if same {
                "the host refused the change"
            } else {
                CHANGED
            };
            out.fail(asked.session, asked.control, reason.into(), true);
        }
    }
}

/// How long the host has to say whether it changed a queued message, after it
/// took the request.
const VERDICT_WITHIN: Duration = Duration::from_secs(30);
const UNTOLD: &str = "the host did not say whether it did this; it may be done";
const LEFT: &str = "the session was left before the host said whether it did this";
const CHANGED: &str = "the message changed or left the queue in the meantime";

impl Out {
    pub(crate) fn fail(
        &mut self,
        session: Option<String>,
        control: Control,
        reason: String,
        known: bool,
    ) {
        self.changes.push(Change::Failed {
            session,
            control,
            reason,
            known,
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
pub(crate) mod tests;
