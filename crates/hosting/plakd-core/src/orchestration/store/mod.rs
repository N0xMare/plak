//! The agent tree's durable store.
//!
//! Tree persistence in the product database. Tree CAS and custody remain
//! independent of session revisions and runtime branch leases.

pub mod admission;
pub mod conversations;
mod custody;
pub mod database;
mod directory;
mod image;
pub mod rows;
pub mod schema;
#[allow(
    clippy::module_inception,
    reason = "retain the tree store module layout"
)]
pub mod store;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod writer;
#[cfg(not(feature = "test-support"))]
mod test_support {
    pub(super) const fn schema(
        base: crate::orchestration::store::admission::Schema,
    ) -> crate::orchestration::store::admission::Schema {
        base
    }

    pub(super) const fn record_tree_load(_path: &std::path::Path) {}
}

pub use database::{OpenError, SCHEMA_VERSION, TreeInspection};
pub use directory::TreeDirectoryProbe;
pub use store::{SqliteTreeStore, TreeChange};

/// The `SQLite` integer bound: every count, stamp, and revision a row carries
/// has to survive the round trip through `i64`.
pub(crate) fn to_i64(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| "agent tree value exceeds the SQLite integer range".to_owned())
}

/// The reverse: a stored integer that is negative is a corrupt row, not a
/// small number.
pub(crate) fn from_i64(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::InvalidColumnType(0, "u64".to_owned(), rusqlite::types::Type::Integer)
    })
}
