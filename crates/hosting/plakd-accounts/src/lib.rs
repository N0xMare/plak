//! Account identity and the product home's private credential files.
//!
//! [`AccountRef`] names one local credential (`claude`, `openai/work`)
//! without resolving it. On native targets [`home`] finds the product and
//! state homes, [`private_read`] reads secret files without following links
//! and, with the `api-keys` feature, [`secrets`] is the home's API-key store,
//! including each API vertical's shelf of named keys. With `usage`, [`usage`] projects one native
//! subscription allowance read for the Usage surfaces.
//! The credential gateway, the runner and the host all build on this crate.

#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::unwrap_in_result,
        reason = "unit tests"
    )
)]

mod account;
#[cfg(not(target_arch = "wasm32"))]
pub mod home;
#[cfg(not(target_arch = "wasm32"))]
pub mod private_read;
#[cfg(all(not(target_arch = "wasm32"), feature = "api-keys"))]
pub mod secrets;
#[cfg(all(not(target_arch = "wasm32"), feature = "usage"))]
pub mod usage;

pub use account::{AccountAdmissionError, AccountName, AccountRef, ServiceKey, Vertical};
#[cfg(not(target_arch = "wasm32"))]
pub use home::{
    APPLICATION, application_state_home, product_home, resolve_product_home, user_home,
};
