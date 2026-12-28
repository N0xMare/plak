//! The state behind a Plak UI, without a UI, a socket or a clock.
//!
//! A UI owns one [`Client`]. It passes in each [`Action`] with the current
//! time and redraws what the returned [`Change`]s name.

use std::time::Duration;

use plak_client::view::Row;
use plak_client::{Answer, Event, Skipped};
use plakd_wire_types::v14::{self, HostFrame, HostFrameV14};
use plakd_wire_types::views::transcript::RowKey;

mod link;
mod open;
mod sessions;
mod transcript;

pub use link::{Link, LinkEvent};
pub use open::{Load, Older, Open};
pub use sessions::{
    GroupBy, GroupKey, INACTIVE_AFTER, Need, Session, SessionGroup, Sessions, Status,
};
pub use transcript::{
    Cut, Done, Entry, GroupId, ReadState, RowId, Shown, Splice, StepKind, ToolGroup, Work,
};

/// Something the user did, the connection reported, or time passing.
#[derive(Clone, Debug)]
pub enum Action {
    /// The connection changed.
    Link(LinkEvent),
    /// The host sent a frame that answers no request.
    Frame(HostFrame),
    /// The host sent a message that could not be read.
    Skipped(Skipped),
    /// The answer to [`Change::Request`], or why there is none: a refusal, no
    /// answer in time or an unreadable one.
    Answered {
        ticket: Ticket,
        /// The request's number on the connection, when it was sent.
        id: Option<u64>,
        answer: Result<Answer, String>,
    },
    /// The time of [`Change::Wait`] is over.
    Waited(Ticket),
    /// Group the session list another way.
    GroupBy(GroupBy),
    /// Show this session's transcript. Opening the one already open changes
    /// nothing, except that it tries again after it ended or failed.
    Open(String),
    /// Load the rows before the first one of the open transcript.
    LoadOlder,
    /// Read the whole body of a cut row of the open transcript, while it is
    /// [`Load::Live`].
    ReadRow(RowKey),
    /// The answer to [`Change::ReadRow`]: the whole row, or why it cannot be
    /// read. Every read needs one, also when the connection drops.
    RowRead {
        /// The session that was open when the read was sent.
        session: String,
        key: RowKey,
        row: Box<Result<Row, String>>,
    },
    /// Time passed: sessions become inactive without a message from the host.
    Tick,
}

/// What an action changed, for the UI to redraw or to do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// [`Client::link`].
    Link,
    /// [`Client::sessions`].
    Sessions,
    /// [`Client::skipped`].
    Skipped,
    /// Another session is open.
    Open,
    /// [`Open::load`], [`Open::older`], [`Open::outdated`] or
    /// [`Open::running`].
    Load,
    /// These entries of the open transcript. An action returns at most one.
    Transcript(Splice),
    /// Send this request and pass its answer to [`Action::Answered`].
    Request { ticket: Ticket, op: v14::Op },
    /// Pass [`Action::Waited`] after this time.
    Wait { ticket: Ticket, time: Duration },
    /// Read this row in full with [`plak_client::view::whole`] and pass the
    /// result to [`Action::RowRead`].
    ReadRow { attachment: u64, row: Box<Row> },
}

/// Which request or wait an action belongs to. One the client no longer
/// needs, as after the connection dropped, is ignored.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Ticket(u64);

/// What an action changed so far.
#[derive(Debug, Default)]
struct Out {
    changes: Vec<Change>,
    /// The latest ticket.
    last: u64,
}

impl Out {
    fn ticket(&mut self) -> Ticket {
        self.last += 1;
        Ticket(self.last)
    }

    fn request(&mut self, op: v14::Op) -> Ticket {
        let ticket = self.ticket();
        self.changes.push(Change::Request { ticket, op });
        ticket
    }

    /// Notes that entries were replaced. The caller sees only the last ones, so
    /// all that was replaced becomes one splice.
    fn redraw(&mut self, splice: Option<Splice>) {
        let Some(splice) = splice else {
            return;
        };
        let mut changes = self.changes.iter_mut();
        let held = changes.find_map(|change| match change {
            Change::Transcript(held) => Some(held),
            _ => None,
        });
        match held {
            Some(held) => *held = held.then(splice),
            None => self.changes.push(Change::Transcript(splice)),
        }
    }

    fn wait(&mut self, time: Duration) -> Ticket {
        let ticket = self.ticket();
        self.changes.push(Change::Wait { ticket, time });
        ticket
    }
}

/// Everything a UI shows of one host.
#[derive(Debug, Default)]
pub struct Client {
    link: Link,
    sessions: Sessions,
    open: Option<Open>,
    skipped: bool,
    out: Out,
}

impl Client {
    /// Applies `action` at `now`, in Unix seconds.
    pub fn apply(&mut self, action: Action, now: u64) -> Vec<Change> {
        let load = |open: &Open| {
            let (older, outdated) = (open.older(), open.outdated());
            (open.load().clone(), older, outdated, open.running())
        };
        let before = self.open.as_ref().map(load);
        self.act(action, now);
        if let Some(open) = &mut self.open {
            if self.link == Link::Connected {
                let row = |session: &str| self.sessions.get(session);
                open.attach(
                    |session| Some(row(session)?.row.node.clone()),
                    &mut self.out,
                );
            }
            open.pause(&mut self.out);
        }
        let mut changes = std::mem::take(&mut self.out.changes);
        if self.open.as_ref().map(load) != before && !changes.contains(&Change::Open) {
            changes.push(Change::Load);
        }
        changes
    }

    fn act(&mut self, action: Action, now: u64) {
        let out = &mut self.out;
        let change = match action {
            Action::Link(event) => {
                // Whatever it was, the attachment of the old connection is over.
                if let Some(open) = &mut self.open {
                    open.detach();
                }
                if event == LinkEvent::Connected && std::mem::take(&mut self.skipped) {
                    out.changes.push(Change::Skipped);
                }
                self.link.apply(event, now).then_some(Change::Link)
            }
            Action::Frame(HostFrame::Draft(frame))
                if matches!(*frame, HostFrameV14::Directory { .. }) =>
            {
                let HostFrameV14::Directory { snapshot, rows, .. } = *frame else {
                    return;
                };
                let changed = self.sessions.receive(snapshot, rows, now);
                changed.then_some(Change::Sessions)
            }
            Action::Frame(frame) => {
                if let Some(open) = &mut self.open {
                    open.event(Event::Frame(frame), out);
                }
                None
            }
            Action::Skipped(skipped) => {
                if let Some(open) = &mut self.open {
                    open.event(Event::Skipped(skipped), out);
                }
                (!std::mem::replace(&mut self.skipped, true)).then_some(Change::Skipped)
            }
            Action::Answered { ticket, id, answer } => {
                if let Some(open) = &mut self.open {
                    open.answered(ticket, id, answer, out);
                }
                None
            }
            Action::Waited(ticket) => {
                if let Some(open) = &mut self.open {
                    open.waited(ticket, out);
                }
                None
            }
            Action::GroupBy(by) => self.sessions.group_by(by, now).then_some(Change::Sessions),
            Action::Open(session) => match &mut self.open {
                Some(open) if open.session() == session => {
                    open.retry();
                    None
                }
                open => {
                    *open = Some(Open::new(session));
                    Some(Change::Open)
                }
            },
            Action::LoadOlder => {
                if let Some(open) = &mut self.open {
                    open.load_older(out);
                }
                None
            }
            Action::ReadRow(key) => {
                if let Some(open) = &mut self.open {
                    open.read(key, out);
                }
                None
            }
            Action::RowRead { session, key, row } => {
                let open = self.open.as_mut();
                if let Some(open) = open.filter(|open| open.session() == session) {
                    open.row_read(key, *row, out);
                }
                None
            }
            Action::Tick => self.sessions.tick(now).then_some(Change::Sessions),
        };
        out.changes.extend(change);
    }

    pub const fn link(&self) -> &Link {
        &self.link
    }

    pub const fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    pub const fn open(&self) -> Option<&Open> {
        self.open.as_ref()
    }

    /// Whether the host sent something on this connection that this client
    /// does not know: what is shown may be incomplete, and the app may need an
    /// update.
    pub const fn skipped(&self) -> bool {
        self.skipped
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
