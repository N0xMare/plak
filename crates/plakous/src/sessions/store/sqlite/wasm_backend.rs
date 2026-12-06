//! The production Durable Object store: one line's session store in its
//! object's synchronous SQLite storage, reached through a host SQL function.
//!
//! Cloudflare bounds each object's SQLite storage at 10 GB and each string,
//! BLOB or row at 2 MB. Object bytes are written in [`wasm_chunks`] rows, feed
//! records are capped by `MAX_FEED_RECORD_BYTES` and trimmed after, never
//! inside, the write that published them, and the logical bounds below leave
//! the remaining quota to indexes, receipts and transaction overhead.

use plakous_agent::internal::{
    LineId, LineJobTerminal, LineRecord, LineTerminalsReceipt, RecordLineJobTerminals,
};

use super::*;

type Result<T> = std::result::Result<T, SessionStoreError>;
/// The object's own layout marker, persisted as `session_sql_proof`.
const LAYOUT: i64 = 1;
/// The documented per-object SQLite storage quota.
const OBJECT_QUOTA_BYTES: u64 = 10 * 1000 * 1000 * 1000;
const MAX_OBJECT_BYTES: usize = 256 * 1024 * 1024;

// Every bounded row fits the platform's row limit with room for its key
// columns, and the retained logical state of one line, objects plus a full
// feed window, stays under a quarter of the object's quota.
const _: () = assert!(sql::cell_fits(wasm_chunks::CHUNK_BYTES + 1024));
const _: () = assert!(sql::cell_fits(
    plakous_agent::internal::MAX_FEED_RECORD_BYTES + 1024
));
const _: () = assert!(
    (MAX_OBJECT_BYTES as u64 + plakous_agent::internal::MAX_FEED_BYTES_PER_SESSION) * 4
        < OBJECT_QUOTA_BYTES
);

struct DurableObjectSqlStore {
    connection: Connection,
    clock: DurableObjectClock,
    limits: MemoryStoreLimits,
}

struct DurableObjectClock {
    runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
    domain: LeaseDomain,
}

impl LeaseClock for DurableObjectClock {
    fn now(&self) -> Result<LeaseInstant> {
        let now = self.runtime.now();
        LeaseInstant::new(self.domain, now.as_secs(), now.subsec_nanos())
    }
}

pub(in crate::sessions) fn open_wasm_sql_backend(
    runtime: Arc<dyn plakous_model::Runtime + Send + Sync>,
    host: js_sys::Function,
    seed: Option<&str>,
) -> Result<(Arc<dyn SessionStore>, Option<String>)> {
    let mut connection = Connection::new(host)?;
    let (domain, seed) = connection.write(|sql| {
        let domain = admit_instance(sql)?;
        Ok((domain, admit_seed(sql, seed)?))
    })?;
    let store = Arc::new(DurableObjectSqlStore {
        connection,
        clock: DurableObjectClock { runtime, domain },
        // One object holds one line: one session and one branch.
        limits: MemoryStoreLimits::new(
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            bound(8_192),
            bound(131_072),
            bound(MAX_OBJECT_BYTES),
            MemoryStoreLimits::default().max_page_size(),
        ),
    });
    Ok((store, seed))
}

fn admit_seed(sql: &Connection, seed: Option<&str>) -> Result<Option<String>> {
    // This is host authorization, not part of the checkpoint format. A reset
    // reads it back even if the host no longer sends the creation envelope.
    sql.batch(
        "CREATE TABLE IF NOT EXISTS session_sql_seed(
            id INTEGER PRIMARY KEY CHECK(id=1),
            commitment TEXT NOT NULL CHECK(length(commitment)=64)
         ) STRICT;",
    )
    .map_err(map_sqlite)?;
    let recorded = sql
        .one(
            "SELECT commitment FROM session_sql_seed WHERE id=1",
            bind![],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    let Some(seed) = seed else {
        return Ok(recorded);
    };
    if seed.len() != 64
        || !seed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(SessionStoreError::IdentityConflict);
    }
    if let Some(recorded) = recorded {
        return if recorded == seed {
            Ok(Some(recorded))
        } else {
            Err(SessionStoreError::IdentityConflict)
        };
    }
    if sql
        .one(
            "SELECT EXISTS(SELECT 1 FROM sessions) OR EXISTS(SELECT 1 FROM delete_tombstones)",
            bind![],
            |row| row.get::<_, bool>(0),
        )
        .map_err(map_sqlite)?
    {
        return Err(SessionStoreError::IdentityConflict);
    }
    sql.run("INSERT INTO session_sql_seed VALUES(1,?1)", bind![seed])
        .map_err(map_sqlite)?;
    Ok(Some(seed.to_owned()))
}

const fn bound(value: usize) -> NonZeroUsize {
    match NonZeroUsize::new(value) {
        Some(bound) => bound,
        None => unreachable!(),
    }
}

fn admit_instance(sql: &Connection) -> Result<LeaseDomain> {
    // Native admission can build a reference catalog in a separate bundled
    // SQLite connection. This store has only the supplied storage handle.
    // Check our own markers without treating host-owned tables as our schema.
    let fresh = !sql
        .one(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table'
            AND name IN ('session_sql_proof','session_sql_seed','store_meta','runtime_writer','sessions',
                'runtime_objects','runtime_object_chunks'))",
            bind![],
            |row| row.get::<_, bool>(0),
        )
        .map_err(map_sqlite)?;
    if fresh {
        sql.batch(SCHEMA).map_err(map_sqlite)?;
        sql.batch(ADMISSION_REVISION).map_err(map_sqlite)?;
        wasm_chunks::initialize(sql)?;
        initialize_writer_epoch(sql)?;
        sql.batch(
            "CREATE TABLE session_sql_proof(id INTEGER PRIMARY KEY CHECK(id=1),
                schema_version INTEGER NOT NULL, generation BLOB NOT NULL CHECK(length(generation)=8)) STRICT;",
        ).map_err(map_sqlite)?;
        sql.run(
            "INSERT INTO session_sql_proof VALUES(1,?1,zeroblob(8))",
            bind![LAYOUT],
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
    if version != LAYOUT {
        return Err(SessionStoreError::UnsupportedSchema);
    }
    require_readable_objects(sql, true)?;
    require_writer_epoch(sql)?;
    let generation = read_u64(&generation)?;
    let previous = bound_domain(sql)?;
    if previous.epoch() != u128::from(generation).to_be_bytes() {
        return Err(SessionStoreError::corrupt());
    }
    let generation = generation
        .checked_add(1)
        .ok_or(SessionStoreError::BackendUnavailable)?;
    let mut scope = previous.scope();
    if fresh {
        getrandom::fill(&mut scope).map_err(|_| SessionStoreError::BackendUnavailable)?;
    }
    let domain = LeaseDomain::new(u128::from(generation).to_be_bytes(), scope);
    bind_domain(sql, domain)?;
    // No lease deadline spans instance clocks. Retire the old tokens without
    // publishing a release or resetting the branch's last fence.
    let retired = sql
        .run(
            "UPDATE branches SET active_owner=NULL,active_fence=NULL,active_time=NULL,
            active_ns=NULL,active_duration=NULL,previous_time=NULL,previous_ns=NULL,
            released_owner=NULL,released_fence=NULL,released_time=NULL,released_ns=NULL,
            released_duration=NULL
         WHERE active_owner IS NOT NULL OR released_owner IS NOT NULL",
            bind![],
        )
        .map_err(map_sqlite)?;
    if retired != 0 {
        bump(sql)?;
    }
    exactly_one(
        sql.run(
            "UPDATE session_sql_proof SET generation=?1 WHERE id=1",
            bind![u64b(generation)],
        )
        .map_err(map_sqlite)?,
    )?;
    Ok(domain)
}

impl DurableObjectSqlStore {
    fn trim_feed(&self, session: SessionId) {
        let _ = feed::trim_batches(
            &mut self.connection.clone(),
            self.clock.domain,
            self.limits.feed_limits(),
            session,
        );
    }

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

impl SessionStore for DurableObjectSqlStore {
    fn lease_now(&self) -> Result<LeaseInstant> {
        self.clock.now()
    }

    fn create(&self, request: CreateSession) -> StoreFuture<'_, CreateReceipt> {
        Box::pin(async move {
            if request.continuation().is_some() {
                return Err(SessionStoreError::BackendUnavailable);
            }
            let candidate = ops::prepare_create(&request, RuntimeDurability::Required)?;
            let receipt = self
                .connection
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
                .receipt()?;
            self.trim_feed(request.session().session_id());
            Ok(receipt)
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
            match self.mutate(|sql, now| ops::acquire_in(sql, request, now, |_| false))? {
                ops::AcquireWrite::Unchanged(result) => result,
                ops::AcquireWrite::Granted(lease) => Ok(lease),
            }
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
            })?;
            for session in leases
                .iter()
                .map(|l| l.session().session_id())
                .collect::<BTreeSet<_>>()
            {
                self.trim_feed(session);
            }
            Ok(())
        })
    }

    fn commit(&self, request: CommitCheckpoint) -> StoreFuture<'_, CommitReceipt> {
        Box::pin(async move {
            let candidate = candidate(request.checkpoint())?;
            let receipt = self
                .connection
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
                })
                .map_err(|error| match error {
                    SessionStoreError::LeaseDomainMismatch => SessionStoreError::FenceSuperseded,
                    other => other,
                })?
                .receipt()?;
            self.trim_feed(request.expected().session().session_id());
            Ok(receipt)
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

    fn reclaim(&self, mode: StoreReclaimMode) -> StoreFuture<'_, StoreReclaimReport> {
        Box::pin(async move {
            let mut objects = 0_u64;
            let mut bytes = 0_u64;
            loop {
                let (report, orphan_bytes, orphans_pending) = self.mutate(|sql, _| {
                    let report = gc::step_in(sql, 16, 8 * 1024 * 1024)?;
                    let (bytes, pending) = wasm_chunks::reclaim(sql)?;
                    Ok((report, bytes, pending))
                })?;
                objects = objects
                    .checked_add(report.objects())
                    .ok_or_else(SessionStoreError::corrupt)?;
                bytes = bytes
                    .checked_add(report.object_bytes())
                    .and_then(|bytes| bytes.checked_add(orphan_bytes))
                    .ok_or_else(SessionStoreError::corrupt)?;
                let pending = report.pending() || orphans_pending;
                if !pending || mode == StoreReclaimMode::Bounded {
                    return Ok(StoreReclaimReport::from_store(objects, bytes, pending));
                }
            }
        })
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
    fn archive(&self, request: ArchiveSession) -> StoreFuture<'_, ArchiveReceipt> {
        Box::pin(async move {
            let receipt = self.mutate(|sql, now| ops::archive_in(sql, request, now))?;
            self.trim_feed(request.session_id());
            Ok(receipt)
        })
    }
    fn delete(&self, request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
        Box::pin(async move { self.mutate(|sql, _| ops::delete_in(sql, request)) })
    }
    fn recover_delete(&self, request: DeleteSession) -> StoreFuture<'_, DeleteReceipt> {
        Box::pin(async move { ops::load_delete(&self.connection, request) })
    }
    fn prune(&self, request: PruneBranch) -> StoreFuture<'_, PruneReceipt> {
        Box::pin(async move {
            let receipt = self.mutate(|sql, now| ops::prune_in(sql, &request, now))?;
            self.trim_feed(request.expected().session().session_id());
            Ok(receipt)
        })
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
