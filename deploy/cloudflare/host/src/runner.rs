//! Hosted runner bindings on the Workers platform: thin `wasm-bindgen`
//! adapters supplying Cloudflare's JS WebSocket relay leg opener to
//! `plakd-core`'s portable runner carrier, leg, channel and RPC helpers.

mod channel;

pub use channel::{opener, version};
