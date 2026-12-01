//! The agent tree's durable store.
//!
//! One `SQLite` file of its own, `subagents.sqlite3`, with its own schema
//! version and DDL fingerprint under the same fail-closed admission the
//! product store keeps (spec 03 §14). This module implements the tree's
//! `TreeStore` port without giving the product store tree authority.
//!
//! [`admission`] holds the single-file `SQLite` admission steps this store
//! shares with the product store, [`database`] owns the file and its
//! descriptors, [`rows`] the codecs, `image` the row-level diff against the
//! last acknowledged save, [`store`] the `TreeStore` port over them, and
//! `custody` the store's `TreeCustody` over the custody record. The
//! tree tables are separate from `product.sqlite3`: the two files carry their
//! own schema versions; no transaction spans both.

pub(crate) mod admission;
mod custody;
pub(crate) mod database;
mod directory;
mod image;
pub(crate) mod rows;
#[allow(
    clippy::module_inception,
    reason = "retain the tree store module layout"
)]
pub(crate) mod store;
#[cfg(feature = "test-support")]
pub(crate) mod test_support;
#[cfg(not(feature = "test-support"))]
mod test_support {
    pub(super) const fn schema(
        base: crate::orchestration::store::admission::Schema,
    ) -> crate::orchestration::store::admission::Schema {
        base
    }

    pub(super) const fn record_tree_load(_path: &std::path::Path) {}
}

pub(crate) use database::{
    GENERATION, OpenError, OpenErrorKind, SCHEMA_VERSION, TreeInspection,
    expected_schema_fingerprint,
};
pub(crate) use directory::{TreeDirectoryChanges, TreeDirectoryProbe, TreeQualificationStamp};
pub(crate) use store::{SqliteTreeStore, TreeChange};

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
