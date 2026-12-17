//! The epoch-42 row store: every DDL and DML statement, shared by the
//! native SQLite store and the Durable Object store over the `Sql` port.

use std::sync::atomic::{AtomicBool, Ordering};

use plakous_agent::internal::{DurabilityReport, RuntimeDurability};

use super::MemoryStoreLimits;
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
pub(super) use topology::{archive, delete, fork, prune, reclaim};

/// Copies committed WAL frames into the database file without waiting on
/// readers or writers. A store without a WAL, such as `:memory:`, reports
/// nothing to copy; the Durable Object store has no WAL of its own.
pub(super) fn passive_checkpoint<C: sql::Sql>(
    c: &C,
) -> Result<(), plakous_agent::internal::SessionStoreError> {
    #[cfg(not(target_arch = "wasm32"))]
    codec::one(c, "PRAGMA wal_checkpoint(PASSIVE)", sql::bind![], |row| {
        row.get::<_, i64>(0)
    })?;
    #[cfg(target_arch = "wasm32")]
    let _ = c;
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

/// Implements `RowStore` for a backend with
/// `fn with<T>(&self, op: impl FnOnce(&mut C, &Meta) -> Result<T>) -> Result<T>`.
macro_rules! impl_row_store {
    ($store:ty) => {
        impl RowStore for $store {
            fn writer_generation(&self) -> u64 {
                self.meta.generation
            }
            fn create(&self, request: NewSession) -> StoreFuture<'_, Committed> {
                Box::pin(async move { self.with(|c, m| rows::create(c, m, &request)) })
            }
            fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows> {
                Box::pin(async move { self.with(|c, m| rows::open(c, m, session)) })
            }
            fn commit(&self, commit: Commit) -> StoreFuture<'_, Committed> {
                Box::pin(async move { self.with(|c, m| rows::commit(c, m, &commit)) })
            }
            fn release(&self, session: SessionId, head: Head) -> StoreFuture<'_, ()> {
                Box::pin(async move { self.with(|c, m| rows::release(c, m, session, head)) })
            }
            fn items(&self, read: ItemsRead) -> StoreFuture<'_, Option<Vec<HistorySegment>>> {
                Box::pin(async move { self.with(|c, m| rows::items(c, m, &read)) })
            }
            fn rows_at(&self, read: RowsRead) -> StoreFuture<'_, RowsAt> {
                Box::pin(async move { self.with(|c, m| rows::rows_at(c, m, &read)) })
            }
            fn read_feed(
                &self,
                session: SessionId,
                after: FeedSeq,
                limit: NonZeroUsize,
            ) -> StoreFuture<'_, FeedRows> {
                Box::pin(
                    async move { self.with(|c, m| rows::read_feed(c, m, session, after, limit)) },
                )
            }
            fn feed_tail(&self, session: SessionId) -> StoreFuture<'_, FeedTail> {
                Box::pin(async move { self.with(|c, m| rows::feed_tail(c, m, session)) })
            }
            fn list(&self, query: SessionQuery) -> StoreFuture<'_, Page<SessionSummary>> {
                Box::pin(async move { self.with(|c, m| rows::list(c, m, query)) })
            }
            fn usage(&self) -> StoreFuture<'_, StoreUsage> {
                Box::pin(async move { self.with(|c, m| rows::usage(c, m)) })
            }
            fn fork(&self, request: ForkSession) -> StoreFuture<'_, Committed> {
                Box::pin(async move { self.with(|c, m| rows::fork(c, m, &request)) })
            }
            fn archive(&self, request: ArchiveSession) -> StoreFuture<'_, ArchiveReceipt> {
                Box::pin(async move { self.with(|c, m| rows::archive(c, m, &request)) })
            }
            fn delete(&self, request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
                Box::pin(async move { self.with(|c, m| rows::delete(c, m, &request)) })
            }
            fn prune(&self, request: PruneSession) -> StoreFuture<'_, PruneReceipt> {
                Box::pin(async move { self.with(|c, m| rows::prune(c, m, &request)) })
            }
            fn reclaim(&self, mode: StoreReclaimMode) -> StoreFuture<'_, StoreReclaimReport> {
                Box::pin(async move { self.with(|c, m| rows::reclaim(c, m, mode)) })
            }
            fn flush(&self) -> StoreFuture<'_, DurabilityReport> {
                Box::pin(async move {
                    self.with(|c, m| {
                        rows::passive_checkpoint(c)?;
                        Ok(m.report())
                    })
                })
            }
            fn shutdown(&self) -> StoreFuture<'_, DurabilityReport> {
                Box::pin(async move {
                    self.with(|_, m| {
                        m.stop();
                        Ok(m.report())
                    })
                })
            }
        }
    };
}
pub(super) use impl_row_store;
