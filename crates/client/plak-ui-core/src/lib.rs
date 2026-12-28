//! The state behind a Plak UI, without a UI, a socket or a clock.
//!
//! A UI owns one [`Client`]. It passes in each [`Action`] with the current
//! time and redraws what the returned [`Change`]s name.

use plakd_wire_types::v14::{HostFrame, HostFrameV14};
use plakd_wire_types::views::transcript::RowKey;

mod link;
mod sessions;
mod transcript;

pub use link::{Link, LinkEvent};
pub use sessions::{GroupBy, GroupKey, INACTIVE_AFTER, Session, SessionGroup, Sessions, Status};
pub use transcript::{
    Cut, Entry, GroupId, ReadState, Row, RowId, Shown, Splice, ToolGroup, Transcript,
};

/// Something the user did, the connection reported, or time passing.
#[derive(Clone, Debug)]
pub enum Action {
    /// The connection changed.
    Link(LinkEvent),
    /// The host sent a frame that answers no request.
    Frame(HostFrame),
    /// Group the session list another way.
    GroupBy(GroupBy),
    /// Show this session's transcript. Opening the one already open, as after
    /// a reconnect, keeps its rows and their identities.
    Open(String),
    /// Show no transcript.
    Close,
    /// Read the whole body of a cut row of the open transcript.
    ReadRow(RowKey),
    /// The answer to [`Change::ReadRow`]: the whole body, or why it cannot be
    /// read. Every read needs one, also when the connection drops.
    RowRead {
        /// The session that was open when the read was sent.
        session: String,
        key: RowKey,
        text: Result<String, String>,
    },
    /// Time passed: sessions become inactive without a message from the host.
    Tick,
}

/// What an action changed, for the UI to redraw.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    /// [`Client::link`].
    Link,
    /// [`Client::sessions`].
    Sessions,
    /// Another session, or none, is open.
    Open,
    /// These entries of the open transcript.
    Transcript(Splice),
    /// Nothing to redraw: send a read of this row's whole body to the host.
    ReadRow(RowKey),
}

/// The open session.
#[derive(Debug)]
pub struct Open {
    pub session: String,
    pub transcript: Transcript,
}

/// Everything a UI shows of one host.
#[derive(Debug, Default)]
pub struct Client {
    link: Link,
    sessions: Sessions,
    open: Option<Open>,
}

impl Client {
    /// Applies `action` at `now`, in Unix seconds.
    pub fn apply(&mut self, action: Action, now: u64) -> Vec<Change> {
        let change = match action {
            Action::Link(event) => self.link.apply(event, now).then_some(Change::Link),
            Action::Frame(frame) => return self.frame(frame, now),
            Action::GroupBy(by) => self.sessions.group_by(by, now).then_some(Change::Sessions),
            Action::Open(session) => {
                let other = self
                    .open
                    .as_ref()
                    .is_none_or(|open| open.session != session);
                other.then(|| {
                    self.open = Some(Open {
                        session,
                        transcript: Transcript::default(),
                    });
                    Change::Open
                })
            }
            Action::Close => self.open.take().map(|_| Change::Open),
            Action::ReadRow(key) => {
                let splice = self.transcript_mut().and_then(|open| open.ask(key));
                return splice.map_or_else(Vec::new, |splice| {
                    vec![Change::ReadRow(key), Change::Transcript(splice)]
                });
            }
            Action::RowRead { session, key, text } => self
                .open
                .as_mut()
                .filter(|open| open.session == session)
                .and_then(|open| open.transcript.answer(key, text))
                .map(Change::Transcript),
            Action::Tick => self.sessions.tick(now).then_some(Change::Sessions),
        };
        change.into_iter().collect()
    }

    fn frame(&mut self, frame: HostFrame, now: u64) -> Vec<Change> {
        let HostFrame::Draft(frame) = frame else {
            return Vec::new();
        };
        match *frame {
            HostFrameV14::Directory { snapshot, rows, .. } => self
                .sessions
                .receive(snapshot, rows, now)
                .then_some(Change::Sessions)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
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

    /// The open transcript, for the view that holds its rows to feed.
    pub fn transcript_mut(&mut self) -> Option<&mut Transcript> {
        self.open.as_mut().map(|open| &mut open.transcript)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
