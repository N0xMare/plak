//! The Durable Object row store: the shared row statements over the
//! object's synchronous SQLite storage, reached through a host SQL function.
//!
//! The platform runs one activation per object, so the writer generation
//! taken at open is the whole single-owner mechanism: a handle from an
//! earlier activation fails its first write with `FenceSuperseded`.

use std::num::NonZeroUsize;

use plakous_agent::internal::rows::{
    Commit, Committed, FeedRows, Head, ItemsRead, NewSession, OpenedRows, PruneReceipt,
    PruneSession, RowStore, RowsAt, RowsRead,
};
use plakous_agent::internal::{
    ArchiveReceipt, ArchiveSession, DeleteReceipt, DeleteSession, DurabilityReport, FeedSeq,
    FeedTail, Page, RuntimeDurability, SessionId, SessionQuery, SessionStoreError, SessionSummary,
    StoreFuture, StoreReclaimMode, StoreReclaimReport, StoreUsage,
};
use plakous_model::HistorySegment;

use super::MemoryStoreLimits;
use super::rows::{self, Meta};
use super::sql::Connection;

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
/// `UnsupportedSchema` for an object of an older epoch, `IdentityConflict` for a
/// seed that disagrees with the recorded one or arrives after a session
/// exists, or a backend failure.
pub(in crate::sessions) fn open_wasm_rows(
    host: js_sys::Function,
    seed: Option<&str>,
    limits: MemoryStoreLimits,
) -> Result<(WasmRowStore, Option<String>), SessionStoreError> {
    let mut connection = Connection::new(host)?;
    let (generation, seed) = rows::bootstrap(&mut connection, seed)?;
    let meta = Meta::new(generation, limits, RuntimeDurability::Required);
    rows::resume(&mut connection, &meta)?;
    Ok((WasmRowStore { connection, meta }, seed))
}

impl WasmRowStore {
    const fn generation(&self) -> u64 {
        self.meta.generation
    }

    fn with<'a, T: 'a>(
        &'a self,
        operation: impl FnOnce(&mut Connection, &Meta) -> Result<T, SessionStoreError> + Send + 'a,
    ) -> StoreFuture<'a, T> {
        // The connection is a handle to the isolate's host function; a clone
        // names the same storage.
        Box::pin(async move { operation(&mut self.connection.clone(), &self.meta) })
    }
}

rows::impl_row_store!(WasmRowStore);
