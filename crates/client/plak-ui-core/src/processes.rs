//! The background processes of the open session, read again while they are
//! looked at.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::time::Duration;

use plak_client::{Body, Call};
use plakd_wire_types::views::{ProcessStatus, ProcessView};
use serde::Deserialize;
use serde_json::json;

use crate::{Change, Control, Fetched, NoAnswer, Out, Ticket};

/// The time from one answer to the next read.
const PAUSE: Duration = Duration::from_secs(3);

/// The processes of a session, its root agent's and its sub-agents'.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcessList {
    /// Those that may still be alive, the oldest first, so that a new one
    /// moves none.
    pub running: Vec<ProcessView>,
    /// Those that are over, the last one to end first.
    pub finished: Vec<ProcessView>,
}

#[derive(Debug, Default)]
pub(crate) struct Processes {
    pub(crate) list: Fetched<ProcessList>,
    watched: bool,
    /// The wait before the next read.
    pause: Option<Ticket>,
    /// Those the user stopped that ran when last read.
    stopping: BTreeSet<String>,
}

impl Processes {
    pub(crate) fn watch(&mut self, watched: bool) {
        self.watched = watched;
        self.pause = self.pause.take().filter(|_| watched);
    }

    /// Reads the processes of `session` when that is due.
    pub(crate) fn follow(&mut self, session: &str, out: &mut Out) {
        if self.watched && self.pause.is_none() && !self.list.loading() {
            let path = format!("/api/sessions/{session}/processes");
            self.list.read(Call::post(path, json!({})), out);
        }
    }

    pub(crate) fn waited(&mut self, ticket: Ticket) {
        self.pause.take_if(|asked| *asked == ticket);
    }

    /// Takes the answer to the last read; whether `ticket` is for it.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        if !self.list.answered(ticket, answer, parse) {
            return false;
        }
        if let Some(list) = self.list.value() {
            // One read before the stop reached the host still runs there.
            self.stopping.retain(|id| {
                let mut running = list.running.iter();
                running.any(|held| held.id == *id && held.status == ProcessStatus::Running)
            });
        }
        self.pause = self.watched.then(|| out.wait(PAUSE));
        true
    }

    /// Takes a stop that was asked for, or that failed.
    pub(crate) fn note(&mut self, change: &Change) -> bool {
        match change {
            Change::Failed {
                control: Control::StopProcess { id, .. },
                ..
            } => self.stopping.remove(id),
            _ => false,
        }
    }

    pub(crate) fn stop(&mut self, id: String) {
        self.stopping.insert(id);
    }

    pub(crate) fn stopping(&self, id: &str) -> bool {
        self.stopping.contains(id)
    }
}

pub(crate) fn parse(body: &Body) -> Option<ProcessList> {
    let all = Vec::<ProcessView>::deserialize(body.value.get("processes")?).ok()?;
    let (mut running, mut finished): (Vec<_>, Vec<_>) =
        (all.into_iter()).partition(|process| process.status.is_live());
    running.sort_by_key(|process| process.started_at);
    finished.sort_by_key(|process| {
        Reverse(
            process
                .started_at
                .saturating_mul(1000)
                .saturating_add(process.elapsed_ms),
        )
    });
    Some(ProcessList { running, finished })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
