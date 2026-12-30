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
    /// Whether the first list came, which tells nothing.
    listed: bool,
    /// Whether the next list is the first one of its connection.
    behind: bool,
    /// What happened, until the wait ends.
    untold: BTreeMap<String, News>,
    wait: Option<Ticket>,
    /// What was asked to tell last of each session since the user last looked
    /// at it. The answer can take as long as they like.
    asked: BTreeMap<String, News>,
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

    /// Notes what the list the host just sent tells. `changed` has the sessions
    /// that are not as they were, and how they were.
    pub fn listed(
        &mut self,
        changed: Vec<(String, Option<Arc<Session>>)>,
        sessions: &Sessions,
        out: &mut Out,
    ) {
        let behind = std::mem::take(&mut self.behind);
        let first = !std::mem::replace(&mut self.listed, true);
        for (id, before) in changed {
            let Some(session) = sessions.get(&id) else {
                self.asked.remove(&id);
                self.told.remove(&id);
                continue;
            };
            let news = News::of(before.as_deref(), session, behind);
            if let Some(news) = news.filter(|_| !first) {
                self.untold.insert(id, news);
            }
        }
        if !self.untold.is_empty() && self.wait.is_none() {
            self.wait = Some(out.wait(SETTLE));
        }
    }

    /// Forgets what the user sees by themselves: all of the `open` session,
    /// while they look at it.
    pub fn seen(&mut self, open: Option<&str>) {
        if let Some(open) = open.filter(|_| self.looking) {
            self.untold.remove(open);
            self.asked.remove(open);
            self.told.remove(open);
        }
    }

    /// Asks to tell what is still so when the wait of `ticket` ends, and says
    /// whether that was its wait.
    pub fn waited(&mut self, ticket: Ticket, sessions: &Sessions, now: u64, out: &mut Out) -> bool {
        if self.wait.take_if(|wait| *wait == ticket).is_none() {
            return false;
        }
        let untold = std::mem::take(&mut self.untold);
        for news in [News::NeedsYou, News::Finished] {
            let ids = untold.iter().filter(|(_, of)| **of == news);
            let Some(notice) = self.fresh(news, ids.map(|(id, _)| &**id), sessions, now) else {
                continue;
            };
            let ids = notice.sessions.iter().map(|of| of.row.session.clone());
            self.asked.extend(ids.map(|id| (id, news)));
            out.changes.push(Change::AskToTell(notice));
        }
        true
    }

    /// Tells what is still so of `notice`, but nothing of a session the user
    /// looked at since it was asked. Only what is told here counts as told.
    pub fn tell(&mut self, notice: &Notice, sessions: &Sessions, now: u64, out: &mut Out) {
        let ids = notice.sessions.iter().map(|session| &*session.row.session);
        let ids = ids.filter(|id| self.asked.get(*id) == Some(&notice.news));
        let Some(notice) = self.fresh(notice.news, ids, sessions, now) else {
            return;
        };
        for session in &notice.sessions {
            let told = self.told.entry(session.row.session.clone()).or_default();
            told.retain(|(_, at)| now.saturating_sub(*at) < AGAIN);
            told.push((Arc::clone(session), now));
        }
        out.changes.push(Change::Tell(notice));
    }

    /// `news` of those of these sessions that it holds for and that were not
    /// told of it, as they are now.
    fn fresh<'a>(
        &self,
        news: News,
        ids: impl Iterator<Item = &'a str>,
        sessions: &Sessions,
        now: u64,
    ) -> Option<Notice> {
        let new = |session: &&Arc<Session>| {
            let told = self.told.get(&session.row.session);
            !told
                .into_iter()
                .flatten()
                .any(|(was, at)| now.saturating_sub(*at) < AGAIN && was.need() == session.need())
        };
        let held = ids.filter_map(|id| sessions.all().get(id));
        let still = held.filter(|session| news.holds(session)).filter(new);
        let sessions: Vec<_> = still.cloned().collect();
        (!sessions.is_empty()).then_some(Notice { news, sessions })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
