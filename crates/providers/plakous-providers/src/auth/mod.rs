//! Provider-neutral secure authentication foundations.
//!
//! The primary APIs provide secret containers, OAuth callback binding,
//! credential metadata, credential custody, serialization boundaries, and
//! durable private storage. Core primitives deliberately know nothing about
//! providers, endpoints, client IDs, or models; OAuth parsing helpers live
//! in `crate::oauth`. The optional `auth-refresh` feature adds the claimed-refresh and
//! revoke ladders (with `dispatch`, beside their one caller), loopback request
//! reads and the JWKS cache
//! (`oauth_orchestrator`) plus one provider-blind bridge to the concrete
//! Plakous HTTP transport so transmission facts cannot be separated from
//! durable refresh-claim transitions. The three provider logins themselves
//! run on `crate::oauth`.

pub mod api_key;
mod binding;
mod compatibility;
mod credential;
pub mod custody;
#[cfg(all(feature = "auth-jwt", not(target_arch = "wasm32")))]
mod jwt_crypto;
#[cfg(unix)]
#[doc(hidden)]
pub mod private_fs;
#[cfg(not(target_arch = "wasm32"))]
mod private_store;
#[cfg(unix)]
#[doc(hidden)]
pub mod private_temps;
mod secret;

/// Claimed OAuth refresh/revoke, browser loopback, and JWKS orchestrators
/// (feature `auth-refresh`).
#[cfg(all(feature = "auth-refresh", not(target_arch = "wasm32")))]
pub mod oauth_orchestrator;
/// The portable refresh observations and body refusals (wasm32): refresh
/// itself runs at the credential gateway.
#[cfg(all(feature = "auth-refresh", target_arch = "wasm32"))]
#[path = "oauth_orchestrator/portable.rs"]
pub mod oauth_orchestrator;

#[doc(hidden)]
pub mod subscription_limit;

pub use binding::*;
pub use compatibility::CompatibilityDrift;
pub use credential::*;
#[cfg(not(target_arch = "wasm32"))]
pub use private_store::*;
pub use secret::*;
