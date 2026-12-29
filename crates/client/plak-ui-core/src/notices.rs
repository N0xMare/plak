//! What a UI tells the user about sessions they do not look at.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::sessions::{Session, Sessions};
use crate::{Change, Out, Ticket};

/// How long something waits before it is told, and must still be so. What
/// happens meanwhile is told with it.
const SETTLE: Duration = Duration::from_secs(3);
/// Seconds until the same is told again of a session nobody looked at since.
const AGAIN: u64 = 60 * 60;

/// Something to tell the user, once.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Notice {
    pub news: News,
    /// The sessions it happened to, at least one.
    pub sessions: Vec<Arc<Session>>,
}

/// What happened to a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum News {
    /// It came to need the user: [`Session::need`] tells why.
    NeedsYou,
    /// Its root agent ended its work, and no sub-agent goes on. A turn that
    /// was stopped is no news to whoever stopped it.
    Finished,
}

impl News {
    /// What happened to a session that was `before`, if anything. After a time
    /// without a connection, `behind`, only that it needs the user still
    /// matters.
    fn of(before: Option<&Session>, session: &Session, behind: bool) -> Option<Self> {
        let need = session.need();
        if need.is_some() {
            (before.and_then(Session::need) != need).then_some(Self::NeedsYou)
        } else {
            let worked = !behind && before.is_some_and(Session::agents_run);
            (worked && session.finished()).then_some(Self::Finished)
        }
    }

    fn holds(self, session: &Session) -> bool {
        match self {
            Self::NeedsYou => session.need().is_some(),
            Self::Finished => session.finished(),
        }
    }
}

/// What is told of the session list, and when.
#[derive(Debug, Default)]
pub(crate) struct Notices {
    /// The list as it was last; `None` before the first one, which tells
    /// nothing.
    known: Option<BTreeMap<String, Arc<Session>>>,
    /// Whether the next list is the first one of its connection.
    pub behind: bool,
    /// What happened and is not told yet, until the wait ends.
    untold: BTreeMap<String, News>,
    wait: Option<Ticket>,
    /// What was told of each session since the user last looked at it, as it
    /// was then, and when.
    told: BTreeMap<String, Vec<(Arc<Session>, u64)>>,
    /// Whether the user has the open session in sight.
    pub looking: bool,
}

impl Notices {
    pub fn connected(&mut self) {
        self.behind = true;
    }

    /// Notes what the list the host just sent tells.
    pub fn listed(&mut self, sessions: &Sessions, out: &mut Out) {
        let behind = std::mem::take(&mut self.behind);
        let list = sessions.all();
        if let Some(known) = self.known.replace(list.clone()) {
            for (id, session) in list {
                let before = known.get(id).map(AsRef::as_ref);
                if let Some(news) = News::of(before, session, behind) {
                    self.untold.insert(id.clone(), news);
                }
            }
        }
        self.told.retain(|id, _| list.contains_key(id));
        if !self.untold.is_empty() && self.wait.is_none() {
            self.wait = Some(out.wait(SETTLE));
        }
    }

    /// Forgets what the user sees by themselves: all of the `open` session,
    /// while they look at it.
    pub fn seen(&mut self, open: Option<&str>) {
        if let Some(open) = open.filter(|_| self.looking) {
            self.untold.remove(open);
            self.told.remove(open);
        }
    }

    /// Tells what is still so when the wait of `ticket` ends, and says whether
    /// that was its wait.
    pub fn waited(&mut self, ticket: Ticket, sessions: &Sessions, now: u64, out: &mut Out) -> bool {
        if self.wait.take_if(|wait| *wait == ticket).is_none() {
            return false;
        }
        let untold = std::mem::take(&mut self.untold);
        for news in [News::NeedsYou, News::Finished] {
            let ids = untold.iter().filter(|(_, of)| **of == news);
            let still = ids.filter_map(|(id, _)| Some((id, sessions.all().get(id)?)));
            let mut fresh = Vec::new();
            for (id, session) in still.filter(|(_, session)| news.holds(session)) {
                let told = self.told.entry(id.clone()).or_default();
                told.retain(|(_, at)| now.saturating_sub(*at) < AGAIN);
                if !told.iter().any(|(was, _)| was.need() == session.need()) {
                    told.push((Arc::clone(session), now));
                    fresh.push(Arc::clone(session));
                }
            }
            if !fresh.is_empty() {
                out.changes.push(Change::Tell(Notice {
                    news,
                    sessions: fresh,
                }));
            }
        }
        true
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
