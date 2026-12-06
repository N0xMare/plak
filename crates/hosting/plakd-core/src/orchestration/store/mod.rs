//! The agent tree's durable store.
//!
//! Tree persistence in the product database. Tree CAS and custody remain
//! independent of session revisions and runtime branch leases.

#[cfg(not(target_arch = "wasm32"))]
pub mod admission;
#[cfg(not(target_arch = "wasm32"))]
pub mod conversations;
#[cfg(target_arch = "wasm32")]
pub(crate) mod conversations;
#[cfg(not(target_arch = "wasm32"))]
mod custody;
#[cfg(not(target_arch = "wasm32"))]
pub mod database;
#[cfg(not(target_arch = "wasm32"))]
mod directory;
mod durable_object;
mod image;
#[cfg(not(target_arch = "wasm32"))]
pub mod rows;
#[cfg(target_arch = "wasm32")]
mod rows;
pub(crate) mod sql;
pub use durable_object::DoTreeStore;
#[cfg(not(target_arch = "wasm32"))]
pub mod schema;
#[cfg(target_arch = "wasm32")]
mod schema;
#[allow(
    clippy::module_inception,
    reason = "retain the tree store module layout"
)]
#[cfg(not(target_arch = "wasm32"))]
pub mod store;
#[cfg(all(feature = "test-support", not(target_arch = "wasm32")))]
pub mod test_support;
#[cfg(not(target_arch = "wasm32"))]
pub mod writer;
#[cfg(all(not(feature = "test-support"), not(target_arch = "wasm32")))]
mod test_support {
    pub(super) const fn schema(
        base: crate::orchestration::store::admission::Schema,
    ) -> crate::orchestration::store::admission::Schema {
        base
    }

    pub(super) const fn record_tree_load(_path: &std::path::Path) {}
}

#[cfg(not(target_arch = "wasm32"))]
pub use database::{OpenError, SCHEMA_VERSION, TreeInspection};
#[cfg(not(target_arch = "wasm32"))]
pub use directory::TreeDirectoryProbe;
#[cfg(not(target_arch = "wasm32"))]
pub use store::{SqliteTreeStore, TreeChange};

/// The `SQLite` integer bound: every count, stamp, and revision a row carries
/// has to survive the round trip through `i64`.
pub(crate) fn to_i64(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| "agent tree value exceeds the SQLite integer range".to_owned())
}

/// The reverse: a stored integer that is negative is a corrupt row, not a
/// small number.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn from_i64(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::InvalidColumnType(0, "u64".to_owned(), rusqlite::types::Type::Integer)
    })
}

pub(crate) fn write_error(
    error: sql::Error,
    phase: String,
) -> crate::orchestration::tree::TreeStoreError {
    use crate::hosted::cloud::sql::Error;
    use crate::orchestration::tree::TreeStoreError;
    match error {
        #[cfg(not(target_arch = "wasm32"))]
        sql::Error::Native(error) => store::sqlite_write_error(error, phase),
        sql::Error::Hosted(Error::Limit) => TreeStoreError::representation_limit(phase),
        sql::Error::Hosted(Error::StorageFull) => TreeStoreError::storage_full(),
        _ => TreeStoreError::unavailable(phase),
    }
}
