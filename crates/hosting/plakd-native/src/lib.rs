//! Native host runtime foundation: configuration, state locks, per-actor
//! SQLite storage, atomic snapshots, token/cookie authentication, outbound
//! HTTP ports, in-process runner-link rendezvous relay, and systemd readiness
//! notification.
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

pub mod auth;
pub mod backup;
pub mod config;
pub mod holder;
pub mod http_client;
mod io_file;
pub mod notify;
pub mod runner_link;
pub mod storage;
