//! External cloud agents: a provider seam for agents that run in another
//! platform's cloud, the Amp Threads API v2 client behind it, and the
//! `external_agent_*` tool pack a line presents to its model.
//!
//! The seam is Sans-IO over the portable [`HttpTransport`]: the same client
//! runs natively and on `wasm32-unknown-unknown` behind a fetch or service
//! binding, and through a credential gateway that holds the token
//! ([`AmpExternalAgent::through_gateway`], feature `gateway-client`). A
//! provider maps one platform's API onto the portable types here, so a later
//! platform plugs in without changing the tools' contracts.

#![forbid(unsafe_code)]

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use serde::Serialize;

mod amp;
#[cfg(feature = "gateway-client")]
mod gateway;
mod pack;

#[cfg(feature = "gateway-client")]
pub use amp::pins;
pub use amp::{
    AMP_DEFAULT_ORIGIN, AmpActor, AmpEndpoint, AmpExternalAgent, MAX_RESPONSE_BYTES,
    MAX_SUB_THREADS,
};
pub use pack::{EXTERNAL_AGENT_TOOL_NAMES, ExternalAgentsPack, MAX_TOOL_OUTPUT_BYTES};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;

#[cfg(feature = "gateway-client")]
pub use gateway::AmpGatewayTransport;

/// The future every provider call returns. Natively it is `Send`; on
/// `wasm32` it may hold the host's `!Send` fetch.
#[cfg(not(target_arch = "wasm32"))]
pub type ExternalAgentFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ExternalAgentError>> + Send + 'a>>;
/// The future every provider call returns. Natively it is `Send`; on
/// `wasm32` it may hold the host's `!Send` fetch.
#[cfg(target_arch = "wasm32")]
pub type ExternalAgentFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ExternalAgentError>> + 'a>>;

/// One external cloud agent platform: start a remote agent thread, list,
/// poll, read and message it. Every call is one bounded exchange; none is
/// retried.
pub trait ExternalAgentProvider: Send + Sync {
    /// A stable provider id, such as `amp`, shown to the model with results.
    fn id(&self) -> &'static str;

    /// Starts a remote agent thread on its first message.
    fn spawn(&self, request: SpawnRequest) -> ExternalAgentFuture<'_, ExternalThreadSummary>;

    /// One page of the caller's threads, newest first.
    fn list(&self, request: ListRequest) -> ExternalAgentFuture<'_, ExternalThreadPage>;

    /// One thread's metadata and its agent's last reported state.
    fn status(&self, thread: ExternalThreadId) -> ExternalAgentFuture<'_, ExternalThreadStatus>;

    /// One page of a thread's messages, oldest first.
    fn read(&self, request: ReadRequest) -> ExternalAgentFuture<'_, ExternalMessagePage>;

    /// Posts one message to a thread, queued behind its turn or steered into it.
    fn send(&self, request: SendMessageRequest) -> ExternalAgentFuture<'_, SendMessageReceipt>;
}

/// Most bytes in one thread id.
pub const MAX_THREAD_ID_BYTES: usize = 128;

/// A remote thread id, checked to be one safe URL path segment: 1 to 128
/// ASCII letters, digits, `-` or `_`. Dots, slashes, `%` escapes and every
/// other byte are refused, so no id can traverse or rewrite a request path.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ExternalThreadId(String);

impl ExternalThreadId {
    /// Checks `value`.
    ///
    /// # Errors
    /// [`ExternalAgentError::InvalidRequest`] for anything but one safe segment.
    pub fn new(value: impl Into<String>) -> Result<Self, ExternalAgentError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_THREAD_ID_BYTES
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(ExternalAgentError::InvalidRequest(
                "thread id must be 1-128 ASCII letters, digits, '-' or '_'".to_owned(),
            ));
        }
        Ok(Self(value))
    }

    /// The id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ExternalThreadId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A new remote agent thread. Only `message` is required; every other field
/// is the platform's own option and is omitted when unset.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SpawnRequest {
    /// The first user message; the agent starts on it at once.
    pub message: String,
    /// The project to run in: an id or `namespace/name`.
    pub project: Option<String>,
    /// The agent mode, such as `smart`.
    pub agent_mode: Option<String>,
    /// The thread title; the platform names it when unset.
    pub title: Option<String>,
    /// Labels for the thread.
    pub labels: Vec<String>,
    /// The orb provider the thread runs on.
    pub orb_provider: Option<String>,
    /// The orb size or type.
    pub orb_size: Option<String>,
    /// The Space to create the thread in.
    pub space_id: Option<String>,
    /// The sandbox profile the orb runs in.
    pub orb_sandbox: Option<String>,
}

/// One page request of the caller's threads.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ListRequest {
    /// Threads per page, 1 to 100; the platform default when unset.
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    pub cursor: Option<String>,
}

/// One page request of a thread's messages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadRequest {
    /// The thread.
    pub thread: ExternalThreadId,
    /// Messages per page, 1 to 100; the platform default when unset.
    pub limit: Option<u32>,
    /// The previous page's `next_cursor`.
    pub cursor: Option<String>,
}

/// One message for a thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SendMessageRequest {
    /// The thread.
    pub thread: ExternalThreadId,
    /// The message text.
    pub message: String,
    /// Deliver into the running turn instead of after it.
    pub steer: bool,
}

/// What a remote agent last reported.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentState {
    /// The agent has not reported yet, as for a thread just started.
    Pending,
    /// The agent is running a turn.
    Working,
    /// The agent finished its turn and waits for the next message.
    Idle,
    /// The agent waits for a person to approve a tool call at the thread's URL.
    AwaitingApproval,
    /// The turn stopped on an error; the platform may retry it.
    Error,
    /// A state this client does not know.
    Unknown,
}

/// One thread as a list or a spawn reports it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalThreadSummary {
    /// The thread id, for status, read and send.
    pub id: ExternalThreadId,
    /// The thread in the platform's web app.
    pub url: String,
    /// The title, when the platform reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The agent's last reported state.
    pub state: ExternalAgentState,
    /// Whether the thread is archived.
    pub archived: bool,
    /// The thread's labels.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// The agent mode the thread runs, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_mode: Option<String>,
    /// When the thread last changed, as the platform reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// One page of threads.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalThreadPage {
    /// The threads.
    pub threads: Vec<ExternalThreadSummary>,
    /// The cursor of the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One thread's metadata and agent state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalThreadStatus {
    /// The thread.
    #[serde(flatten)]
    pub thread: ExternalThreadSummary,
    /// When the agent reported its state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_updated_at: Option<String>,
    /// Messages in the thread, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_count: Option<u64>,
    /// Threads this thread started, at most [`MAX_SUB_THREADS`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sub_threads: Vec<ExternalThreadSummary>,
    /// How many sub-threads the platform reported.
    #[serde(skip_serializing_if = "is_zero")]
    pub sub_thread_count: usize,
    /// More sub-threads exist than `sub_threads` holds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sub_threads_truncated: bool,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip predicate takes a reference"
)]
const fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// One message of a thread, reduced to its text.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalMessage {
    /// The platform's message id, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// `user`, `assistant` or the platform's other role.
    pub role: String,
    /// When the message was created, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// The message's text, with each tool call or result as one short line.
    pub text: String,
    /// The text was cut at the per-message bound.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// One page of a thread's messages.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalMessagePage {
    /// The thread.
    pub thread: ExternalThreadId,
    /// The messages, oldest first.
    pub messages: Vec<ExternalMessage>,
    /// The cursor of the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A message the platform accepted.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SendMessageReceipt {
    /// The thread.
    pub thread: ExternalThreadId,
    /// The thread in the platform's web app.
    pub url: String,
    /// The accepted message's id; the agent's reply follows it.
    pub message_id: String,
    /// Whether it was steered into the running turn.
    pub steered: bool,
}

/// Why a provider call failed. Messages are bounded, carry no credential and
/// never echo request headers.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExternalAgentError {
    /// The request was refused before anything was sent.
    InvalidRequest(String),
    /// The platform refused the credential (HTTP 401).
    Unauthorized(String),
    /// The credential lacks a scope or access to the resource (HTTP 403).
    Forbidden(String),
    /// The account is out of credits (HTTP 402).
    OutOfCredits(String),
    /// No such thread or resource visible to the credential (HTTP 404).
    NotFound(String),
    /// The platform refused the request in the resource's state (HTTP 409).
    Conflict(String),
    /// The platform rate-limited the call (HTTP 429); nothing was retried.
    RateLimited {
        /// Seconds the platform asked to wait, when it said.
        retry_after_seconds: Option<u64>,
    },
    /// Another non-success answer.
    Upstream {
        /// The HTTP status.
        status: u16,
        /// The platform's bounded error text.
        message: String,
    },
    /// The exchange broke. `may_have_acted` is set once the request may
    /// have reached the platform.
    Transport {
        /// The transport's redaction-safe failure.
        message: String,
        /// The platform may have acted on the request.
        may_have_acted: bool,
    },
    /// The answer was oversized or not of the documented shape.
    InvalidResponse(String),
}

impl ExternalAgentError {
    /// A short stable code for the model and logs.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::Unauthorized(_) => "unauthorized",
            Self::Forbidden(_) => "forbidden",
            Self::OutOfCredits(_) => "out_of_credits",
            Self::NotFound(_) => "not_found",
            Self::Conflict(_) => "conflict",
            Self::RateLimited { .. } => "rate_limited",
            Self::Upstream { .. } => "upstream_error",
            Self::Transport { .. } => "transport",
            Self::InvalidResponse(_) => "invalid_response",
        }
    }

    /// Whether the platform may have acted on a request that failed this way.
    #[must_use]
    pub const fn may_have_acted(&self) -> bool {
        match self {
            Self::Transport { may_have_acted, .. } => *may_have_acted,
            // A server error may come after the platform acted.
            Self::Upstream { status, .. } => *status >= 500,
            Self::InvalidResponse(_) => true,
            _ => false,
        }
    }
}

impl fmt::Display for ExternalAgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(formatter, "invalid request: {message}"),
            Self::Unauthorized(message) => {
                write!(
                    formatter,
                    "the platform refused the credential (HTTP 401): {message}"
                )
            }
            Self::Forbidden(message) => write!(
                formatter,
                "the credential lacks a required scope or access (HTTP 403): {message}"
            ),
            Self::OutOfCredits(message) => {
                write!(
                    formatter,
                    "the account is out of credits (HTTP 402): {message}"
                )
            }
            Self::NotFound(message) => write!(formatter, "not found (HTTP 404): {message}"),
            Self::Conflict(message) => write!(formatter, "conflict (HTTP 409): {message}"),
            Self::RateLimited {
                retry_after_seconds: Some(seconds),
            } => write!(
                formatter,
                "rate limited (HTTP 429); retry after {seconds} seconds; nothing was retried"
            ),
            Self::RateLimited {
                retry_after_seconds: None,
            } => formatter.write_str("rate limited (HTTP 429); nothing was retried"),
            Self::Upstream { status, message } => {
                write!(formatter, "the platform answered HTTP {status}: {message}")
            }
            Self::Transport { message, .. } => write!(formatter, "the exchange failed: {message}"),
            Self::InvalidResponse(message) => write!(formatter, "invalid response: {message}"),
        }
    }
}

impl std::error::Error for ExternalAgentError {}

/// Runs `work` to completion. Natively it is awaited in place; on `wasm32`
/// the fetch future is `!Send`, so it runs on the scoped local runtime and
/// only its owned result crosses back, keeping tool futures `Send`.
/// Dropping the caller aborts the work. `None` is work that never finished.
#[cfg(not(target_arch = "wasm32"))]
async fn detached<T>(work: impl Future<Output = T>) -> Option<T> {
    Some(work.await)
}

#[cfg(target_arch = "wasm32")]
fn detached<T: Send + 'static>(
    work: impl Future<Output = T> + 'static,
) -> impl Future<Output = Option<T>> + Send {
    use futures_util::future::{AbortHandle, Abortable};
    struct AbortOnDrop(AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (abort, registration) = AbortHandle::new_pair();
    let guard = AbortOnDrop(abort);
    let task = Abortable::new(
        async move {
            let _ = sender.send(work.await);
        },
        registration,
    );
    drop(
        plakous_model::local_runtime::current().spawn(Box::pin(async move {
            let _ = task.await;
        })),
    );
    async move {
        let _guard = guard;
        receiver.await.ok()
    }
}
