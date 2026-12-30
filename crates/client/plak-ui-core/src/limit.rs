//! The account that the open session's root agent runs on, the limit that
//! stopped it, and what the user decides about both.

use plak_client::view::View;
use plak_client::{Answer, Refusal};
use plakd_wire_types::v14::{self, OpV14, RequestRefusalV14, RootAccountView, RootLimit};
use plakd_wire_types::{AccountChoiceRefusal, wire};

use crate::{Account, Accounts, Limit, NoAnswer, Out, Reset, Ticket};

/// What the user decides about the account of the open session. Plak decides
/// none of it by itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountStep {
    /// Go on with the turn that the limit stopped, once it resets.
    Wait,
    /// Take [`AccountStep::Wait`] back.
    Cancel,
    /// Move the root agent to this account, and go on there with a turn that
    /// the limit stopped. Its sub-agents stay where they are.
    Move(String),
    /// Forget [`RootAccount::problem`].
    Dismiss,
}

/// What a decision is about: the account that the user saw, and the turn that
/// its limit stopped. The host refuses the decision once either is another.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Seen {
    account: String,
    turn: Option<String>,
}

impl Seen {
    fn of(told: &RootAccountView) -> Self {
        Self {
            account: told.account.clone(),
            turn: told.limit.as_ref().map(|limit| limit.turn_id.clone()),
        }
    }
}

/// How the root agent stands with its account.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Standing<'a> {
    /// No limit stopped its last turn.
    Free,
    Limited {
        /// Unix seconds; `None` when the provider did not say. It then cannot
        /// wait for it.
        resets_at: Option<u64>,
    },
    /// It goes on at this time, in Unix seconds.
    Waits {
        until: u64,
    },
    Moves {
        to: &'a str,
    },
}

/// A step that did not happen, or may not have.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    pub step: AccountStep,
    /// What the step was about. Once that is another, the same step would do
    /// something else.
    pub seen: Seen,
    pub cause: Cause,
}

/// What came of a step that is a [`Problem`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cause {
    /// It did not happen, because of this.
    Refused(String),
    /// The host did not answer, so it may have happened.
    Unanswered,
    /// The host took a move and gave it up later. The transcript says why.
    GivenUp,
}

/// A step that is not over.
#[derive(Debug)]
struct Asked {
    ticket: Ticket,
    step: AccountStep,
    seen: Seen,
    /// Whether the host took it, and whether it told how things stand since it
    /// was asked. It is over after both, which come in either order.
    taken: bool,
    told: bool,
    /// Whether it was [`over`] since then, so that a lost answer leaves no
    /// doubt.
    over: bool,
}

/// The account of the open session's root agent.
#[derive(Debug, Default)]
pub struct RootAccount {
    told: Option<RootAccountView>,
    asked: Option<Asked>,
    problem: Option<Problem>,
    /// Changes with all of it.
    version: u64,
}

impl RootAccount {
    /// As in `claude/work`.
    pub fn name(&self) -> &str {
        self.told.as_ref().map_or("", |told| &told.account)
    }

    /// For [`crate::Action::Account`], as of what is on screen.
    pub fn seen(&self) -> Seen {
        self.told.as_ref().map_or_default(Seen::of)
    }

    pub fn standing(&self) -> Standing<'_> {
        let moves = self.told.as_ref().and_then(|told| told.moving_to.as_ref());
        let asks = match &self.asked {
            Some(Asked {
                step: AccountStep::Move(to),
                ..
            }) => Some(to),
            _ => None,
        };
        match (moves.or(asks), self.limit()) {
            (Some(to), _) => Standing::Moves { to },
            (None, None) => Standing::Free,
            (None, Some(limit)) => match limit.continue_at {
                Some(until) => Standing::Waits { until },
                None => Standing::Limited {
                    resets_at: limit.resets_at,
                },
            },
        }
    }

    /// Whether a step is under way. Another one is ignored until it is over.
    pub fn busy(&self) -> bool {
        self.asked.is_some() || matches!(self.standing(), Standing::Moves { .. })
    }

    /// What went wrong with the last step, until something changes. One without
    /// an answer stays until the host shows that it happened, or that it is
    /// about something else by now.
    pub const fn problem(&self) -> Option<&Problem> {
        self.problem.as_ref()
    }

    fn limit(&self) -> Option<&RootLimit> {
        self.told.as_ref()?.limit.as_ref()
    }

    pub(crate) const fn known(&self) -> bool {
        self.told.is_some()
    }

    pub(crate) const fn version(&self) -> u64 {
        self.version
    }

    /// Whether a message must wait in the queue. As a prompt it would run at
    /// once, on the account that is used up.
    pub fn holds(&self) -> bool {
        let asks = self.asked.as_ref().map(|asked| &asked.step);
        matches!(asks, Some(AccountStep::Wait))
            || matches!(
                self.standing(),
                Standing::Waits { .. } | Standing::Moves { .. }
            )
    }

    /// Whether a step has no answer yet. A message sent now could reach the host
    /// first, and run on the account that the user leaves.
    pub(crate) fn asks(&self) -> bool {
        self.asked.as_ref().is_some_and(|asked| !asked.taken)
    }

    /// Takes how things stand from the host.
    pub(crate) fn tell(&mut self, told: &RootAccountView) {
        self.version += 1;
        let was = self.told.replace(told.clone());
        let changed = was.as_ref() != Some(told);
        self.problem.take_if(|problem| match problem.cause {
            Cause::Unanswered => over(told, &problem.step, &problem.seen),
            Cause::Refused(_) | Cause::GivenUp => changed,
        });
        if let Some(was) = was
            && let Some(to) = &was.moving_to
        {
            self.check(to.clone(), Seen::of(&was));
        }
        if let Some(asked) = &mut self.asked {
            asked.told = true;
            asked.over |= over(told, &asked.step, &asked.seen);
        }
        self.settle();
    }

    /// Notes when the root agent is neither on its way to `to` nor there.
    fn check(&mut self, to: String, seen: Seen) {
        if let Some(told) = &self.told
            && told.moving_to.is_none()
            && told.account != to
        {
            self.problem = Some(Problem {
                step: AccountStep::Move(to),
                seen,
                cause: Cause::GivenUp,
            });
        }
    }

    fn settle(&mut self) {
        if let Some(asked) = self.asked.take_if(|asked| asked.taken && asked.told)
            && let AccountStep::Move(to) = asked.step
        {
            self.check(to, asked.seen);
        }
    }

    /// Asks the host for `step`, unless another one is under way or the
    /// session no longer stands as the user saw it. `view` is the session's,
    /// while it is live.
    pub(crate) fn ask(
        &mut self,
        step: AccountStep,
        seen: Seen,
        view: Option<&View>,
        out: &mut Out,
    ) {
        if step == AccountStep::Dismiss {
            self.version += u64::from(self.problem.take().is_some());
            return;
        }
        if !self.known() || self.busy() || self.seen() != seen {
            return;
        }
        let waits = matches!(self.standing(), Standing::Waits { .. });
        let Some(attachment) = view.map(|view| view.attachment) else {
            self.version += 1;
            let cause = Cause::Refused("the session is not loaded".into());
            self.problem = Some(Problem { step, seen, cause });
            return;
        };
        let op = match (&step, seen.turn.clone()) {
            (AccountStep::Move(to), turn_id) if *to != seen.account => OpV14::MoveRootAccount {
                attachment,
                from: seen.account.clone(),
                to: to.clone(),
                turn_id,
            },
            (AccountStep::Wait, Some(turn_id)) if !waits => OpV14::ContinueAtReset {
                attachment,
                turn_id,
            },
            (AccountStep::Cancel, Some(turn_id)) if waits => OpV14::CancelContinue {
                attachment,
                turn_id,
            },
            _ => return,
        };
        self.version += 1;
        // Asked for again, it may still have been done before.
        self.problem
            .take_if(|problem| problem.step != step || problem.cause != Cause::Unanswered);
        self.asked = Some(Asked {
            ticket: out.request(v14::Op::Draft(op)),
            step,
            seen,
            taken: false,
            told: false,
            over: false,
        });
    }

    /// Takes the answer to a step; whether `ticket` was for one.
    pub(crate) fn answered(&mut self, ticket: Ticket, answer: &Result<Answer, NoAnswer>) -> bool {
        let Some(asked) = self.asked.as_mut().filter(|asked| asked.ticket == ticket) else {
            return false;
        };
        self.version += 1;
        let cause = match answer {
            Ok(Answer::Wire(wire::Answer::Accepted { .. })) => {
                asked.taken = true;
                self.problem
                    .take_if(|problem| problem.cause == Cause::Unanswered);
                self.settle();
                return true;
            }
            Ok(_) | Err(NoAnswer::Unknown(_)) => Cause::Unanswered,
            Err(reason) => Cause::Refused(reason.to_string()),
        };
        if let Some(asked) = self.asked.take()
            && !(asked.over && cause == Cause::Unanswered)
        {
            let Asked { step, seen, .. } = asked;
            self.problem = Some(Problem { step, seen, cause });
        }
        true
    }

    /// The attachment is over, and with it what was asked on it. The next one
    /// tells how things stand.
    pub(crate) fn detach(&mut self) {
        if let Some(asked) = self.asked.take() {
            self.version += 1;
            if !asked.taken && !asked.over {
                self.problem = Some(Problem {
                    step: asked.step,
                    seen: asked.seen,
                    cause: Cause::Unanswered,
                });
            }
        }
    }
}

/// Whether `step`, asked for when things stood as in `seen`, happened as far as
/// `told` shows, or is about another account or turn than `told`.
fn over(told: &RootAccountView, step: &AccountStep, seen: &Seen) -> bool {
    let limit = told.limit.as_ref();
    let waits = limit.is_some_and(|limit| limit.continue_at.is_some());
    Seen::of(told) != *seen
        || match step {
            AccountStep::Wait => waits,
            AccountStep::Cancel => !waits,
            AccountStep::Move(to) => told.moving_to.as_ref() == Some(to),
            AccountStep::Dismiss => false,
        }
}

/// Why the host refused an [`AccountStep`], for a reader; `None` when it
/// refused something else.
pub fn step_refusal(refusal: &Refusal) -> Option<String> {
    let v14::RequestRefusal::Draft(RequestRefusalV14::AccountChoiceRefused { reason }) = &refusal.0
    else {
        return None;
    };
    Some(match &**reason {
        AccountChoiceRefusal::RootBusy => {
            "the agent is working; stop its turn or wait for its end".into()
        }
        AccountChoiceRefusal::NoFailedTurn => "another turn came after the stopped one".into(),
        AccountChoiceRefusal::AlreadyContinued => "the stopped turn already goes on".into(),
        AccountChoiceRefusal::NoResetTime => {
            "the provider did not say when the limit resets".into()
        }
        AccountChoiceRefusal::AccountChoiceInvalid {
            account, reason, ..
        } => format!("{account} cannot be used: {reason}"),
        AccountChoiceRefusal::AccountChoiceRequired { .. } => {
            "another account must be chosen first".into()
        }
        AccountChoiceRefusal::Failed { reason } => reason.clone(),
    })
}

/// An account that the root agent can move to.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice<'a> {
    pub name: &'a str,
    pub left: Left<'a>,
    /// The models and functions whose own limit is used up.
    pub without: Vec<&'a str>,
}

/// What is left of an account.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Left<'a> {
    /// The least that one of its limits leaves, as [`Limit::left`].
    Percent(u8),
    /// This limit is used up.
    Nothing(&'a Limit),
    /// It is still being read.
    Unread,
    /// It could not be read, or the provider does not say.
    Unknown,
}

impl Left<'_> {
    /// Most first, and what is not known before nothing.
    pub(crate) fn order(&self) -> u8 {
        match self {
            Self::Percent(left) => 100 - left,
            Self::Unread | Self::Unknown => 101,
            Self::Nothing(_) => 102,
        }
    }
}

/// Whether `limit` is used up at `now`. What was read before a reset does not
/// count after it.
fn used_up(limit: &Limit, now: u64) -> bool {
    limit.used_up && !matches!(limit.resets, Some(Reset::At(at)) if at <= now)
}

/// What is left of the account `name`.
pub(crate) fn choice<'a>(name: &'a str, accounts: &'a Accounts, now: u64) -> Choice<'a> {
    let account = find(accounts, name);
    let limits = account.and_then(Account::limits);
    let all = || limits.into_iter().flat_map(|limits| &limits.all);
    // The one that lasts longest says when the account is of use again.
    let resets = |limit: &&Limit| match limit.resets {
        Some(Reset::At(at)) => at,
        _ => u64::MAX,
    };
    let whole = || all().filter(|limit| limit.group.is_none());
    let nothing = whole()
        .filter(|limit| used_up(limit, now))
        .max_by_key(resets);
    let least = whole()
        .filter(|limit| !limit.used_up)
        .filter_map(|limit| limit.left);
    let left = match (nothing, least.min()) {
        (Some(limit), _) => Left::Nothing(limit),
        (None, Some(left)) => Left::Percent(left),
        _ if limits.is_none()
            && account.map_or_else(|| accounts.gateway().loading(), Account::loading) =>
        {
            Left::Unread
        }
        _ => Left::Unknown,
    };
    let without = all().filter(|limit| used_up(limit, now));
    Choice {
        name,
        left,
        without: without.filter_map(|limit| limit.group.as_deref()).collect(),
    }
}

/// The accounts that `root` can move to, those with most left first: the
/// usable ones of its provider. Until the gateway first lists its accounts they
/// are those that the host named with the limit, which it does only once.
pub(crate) fn choices<'a>(
    root: &'a RootAccount,
    accounts: &'a Accounts,
    now: u64,
) -> Vec<Choice<'a>> {
    let Some(told) = &root.told else {
        return Vec::new();
    };
    let usable = accounts.all().iter().filter(|account| account.ready);
    let usable = usable.map(|account| &*account.name);
    let usable = usable.filter(|name| name.split('/').next() == Some(&told.kind));
    let offered = told.limit.as_ref().map(|limit| &limit.alternatives);
    let offered = offered.filter(|_| !accounts.known());
    let offered = offered.into_iter().flatten().map(String::as_str);
    let names = usable.chain(offered).filter(|name| *name != told.account);
    let mut all: Vec<_> = names.map(|name| choice(name, accounts, now)).collect();
    all.sort_by_key(|choice| choice.left.order());
    all
}

fn find<'a>(accounts: &'a Accounts, name: &str) -> Option<&'a Account> {
    accounts.all().iter().find(|account| account.name == name)
}

/// Seconds that a provider's two answers about one reset may differ.
const SAME: u64 = 300;

/// The limit that stopped `root`, when what its account tells leaves no doubt
/// which of them it was.
pub(crate) fn reached<'a>(root: &RootAccount, accounts: &'a Accounts) -> Option<&'a Limit> {
    let resets_at = root.limit()?.resets_at;
    let same = |limit: &&Limit| match (&limit.resets, resets_at) {
        (Some(Reset::At(at)), Some(told)) => at.abs_diff(told) <= SAME,
        _ => true,
    };
    let limits = &find(accounts, root.name())?.limits()?.all;
    let used = limits.iter().filter(|limit| limit.used_up);
    let mut found = used.filter(same);
    found.next().filter(|_| found.next().is_none())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
