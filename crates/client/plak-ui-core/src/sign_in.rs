//! Signing in to a provider account from this device. The gateway does the
//! login, the host passes the messages on, and this says where each one is.
//!
//! A host could be compromised, so what it sends is checked here: the link
//! leads to the provider's own page, and the code is no more than a code.

use std::collections::BTreeMap;
use std::time::Duration;

use plak_client::{Body, Call};
use plakd_wire_types::sign_in::{
    AttemptRequest, Challenge, CompleteRequest, Method, Offer, OfferRequest, Progress, Refused,
    StartRequest,
};
pub use plakd_wire_types::sign_in::{Notice, Refusal, Secret, State};
use plakd_wire_types::valid_account;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::accounts::Accounts;
use crate::{NoAnswer, Out, Ticket};

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;

/// How often to ask where an open sign-in is.
const LOOK: Duration = Duration::from_secs(3);
/// For how many seconds after its time to ask on when nobody answers.
const LATE: u64 = 60;
/// The longest link, in bytes.
const LINK: usize = 4096;

/// What each provider's sign-in is: the only page its link may lead to, and
/// how it ends.
const PAGES: [(&str, &str, Method); 3] = [
    (
        "claude",
        "https://claude.com/cai/oauth/authorize",
        Method::Paste,
    ),
    (
        "codex",
        "https://auth.openai.com/codex/device",
        Method::DeviceCode,
    ),
    ("grok", "https://auth.x.ai/oauth2/authorize", Method::Paste),
];

/// Something the user did to sign in.
#[derive(Clone, Debug)]
pub enum SignInAction {
    /// Sign in to this account, whose [`SignIn::Offered`] notice they accept.
    Start(String),
    /// What the provider's page gave them.
    Complete { account: String, pasted: Secret },
    /// Give up. [`SignIn::Over`] tells whether that was in time.
    Cancel(String),
    /// Forget one that is over.
    Close(String),
}

/// Where the sign-in to an account is.
#[derive(Clone, Debug, PartialEq)]
pub enum SignIn {
    /// The host is asked whether it can be done from here.
    Asking,
    /// It can, and accepts this.
    Offered(Notice),
    /// It cannot, but on the gateway's machine it can.
    Barred(Barred),
    /// The host was asked for the provider's page.
    Starting,
    /// It waits for the user.
    Open(Opened),
    Over(Over),
}

/// Why nobody can sign in from here.
#[derive(Clone, Debug, PartialEq)]
pub struct Barred {
    pub why: Unopened,
    /// The command that permits it, on the machine that runs the gateway.
    pub permit: Option<String>,
}

/// Why a sign-in did not open.
#[derive(Clone, Debug, PartialEq)]
pub enum Unopened {
    Refused(Refusal),
    /// The host did not answer, for this reason.
    NoAnswer(String),
}

/// A sign-in that goes on. It does not end with the connection.
#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    attempt: Secret,
    /// The provider's page, to open in any browser on any device.
    pub link: Secret,
    /// The same without what only this sign-in has, for the user to check.
    pub page: &'static str,
    /// What to type there. Without it, the page gives a code to paste here.
    pub code: Option<Secret>,
    /// When its time is over, in Unix seconds.
    pub until: u64,
    /// Whether the gateway finishes it, as far as the host told.
    pub finishing: bool,
    /// What was pasted last did not do.
    pub paste: Option<BadPaste>,
    /// Why nobody told lately where it is, until somebody does.
    pub silent: Option<String>,
    /// Whether something pasted may have arrived, as no answer came.
    unsure: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BadPaste {
    /// It is not what the provider's page gives for this sign-in.
    Invalid,
    /// It did not arrive.
    Lost,
}

/// How a sign-in ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Over {
    /// As the gateway told: never [`State::Waiting`] or [`State::Finishing`].
    Told(State),
    /// Nothing opened, unless it is [`Refusal::OutcomeUnknown`].
    Unopened(Unopened),
    /// The host sent a link that does not lead to the provider's own page, or
    /// something else that this sign-in does not have. It was cancelled.
    WrongPage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Offer,
    Start,
    Complete,
    Poll,
    Cancel,
}

#[derive(Debug)]
struct Held {
    state: SignIn,
    asked: Option<(Ticket, Step)>,
    wait: Option<Ticket>,
    /// Whether the account needed no login since this one was over.
    settled: bool,
}

/// The sign-ins of this device, by account.
#[derive(Debug, Default)]
pub(crate) struct SignIns(BTreeMap<String, Held>);

impl SignIns {
    pub fn get(&self, account: &str) -> Option<&SignIn> {
        self.0.get(account).map(|held| &held.state)
    }

    /// Forgets what the host of the last connection said it can do.
    pub fn reconnected(&mut self) {
        self.0.retain(|_, held| {
            !matches!(
                held.state,
                SignIn::Asking | SignIn::Offered(_) | SignIn::Barred(_)
            )
        });
    }

    /// Asks whether the host can sign in to the `accounts` that need it, and
    /// forgets that of those that no longer do, and how the last one ended of
    /// those that need the next one.
    pub fn follow(&mut self, accounts: &Accounts, out: &mut Out) {
        let needs = |name: &str| {
            let mut all = accounts.all().iter();
            all.any(|account| account.name == name && account.needs_login())
        };
        self.0.retain(|name, held| match held.state {
            SignIn::Asking | SignIn::Offered(_) | SignIn::Barred(_) => needs(name),
            SignIn::Over(_) if needs(name) => !held.settled,
            SignIn::Over(_) => {
                held.settled = true;
                true
            }
            SignIn::Starting | SignIn::Open(_) => true,
        });
        for account in accounts.all().iter().filter(|at| at.needs_login()) {
            if !self.0.contains_key(&account.name) {
                self.offer(&account.name, out);
            }
        }
    }

    /// Asks again what the host can do for `account`, or for all.
    pub fn refresh(&mut self, account: Option<&str>, out: &mut Out) {
        let stands = |held: &Held| matches!(held.state, SignIn::Offered(_) | SignIn::Barred(_));
        let all = self.0.iter().filter(|(name, held)| {
            held.asked.is_none() && stands(held) && account.is_none_or(|account| account == **name)
        });
        for name in all.map(|(name, _)| name.clone()).collect::<Vec<_>>() {
            self.offer(&name, out);
        }
    }

    fn offer(&mut self, account: &str, out: &mut Out) {
        let request = OfferRequest {
            account: account.to_owned(),
        };
        let asked = Some((call("offer", &request, out), Step::Offer));
        let held = self.0.entry(account.to_owned()).or_insert(Held {
            state: SignIn::Asking,
            asked: None,
            wait: None,
            settled: false,
        });
        held.asked = asked;
    }

    /// Does `action`, unless the sign-in stands differently by now, and tells
    /// whether it did.
    pub fn act(&mut self, action: SignInAction, out: &mut Out) -> bool {
        let account = match &action {
            SignInAction::Start(account)
            | SignInAction::Complete { account, .. }
            | SignInAction::Cancel(account)
            | SignInAction::Close(account) => account.clone(),
        };
        let Some(held) = self.0.get_mut(&account) else {
            return false;
        };
        match (action, &mut held.state) {
            (SignInAction::Start(_), SignIn::Offered(notice)) => {
                let request = StartRequest {
                    account,
                    notice_revision: notice.revision.clone(),
                };
                held.asked = Some((call("start", &request, out), Step::Start));
                held.state = SignIn::Starting;
            }
            (SignInAction::Complete { pasted, .. }, SignIn::Open(open))
                if !open.finishing && open.code.is_none() =>
            {
                let request = CompleteRequest {
                    attempt: open.attempt.clone(),
                    pasted,
                };
                held.asked = Some((call("complete", &request, out), Step::Complete));
                (open.finishing, open.paste) = (true, None);
            }
            (SignInAction::Cancel(_), SignIn::Open(open)) => {
                let ticket = call("cancel", &open.request(), out);
                held.asked = Some((ticket, Step::Cancel));
            }
            (SignInAction::Close(_), SignIn::Over(_)) => {
                self.0.remove(&account);
            }
            _ => return false,
        }
        true
    }

    /// Looks where the sign-in is whose wait `ticket` ends.
    pub fn waited(&mut self, ticket: Ticket, out: &mut Out) {
        for held in self.0.values_mut() {
            if held.wait.take_if(|wait| *wait == ticket).is_none() {
                continue;
            }
            if let SignIn::Open(open) = &held.state {
                if held.asked.is_none() {
                    held.asked = Some((call("poll", &open.request(), out), Step::Poll));
                }
                held.wait = Some(out.wait(LOOK));
            }
        }
    }

    /// Takes the answer when it is to one of its calls, and tells whether it
    /// was. However a sign-in ended, its account is read again: to start it
    /// accepted the notice, which may be all that the account lacked.
    pub fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        accounts: &mut Accounts,
        now: u64,
        out: &mut Out,
    ) -> bool {
        let mut all = self.0.iter_mut();
        let asked = all.find_map(|(name, held)| {
            let (_, step) = held.asked.take_if(|(at, _)| *at == ticket)?;
            Some((name, held, step))
        });
        let Some((name, held, step)) = asked else {
            return false;
        };
        let next = match (step, &mut held.state) {
            (Step::Offer, SignIn::Asking | SignIn::Offered(_) | SignIn::Barred(_)) => {
                Some(offered(name, answer))
            }
            (Step::Start, SignIn::Starting) => Some(started(name, answer, now, out)),
            (Step::Complete | Step::Poll | Step::Cancel, SignIn::Open(open)) => {
                open.told(step, answer, now).map(SignIn::Over)
            }
            _ => None,
        };
        if let Some(next) = next {
            held.state = next;
            held.wait = matches!(held.state, SignIn::Open(_)).then(|| out.wait(LOOK));
            if let SignIn::Over(_) = held.state {
                accounts.refresh(Some(name), now, out);
            }
        }
        true
    }
}

impl Opened {
    fn request(&self) -> AttemptRequest {
        AttemptRequest {
            attempt: self.attempt.clone(),
        }
    }

    /// Takes the answer to `step` and tells how the sign-in ended, if it did.
    fn told(&mut self, step: Step, answer: &Result<Body, NoAnswer>, now: u64) -> Option<Over> {
        let pasted = step == Step::Complete;
        let silent = match answer.as_ref().map(told::<Progress>) {
            Ok(Some(Ok(Progress { state }))) => {
                self.silent = None;
                if state.over() {
                    return Some(Over::Told(state));
                }
                let unsure = std::mem::take(&mut self.unsure);
                self.finishing = state == State::Finishing;
                if !self.finishing && (pasted || unsure) {
                    self.paste = Some(BadPaste::Lost);
                }
                return None;
            }
            Ok(Some(Err(refused))) if refused.error == Refusal::PasteInvalid => {
                (self.finishing, self.paste) = (false, Some(BadPaste::Invalid));
                self.silent = None;
                return None;
            }
            Ok(Some(Err(refused))) if refused.error == Refusal::TooSoon => return None,
            Ok(Some(Err(refused))) => refused.message,
            Ok(None) => crate::fetched::UNREADABLE.to_owned(),
            Err(error) => {
                if pasted && matches!(error, NoAnswer::Refused(_)) {
                    (self.finishing, self.paste) = (false, Some(BadPaste::Lost));
                    self.silent = Some(error.to_string());
                    return None;
                }
                error.to_string()
            }
        };
        self.unsure |= pasted;
        self.silent = Some(silent);
        // Whoever knew it does not any more.
        (now > self.until.saturating_add(LATE)).then_some(Over::Told(State::Unknown))
    }
}

/// Calls the route of `step`.
fn call(step: &str, request: &impl Serialize, out: &mut Out) -> Ticket {
    let body = serde_json::to_value(request).unwrap_or_default();
    out.call(Call::post(format!("/api/gateway/sign-in/{step}"), body))
}

/// What a route answered; `None` when it cannot be read.
fn told<T: DeserializeOwned>(body: &Body) -> Option<Result<T, Refused>> {
    if body.value.get("error").is_some() {
        return Refused::deserialize(&body.value).ok().map(Err);
    }
    T::deserialize(&body.value).ok().map(Ok)
}

/// Why nothing was offered or opened, and the command that would permit it.
fn unopened<T>(account: &str, answer: Result<Option<Result<T, Refused>>, &NoAnswer>) -> Barred {
    let refused = match answer {
        Ok(Some(Err(refused))) => refused,
        Ok(_) => return Barred::silent(crate::fetched::UNREADABLE),
        Err(error) => return Barred::silent(&error.to_string()),
    };
    // It is shown as a command to run, so it is a name and nothing else.
    let caller = refused.caller.filter(|caller| {
        refused.error == Refusal::NotPermitted && valid_account(caller) && !caller.contains('/')
    });
    Barred {
        why: Unopened::Refused(refused.error),
        permit: caller.map(|caller| format!("plak-gateway caller login {caller} {account}")),
    }
}

impl Barred {
    fn silent(reason: &str) -> Self {
        Self {
            why: Unopened::NoAnswer(reason.to_owned()),
            permit: None,
        }
    }
}

fn offered(account: &str, answer: &Result<Body, NoAnswer>) -> SignIn {
    match answer.as_ref().map(told::<Offer>) {
        Ok(Some(Ok(offer))) => SignIn::Offered(offer.notice),
        answer => SignIn::Barred(unopened(account, answer)),
    }
}

fn started(account: &str, answer: &Result<Body, NoAnswer>, now: u64, out: &mut Out) -> SignIn {
    let challenge = match answer.as_ref().map(told::<Challenge>) {
        Ok(Some(Ok(challenge))) => challenge,
        // The host may have opened one and only its answer is lost.
        Ok(None) | Err(NoAnswer::Unknown(_)) => {
            let why = Unopened::Refused(Refusal::OutcomeUnknown);
            return SignIn::Over(Over::Unopened(why));
        }
        answer => return SignIn::Over(Over::Unopened(unopened(account, answer).why)),
    };
    let attempt = challenge.attempt.clone();
    if let Some(open) = opened(account, challenge, now) {
        return SignIn::Open(open);
    }
    // Whether that works changes nothing for the user, who gets no link.
    call("cancel", &AttemptRequest { attempt }, out);
    SignIn::Over(Over::WrongPage)
}

/// The sign-in, when it is what the account's provider has.
fn opened(account: &str, challenge: Challenge, now: u64) -> Option<Opened> {
    let provider = account.split('/').next()?;
    let mut pages = PAGES.iter();
    let (_, page, method) = pages.find(|(name, ..)| *name == provider)?;
    let link = challenge.url.expose();
    let own = link.strip_prefix(page)?;
    // The rest can lead nowhere else: the address before it is whole.
    let ends = match method {
        // This page needs no more, and a code in its link would not be the one
        // that is shown.
        Method::DeviceCode => own.is_empty(),
        Method::Paste => own.starts_with('?') && !own.contains('#'),
    };
    let fits = link.len() <= LINK && link.bytes().all(|at| at.is_ascii_graphic());
    let code = |code: &Secret| {
        let code = code.expose();
        let plain = |at: u8| at.is_ascii_alphanumeric() || at == b'-';
        (4..=32).contains(&code.len()) && code.bytes().all(plain)
    };
    let method_fits = challenge.method == *method
        && match method {
            Method::Paste => challenge.user_code.is_none(),
            Method::DeviceCode => challenge.user_code.as_ref().is_some_and(code),
        };
    (ends && fits && method_fits).then(|| Opened {
        attempt: challenge.attempt,
        page: page.trim_start_matches("https://"),
        link: challenge.url,
        code: challenge.user_code,
        until: now.saturating_add(challenge.expires_in_ms / 1000),
        finishing: false,
        paste: None,
        silent: None,
        unsure: false,
    })
}
