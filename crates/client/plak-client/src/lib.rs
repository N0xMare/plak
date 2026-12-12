//! The Plak host client: configured hosts and their credentials
//! ([`config`]), an authenticated wire protocol 14 connection ([`wire`]),
//! the host's JSON routes ([`routes`]) and a session API that attaches,
//! prompts and waits ([`session`]).
//!
//! The client follows the integrating guide's contract: Hello first, answers
//! correlated by request id, integers kept as `u64`, attach then assemble
//! snapshot pages, and a reconnect is a new attach that never resends a
//! prompt.

#![cfg_attr(
    test,
    allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")
)]

pub mod config;
pub mod routes;
pub mod session;
mod transport;
pub mod wire;

pub use config::{Config, Host};
pub use wire::{Answer, Connection, Refusal};

/// What a client operation could not do.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The configuration or an argument it names is unusable.
    #[error("{0}")]
    Config(String),
    /// The host could not be reached.
    #[error("could not connect to {url}: {detail}")]
    Connect { url: String, detail: String },
    /// The host refused the credentials.
    #[error("the host refused the credentials (HTTP {status})")]
    Auth { status: u16 },
    /// The host refused the Hello.
    #[error("the host refused the hello: {0}")]
    Handshake(String),
    /// The connection ended.
    #[error("the connection closed: {0}")]
    Closed(String),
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
}

pub type Result<T> = std::result::Result<T, Error>;
