//! The facade's JavaScript-host runtime under the names this host uses.

pub use plakous::runtime::{
    WasmRuntime as WorkerRuntime, WasmUtcClock as UtcClock, sleep, yield_now,
};
