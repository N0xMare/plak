//! The agent tree's durable store.
//!
//! Tree persistence in the coordinator object's SQLite storage. Tree CAS and
//! custody remain independent of session revisions and runtime branch leases.

pub(crate) mod conversations;
mod durable_object;
mod image;
mod rows;
pub(crate) mod sql;
pub use durable_object::DoTreeStore;
mod schema;

pub(crate) fn to_i64(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| "agent tree value exceeds the SQLite integer range".to_owned())
}

pub(crate) fn write_error(
    error: sql::Error,
    phase: String,
) -> crate::orchestration::tree::TreeStoreError {
    use crate::hosted::cloud::sql::Error;
    use crate::orchestration::tree::TreeStoreError;
    match error {
        sql::Error::Hosted(Error::Limit) => TreeStoreError::representation_limit(phase),
        sql::Error::Hosted(Error::StorageFull) => TreeStoreError::storage_full(),
        _ => TreeStoreError::unavailable(phase),
    }
}
