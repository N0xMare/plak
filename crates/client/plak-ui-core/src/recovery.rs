//! The recovery of the open session, once a turn ended and nobody can tell
//! what its last command did, as when the runner restarted under it.

use std::time::Duration;

use plak_client::Answer;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::v14::{AttentionReason, SessionRow};
use plakd_wire_types::wire;

use crate::{NoAnswer, Open, Out, Ticket, UNEXPECTED, intent_op};

/// How long the host has from its answer until the session list shows the end,
/// before the user can ask again.
const PATIENCE: Duration = Duration::from_secs(15);

/// How a session that needs a recovery stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Recovery {
    /// [`Action::Recover`](crate::Action::Recover) starts it. `problem` is why
    /// the last one did not.
    Needed { problem: Option<String> },
    /// It was asked for, and because of `reason` nobody can tell whether it was
    /// done. It can be asked for again: that repeats nothing.
    Unsure { reason: String },
    /// It was asked for, and the session list does not show its end yet.
    UnderWay,
    /// The host took the request a while ago, and the list still shows none. It
    /// may be trying, or be done: the list can show the need of a turn that is
    /// closed until the next message. It can be asked for again as well.
    Unfinished,
}

/// Since when `row` needs a recovery. The host says so of a turn that ended
/// this way until it is closed, and of a session that it stopped at one.
pub(crate) fn needed(row: &SessionRow) -> Option<u64> {
    let mut reasons = row.attention.iter();
    reasons.find_map(|reason| match reason {
        AttentionReason::RecoveryRequired { since } => Some(*since),
        _ => None,
    })
}

#[derive(Debug)]
enum Asked {
    /// The host did not answer yet.
    Sent(Ticket),
    /// It took the request, and this wait for the session list runs.
    Taken(Ticket),
    /// That wait is over.
    Unfinished,
    /// It did not happen.
    Failed(String),
    /// It may have happened.
    Unsure(String),
}

/// What was asked of the host for the open session.
#[derive(Debug, Default)]
pub(crate) struct Repair {
    asked: Option<Asked>,
    /// [`needed`] of the session, when it last changed.
    since: Option<u64>,
}

impl Repair {
    pub(crate) fn standing(&self) -> Recovery {
        match &self.asked {
            Some(Asked::Sent(_) | Asked::Taken(_)) => Recovery::UnderWay,
            Some(Asked::Unfinished) => Recovery::Unfinished,
            Some(Asked::Unsure(reason)) => Recovery::Unsure {
                reason: reason.clone(),
            },
            Some(Asked::Failed(problem)) => Recovery::Needed {
                problem: Some(problem.clone()),
            },
            None => Recovery::Needed { problem: None },
        }
    }

    /// Asks for the recovery of `open`, unless that is under way or the session
    /// is not live.
    pub(crate) fn ask(&mut self, open: &Open, out: &mut Out) {
        let Some(view) = open
            .live()
            .filter(|_| self.standing() != Recovery::UnderWay)
        else {
            return;
        };
        self.asked = Some(match intent_op(view.attachment, SessionIntent::Recover) {
            Ok(op) => Asked::Sent(out.request(op)),
            Err(reason) => Asked::Failed(reason),
        });
    }

    /// Takes since when the session needs a recovery. What was asked for the
    /// last one is not about another, nor is what still comes of it.
    pub(crate) fn follow(&mut self, since: Option<u64>) {
        if self.since != since {
            self.since = since;
            self.asked = None;
        }
    }

    /// Takes the answer to the request; whether `ticket` was for it.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Answer, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        if !matches!(&self.asked, Some(Asked::Sent(asked)) if *asked == ticket) {
            return false;
        }
        self.asked = Some(match answer {
            Ok(Answer::Wire(wire::Answer::Accepted { .. })) => Asked::Taken(out.wait(PATIENCE)),
            Ok(_) => Asked::Unsure(UNEXPECTED.into()),
            Err(NoAnswer::Refused(reason)) => Asked::Failed(if reason.trim().is_empty() {
                "the host refused".into()
            } else {
                reason.clone()
            }),
            Err(reason) => Asked::Unsure(reason.to_string()),
        });
        true
    }

    /// The time for the session list is over.
    pub(crate) fn waited(&mut self, ticket: Ticket) {
        if matches!(&self.asked, Some(Asked::Taken(wait)) if *wait == ticket) {
            self.asked = Some(Asked::Unfinished);
        }
    }

    /// The connection is over, and with it an answer that did not come.
    pub(crate) fn detach(&mut self) {
        if matches!(self.asked, Some(Asked::Sent(_))) {
            let ended = "the connection ended before the host answered";
            self.asked = Some(Asked::Unsure(ended.into()));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
