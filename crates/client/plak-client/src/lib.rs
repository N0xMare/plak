//! The Plak host client: configured hosts and their credentials
//! ([`config`]), an authenticated wire protocol 14 connection
//! ([`Connection`]), the host's JSON routes ([`routes`]) and a session API
//! that attaches, prompts and waits ([`session`]).
//!
//! The protocol's bookkeeping ([`wire`]), the transcript ([`view`]) and a
//! route's [`Call`] hold no socket, timer or file, and are all of the crate a
//! browser builds: a client there brings its own socket and HTTP.
//!
//! The client follows the integrating guide's contract: Hello first, answers
//! correlated by request id, integers kept as `u64`, attach then assemble
//! snapshot pages, and a reconnect is a new attach that never resends a
//! prompt.

#![cfg_attr(
    test,
    allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")
)]

mod call;
#[cfg(not(target_arch = "wasm32"))]
pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod connection;
#[cfg(not(target_arch = "wasm32"))]
pub mod fleet;
#[cfg(not(target_arch = "wasm32"))]
pub mod routes;
#[cfg(not(target_arch = "wasm32"))]
pub mod session;
#[cfg(not(target_arch = "wasm32"))]
pub mod telemetry;
#[cfg(not(target_arch = "wasm32"))]
mod transport;
pub mod view;
pub mod wire;

pub use call::{Body, Call, Reply};
#[cfg(not(target_arch = "wasm32"))]
pub use config::{Config, DirectMachineConfig, Host, NewHost};
#[cfg(not(target_arch = "wasm32"))]
pub use connection::{Connection, Events, Pending, Requests};
#[cfg(not(target_arch = "wasm32"))]
pub use session::Outcome;
pub use view::View;
pub use wire::{Answer, Event, Refusal, Skipped};

/// A lower-level error kept as a typed source.
pub type Source = Box<dyn std::error::Error + Send + Sync>;

/// What a client operation could not do.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The configuration or an argument it names is unusable.
    #[error("{0}")]
    Config(String),
    /// The host could not be reached; nothing was sent.
    #[error("could not connect to {url}")]
    Connect {
        url: String,
        #[source]
        source: Source,
    },
    /// The host refused the credentials.
    #[error("the host refused the credentials (HTTP {status})")]
    Auth { status: u16 },
    /// The host refused the Hello.
    #[error("the host refused the hello: {0}")]
    Handshake(String),
    /// The socket failed.
    #[error("the connection failed")]
    Socket(#[source] Source),
    /// The connection ended or stopped answering.
    #[error("the connection closed: {0}")]
    Closed(String),
    /// A frame or a route's body did not decode.
    #[error("the host sent what this client cannot read")]
    Decode(#[source] Source),
    /// A frame did not follow protocol 14.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The host refused a request; nothing it asked for happened.
    #[error("{0}")]
    Refused(Refusal),
    /// A JSON route answered with a status the client does not accept.
    #[error("HTTP {status} from {path}{}", if body.is_empty() { String::new() } else { format!(": {body}") })]
    Http {
        status: u16,
        path: String,
        body: String,
    },
    /// A wait passed its deadline.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The connection failed after a draft went out: the host may have
    /// taken it. Never resend it; read the transcript instead.
    #[error("the prompt may have been delivered")]
    OutcomeUnknown(#[source] Box<Error>),
}

impl Error {
    /// The connection is gone or unusable, so a new one may help.
    pub const fn disconnected(&self) -> bool {
        matches!(
            self,
            Self::Connect { .. } | Self::Socket(_) | Self::Closed(_)
        )
    }

    /// The same error for another reader of an ended connection, its source
    /// kept as text.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn copy(&self) -> Self {
        match self {
            Self::Socket(source) => Self::Socket(source.to_string().into()),
            Self::Decode(source) => Self::Decode(source.to_string().into()),
            Self::Protocol(what) => Self::Protocol(what.clone()),
            Self::Closed(why) => Self::Closed(why.clone()),
            other => Self::Closed(other.to_string()),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
