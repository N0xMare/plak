use super::*;

macro_rules! forward_rows {
    () => {
        fn writer_generation(&self) -> u64 {
            self.inner.writer_generation()
        }
        fn create(&self, request: NewSession) -> StoreFuture<'_, Committed> {
            self.inner.create(request)
        }
        fn release(&self, session: SessionId, head: Head) -> StoreFuture<'_, ()> {
            self.inner.release(session, head)
        }
        fn items(
            &self,
            read: ItemsRead,
        ) -> StoreFuture<'_, Option<Vec<plakous_model::HistorySegment>>> {
            self.inner.items(read)
        }
        fn read_feed(
            &self,
            session: SessionId,
            after: store_api::FeedSeq,
            limit: std::num::NonZeroUsize,
        ) -> StoreFuture<'_, FeedRows> {
            self.inner.read_feed(session, after, limit)
        }
        fn feed_tail(&self, session: SessionId) -> StoreFuture<'_, store_api::FeedTail> {
            self.inner.feed_tail(session)
        }
        fn list(
            &self,
            query: store_api::SessionQuery,
        ) -> StoreFuture<'_, store_api::Page<store_api::SessionSummary>> {
            self.inner.list(query)
        }
        fn archive(
            &self,
            request: store_api::ArchiveSession,
        ) -> StoreFuture<'_, store_api::ArchiveReceipt> {
            self.inner.archive(request)
        }
        fn delete(
            &self,
            request: store_api::DeleteSession,
        ) -> StoreFuture<'_, store_api::DeleteReceipt> {
            self.inner.delete(request)
        }
        fn prune(&self, request: PruneSession) -> StoreFuture<'_, PruneReceipt> {
            self.inner.prune(request)
        }
        fn flush(&self) -> StoreFuture<'_, store_api::DurabilityReport> {
            self.inner.flush()
        }
        fn shutdown(&self) -> StoreFuture<'_, store_api::DurabilityReport> {
            self.inner.shutdown()
        }
    };
    (usage) => {
        fn usage(&self) -> StoreFuture<'_, store_api::StoreUsage> {
            self.inner.usage()
        }
        fn reclaim(
            &self,
            mode: store_api::StoreReclaimMode,
        ) -> StoreFuture<'_, store_api::StoreReclaimReport> {
            self.inner.reclaim(mode)
        }
    };
    (reads_and_fork) => {
        fn rows_at(&self, request: RowsRead) -> StoreFuture<'_, RowsAt> {
            self.inner.rows_at(request)
        }
        fn fork(&self, request: ForkSession) -> StoreFuture<'_, Committed> {
            self.inner.fork(request)
        }
    };
}
pub(super) use forward_rows;

#[derive(Clone, Copy)]
pub(super) enum Cut {
    Observe,
    ForkAck,
    HostedPause,
    Prepared,
    Settled,
    RefuseFence,
}

pub(super) struct Probe {
    inner: Arc<SqliteRowStore>,
    cut: Cut,
    armed: AtomicBool,
    stopped: AtomicBool,
    pub(super) opens: AtomicUsize,
    pub(super) reads: AtomicUsize,
}

impl Probe {
    pub(super) fn new(inner: Arc<SqliteRowStore>, cut: Cut) -> Arc<Self> {
        Arc::new(Self {
            inner,
            cut,
            armed: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            opens: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        })
    }

    pub(super) fn reset(&self) {
        self.opens.store(0, Ordering::SeqCst);
        self.reads.store(0, Ordering::SeqCst);
    }

    pub(super) fn resume_commits(&self) {
        assert!(self.stopped.swap(false, Ordering::SeqCst));
    }
}

impl RowStore for Probe {
    forward_rows!();
    forward_rows!(usage);

    fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.inner.open(session)
    }

    fn rows_at(&self, request: RowsRead) -> StoreFuture<'_, RowsAt> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.rows_at(request)
    }

    fn commit(&self, request: Commit) -> StoreFuture<'_, Committed> {
        Box::pin(async move {
            if self.stopped.load(Ordering::Acquire) {
                return Err(SessionStoreError::BackendUnavailable);
            }
            if matches!(self.cut, Cut::RefuseFence)
                && request.rows.iter().any(|row| {
                    matches!(
                        row,
                        RowDelta::Attempt(AttemptPhaseRow {
                            phase: AttemptPhase::Bound | AttemptPhase::Dispatched,
                            ..
                        })
                    )
                })
            {
                let bound = self.inner.usage().await?.bounds()[0];
                return Err(SessionStoreError::admission_capacity(
                    store_api::StoreCapacityBound::Checkpoints,
                    bound.used(),
                    bound.limit(),
                    store_api::StoreAdmission::Ordinary,
                ));
            }
            let stop = request.rows.iter().any(|row| {
                matches!(
                    (self.cut, row),
                    (
                        Cut::HostedPause,
                        RowDelta::SetFrame {
                            frame: Some(Frame {
                                kind: FrameKind::ServerPause,
                                ..
                            }),
                            ..
                        }
                    ) | (
                        Cut::Prepared,
                        RowDelta::Attempt(AttemptPhaseRow {
                            phase: AttemptPhase::Prepared { .. },
                            ..
                        })
                    ) | (
                        Cut::Settled,
                        RowDelta::Attempt(AttemptPhaseRow {
                            phase: AttemptPhase::Settled { .. },
                            ..
                        })
                    )
                )
            });
            let receipt = self.inner.commit(request).await?;
            if stop && self.armed.swap(false, Ordering::AcqRel) {
                self.stopped.store(true, Ordering::Release);
            }
            Ok(receipt)
        })
    }

    fn fork(&self, request: ForkSession) -> StoreFuture<'_, Committed> {
        Box::pin(async move {
            let receipt = self.inner.fork(request).await?;
            if matches!(self.cut, Cut::ForkAck) && !self.stopped.swap(true, Ordering::AcqRel) {
                return Err(SessionStoreError::BackendUnavailable);
            }
            Ok(receipt)
        })
    }
}
