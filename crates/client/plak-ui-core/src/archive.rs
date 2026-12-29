//! Taking sessions off the list, and those that are off it.
//!
//! Archiving stops nothing, so work would go on out of sight. The session list
//! tells of turns and sub-agents but of no background process, which the host
//! has to ask the session's machine for. While that is not known, the user
//! decides.

use std::sync::Arc;
use std::time::Duration;

use plak_client::{Answer, Body, Call};
use plakd_wire_types::v14::AnswerV14;
use plakd_wire_types::wire;
use serde_json::json;

use crate::{Change, Fetched, NoAnswer, Out, Session, Ticket, processes};

/// How long a machine may take to name its processes before the user is asked.
const PATIENCE: Duration = Duration::from_secs(2);

/// A session about to be archived, while its processes are asked for.
#[derive(Debug)]
struct Leaving {
    session: String,
    call: Ticket,
    wait: Ticket,
}

#[derive(Debug, Default)]
pub(crate) struct Archive {
    leaving: Vec<Leaving>,
    list: Fetched<Vec<Arc<Session>>>,
    /// Whether the list was ever asked for.
    wanted: bool,
}

impl Archive {
    /// Asks what runs in `session`.
    pub(crate) fn look(&mut self, session: String, out: &mut Out) {
        if self.leaving.iter().any(|held| held.session == session) {
            return;
        }
        let path = format!("/api/sessions/{session}/processes");
        self.leaving.push(Leaving {
            session,
            call: out.call(Call::post(path, json!({}))),
            wait: out.wait(PATIENCE),
        });
    }

    /// The session whose processes `answer` tells, and whether one may still be
    /// alive, if it does tell.
    pub(crate) fn told(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
    ) -> Option<(String, Option<bool>)> {
        let at = self.leaving.iter().position(|held| held.call == ticket)?;
        let processes = answer.as_ref().ok().and_then(processes::parse);
        let runs = processes.map(|processes| !processes.running.is_empty());
        Some((self.leaving.remove(at).session, runs))
    }

    /// The session whose machine did not answer in time.
    pub(crate) fn waited(&mut self, ticket: Ticket) -> Option<String> {
        let at = self.leaving.iter().position(|held| held.wait == ticket)?;
        Some(self.leaving.remove(at).session)
    }

    pub(crate) const fn list(&self) -> &Fetched<Vec<Arc<Session>>> {
        &self.list
    }

    pub(crate) const fn wanted(&self) -> bool {
        self.wanted
    }

    /// Whether the last read of the list is over.
    pub(crate) const fn read(&self) -> bool {
        self.wanted && !self.list.loading()
    }

    /// The archived session with this ID, as far as the list was read.
    pub(crate) fn get(&self, session: &str) -> Option<&Session> {
        let mut held = self.list.value()?.iter();
        held.find(|held| held.row.session == session)
            .map(AsRef::as_ref)
    }

    pub(crate) fn load(&mut self, out: &mut Out) {
        self.wanted = true;
        let list = plak_client::wire::op(wire::Op::ListSessions {
            workspace: None,
            runner: None,
            include_archived: true,
        });
        if let Ok(list) = list {
            self.list.asked(out.request(list));
            out.changes.push(Change::ArchivedList);
        }
    }

    /// Takes the answer to [`Archive::load`]; whether `ticket` was for it.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Answer, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        let read = self.list.answered(ticket, answer, |answer| {
            let Answer::V14(AnswerV14::Sessions { rows }) = answer else {
                return None;
            };
            let archived = rows.iter().filter(|row| row.archived).cloned();
            Some(
                archived
                    .map(|row| Arc::new(Session::new(row, None)))
                    .collect(),
            )
        });
        if read {
            out.changes.push(Change::ArchivedList);
        }
        read
    }

    /// Drops those that are `listed` again.
    pub(crate) fn returned(&mut self, listed: impl Fn(&str) -> bool, out: &mut Out) {
        if let Some(held) = self.list.value_mut() {
            let before = held.len();
            held.retain(|session| !listed(&session.row.session));
            if held.len() != before {
                out.changes.push(Change::ArchivedList);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
