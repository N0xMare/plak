//! Repository-only durable fixture. A new instance fences the old one, but
//! cannot take over an unreleased lease or recover its unfinished work.

use plakous_agent::internal::{
    LineId, LineJobTerminal, LineRecord, LineTerminalsReceipt, RecordLineJobTerminals,
};

use super::*;

type Result<T> = std::result::Result<T, SessionStoreError>;

struct ProofStore {
    connection: Connection,
    clock: ProofClock,
    limits: MemoryStoreLimits,
}

struct ProofClock {
    runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
    domain: LeaseDomain,
}

impl LeaseClock for ProofClock {
    fn now(&self) -> Result<LeaseInstant> {
        let now = self.runtime.now();
        LeaseInstant::new(self.domain, now.as_secs(), now.subsec_nanos())
    }
}

pub(in crate::sessions) fn open_sql_test_backend(
    runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
    host: js_sys::Function,
) -> Result<Arc<dyn SessionStore>> {
    let mut connection = Connection::new(host)?;
    let domain = connection.write(admit_instance)?;
    Ok(Arc::new(ProofStore {
        connection,
        clock: ProofClock { runtime, domain },
        limits: MemoryStoreLimits::default(),
    }))
}

fn admit_instance(sql: &Connection) -> Result<LeaseDomain> {
    let fresh = !sql.one(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*')",
        bind![],
        |row| row.get::<_, bool>(0),
    ).map_err(map_sqlite)?;
    if fresh {
        sql.batch(SCHEMA).map_err(map_sqlite)?;
        sql.batch(ADMISSION_REVISION).map_err(map_sqlite)?;
        initialize_writer_epoch(sql)?;
        sql.batch(
            "CREATE TABLE session_sql_proof(id INTEGER PRIMARY KEY CHECK(id=1),
                schema_version INTEGER NOT NULL, generation BLOB NOT NULL CHECK(length(generation)=8)) STRICT;",
        ).map_err(map_sqlite)?;
        sql.run(
            "INSERT INTO session_sql_proof VALUES(1,?1,zeroblob(8))",
            bind![SCHEMA_VERSION],
        )
        .map_err(map_sqlite)?;
    }
    let (version, generation) = sql
        .one(
            "SELECT schema_version,generation FROM session_sql_proof WHERE id=1",
            bind![],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .map_err(map_sqlite)?;
    if version != SCHEMA_VERSION {
        return Err(SessionStoreError::UnsupportedSchema);
    }
    require_writer_epoch(sql)?;
    let generation = read_u64(&generation)?
        .checked_add(1)
        .ok_or(SessionStoreError::BackendUnavailable)?;
    let mut scope = bound_domain(sql)?.scope();
    if fresh {
        getrandom::fill(&mut scope).map_err(|_| SessionStoreError::BackendUnavailable)?;
    }
    let mut epoch = [0; 16];
    epoch[8..].copy_from_slice(&generation.to_be_bytes());
    let domain = LeaseDomain::new(epoch, scope);
    bind_domain(sql, domain)?;
    exactly_one(
        sql.run(
            "UPDATE session_sql_proof SET generation=?1 WHERE id=1",
            bind![u64b(generation)],
        )
        .map_err(map_sqlite)?,
    )?;
    Ok(domain)
}

impl ProofStore {
    fn mutate<T>(
        &self,
        operation: impl FnOnce(&Connection, LeaseInstant) -> Result<T>,
    ) -> Result<T> {
        self.connection.clone().write(|sql| {
            require_writer_epoch(sql)?;
            require_bound_domain(sql, self.clock.domain)?;
            operation(sql, self.clock.now()?)
        })
    }
}

fn unsupported<T: Send>() -> StoreFuture<'static, T> {
    Box::pin(async { Err(SessionStoreError::BackendUnavailable) })
}

impl SessionStore for ProofStore {
    fn lease_now(&self) -> Result<LeaseInstant> {
        self.clock.now()
    }

    fn create(&self, request: CreateSession) -> StoreFuture<'_, CreateReceipt> {
        Box::pin(async move {
            if request.continuation().is_some() {
                return Err(SessionStoreError::BackendUnavailable);
            }
            let candidate = ops::prepare_create(&request)?;
            self.connection
                .clone()
                .write(|sql| {
                    ops::create_in(
                        sql,
                        &request,
                        &candidate,
                        self.limits,
                        &self.clock,
                        self.clock.domain,
                    )
                })?
                .receipt()
        })
    }

    fn recover_create(&self, request: CreateSession) -> StoreFuture<'_, CreateReceipt> {
        Box::pin(async move { ops::recover_create(&self.connection, &request) })
    }

    fn load_branch(
        &self,
        session: SessionRef,
        _operation: &'static str,
    ) -> StoreFuture<'_, LoadedBranch> {
        Box::pin(async move { load_branch(&self.connection, session) })
    }

    fn load_checkpoint(&self, checkpoint: CheckpointId) -> StoreFuture<'_, StoredCheckpoint> {
        Box::pin(async move { load_checkpoint(&self.connection, checkpoint) })
    }

    fn acquire(&self, request: AcquireBranch) -> StoreFuture<'_, BranchLease> {
        Box::pin(async move {
            self.mutate(|sql, now| {
                live_session(sql, request.session().session_id())?;
                let row = branch_row(sql, request.session())?.ok_or(SessionStoreError::NotFound)?;
                if let Some(active) = row.active
                    && !expired(&active, now)?
                {
                    if active.owner() == request.owner()
                        && active.lease_seconds() == request.lease_seconds()
                    {
                        return Ok(active);
                    }
                    return Err(SessionStoreError::LeaseHeld);
                }
                let fence = row
                    .last_fence
                    .checked_add(1)
                    .and_then(NonZeroU64::new)
                    .ok_or_else(|| {
                        SessionStoreError::capacity(
                            StoreCapacityBound::LeaseFence,
                            row.last_fence,
                            0,
                        )
                    })?;
                let lease = BranchLease::from_store(
                    request.session(),
                    request.owner(),
                    fence,
                    expiry(now, request.lease_seconds())?,
                    request.lease_seconds(),
                );
                ops::write_active(sql, &lease, None)?;
                bump(sql)?;
                Ok(lease)
            })
        })
    }

    fn renew(&self, lease: BranchLease) -> StoreFuture<'_, BranchLease> {
        Box::pin(async move {
            self.mutate(|sql, now| {
                live_session(sql, lease.session().session_id())?;
                let row = branch_row(sql, lease.session())?.ok_or(SessionStoreError::NotFound)?;
                ops::renew_in(sql, &row, &lease, now)
            })?
        })
    }

    fn release(&self, lease: BranchLease) -> StoreFuture<'_, ()> {
        self.release_many(vec![lease])
    }

    fn release_many(&self, leases: Vec<BranchLease>) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.mutate(|sql, now| {
                let mut changed = false;
                for lease in &leases {
                    live_session(sql, lease.session().session_id())?;
                    let row =
                        branch_row(sql, lease.session())?.ok_or(SessionStoreError::NotFound)?;
                    changed |= ops::publish_release(sql, &row, lease, now)?;
                }
                if changed {
                    bump(sql)?;
                }
                Ok(())
            })
        })
    }

    fn commit(&self, request: CommitCheckpoint) -> StoreFuture<'_, CommitReceipt> {
        Box::pin(async move {
            let candidate = candidate(request.checkpoint())?;
            self.connection
                .clone()
                .write(|sql| {
                    ops::commit_in(
                        sql,
                        &request,
                        &candidate,
                        self.limits,
                        &self.clock,
                        self.clock.domain,
                    )
                })?
                .receipt()
        })
    }

    fn recover_commit(&self, checkpoint: CheckpointId) -> StoreFuture<'_, CommittedCheckpoint> {
        Box::pin(async move { ops::recover_commit(&self.connection, checkpoint) })
    }

    fn list(&self, query: SessionQuery) -> StoreFuture<'_, Page<SessionSummary>> {
        Box::pin(async move { list(&self.connection, self.limits, query) })
    }

    fn usage(&self) -> StoreFuture<'_, StoreUsage> {
        Box::pin(async move { usage(&self.connection, self.limits) })
    }

    fn read_feed(
        &self,
        session: SessionId,
        after: FeedSeq,
        max_records: NonZeroUsize,
    ) -> StoreFuture<'_, FeedPage> {
        Box::pin(async move { feed::read(&self.connection, session, after, max_records) })
    }

    fn feed_tail(&self, session_id: SessionId) -> StoreFuture<'_, FeedTail> {
        Box::pin(async move { feed::tail(&self.connection, session_id) })
    }

    fn branch_line(&self, session: SessionRef) -> StoreFuture<'_, LineId> {
        Box::pin(async move {
            lines::branch_line(&self.connection, session)?
                .map(|(line, _)| line)
                .ok_or(SessionStoreError::NotFound)
        })
    }

    fn load_line(&self, line: LineId) -> StoreFuture<'_, LineRecord> {
        Box::pin(async move { lines::load_line(&self.connection, line) })
    }

    fn line_job_terminals(&self, line: LineId) -> StoreFuture<'_, Vec<LineJobTerminal>> {
        Box::pin(async move { lines::line_job_terminals(&self.connection, line) })
    }

    fn flush(&self) -> StoreFuture<'_, DurabilityReport> {
        Box::pin(async move {
            self.mutate(|_, _| {
                Ok(DurabilityReport::from_store(
                    RuntimeDurability::Required,
                    0,
                    None,
                ))
            })
        })
    }

    fn fork(&self, _request: ForkBranch) -> StoreFuture<'_, ForkReceipt> {
        unsupported()
    }
    fn recover_fork(&self, _request: RecoverFork) -> StoreFuture<'_, ForkReceipt> {
        unsupported()
    }
    fn archive(&self, _request: ArchiveSession) -> StoreFuture<'_, ArchiveReceipt> {
        unsupported()
    }
    fn delete(&self, _request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
        unsupported()
    }
    fn recover_delete(&self, _request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
        unsupported()
    }
    fn prune(&self, _request: PruneBranch) -> StoreFuture<'_, PruneReceipt> {
        unsupported()
    }
    fn record_line_job_terminals(
        &self,
        _request: RecordLineJobTerminals,
    ) -> StoreFuture<'_, LineTerminalsReceipt> {
        unsupported()
    }
    fn shutdown(&self) -> StoreFuture<'_, DurabilityReport> {
        unsupported()
    }
}
