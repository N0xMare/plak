//! Signing in to a provider account through the gateway. The gateway holds
//! the login; Home passes its answers on and stores and logs none of them.
//!
//! The gateway knows Home as one caller, so Home tells its users apart: the
//! `attempt` a client gets is the gateway's own, sealed for the user who
//! started it. The key that seals it is derived from the caller key of this
//! deployment, which Home holds in memory alone.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use plakd_wire_types::sign_in::{
    Challenge, Method, Notice, Offer, Progress, Refusal, Refused, Secret, State,
};
use plakous::gateway::protocol::admin::{
    AdminRefusal, AdminRequest, AdminResponse, LoginMethod, LoginPhase, LoginRow,
};
use plakous::gateway::protocol::{
    BoundedText, GatewayAccount, SecretText, UuidText, scope::CallerKey,
};
use plakous::runtime::HttpTransport;
use ring::hmac;

use super::{Gateway, refusal};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

/// The admin calls of the first gateway that signs in for a caller.
pub(super) const ADMIN: &str = "/v4/admin";
/// How long a login's end can be read after it, in milliseconds. The gateway
/// keeps it as long.
const TOLD_MS: i64 = 15 * 60 * 1_000;
/// How long Home watches a login that was opened now: while it is open, and
/// while its end can be read.
pub(crate) const WATCH_MS: i64 = 2 * TOLD_MS;

type Answer<T> = Result<T, Refused>;

/// The gateway for one user of this host.
pub(crate) struct SignIns<'a> {
    gateway: Gateway<'a>,
    principal: &'a str,
}

/// How the gateway did not answer an admin call.
enum Failure {
    /// Nothing tells whether it arrived.
    Lost,
    /// The gateway itself refused it, with this code.
    Gateway(String),
    /// The call was refused.
    Admin(AdminRefusal),
}

impl Gateway<'_> {
    async fn admin(&self, request: &AdminRequest) -> Result<AdminResponse, Failure> {
        let (status, reply) = self.post(ADMIN, request).await.ok_or(Failure::Lost)?;
        if status != 200 {
            return Err(Failure::Gateway(refusal(&reply).to_owned()));
        }
        match serde_json::from_value(reply) {
            Ok(AdminResponse::Refused { refusal }) => Err(Failure::Admin(refusal)),
            Ok(response) => Ok(response),
            Err(_) => Err(Failure::Lost),
        }
    }
}

impl<'a> SignIns<'a> {
    pub(crate) const fn new(
        transport: &'a dyn HttpTransport,
        key: &'a str,
        principal: &'a str,
    ) -> Self {
        Self {
            gateway: Gateway { transport, key },
            principal,
        }
    }

    /// What a sign-in to `account` accepts, when this host may start one.
    pub(crate) async fn offer(&self, account: &str) -> Answer<Offer> {
        let request = AdminRequest::LoginOffer {
            account: named(account)?,
        };
        match self.gateway.admin(&request).await {
            Ok(AdminResponse::LoginOffer {
                profile,
                notice_revision,
                ..
            }) => Ok(Offer {
                notice: Notice {
                    profile: profile.as_str().to_owned(),
                    revision: notice_revision.as_str().to_owned(),
                },
            }),
            Ok(_) | Err(Failure::Lost) => Err(refused(Refusal::GatewayUnavailable)),
            Err(failure) => Err(self.not_opened(&failure)),
        }
    }

    /// Opens a sign-in to `account` at `now`, under the notice the user
    /// accepted.
    pub(crate) async fn start(
        &self,
        account: &str,
        notice_revision: &str,
        now: i64,
    ) -> Answer<Challenge> {
        let request = AdminRequest::LoginStart {
            account: named(account)?,
            notice_revision: BoundedText::new(notice_revision)
                .map_err(|_| refused(Refusal::StaleNotice))?,
            replace_newer: false,
        };
        match self.gateway.admin(&request).await {
            Ok(AdminResponse::Challenge {
                attempt,
                method,
                authorize_url,
                user_code,
                expires_in_ms,
                ..
            }) => {
                let open = i64::try_from(expires_in_ms).unwrap_or(TOLD_MS).min(TOLD_MS);
                let until = now.saturating_add(open).saturating_add(TOLD_MS);
                Ok(Challenge {
                    attempt: Secret::new(self.seal(&attempt, until)),
                    method: match method {
                        LoginMethod::Paste => Method::Paste,
                        LoginMethod::DeviceCode => Method::DeviceCode,
                    },
                    url: Secret::new(authorize_url.expose()),
                    user_code: user_code.map(|code| Secret::new(code.expose())),
                    expires_in_ms,
                })
            }
            // It may have opened, but nobody has its ID: it ends by itself.
            Ok(_) | Err(Failure::Lost) => Err(refused(Refusal::OutcomeUnknown)),
            Err(failure) => Err(self.not_opened(&failure)),
        }
    }

    pub(crate) async fn complete(
        &self,
        attempt: &Secret,
        pasted: &Secret,
        now: i64,
    ) -> Answer<Progress> {
        let Some(attempt) = self.unseal(attempt, now) else {
            return state(State::Unknown);
        };
        let pasted = SecretText::new(pasted.expose().to_owned().into())
            .map_err(|_| refused(Refusal::PasteInvalid))?;
        let request = AdminRequest::LoginComplete {
            attempt: attempt.clone(),
            pasted,
        };
        self.after(&attempt, request).await
    }

    pub(crate) async fn cancel(&self, attempt: &Secret, now: i64) -> Answer<Progress> {
        let Some(attempt) = self.unseal(attempt, now) else {
            return state(State::Unknown);
        };
        let request = AdminRequest::LoginCancel {
            attempt: attempt.clone(),
        };
        self.after(&attempt, request).await
    }

    pub(crate) async fn poll(&self, attempt: &Secret, now: i64) -> Answer<Progress> {
        let Some(attempt) = self.unseal(attempt, now) else {
            return state(State::Unknown);
        };
        reached(
            self.gateway
                .admin(&AdminRequest::LoginPoll { attempt })
                .await,
        )
    }

    /// Sends `request` about `attempt`. A gateway that has nothing to complete
    /// or cancel any more still tells where the login is.
    async fn after(&self, attempt: &UuidText, request: AdminRequest) -> Answer<Progress> {
        let answer = self.gateway.admin(&request).await;
        if !matches!(answer, Err(Failure::Admin(AdminRefusal::AttemptUnknown {}))) {
            return reached(answer);
        }
        let attempt = attempt.clone();
        reached(
            self.gateway
                .admin(&AdminRequest::LoginPoll { attempt })
                .await,
        )
    }

    /// Why no sign-in was opened or offered.
    fn not_opened(&self, failure: &Failure) -> Refused {
        use AdminRefusal as Admin;
        refused(match failure {
            Failure::Lost => Refusal::OutcomeUnknown,
            Failure::Gateway(code) => match &**code {
                "version_unsupported" => Refusal::GatewayOutdated,
                "scope_denied" | "account_disabled" | "gateway_disabled" => {
                    let caller = CallerKey::parse(self.gateway.key).ok();
                    return Refused {
                        caller: caller
                            .filter(|_| code == "scope_denied")
                            .map(|key| key.id().as_str().to_owned()),
                        ..refused(Refusal::NotPermitted)
                    };
                }
                _ => Refusal::GatewayUnavailable,
            },
            Failure::Admin(refusal) => match refusal {
                Admin::LocalAdminRequired {} | Admin::WrittenByNewerBuild {} => {
                    Refusal::GatewayMachineOnly
                }
                Admin::WrongAccountClass {} => Refusal::NoSignIn,
                Admin::NoticeMismatch {} => Refusal::StaleNotice,
                Admin::AttemptLimit {} | Admin::AccountBusy {} => Refusal::InProgress,
                Admin::OutcomeUnknown {} => Refusal::OutcomeUnknown,
                Admin::Unavailable {} => Refusal::Unavailable,
                _ => Refusal::ProviderRefused,
            },
        })
    }

    fn seal(&self, attempt: &UuidText, until: i64) -> String {
        let named = format!("{}.{until}", attempt.as_str());
        let tag = hmac::sign(&self.sealing_key(), &self.sealed(&named));
        format!("{named}.{}", URL_SAFE_NO_PAD.encode(tag))
    }

    /// The gateway's name of `attempt`, when this host gave it to this user
    /// and it can still tell something.
    fn unseal(&self, attempt: &Secret, now: i64) -> Option<UuidText> {
        let (named, tag) = attempt.expose().rsplit_once('.')?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        hmac::verify(&self.sealing_key(), &self.sealed(named), &tag).ok()?;
        let (attempt, until) = named.split_once('.')?;
        (now < until.parse().ok()?).then(|| UuidText::new(attempt).ok())?
    }

    /// The key is this deployment's caller key under a label of its own, so a
    /// tag tells nothing about that key and is no use for anything else.
    fn sealing_key(&self) -> hmac::Key {
        let caller = hmac::Key::new(hmac::HMAC_SHA256, self.gateway.key.as_bytes());
        let derived = hmac::sign(&caller, b"plak sign-in attempt v1");
        hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref())
    }

    /// `named` for this user. The length keeps the two apart.
    fn sealed(&self, named: &str) -> Vec<u8> {
        format!("{}:{}{named}", self.principal.len(), self.principal).into_bytes()
    }
}

/// This host's logins at the gateway: those that go on, and those that ended
/// and are not in `seen`. None when it does not tell.
pub(crate) async fn report(
    transport: &dyn HttpTransport,
    key: &str,
    seen: Vec<UuidText>,
) -> Option<Vec<LoginRow>> {
    let gateway = Gateway { transport, key };
    match gateway.admin(&AdminRequest::LoginReport { seen }).await {
        Ok(AdminResponse::LoginReport { logins }) => Some(logins),
        _ => None,
    }
}

/// Where a login is by the gateway's answer to a request about it.
fn reached(answer: Result<AdminResponse, Failure>) -> Answer<Progress> {
    use AdminRefusal as Admin;
    state(match answer {
        Ok(AdminResponse::Progress { phase, .. }) => match phase {
            LoginPhase::Starting | LoginPhase::AwaitingInput => State::Waiting,
            LoginPhase::Exchanging | LoginPhase::Cancelling => State::Finishing,
            LoginPhase::Succeeded => State::SignedIn,
            LoginPhase::Failed => State::Refused,
            LoginPhase::OutcomeUnknown => State::Unknown,
            LoginPhase::Cancelled => State::Cancelled,
            LoginPhase::Expired => State::Expired,
        },
        Ok(_) | Err(Failure::Lost) => return Err(refused(Refusal::GatewayUnavailable)),
        Err(Failure::Gateway(code)) => match &*code {
            "busy" | "internal" | "unauthenticated" => {
                return Err(refused(Refusal::GatewayUnavailable));
            }
            // It ended the login, or was replaced by one that has none.
            _ => State::Unknown,
        },
        Err(Failure::Admin(refusal)) => match refusal {
            Admin::PasteInvalid {} => return Err(refused(Refusal::PasteInvalid)),
            Admin::AttemptLimit {} => return Err(refused(Refusal::TooSoon)),
            Admin::LocalAdminRequired {} => State::OtherAccount,
            Admin::ProviderRejected {} => State::Refused,
            Admin::Unavailable {} => State::Unavailable,
            _ => State::Unknown,
        },
    })
}

#[expect(clippy::unnecessary_wraps, reason = "every caller answers with it")]
const fn state(state: State) -> Answer<Progress> {
    Ok(Progress { state })
}

fn named(account: &str) -> Answer<GatewayAccount> {
    GatewayAccount::new(account).map_err(|_| refused(Refusal::NoSignIn))
}

pub(crate) fn refused(error: Refusal) -> Refused {
    let message = match error {
        Refusal::GatewayOutdated => "the gateway is too old to sign in from an app",
        Refusal::GatewayUnavailable => "the gateway does not answer",
        Refusal::NotPermitted => "the gateway does not permit this host to sign in to the account",
        Refusal::GatewayMachineOnly => "only the gateway's own machine may sign in to the account",
        Refusal::NoSignIn => "the account has no sign-in",
        Refusal::StaleNotice => "the gateway has another notice now",
        Refusal::InProgress => "another sign-in is open",
        Refusal::ProviderRefused => "the sign-in could not be opened",
        Refusal::Unavailable => "the provider does not answer",
        Refusal::PasteInvalid => "the pasted text is not what this sign-in needs",
        Refusal::TooSoon => "asked again too soon",
        Refusal::OutcomeUnknown | Refusal::Other => "nobody can tell whether a sign-in opened",
    };
    Refused {
        error,
        message: message.to_owned(),
        caller: None,
    }
}
