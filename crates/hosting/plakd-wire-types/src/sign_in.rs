//! Signing in to a provider account from an app: the JSON bodies of the hosted
//! Home's `POST /api/gateway/sign-in/{offer,start,complete,poll,cancel}`
//! (chapter 02 section 4.7). The gateway does the login; the host passes these
//! on and keeps none of it.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The capability a client names in `hello.caps` to be told when an account
/// was signed in, and a host that tells it then names in `welcome.caps`.
pub const CAPABILITY: &str = "sign_ins";
/// The most bytes of one request's body.
pub const BODY_BYTES: usize = 16 * 1024;

/// Text that nothing may show or log by accident. Its debug output holds none
/// of it.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps `text`.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The text itself.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[secret]")
    }
}

/// `offer`: what a sign-in to `account` accepts. Refused when this host may
/// not start one.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfferRequest {
    /// The account, such as `claude`.
    pub account: String,
}

/// The answer to an [`OfferRequest`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Offer {
    /// What the user accepts by signing in.
    pub notice: Notice,
}

/// The gateway's compatibility notice for one provider.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Notice {
    /// The compatibility profile the login uses.
    pub profile: String,
    /// The notice's exact revision.
    pub revision: String,
}

/// `start`: opens a sign-in to `account`. The gateway keeps that the user
/// accepted the notice also when the sign-in then fails or is given up, and a
/// login that waited for nothing else can be used again.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    /// The account.
    pub account: String,
    /// The [`Notice::revision`] the user accepted.
    pub notice_revision: String,
}

/// The answer to a [`StartRequest`], for the device that sent it alone.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Challenge {
    /// Names the sign-in in every later request.
    pub attempt: Secret,
    /// How it completes.
    pub method: Method,
    /// The provider's page.
    pub url: Secret,
    /// The code to type there, for [`Method::DeviceCode`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_code: Option<Secret>,
    /// How long it stays open.
    pub expires_in_ms: u64,
}

/// How a sign-in completes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// The user pastes what the provider's page shows.
    Paste,
    /// The user types a code on the provider's page, and the gateway notices.
    DeviceCode,
}

/// `complete`: passes on what the provider's page showed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteRequest {
    /// [`Challenge::attempt`].
    pub attempt: Secret,
    /// What the user pasted.
    pub pasted: Secret,
}

/// `poll` and `cancel`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRequest {
    /// [`Challenge::attempt`].
    pub attempt: Secret,
}

/// The answer to `complete`, `poll` and `cancel`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Progress {
    /// Where the sign-in is.
    pub state: State,
}

/// Where a sign-in is. Every one after [`State::Finishing`] is its end. One
/// that did not work changed no login, but see [`StartRequest`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It waits for the user.
    Waiting,
    /// The gateway asks the provider for the credential.
    Finishing,
    /// The account is signed in.
    SignedIn,
    /// The user approved another provider account than the one signed in, which
    /// stays. Only the gateway's own machine may replace it.
    OtherAccount,
    /// The provider refused it.
    Refused,
    /// The provider or the gateway's store did not answer.
    Unavailable,
    /// It was cancelled.
    Cancelled,
    /// Its time was over.
    Expired,
    /// Nobody can tell how it ended, or this host does not know it. The
    /// account may be signed in.
    Unknown,
}

impl State {
    /// Whether it is the end of the sign-in.
    #[must_use]
    pub const fn over(self) -> bool {
        !matches!(self, Self::Waiting | Self::Finishing)
    }
}

/// The body of a 422: the request changed nothing the host knows of, and the
/// sign-in it names, if any, goes on.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Refused {
    /// Why.
    pub error: Refusal,
    /// The same in words.
    pub message: String,
    /// This host's name at the gateway, for [`Refusal::NotPermitted`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

/// Why a sign-in request was refused.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The gateway is too old to sign in from an app.
    GatewayOutdated,
    /// The gateway is not configured, does not answer or is stopping.
    GatewayUnavailable,
    /// The gateway does not permit this host to sign in to the account.
    NotPermitted,
    /// Only the gateway's own machine may sign in to the account.
    GatewayMachineOnly,
    /// The account has no sign-in.
    NoSignIn,
    /// The gateway's notice is another one now.
    StaleNotice,
    /// A sign-in to the account, or as many as may be, are open already.
    InProgress,
    /// The provider or the gateway's store refused to open it.
    ProviderRefused,
    /// The provider or the gateway's store did not answer.
    Unavailable,
    /// The pasted text is not what this sign-in needs. It can be pasted again.
    PasteInvalid,
    /// Asked again too soon.
    TooSoon,
    /// Nobody can tell whether a sign-in opened.
    OutcomeUnknown,
    /// A reason this version does not know.
    #[serde(other)]
    Other,
}
