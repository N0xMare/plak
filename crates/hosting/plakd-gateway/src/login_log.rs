//! How each login ended. The task that ends a login writes here, so the audit
//! names it and its caller can still read it when nobody waited for the answer
//! or the answer was lost.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use plakous::gateway::protocol::admin::{AdminRefusal, AdminResponse, LoginPhase, LoginRow};
use plakous::gateway::protocol::{GatewayAccount, UuidText};

use crate::accounts::LOGIN_LIFETIME;
use crate::audit::{Audit, AuditEvent};
use crate::auth::Principal;
use crate::dispatch::{lock, refusal_name};

/// The most ends kept of logins that changed nothing.
const MAX_WITHOUT_EFFECT: usize = 32;

/// How a login ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LoginEnd {
    Phase(LoginPhase),
    Refused(AdminRefusal),
}

impl LoginEnd {
    /// The end a login's last answer tells; `None` while it goes on.
    fn of(response: &AdminResponse) -> Option<Self> {
        match response {
            AdminResponse::Progress { phase, .. } => Some(Self::Phase(*phase)),
            AdminResponse::Refused { refusal } => Some(Self::Refused(refusal.clone())),
            _ => None,
        }
    }

    const fn phase(&self) -> LoginPhase {
        match self {
            Self::Phase(phase) => *phase,
            Self::Refused(AdminRefusal::OutcomeUnknown {}) => LoginPhase::OutcomeUnknown,
            Self::Refused(_) => LoginPhase::Failed,
        }
    }

    /// Whether the account may have changed.
    const fn effect(&self) -> bool {
        matches!(
            self.phase(),
            LoginPhase::Succeeded | LoginPhase::OutcomeUnknown
        )
    }

    fn response(&self, attempt: &UuidText) -> AdminResponse {
        match self {
            Self::Phase(phase) => AdminResponse::Progress {
                attempt: attempt.clone(),
                phase: *phase,
                warning: None,
            },
            Self::Refused(refusal) => AdminResponse::Refused {
                refusal: refusal.clone(),
            },
        }
    }
}

struct Ended {
    row: LoginRow,
    owner: Principal,
    end: LoginEnd,
    at: Instant,
    /// Whether its caller took note of it.
    seen: bool,
}

/// The logins that ended in the last [`LOGIN_LIFETIME`].
pub(crate) struct LoginLog {
    audit: Arc<Audit>,
    instance: UuidText,
    ended: Mutex<Vec<Ended>>,
}

impl LoginLog {
    pub(crate) const fn new(audit: Arc<Audit>, instance: UuidText) -> Self {
        Self {
            audit,
            instance,
            ended: Mutex::new(Vec::new()),
        }
    }

    /// Notes how `attempt` ended, once.
    pub(crate) fn settle(
        &self,
        attempt: &UuidText,
        owner: &Principal,
        account: &GatewayAccount,
        response: &AdminResponse,
    ) {
        let Some(end) = LoginEnd::of(response) else {
            return;
        };
        let mut ended = self.ended();
        if ended.iter().any(|login| login.row.attempt == *attempt) {
            return;
        }
        // Many that failed must not push out one that signed an account in.
        let mut without_effect = ended.iter().filter(|login| !login.end.effect());
        if without_effect.clone().count() >= MAX_WITHOUT_EFFECT
            && let Some(oldest) = without_effect.next().map(|login| login.row.attempt.clone())
        {
            ended.retain(|login| login.row.attempt != oldest);
        }
        self.audit.record(&AuditEvent {
            ts: crate::audit::stamp(),
            instance: self.instance.as_str().to_owned(),
            caller: owner.audit_name(),
            verb: "login".to_owned(),
            account: Some(account.to_string()),
            gateway_error: match &end {
                LoginEnd::Phase(LoginPhase::Succeeded) => None,
                LoginEnd::Phase(LoginPhase::Cancelled) => Some("cancelled".to_owned()),
                LoginEnd::Phase(_) => Some("expired".to_owned()),
                LoginEnd::Refused(refusal) => refusal_name(refusal),
            },
            ..AuditEvent::default()
        });
        ended.push(Ended {
            row: LoginRow {
                attempt: attempt.clone(),
                account: account.clone(),
                phase: end.phase(),
            },
            owner: owner.clone(),
            end,
            at: Instant::now(),
            seen: false,
        });
    }

    /// Those that are not over for longer than [`LOGIN_LIFETIME`].
    fn ended(&self) -> MutexGuard<'_, Vec<Ended>> {
        let mut ended = lock(&self.ended);
        ended.retain(|login| login.at.elapsed() < LOGIN_LIFETIME);
        ended
    }

    /// Who started `attempt`, and for which account, when it ended.
    pub(crate) fn info(&self, attempt: &UuidText) -> Option<(Principal, GatewayAccount)> {
        self.ended()
            .iter()
            .find(|login| login.row.attempt == *attempt)
            .map(|login| (login.owner.clone(), login.row.account.clone()))
    }

    /// How `owner`'s `attempt` ended, as its last answer told.
    pub(crate) fn response(&self, owner: &Principal, attempt: &UuidText) -> Option<AdminResponse> {
        self.ended()
            .iter()
            .find(|login| login.row.attempt == *attempt && login.owner == *owner)
            .map(|login| login.end.response(attempt))
    }

    /// `owner`'s ended logins it took no note of before, or in `seen`, on the
    /// accounts it `may` sign in to.
    pub(crate) fn report(
        &self,
        owner: &Principal,
        seen: &[UuidText],
        may: impl Fn(&GatewayAccount) -> bool,
    ) -> Vec<LoginRow> {
        let mut ended = self.ended();
        let mut told = Vec::new();
        for login in ended.iter_mut() {
            if login.owner != *owner || !may(&login.row.account) {
                continue;
            }
            login.seen |= seen.contains(&login.row.attempt);
            if !login.seen {
                told.push(login.row.clone());
            }
        }
        told
    }

    /// Lets every end be `by` older.
    #[cfg(test)]
    pub(crate) fn age(&self, by: std::time::Duration) {
        for login in lock(&self.ended).iter_mut() {
            login.at -= by;
        }
    }
}
