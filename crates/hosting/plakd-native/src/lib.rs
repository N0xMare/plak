//! Native actor host runtime: configuration, locks, per-actor SQLite
//! storage, atomic snapshots, token/cookie authentication, outbound HTTP
//! ports, in-process runner-link rendezvous relay, durable alarm wheel,
//! sharded `LocalSet` actor supervisor, HTTP/WS + `0600` Unix admin server,
//! lifecycle drain, and operator CLI helpers.
//!
//! This repository-only host crate has no supported Rust API.

#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        reason = "unit and integration tests"
    )
)]

pub mod alarms;
pub mod auth;
pub mod backup;
pub mod config;
pub mod holder;
pub mod http_client;
mod io_file;
pub mod lifecycle;
pub mod line_host;
pub mod notify;
pub mod ops;
pub mod runner_link;
pub mod runners;
pub mod server;
pub mod storage;
pub mod supervisor;
