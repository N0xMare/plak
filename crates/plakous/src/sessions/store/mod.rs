//! The SQLite engine behind every semantic session store: bundled SQLite on
//! native targets, file-backed or `:memory:`, and the Durable Object SQL port
//! on wasm32 with `sessions-wasm-sql`.

/// Repository-only, process-wide durable SQLite commit tracing.
#[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
pub mod commit_trace;

#[cfg(not(target_arch = "wasm32"))]
mod holder;
#[cfg(not(target_arch = "wasm32"))]
mod lease_clock;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
mod limits;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
pub use limits::{MemoryFeedLimits, MemoryStoreLimits};
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
mod receipts;

#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
mod sqlite;

// The epoch-42 row store. The runtime cuts over to it in a later change;
// until then only repository tests reach it.
#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(
    not(feature = "test-support"),
    allow(dead_code, reason = "the runtime cutover wires the row store in")
)]
mod native;
#[cfg(any(not(target_arch = "wasm32"), feature = "sessions-wasm-sql"))]
#[cfg_attr(
    not(feature = "test-support"),
    allow(dead_code, reason = "the runtime cutover wires the row store in")
)]
mod rows;
#[cfg(not(target_arch = "wasm32"))]
pub use native::SqliteRowStore;
#[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
#[allow(dead_code, reason = "the runtime cutover wires the row store in")]
mod wasm;
#[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
pub(super) use sqlite::open_wasm_sql_backend;
#[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
#[doc(hidden)]
pub use sqlite::{
    BUNDLED_SQLITE_REQUIRED_COMPILE_OPTIONS, BUNDLED_SQLITE_SOURCE_ID, BUNDLED_SQLITE_VERSION,
    SqliteCommitTrace, SqliteStoreStats, SqliteTraceCollector,
};
#[cfg(not(target_arch = "wasm32"))]
pub use sqlite::{
    BranchHolder, SQLITE_SCHEMA_VERSION, SqliteFeedUsage, SqliteFileUsage, SqlitePersistenceShape,
    SqliteSessionStore, SqliteStoreOptions, branch_holder,
};

#[cfg(test)]
#[allow(
    dead_code,
    reason = "the store integration target uses the rest of the shared fixture"
)]
#[path = "../../../tests/store/fixture.rs"]
mod integrity_fixture;
