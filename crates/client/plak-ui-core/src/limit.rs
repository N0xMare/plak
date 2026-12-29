//! The account that the open session's root agent runs on, the limit that
//! stopped it, and what the user decides about both.

use plak_client::view::View;
use plak_client::{Answer, Refusal};
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::v14::{self, OpV14, RequestRefusalV14, RootAccountView, RootLimit};
use plakd_wire_types::{AccountChoiceRefusal, SurfaceIntent, Vertical, wire};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::Error;

use crate::{Account, Accounts, Limit, NoAnswer, Out, Reset, Ticket, UNEXPECTED};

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

/// A step that did not happen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    pub step: AccountStep,
    /// `None` when only the transcript says why: the host took a move and gave
    /// it up later.
    pub reason: Option<String>,
}

/// A step that is not over.
#[derive(Debug)]
struct Asked {
    ticket: Ticket,
    step: AccountStep,
    /// Whether the host took it, and whether it told how things stand since it
    /// was asked. It is over after both, which come in either order.
    taken: bool,
    told: bool,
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

    /// Why the last step did not happen, until something changes.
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
    pub(crate) fn holds(&self) -> bool {
        let asks = self.asked.as_ref().map(|asked| &asked.step);
        matches!(asks, Some(AccountStep::Wait))
            || matches!(
                self.standing(),
                Standing::Waits { .. } | Standing::Moves { .. }
            )
    }

    /// Takes how things stand from the host.
    pub(crate) fn tell(&mut self, told: &RootAccountView) {
        self.version += 1;
        let was = self.told.replace(told.clone());
        if was.as_ref() != Some(told) {
            self.problem = None;
        }
        let moved = was.and_then(|was| was.moving_to);
        self.check(moved);
        if let Some(asked) = &mut self.asked {
            asked.told = true;
        }
        self.settle();
    }

    /// Notes when the root agent is neither on its way to `to` nor there.
    fn check(&mut self, to: Option<String>) {
        if let Some(to) = to
            && let Some(told) = &self.told
            && told.moving_to.is_none()
            && told.account != to
        {
            self.problem = Some(Problem {
                step: AccountStep::Move(to),
                reason: None,
            });
        }
    }

    fn settle(&mut self) {
        if let Some(asked) = self.asked.take_if(|asked| asked.taken && asked.told)
            && let AccountStep::Move(to) = asked.step
        {
            self.check(Some(to));
        }
    }

    /// Asks the host for `step`, unless another one is under way or the
    /// session no longer stands as it did when the user chose it. `view` is
    /// the session's, while it is live.
    pub(crate) fn ask(&mut self, step: AccountStep, view: Option<&View>, out: &mut Out) {
        if step == AccountStep::Dismiss {
            self.version += u64::from(self.problem.take().is_some());
            return;
        }
        let Some(told) = self.told.as_ref().filter(|_| !self.busy()) else {
            return;
        };
        let turn = told.limit.as_ref().map(|limit| limit.turn_id.clone());
        let waits = matches!(self.standing(), Standing::Waits { .. });
        let op = match (view, &step) {
            (None, _) => Err("the session is not loaded".to_owned()),
            (Some(view), AccountStep::Move(to)) if *to != told.account => {
                choose(view.attachment, &told.kind, to, turn.is_some())
            }
            (Some(view), AccountStep::Wait) if !waits && let Some(turn_id) = turn => {
                Ok(v14::Op::Draft(OpV14::ContinueAtReset {
                    attachment: view.attachment,
                    turn_id,
                }))
            }
            (Some(view), AccountStep::Cancel) if waits && let Some(turn_id) = turn => {
                Ok(v14::Op::Draft(OpV14::CancelContinue {
                    attachment: view.attachment,
                    turn_id,
                }))
            }
            _ => return,
        };
        self.version += 1;
        self.problem = None;
        match op {
            Ok(op) => {
                self.asked = Some(Asked {
                    ticket: out.request(op),
                    step,
                    taken: false,
                    told: false,
                });
            }
            Err(reason) => self.refuse(step, reason),
        }
    }

    fn refuse(&mut self, step: AccountStep, reason: String) {
        let reason = Some(reason);
        self.problem = Some(Problem { step, reason });
    }

    /// Takes the answer to a step; whether `ticket` was for one.
    pub(crate) fn answered(&mut self, ticket: Ticket, answer: &Result<Answer, NoAnswer>) -> bool {
        let Some(asked) = self.asked.as_mut().filter(|asked| asked.ticket == ticket) else {
            return false;
        };
        self.version += 1;
        let reason = match answer {
            Ok(Answer::Wire(wire::Answer::Accepted { .. })) => {
                asked.taken = true;
                self.settle();
                return true;
            }
            Ok(_) => UNEXPECTED.to_owned(),
            Err(reason) => reason.to_string(),
        };
        if let Some(asked) = self.asked.take() {
            self.refuse(asked.step, reason);
        }
        true
    }

    /// The attachment is over, and with it what was asked on it. The next one
    /// tells how things stand.
    pub(crate) fn detach(&mut self) {
        if let Some(asked) = self.asked.take() {
            self.version += 1;
            if !asked.taken {
                let reason = "the connection ended before the host answered";
                self.refuse(asked.step, reason.into());
            }
        }
    }
}

/// The request that moves the root agent to `account`.
fn choose(attachment: u64, kind: &str, account: &str, go_on: bool) -> Result<v14::Op, String> {
    let kind: Result<_, Error> = Vertical::deserialize(kind.into_deserializer());
    let kind = kind.map_err(|_| "this app does not know the account's provider".to_owned())?;
    let intent = SurfaceIntent::ChooseAccount {
        kind,
        account: account.to_owned(),
        continue_failed: go_on,
    };
    let op = wire::Op::Intent {
        attachment,
        intent: SessionIntent::Extension(intent),
        client_id: None,
        blobs: Vec::new(),
    };
    plak_client::wire::op(op).map_err(|error| error.to_string())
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
        AccountChoiceRefusal::NoFailedTurn => "there is no stopped turn to go on with".into(),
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
    /// The least that one of its limits leaves, in percent.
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
    fn order(&self) -> u8 {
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
    limit.left == Some(0) && !matches!(limit.resets, Some(Reset::At(at)) if at <= now)
}

fn choice<'a>(name: &'a str, account: Option<&'a Account>, reads: bool, now: u64) -> Choice<'a> {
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
        .filter(|limit| limit.left != Some(0))
        .filter_map(|limit| limit.left);
    let left = match (nothing, least.min()) {
        (Some(limit), _) => Left::Nothing(limit),
        (None, Some(left)) => Left::Percent(left),
        _ if limits.is_none() && account.map_or(reads, Account::loading) => Left::Unread,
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
/// usable ones of its provider. Until the gateway listed any they are those
/// that the host named with the limit, which it does only once.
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
    let offered = offered.filter(|_| accounts.all().is_empty());
    let offered = offered.into_iter().flatten().map(String::as_str);
    let reads = accounts.gateway().loading();
    let names = usable.chain(offered).filter(|name| *name != told.account);
    let mut all: Vec<_> = names
        .map(|name| choice(name, find(accounts, name), reads, now))
        .collect();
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
    let used = limits.iter().filter(|limit| limit.left == Some(0));
    let mut found = used.filter(same);
    found.next().filter(|_| found.next().is_none())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
