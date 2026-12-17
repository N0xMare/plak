//! The Durable Object epoch-42 row store: the shared row statements over the
//! object's synchronous SQLite storage, reached through a host SQL function.
//!
//! The platform runs one activation per object, so the writer generation
//! taken at open is the whole single-owner mechanism: a handle from an
//! earlier activation fails its first write with `FenceSuperseded`.

use std::num::NonZeroUsize;

use plakous_agent::internal::rows::{
    Commit, Committed, FeedRows, ForkSession, Head, ItemsRead, NewSession, OpenedRows,
    PruneReceipt, PruneSession, RowStore, RowsAt, RowsRead,
};
use plakous_agent::internal::{
    ArchiveReceipt, ArchiveSession, DeleteReceipt, DeleteSession, DurabilityReport, FeedSeq,
    FeedTail, Page, RuntimeDurability, SessionId, SessionQuery, SessionStoreError, SessionSummary,
    StoreFuture, StoreReclaimMode, StoreReclaimReport, StoreUsage,
};
use plakous_model::HistorySegment;

use super::MemoryStoreLimits;
use super::rows::{self, Meta};
use super::sqlite::sql::Connection;

/// One activation's handle to its object's row store.
pub(in crate::sessions) struct WasmRowStore {
    connection: Connection,
    meta: Meta,
}

/// Opens the object's row store, creating its schema when absent, and
/// takes the next writer generation. `seed` is the Tree's reservation
/// commitment: recorded on a fresh store, compared on a seeded one. Returns
/// the recorded commitment.
///
/// # Errors
/// `UnsupportedSchema` for an epoch-41 object, `IdentityConflict` for a
/// seed that disagrees with the recorded one or arrives after a session
/// exists, or a backend failure.
pub(in crate::sessions) fn open_wasm_rows(
    host: js_sys::Function,
    seed: Option<&str>,
    limits: MemoryStoreLimits,
) -> Result<(WasmRowStore, Option<String>), SessionStoreError> {
    let mut connection = Connection::new(host)?;
    let (generation, seed) = rows::bootstrap(&mut connection, seed)?;
    Ok((
        WasmRowStore {
            connection,
            meta: Meta::new(generation, limits),
        },
        seed,
    ))
}

impl WasmRowStore {
    fn with<T>(
        &self,
        operation: impl FnOnce(&mut Connection, &Meta) -> Result<T, SessionStoreError>,
    ) -> Result<T, SessionStoreError> {
        // The connection is a handle to the isolate's host function; a clone
        // names the same storage.
        operation(&mut self.connection.clone(), &self.meta)
    }

    const fn meta(&self) -> &Meta {
        &self.meta
    }

    #[allow(clippy::unused_self, reason = "matches the native backend's report")]
    const fn report(&self) -> DurabilityReport {
        DurabilityReport::from_store(RuntimeDurability::Required, 0, None)
    }

    /// The platform reclaims object storage itself.
    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "matches the native backend's maintenance step"
    )]
    const fn vacuum(&self) -> Result<(), SessionStoreError> {
        Ok(())
    }
}

rows::impl_row_store!(WasmRowStore);
