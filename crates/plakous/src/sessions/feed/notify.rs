//! Tail notification after the store acknowledged a mutation.
//!
//! The service's store is wrapped once, so every runtime, driver and workflow
//! write passes through it. A notification is sent only after the store
//! answered success, never inside a commit, and costs one map lookup; a
//! subscriber reads the tail itself after it wakes.

use std::collections::HashMap;
use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Poll, Waker};

use plakous_agent::internal::rows::{
    Commit, Committed, FeedRows, Head, ItemsRead, NewSession, OpenedRows, PruneReceipt,
    PruneSession, RowStore, RowsAt, RowsRead,
};
use plakous_agent::internal::{
    ArchiveReceipt, ArchiveSession, DeleteReceipt, DeleteSession, DurabilityReport, FeedSeq,
    FeedTail, Page, SessionQuery, SessionSummary, StoreFuture, StoreReclaimMode,
    StoreReclaimReport, StoreUsage,
};
use plakous_model::{HistorySegment, SessionId};

#[derive(Default)]
struct Channel {
    state: Mutex<ChannelState>,
}

#[derive(Default)]
struct ChannelState {
    generation: u64,
    wakers: Vec<Waker>,
}

impl Channel {
    fn lock(&self) -> MutexGuard<'_, ChannelState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
pub(in crate::sessions) struct FeedNotifier {
    channels: Mutex<HashMap<SessionId, Weak<Channel>>>,
    histories: Mutex<super::Histories>,
}

impl FeedNotifier {
    pub(super) fn histories(&self) -> MutexGuard<'_, super::Histories> {
        self.histories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn channels(&self) -> MutexGuard<'_, HashMap<SessionId, Weak<Channel>>> {
        self.channels.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn subscribe(&self, session: SessionId) -> FeedChanges {
        let mut channels = self.channels();
        let channel = channels
            .get(&session)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let channel = Arc::new(Channel::default());
                channels.insert(session, Arc::downgrade(&channel));
                channel
            });
        let seen = channel.lock().generation;
        FeedChanges { channel, seen }
    }

    fn notify(&self, session: SessionId) {
        let channel = {
            let mut channels = self.channels();
            let Some(channel) = channels.get(&session).map(Weak::upgrade) else {
                return;
            };
            if channel.is_none() {
                channels.remove(&session);
            }
            channel
        };
        let Some(channel) = channel else {
            return;
        };
        let wakers = {
            let mut state = channel.lock();
            state.generation = state.generation.wrapping_add(1);
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

/// One subscriber's view of a session's change signal.
pub(super) struct FeedChanges {
    channel: Arc<Channel>,
    seen: u64,
}

impl FeedChanges {
    /// Leaves the signal pending until the corresponding tail read succeeds.
    pub(super) async fn pending(&self) -> u64 {
        poll_fn(|context| {
            let mut state = self.channel.lock();
            if state.generation != self.seen {
                return Poll::Ready(state.generation);
            }
            if !state
                .wakers
                .iter()
                .any(|waker| waker.will_wake(context.waker()))
            {
                state.wakers.push(context.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    pub(super) fn acknowledge(&mut self, generation: u64) {
        self.seen = generation;
    }
}

/// Forwards every store call and signals the session after each
/// acknowledged mutation.
pub(in crate::sessions) struct NotifyingStore {
    inner: Arc<dyn RowStore>,
    notifier: Arc<FeedNotifier>,
}

impl NotifyingStore {
    pub(in crate::sessions) fn wrap(
        inner: Arc<dyn RowStore>,
        notifier: Arc<FeedNotifier>,
    ) -> Arc<dyn RowStore> {
        Arc::new(Self { inner, notifier })
    }

    fn notifying<'a, T: 'a>(
        &'a self,
        session: SessionId,
        write: StoreFuture<'a, T>,
    ) -> StoreFuture<'a, T> {
        Box::pin(async move {
            let receipt = write.await?;
            self.notifier.notify(session);
            Ok(receipt)
        })
    }

    fn invalidating<'a, T: 'a>(
        &'a self,
        session: SessionId,
        write: StoreFuture<'a, T>,
    ) -> StoreFuture<'a, T> {
        // Even a cancelled waiter may have dispatched a write.
        struct Evict<'a>(&'a FeedNotifier, SessionId);
        impl Drop for Evict<'_> {
            fn drop(&mut self) {
                self.0.histories().evict(self.1);
            }
        }
        Box::pin(async move {
            let evict = Evict(&self.notifier, session);
            let result = write.await;
            drop(evict);
            let receipt = result?;
            self.notifier.notify(session);
            Ok(receipt)
        })
    }
}

impl RowStore for NotifyingStore {
    fn writer_generation(&self) -> u64 {
        self.inner.writer_generation()
    }

    fn storage_unavailable(&self) -> bool {
        self.inner.storage_unavailable()
    }

    fn storage_wait_cancelled(&self) -> bool {
        self.inner.storage_wait_cancelled()
    }

    fn recover_storage(&self) -> StoreFuture<'_, ()> {
        self.inner.recover_storage()
    }

    fn create(&self, request: NewSession) -> StoreFuture<'_, Committed> {
        self.notifying(request.session, self.inner.create(request))
    }

    fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows> {
        self.inner.open(session)
    }

    fn commit(&self, commit: Commit) -> StoreFuture<'_, Committed> {
        self.notifying(commit.session, self.inner.commit(commit))
    }

    fn release(&self, session: SessionId, head: Head) -> StoreFuture<'_, ()> {
        self.invalidating(session, self.inner.release(session, head))
    }

    fn items(&self, read: ItemsRead) -> StoreFuture<'_, Option<Vec<HistorySegment>>> {
        self.inner.items(read)
    }

    fn rows_at(&self, read: RowsRead) -> StoreFuture<'_, RowsAt> {
        self.inner.rows_at(read)
    }

    fn read_feed(
        &self,
        session: SessionId,
        after: FeedSeq,
        limit: NonZeroUsize,
    ) -> StoreFuture<'_, FeedRows> {
        self.inner.read_feed(session, after, limit)
    }

    fn feed_tail(&self, session: SessionId) -> StoreFuture<'_, FeedTail> {
        self.inner.feed_tail(session)
    }

    fn list(&self, query: SessionQuery) -> StoreFuture<'_, Page<SessionSummary>> {
        self.inner.list(query)
    }

    fn usage(&self) -> StoreFuture<'_, StoreUsage> {
        self.inner.usage()
    }

    fn archive(&self, request: ArchiveSession) -> StoreFuture<'_, ArchiveReceipt> {
        self.notifying(request.session_id(), self.inner.archive(request))
    }

    fn delete(&self, request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
        self.invalidating(request.session_id(), self.inner.delete(request))
    }

    fn prune(&self, request: PruneSession) -> StoreFuture<'_, PruneReceipt> {
        self.invalidating(request.session, self.inner.prune(request))
    }

    fn reclaim(&self, mode: StoreReclaimMode) -> StoreFuture<'_, StoreReclaimReport> {
        self.inner.reclaim(mode)
    }

    fn flush(&self) -> StoreFuture<'_, DurabilityReport> {
        self.inner.flush()
    }

    fn shutdown(&self) -> StoreFuture<'_, DurabilityReport> {
        self.inner.shutdown()
    }
}
