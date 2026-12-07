//! Cloudflare platform bindings for the preview hosted host. Only the
//! runner carrier and relay leg also build natively, for their tests.

#[cfg(target_arch = "wasm32")]
mod admission;
#[cfg(target_arch = "wasm32")]
mod codemode;
#[cfg(target_arch = "wasm32")]
mod database;
#[cfg(all(target_arch = "wasm32", feature = "runner-fixture"))]
mod fixture;
#[cfg(target_arch = "wasm32")]
#[path = "../gateway.rs"]
mod gateway;
#[cfg(target_arch = "wasm32")]
mod home;
#[cfg(target_arch = "wasm32")]
mod line;
#[cfg(target_arch = "wasm32")]
mod pairing;
pub mod runner;
#[cfg(target_arch = "wasm32")]
mod runtime;
#[cfg(target_arch = "wasm32")]
mod tools;
#[cfg(target_arch = "wasm32")]
mod tree;

#[cfg(target_arch = "wasm32")]
pub(crate) use admission::install_panic_hook;
