//! The SQLite engine behind every semantic session store: bundled SQLite on
//! native targets, file-backed or `:memory:`, and the Durable Object SQL port
//! on wasm32 with `sessions-wasm-sql`.

#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
mod limits;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
mod rows;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
mod sql;

#[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
pub use limits::MemoryFeedLimits;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
pub use limits::MemoryStoreLimits;
#[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
pub use rows::trace as commit_trace;

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::SqliteRowStore;

#[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
mod wasm;
#[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
pub(super) use wasm::open_wasm_rows;
