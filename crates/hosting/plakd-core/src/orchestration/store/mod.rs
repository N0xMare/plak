//! The agent tree's durable store.
//!
//! Tree persistence in the coordinator object's SQLite storage. Tree CAS and
//! custody remain independent of session revisions and runtime branch leases.

use crate::hosted::cloud::sql::Error;
use crate::orchestration::tree::TreeStoreError;

pub(crate) mod cells;
pub(crate) mod conversations;
mod durable_object;
mod rows;
pub(crate) use conversations::HOST_ORDINAL;
pub use durable_object::DoTreeStore;
pub(crate) use durable_object::is_deleted_refused;
mod schema;

fn write_error(error: Error, phase: impl Into<String>) -> TreeStoreError {
    match error {
        Error::Limit => TreeStoreError::representation_limit(phase.into()),
        Error::StorageFull => TreeStoreError::storage_full(),
        _ => TreeStoreError::unavailable(phase),
    }
}
