//! Backends for the semantic session store.

/// Repository-only, process-wide durable SQLite commit tracing.
#[cfg(all(feature = "sessions-sqlite", feature = "test-support"))]
pub mod commit_trace;

#[cfg(feature = "sessions-sqlite")]
mod holder;
mod lease_clock;
mod memory_feed;
#[cfg(any(test, feature = "test-support", target_arch = "wasm32"))]
pub use memory_feed::MemoryFeedLimits;

#[cfg(any(
    feature = "sessions-sqlite",
    all(target_arch = "wasm32", feature = "sessions-wasm-sql")
))]
mod sqlite;
#[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
pub(super) use sqlite::open_wasm_sql_backend;
#[cfg(all(feature = "sessions-sqlite", feature = "test-support"))]
#[doc(hidden)]
pub use sqlite::{
    BUNDLED_SQLITE_REQUIRED_COMPILE_OPTIONS, BUNDLED_SQLITE_SOURCE_ID, BUNDLED_SQLITE_VERSION,
    SqliteCommitTrace, SqliteStoreStats, SqliteTraceCollector,
};
#[cfg(feature = "sessions-sqlite")]
pub use sqlite::{
    BranchHolder, SQLITE_SCHEMA_VERSION, SqliteFeedUsage, SqliteFileUsage, SqlitePersistenceShape,
    SqliteSessionStore, SqliteStoreOptions, branch_holder,
};

mod memory;
#[cfg(feature = "test-support")]
pub use memory::MemoryStoreStats;
pub use memory::{MemorySessionStore, MemoryStoreLimits};

#[cfg(test)]
#[path = "../../../tests/store/fixture.rs"]
mod integrity_fixture;
