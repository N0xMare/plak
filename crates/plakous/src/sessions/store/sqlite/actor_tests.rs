use super::*;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::task::{Context, Poll, Waker};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn park(store: &SqliteSessionStore) -> (StoreFuture<'_, ()>, mpsc::SyncSender<()>) {
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let parked = store.dispatch("park", move |_| {
        entered_tx
            .send(())
            .map_err(|_| SessionStoreError::BackendUnavailable)?;
        release_rx
            .recv()
            .map_err(|_| SessionStoreError::BackendUnavailable)?;
        Ok(())
    });
    assert!(entered_rx.recv().is_ok());
    (parked, release_tx)
}

#[tokio::test]
async fn critical_jobs_overtake_queued_reads() -> TestResult {
    let directory = tempfile::tempdir()?;
    let store = SqliteSessionStore::open(directory.path().join("runtime.sqlite3"))?;
    let (parked, release) = park(&store);
    let read = store.stats();
    let critical = store.dispatch("critical_jobs_overtake_queued_reads", |b| {
        b.connection
            .execute("UPDATE store_meta SET semantic_mutations=1 WHERE id=1", [])
            .map_err(map_sqlite)?;
        Ok(())
    });
    release.send(())?;
    parked.await?;
    critical.await?;
    assert_eq!(read.await?.semantic_mutations(), 1);
    Ok(())
}

#[tokio::test]
async fn actor_lanes_have_independent_bounded_capacity() -> TestResult {
    let directory = tempfile::tempdir()?;
    let store = SqliteSessionStore::open_with_clock_and_options(
        directory.path().join("runtime.sqlite3"),
        Arc::new(SystemLeaseClock::new()?),
        SqliteStoreOptions::new(MemoryStoreLimits::default(), NonZeroUsize::MIN),
    )?;
    let (parked, release) = park(&store);
    let critical = store.dispatch("actor_lanes_have_independent_bounded_capacity", |_| Ok(()));
    let read = store.stats();
    assert_eq!(
        store
            .dispatch("actor_lanes_have_independent_bounded_capacity", |_| Ok(()))
            .await,
        Err(SessionStoreError::BackendBusy)
    );
    let mut backpressured = store.stats();
    assert!(
        backpressured
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(store.usage().await.is_ok());
    release.send(())?;
    parked.await?;
    critical.await?;
    read.await?;
    backpressured.await?;
    Ok(())
}

#[tokio::test]
async fn background_aging_runs_one_step_after_32_foreground_jobs() -> TestResult {
    let directory = tempfile::tempdir()?;
    let store = SqliteSessionStore::open(directory.path().join("runtime.sqlite3"))?;
    let executed = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&executed);
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    store
        .dispatch(
            "background_aging_runs_one_step_after_32_foreground_jobs",
            move |b| {
                let mut first = true;
                b.job_hook = Some(Box::new(move |kind| {
                    if let Ok(mut log) = log.lock() {
                        log.push(kind);
                    }
                    if kind == ExecutedJob::Background && first {
                        first = false;
                        assert!(entered_tx.send(()).is_ok());
                        assert!(release_rx.recv().is_ok());
                    }
                }));
                b.wal_pending = true;
                b.vacuum_pending = true;
                Ok(())
            },
        )
        .await?;
    entered_rx.recv()?;
    let jobs: Vec<_> = (0..40)
        .map(|_| {
            store.dispatch(
                "background_aging_runs_one_step_after_32_foreground_jobs",
                |_| Ok(()),
            )
        })
        .collect();
    release_tx.send(())?;
    for job in jobs {
        job.await?;
    }
    let log = executed.lock().map_err(|_| "execution log")?;
    assert_eq!(log[0], ExecutedJob::Background);
    assert!(log[1..33].iter().all(|kind| *kind == ExecutedJob::Critical));
    assert_eq!(log[33], ExecutedJob::Background);
    assert!(
        log[34..42]
            .iter()
            .all(|kind| *kind == ExecutedJob::Critical)
    );
    Ok(())
}

fn seed() -> Result<CreateSession, Box<dyn std::error::Error>> {
    use crate::sessions::store::integrity_fixture as fixture;
    let session = fixture::id::<SessionId>(91_000)?;
    let branch = fixture::id::<plakous_agent::internal::BranchId>(91_001)?;
    let checkpoint = fixture::checkpoint(
        fixture::topology(session, branch, fixture::id(91_002)?, None, 0, None, 1)?,
        1,
        RuntimeDurability::Required,
    )?;
    Ok(CreateSession::new(
        SessionRef::new(session, branch),
        Timestamp::new(50, 0)?,
        fixture::id(91_003)?,
        NonZeroU64::new(3600).ok_or("lease ttl")?,
        fixture::bundle(&checkpoint, None)?,
    ))
}

fn next_checkpoint(
    created: &CreateReceipt,
    prior: &CheckpointObjectBundle,
    revision: u64,
) -> Result<CommitCheckpoint, Box<dyn std::error::Error>> {
    use crate::sessions::store::integrity_fixture as fixture;
    let selector = created.branch().session();
    let checkpoint = fixture::checkpoint(
        fixture::topology(
            selector.session_id(),
            selector.branch_id(),
            fixture::id(91_010 + u128::from(revision))?,
            Some(prior.checkpoint_id()),
            revision,
            None,
            created.lease().fence().get(),
        )?,
        u32::try_from(revision + 1)?,
        RuntimeDurability::Required,
    )?;
    Ok(CommitCheckpoint::new(
        created.lease().clone(),
        created.branch(),
        fixture::bundle(&checkpoint, Some(prior))?,
    ))
}

#[tokio::test]
async fn usage_snapshot_is_published_before_mutation_acknowledgment() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("runtime.sqlite3");
    let store = SqliteSessionStore::open(&path)?;
    assert_eq!(store.usage().await?.bounds()[0].used(), 0);
    store.create(seed()?).await?;
    let expected = store
        .dispatch_read(
            "usage_snapshot_is_published_before_mutation_acknowledgment",
            |b| usage(&b.connection, b.limits),
        )
        .await?;
    assert_eq!(expected.bounds()[0].used(), 1);
    assert_eq!(store.usage().await?, expected);
    drop(store);
    assert_eq!(SqliteSessionStore::open(&path)?.usage().await?, expected);
    Ok(())
}

thread_local! {
    static STATEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static READ_OBJECTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WAL_CHECKPOINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static VACUUM_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "SQLite's trace callback takes its event by value"
)]
fn count_statement(event: TraceEvent<'_>) {
    let TraceEvent::Stmt(_, sql) = event else {
        return;
    };
    STATEMENTS.with(|count| count.set(count.get() + 1));
    if sql.contains("wal_checkpoint") {
        WAL_CHECKPOINTS.with(|count| count.set(count.get() + 1));
    }
    if sql.contains("incremental_vacuum(") {
        VACUUM_STEPS.with(|count| count.set(count.get() + 1));
    }
    if sql.contains("runtime_objects") || sql.contains("WITH RECURSIVE") {
        READ_OBJECTS.with(|read| read.set(true));
    }
}

#[tokio::test]
async fn shutdown_preserves_commits_when_a_reader_pins_the_wal() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("runtime.sqlite3");
    let store = SqliteSessionStore::open(&path)?;
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    reader.execute_batch("BEGIN")?;
    let count =
        |c: &Connection| c.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0));
    assert_eq!(count(&reader)?, 0);
    store.create(seed()?).await?;
    // Resident host handoff uses the PASSIVE flush before closing the store.
    store.flush().await?;
    store
        .dispatch("trace shutdown checkpoints", |b| {
            b.connection
                .trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_statement))
                .map_err(map_sqlite)?;
            WAL_CHECKPOINTS.with(|counter| counter.set(0));
            Ok(())
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(3), store.shutdown()).await??;
    assert_eq!(
        store
            .dispatch_read("check shutdown checkpoints", |_| Ok(
                WAL_CHECKPOINTS.with(std::cell::Cell::get)
            ))
            .await?,
        2
    );
    assert_eq!(
        count(&reader)?,
        0,
        "the backup reader still sees its old cut"
    );
    drop(reader);
    drop(store);
    let reopened = SqliteSessionStore::open(&path)?;
    assert_eq!(reopened.stats().await?.sessions(), 1);
    Ok(())
}

async fn checkpoint_chain(
    store: &SqliteSessionStore,
) -> Result<(CreateReceipt, BranchHead, Vec<StoredCheckpoint>), Box<dyn std::error::Error>> {
    let request = seed()?;
    let mut prior = request.initial().clone();
    let created = store.create(request).await?;
    let mut head = created.branch();
    let mut checkpoints = vec![store.load_checkpoint(prior.checkpoint_id()).await?];
    for revision in 1..=3 {
        let next = next_checkpoint(&created, &prior, revision)?;
        prior = next.checkpoint().clone();
        head = store
            .commit(CommitCheckpoint::new(
                created.lease().clone(),
                head,
                prior.clone(),
            ))
            .await?
            .head();
        checkpoints.push(store.load_checkpoint(prior.checkpoint_id()).await?);
    }
    Ok((created, head, checkpoints))
}

#[tokio::test]
async fn validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact() -> TestResult {
    for (bypass_eviction, budget) in [
        (false, CHECKPOINT_CACHE_BYTES),
        (true, CHECKPOINT_CACHE_BYTES),
        (false, 1),
        (true, 1),
    ] {
        let directory = tempfile::tempdir()?;
        let store = SqliteSessionStore::open(directory.path().join("runtime.sqlite3"))?;
        store
            .dispatch(
                "validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact",
                move |b| {
                    b.checkpoints = CheckpointCache::new(budget);
                    Ok(())
                },
            )
            .await?;
        let (created, head, checkpoints) = checkpoint_chain(&store).await?;
        let pruned_id = checkpoints[1].reference().checkpoint_id();
        let head_id = head.checkpoint().checkpoint_id();
        let request = PruneBranch::new(created.lease().clone(), head, BTreeSet::new(), 1);
        store.load_checkpoint(pruned_id).await?;
        assert!(
            store
                .dispatch_read(
                    "validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact",
                    move |b| Ok(b.checkpoints.get(pruned_id).is_some())
                )
                .await?
        );
        if bypass_eviction {
            // Leave a stale entry deliberately: even a hit must probe authority.
            store
                .dispatch(
                    "validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact",
                    move |b| prune(b, &request),
                )
                .await?;
        } else {
            store.prune(request).await?;
            assert!(
                store
                    .dispatch_read(
                        "validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact",
                        move |b| Ok(b.checkpoints.get(head_id).is_none()
                            && b.checkpoints.get(pruned_id).is_none())
                    )
                    .await?
            );
        }
        assert_eq!(
            store.load_checkpoint(pruned_id).await.err(),
            Some(SessionStoreError::Pruned)
        );
        assert_eq!(store.load_checkpoint(head_id).await?, checkpoints[3]);
        let unknown = crate::sessions::store::integrity_fixture::id::<CheckpointId>(99_999)?;
        assert_eq!(
            store.load_checkpoint(unknown).await.err(),
            Some(SessionStoreError::NotFound)
        );
        store.release(created.lease().clone()).await?;
        let archived = store
            .archive(ArchiveSession::new(
                created.session().session_id(),
                created.session().revision(),
            ))
            .await?;
        let request = DeleteSession::new(
            archived.session().session_id(),
            archived.session().revision(),
        );
        if bypass_eviction {
            store
                .dispatch(
                    "validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact",
                    move |b| delete(b, request),
                )
                .await?;
        } else {
            store.delete(request).await?;
            assert!(
                store
                    .dispatch_read(
                        "validated_checkpoint_cache_keeps_pruned_and_deleted_lookups_exact",
                        move |b| Ok(b.checkpoints.get(head_id).is_none())
                    )
                    .await?
            );
        }
        for checkpoint in &checkpoints {
            assert_eq!(
                store
                    .load_checkpoint(checkpoint.reference().checkpoint_id())
                    .await
                    .err(),
                Some(SessionStoreError::NotFound)
            );
        }
        assert_eq!(store.usage().await?.bounds()[0].used(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn validated_checkpoint_cache_hit_still_verifies_checkpoint_row_seal() -> TestResult {
    for budget in [CHECKPOINT_CACHE_BYTES, 1] {
        let directory = tempfile::tempdir()?;
        let store = SqliteSessionStore::open(directory.path().join("runtime.sqlite3"))?;
        let created = store.create(seed()?).await?;
        store
            .dispatch(
                "validated_checkpoint_cache_hit_still_verifies_checkpoint_row_seal",
                move |b| {
                    b.checkpoints = CheckpointCache::new(budget);
                    Ok(())
                },
            )
            .await?;
        store
            .load_branch(created.branch().session(), "test")
            .await?;
        let head_id = created.branch().checkpoint().checkpoint_id();
        assert!(
            store
                .dispatch_read(
                    "validated_checkpoint_cache_hit_still_verifies_checkpoint_row_seal",
                    move |b| Ok(b.checkpoints.get(head_id).is_some())
                )
                .await?
        );
        store
            .dispatch(
                "validated_checkpoint_cache_hit_still_verifies_checkpoint_row_seal",
                |b| {
                    b.connection
                        .execute("UPDATE checkpoints SET validation_seal=zeroblob(32)", [])
                        .map_err(map_sqlite)?;
                    Ok(())
                },
            )
            .await?;
        assert_eq!(
            store
                .load_branch(created.branch().session(), "test")
                .await
                .err(),
            Some(SessionStoreError::corrupt())
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn read_lane_deadline_refuses_a_stalled_actor() -> TestResult {
    let directory = tempfile::tempdir()?;
    let store = SqliteSessionStore::open_with_clock_and_options(
        directory.path().join("runtime.sqlite3"),
        Arc::new(SystemLeaseClock::new()?),
        SqliteStoreOptions::new(MemoryStoreLimits::default(), NonZeroUsize::MIN),
    )?;
    let (parked, release) = park(&store);
    let queued = store.stats();
    let mut excess = store.stats();
    assert!(
        excess
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    tokio::time::advance(READ_QUEUE_TIMEOUT).await;
    assert_eq!(excess.await, Err(SessionStoreError::BackendBusy));
    // The timeout is proven; joining the real SQLite actor is only liveness.
    tokio::time::resume();
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(30), async {
        parked.await?;
        queued.await?;
        Ok::<(), SessionStoreError>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn a_waiting_read_observes_actor_exit_as_unavailable() -> TestResult {
    let (sender, receiver) = actor_queue(1);
    sender.send(Lane::Read, Box::new(|_| {}))?;
    let mut waiting = sender.send_read(Box::new(|_| {}));
    assert!(
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(receiver);
    assert_eq!(waiting.await, Err(SessionStoreError::BackendUnavailable));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn abandoned_read_waiters_release_all_admission_capacity() -> TestResult {
    for timed_out in [false, true] {
        let (sender, receiver) = actor_queue(1);
        sender.send(Lane::Read, Box::new(|_| {}))?;
        let mut waiting = sender.send_read(Box::new(|_| {}));
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        if timed_out {
            tokio::time::advance(READ_QUEUE_TIMEOUT).await;
            assert_eq!(waiting.await, Err(SessionStoreError::BackendBusy));
            drop(receiver.read.try_recv()?);
            sender.activity.read_space.add_permits(1);
        } else {
            // Cancel after the waiter was assigned the newly available permit,
            // but before it can publish its job.
            drop(receiver.read.try_recv()?);
            sender.activity.read_space.add_permits(1);
            drop(waiting);
        }
        assert_eq!(
            sender.activity.read_space.available_permits(),
            sender.capacity
        );
        let mut next = sender.send_read(Box::new(|_| {}));
        assert!(matches!(
            next.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ));
        drop(next);
        drop(receiver.read.try_recv()?);
        sender.activity.read_space.add_permits(1);
        assert_eq!(
            sender.activity.read_space.available_permits(),
            sender.capacity
        );
    }
    Ok(())
}

#[tokio::test]
async fn vacuum_backlog_is_scheduled_again_on_open() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("runtime.sqlite3");
    let store = SqliteSessionStore::open(&path)?;
    store
        .dispatch("vacuum_backlog_is_scheduled_again_on_open", |b| {
            b.connection
                .execute_batch(
                    "CREATE TABLE housekeeping_test(payload BLOB);
             INSERT INTO housekeeping_test VALUES(zeroblob(8388608));
             DROP TABLE housekeeping_test;",
                )
                .map_err(map_sqlite)
        })
        .await?;
    store.shutdown().await?;
    drop(store);
    let clock: Arc<dyn LeaseClock> = Arc::new(SystemLeaseClock::new()?);
    let progress = StartupProgress(Mutex::new(StartupStage::Connection));
    let mut backend = Backend::open(
        Some(&path),
        Arc::clone(&clock),
        clock.now()?.domain(),
        SqliteStoreOptions::default(),
        &progress,
    )?;
    assert!(backend.vacuum_pending && backend.wal_pending);
    let pages = u64::try_from(backend.connection.pragma_query_value(
        None,
        "freelist_count",
        |r| r.get::<_, i64>(0),
    )?)?;
    let steps = pages.div_ceil(u64::from(BACKGROUND_VACUUM_PAGES)) * 2 + 2;
    for _ in 0..steps {
        backend.background_step();
    }
    assert!(!backend.vacuum_pending && !backend.wal_pending);
    assert_eq!(
        backend
            .connection
            .pragma_query_value(None, "freelist_count", |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}
