//! The row store: every DDL and DML statement, shared by the
//! native SQLite store and the Durable Object store over the `Sql` port.

use std::sync::atomic::{AtomicBool, Ordering};

use plakous_agent::internal::{DurabilityReport, RuntimeDurability};

use super::MemoryStoreLimits;
#[cfg(not(target_arch = "wasm32"))]
use super::sql;

mod admission;
mod codec;
mod commit;
mod open;
mod reads;
mod reclaim;
mod schema;
mod topology;
#[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
pub mod trace;

pub(super) use commit::{commit, create, release};
pub(super) use open::open;
pub(super) use reads::{feed_tail, items, list, read_feed, rows_at, usage};
pub(super) use reclaim::resume;
pub(super) use schema::bootstrap;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use schema::{check_format, reject_legacy_tables, reject_seeded};
pub(super) use topology::{archive, delete, prune, reclaim};

/// Copies committed WAL frames into the database file without waiting on
/// readers or writers. A store without a WAL, such as `:memory:`, reports
/// nothing to copy; the Durable Object store has no WAL of its own.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn passive_checkpoint<C: sql::Sql>(
    c: &C,
) -> Result<(), plakous_agent::internal::SessionStoreError> {
    codec::one(c, "PRAGMA wal_checkpoint(PASSIVE)", sql::bind![], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(())
}

/// What one open handle carries into every transaction.
pub(super) struct Meta {
    /// The writer generation this open took; every write checks it.
    pub(super) generation: u64,
    pub(super) limits: MemoryStoreLimits,
    durability: RuntimeDurability,
    stopped: AtomicBool,
}

impl Meta {
    pub(super) const fn new(
        generation: u64,
        limits: MemoryStoreLimits,
        durability: RuntimeDurability,
    ) -> Self {
        Self {
            generation,
            limits,
            durability,
            stopped: AtomicBool::new(false),
        }
    }

    pub(super) const fn report(&self) -> DurabilityReport {
        DurabilityReport::from_store(self.durability, 0, None)
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

/// Each backend schedules the shared statements through its own `with`.
macro_rules! impl_row_store {
    ($store:ty) => {
        impl RowStore for $store {
            fn writer_generation(&self) -> u64 {
                self.generation()
            }
            fn create(&self, request: NewSession) -> StoreFuture<'_, Committed> {
                self.with(move |c, m| rows::create(c, m, &request))
            }
            fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows> {
                self.with(move |c, _| rows::open(c, session))
            }
            fn commit(&self, commit: Commit) -> StoreFuture<'_, Committed> {
                self.with(move |c, m| rows::commit(c, m, &commit))
            }
            fn release(&self, session: SessionId, head: Head) -> StoreFuture<'_, ()> {
                self.with(move |c, m| rows::release(c, m, session, head))
            }
            fn items(&self, read: ItemsRead) -> StoreFuture<'_, Option<Vec<HistorySegment>>> {
                self.with(move |c, m| rows::items(c, m, &read))
            }
            fn rows_at(&self, read: RowsRead) -> StoreFuture<'_, RowsAt> {
                self.with(move |c, m| rows::rows_at(c, m, &read))
            }
            fn read_feed(
                &self,
                session: SessionId,
                after: FeedSeq,
                limit: NonZeroUsize,
            ) -> StoreFuture<'_, FeedRows> {
                self.with(move |c, m| rows::read_feed(c, m, session, after, limit))
            }
            fn feed_tail(&self, session: SessionId) -> StoreFuture<'_, FeedTail> {
                self.with(move |c, m| rows::feed_tail(c, m, session))
            }
            fn list(&self, query: SessionQuery) -> StoreFuture<'_, Page<SessionSummary>> {
                self.with(move |c, m| rows::list(c, m, query))
            }
            fn usage(&self) -> StoreFuture<'_, StoreUsage> {
                self.with(rows::usage)
            }
            fn archive(&self, request: ArchiveSession) -> StoreFuture<'_, ArchiveReceipt> {
                self.with(move |c, m| rows::archive(c, m, &request))
            }
            fn delete(&self, request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
                self.with(move |c, m| rows::delete(c, m, &request))
            }
            fn prune(&self, request: PruneSession) -> StoreFuture<'_, PruneReceipt> {
                self.with(move |c, m| rows::prune(c, m, &request))
            }
            fn reclaim(&self, mode: StoreReclaimMode) -> StoreFuture<'_, StoreReclaimReport> {
                self.with(move |c, m| rows::reclaim(c, m, mode))
            }
            fn flush(&self) -> StoreFuture<'_, DurabilityReport> {
                self.with(|c, m| {
                    #[cfg(not(target_arch = "wasm32"))]
                    rows::passive_checkpoint(c)?;
                    #[cfg(target_arch = "wasm32")]
                    let _ = c;
                    Ok(m.report())
                })
            }
            fn shutdown(&self) -> StoreFuture<'_, DurabilityReport> {
                self.with(|_, m| {
                    m.stop();
                    Ok(m.report())
                })
            }
        }
    };
}
pub(super) use impl_row_store;
