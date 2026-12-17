use std::error::Error;

#[cfg(unix)]
mod epochs;
use std::fs;
#[cfg(unix)]
use std::num::NonZeroU64;

fn remove_admission_revision(connection: &Connection) -> TestResult {
    let transaction = connection.unchecked_transaction()?;
    let mut statement = transaction.prepare(
        "SELECT type,name FROM sqlite_schema WHERE name GLOB 'admission_*'
         ORDER BY CASE type WHEN 'table' THEN 1 ELSE 0 END",
    )?;
    let objects = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for (kind, name) in objects {
        transaction.execute_batch(&format!("DROP {kind} {name};"))?;
    }
    transaction.commit()?;
    Ok(())
}

#[test]
fn removed_branch_transition_tags_are_unsupported() {
    for tag in [3, 4] {
        assert_eq!(
            super::decode_transition(tag).err(),
            Some(SessionStoreError::UnsupportedCodec)
        );
    }
}

#[test]
fn missing_publication_base_or_root_leaves_sqlite_state_unchanged() -> TestResult {
    use plakous_agent::internal::StoreIntegrityReason;
    for reason in [
        StoreIntegrityReason::MissingBase,
        StoreIntegrityReason::MissingRoot,
    ] {
        let (base, next) = fixture::integrity_publication_pair()?;
        let mut connection = Connection::open_in_memory()?;
        connection.execute_batch(super::SCHEMA)?;
        super::initialize_writer_epoch(&connection)?;
        {
            let transaction = connection.transaction()?;
            super::insert_candidate(
                &transaction,
                &super::candidate(&base)?,
                super::MemoryStoreLimits::default(),
                plakous_agent::internal::StoreAdmission::Ordinary,
            )?;
            transaction.commit()?;
        }
        let before = super::read_stats(&connection)?;
        let mut candidate = super::candidate(&next)?;
        if reason == StoreIntegrityReason::MissingBase {
            candidate.base = Some(candidate.reference.root());
        } else {
            candidate
                .objects
                .retain(|object| object.address() != candidate.reference.root());
        }
        {
            let transaction = connection.transaction()?;
            assert_eq!(
                super::insert_candidate(
                    &transaction,
                    &candidate,
                    super::MemoryStoreLimits::default(),
                    plakous_agent::internal::StoreAdmission::Ordinary
                )
                .err(),
                Some(SessionStoreError::Corrupt(reason)),
            );
            transaction.commit()?;
        }
        assert_eq!(super::read_stats(&connection)?, before);
        assert_eq!(
            super::checkpoint_row(&connection, base.checkpoint_id())?
                .ok_or("base checkpoint")?
                .reference,
            super::bundle_ref(&base)
        );
        assert!(super::checkpoint_row(&connection, next.checkpoint_id())?.is_none());
    }
    Ok(())
}

/// Sealed references can outlive the decoder for their old payload.
#[test]
fn historical_address_decodes_without_a_payload_decoder() -> TestResult {
    let kind = i64::from(super::kind_tag(super::RuntimeObjectKind::CheckpointRoot));
    let epoch = plakous_agent::internal::RUNTIME_FORMAT_EPOCH - 2;
    let address = super::decode_address(kind, i64::from(epoch), vec![0; 32])?;
    assert_eq!(
        super::RuntimeObject::from_store(address, Vec::new(), Vec::new())
            .map_err(super::bundle_error)
            .err(),
        Some(SessionStoreError::UnsupportedRuntimeEpoch(epoch)),
    );
    Ok(())
}

#[test]
fn admission_bootstrap_refuses_an_idle_writer_then_rebuilds_after_it_closes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    drop(SqliteSessionStore::open(&path)?);
    let incumbent = Connection::open(&path)?;
    remove_admission_revision(&incumbent)?;

    assert!(SqliteSessionStore::bootstrap_pending(&path)?);
    assert_eq!(
        SqliteSessionStore::open(&path).err(),
        Some(SessionStoreError::BootstrapRequired)
    );
    assert_eq!(
        SqliteSessionStore::bootstrap_stopped(&path, |_| {}).err(),
        Some(SessionStoreError::BootstrapBusy)
    );
    assert!(
        !path
            .with_extension("pre-admission-revision.sqlite3")
            .exists()
    );
    let scratch = dir.path().join("copy.sqlite3");
    {
        use rusqlite::backup::{Backup, StepResult};
        use std::os::unix::fs::OpenOptionsExt as _;

        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&scratch)?;
        let mut copy = Connection::open(&scratch)?;
        assert!(matches!(
            Backup::new(&incumbent, &mut copy)?.step(-1)?,
            StepResult::Done
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    SqliteSessionStore::rehearse_copied_bootstrap(&scratch, deadline)
        .map_err(|error| format!("private copy rehearsal: {error}"))?;
    let pending = SqliteSessionStore::bootstrap_pending(&scratch)
        .map_err(|error| format!("rehearsed copy inspection: {error}"))?;
    assert!(!pending);
    assert!(
        !scratch
            .with_extension("pre-admission-revision.sqlite3")
            .exists()
    );
    assert!(SqliteSessionStore::bootstrap_pending(&path)?);
    drop(incumbent);
    SqliteSessionStore::bootstrap_stopped(&path, |_| {})?;
    drop(SqliteSessionStore::open_verified(&path)?);
    assert!(!SqliteSessionStore::bootstrap_pending(&path)?);
    let backup = path.with_extension("pre-admission-revision.sqlite3");
    assert!(SqliteSessionStore::bootstrap_pending(&backup)?);
    Ok(())
}

#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use plakous_agent::internal::AcquireBranch;
use plakous_agent::internal::{
    CheckpointId, CheckpointObjectBundle, CommitCheckpoint, CreateReceipt, CreateSession,
    RuntimeCheckpoint, RuntimeDurability, SessionRef, SessionStore, SessionStoreError, Timestamp,
};
use plakous_model::{BranchId, RunId, SessionId};
use rusqlite::Connection;

#[cfg(unix)]
use plakous_agent::internal::{CommitReceipt, FeedChange, FeedPage, FeedSeq};
#[cfg(unix)]
use std::num::NonZeroUsize;

#[cfg(unix)]
use super::{CRASH_CUT_MARKER_ENV, CRASH_CUT_STAGE_ENV, CrashCut, SqliteStoreStats};
use super::{
    SqliteSessionStore, StartupProgress, StartupStage, crash_fixture as fixture, map_sqlite,
    sqlite_failure_category, wait_for_actor,
};

#[cfg(unix)]
const CRASH_DB_ENV: &str = "PLAKOUS_SQLITE_TEST_CRASH_DB";
#[cfg(unix)]
const CRASH_CHILD_TEST: &str = "sessions::store::sqlite::tests::sqlite_crash_cut_child";
#[cfg(unix)]
const CRASH_WAIT: Duration = Duration::from_secs(30);
/// Each commit cut and whether the commit is durable once it is reached.
#[cfg(unix)]
const COMMIT_CUTS: [(CrashCut, bool); 3] = [
    (CrashCut::BeforeCommit, false),
    (CrashCut::PreCommitHook, false),
    (CrashCut::PostCommitPreReply, true),
];
static NEXT_CRASH_DIRECTORY: AtomicU64 = AtomicU64::new(1);
type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct CrashDatabase {
    directory: PathBuf,
    path: PathBuf,
}

#[cfg(unix)]
pub(super) struct KillOnDrop(Option<Child>);

#[cfg(unix)]
impl KillOnDrop {
    pub(super) fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub(super) fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("live crash child")
    }

    pub(super) fn sigkill(mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = {
            let child = self.0.as_mut().expect("live crash child");
            child.kill()?;
            child.wait()
        };
        if status.is_ok() {
            let _ = self.0.take();
        }
        status
    }
}

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl CrashDatabase {
    fn new() -> TestResult<Self> {
        for _ in 0..1_024 {
            let directory = std::env::temp_dir().join(format!(
                "plakous-store-crash-{}-{}",
                std::process::id(),
                NEXT_CRASH_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&directory) {
                Ok(()) => {
                    let path = directory.join("sessions.sqlite3");
                    return Ok(Self { directory, path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique crash-test directory",
        )
        .into())
    }
}

impl Drop for CrashDatabase {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

struct CrashSeed {
    selector: SessionRef,
    checkpoint_id: CheckpointId,
    checkpoint: RuntimeCheckpoint,
    bundle: CheckpointObjectBundle,
    request: CreateSession,
}

#[cfg(unix)]
struct CrashCommit {
    request: CommitCheckpoint,
    checkpoint: RuntimeCheckpoint,
}

fn crash_seed(base: u128) -> TestResult<CrashSeed> {
    let session_id = fixture::id::<SessionId>(base)?;
    let branch_id = fixture::id::<BranchId>(base + 1)?;
    let checkpoint_id = fixture::id::<CheckpointId>(base + 2)?;
    let owner = fixture::id::<RunId>(base + 3)?;
    let selector = SessionRef::new(session_id, branch_id);
    let checkpoint = fixture::checkpoint(
        fixture::topology(session_id, branch_id, checkpoint_id, None, 0, None, 1)?,
        1,
        RuntimeDurability::Required,
    )?;
    let bundle = fixture::bundle(&checkpoint, None)?;
    let request = CreateSession::new(
        selector,
        Timestamp::new(50, 0)?,
        owner,
        NonZeroU64::new(3_600).ok_or("nonzero lease")?,
        bundle.clone(),
    );
    Ok(CrashSeed {
        selector,
        checkpoint_id,
        checkpoint,
        bundle,
        request,
    })
}

#[cfg(unix)]
fn crash_commit(
    seed: &CrashSeed,
    created: &CreateReceipt,
    checkpoint_id: CheckpointId,
) -> TestResult<CrashCommit> {
    let checkpoint = fixture::checkpoint(
        fixture::topology(
            seed.selector.session_id(),
            seed.selector.branch_id(),
            checkpoint_id,
            Some(seed.checkpoint_id),
            1,
            None,
            created.lease().fence().get(),
        )?,
        2,
        RuntimeDurability::Required,
    )?;
    let request = CommitCheckpoint::new(
        created.lease().clone(),
        created.branch(),
        fixture::bundle(&checkpoint, Some(&seed.bundle))?,
    );
    Ok(CrashCommit {
        request,
        checkpoint,
    })
}

#[cfg(unix)]
pub(super) fn wait_for_marker(child: &mut Child, marker: &Path) -> TestResult {
    let deadline = Instant::now() + CRASH_WAIT;
    loop {
        if marker.is_file() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            return Err(std::io::Error::other(format!(
                "crash child exited before its fence: {status}"
            ))
            .into());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "crash child did not reach its fence",
            )
            .into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

#[cfg(unix)]
fn assert_new_stats(
    actual: SqliteStoreStats,
    baseline: SqliteStoreStats,
    request: &CommitCheckpoint,
) {
    let added_objects = u64::try_from(request.checkpoint().supplied_objects().len())
        .expect("fixture object count fits u64");
    let added_bytes = u64::try_from(
        request
            .checkpoint()
            .supplied_objects()
            .iter()
            .map(plakous_agent::internal::RuntimeObject::retained_bytes)
            .sum::<usize>(),
    )
    .expect("fixture object bytes fit u64");
    assert_eq!(actual.sessions(), baseline.sessions());
    assert_eq!(actual.branches(), baseline.branches());
    assert_eq!(actual.checkpoints(), baseline.checkpoints() + 1);
    assert_eq!(actual.objects(), baseline.objects() + added_objects);
    assert_eq!(actual.object_bytes(), baseline.object_bytes() + added_bytes);
    assert_eq!(
        actual.semantic_mutations(),
        baseline.semantic_mutations() + 1
    );
}

/// The commit's record exists exactly when its commit does: the next
/// sequence after the genesis, an `Advanced` record naming the commit,
/// and the sequence its receipt returns.
#[cfg(unix)]
async fn assert_commit_record(
    store: &SqliteSessionStore,
    seed: &CrashSeed,
    checkpoint_id: CheckpointId,
    receipt: &CommitReceipt,
) -> TestResult {
    let session_id = seed.selector.session_id();
    assert_eq!(receipt.feed_seq(), FeedSeq::new(2));
    assert_eq!(store.feed_tail(session_id).await?.tail(), FeedSeq::new(2));
    let FeedPage::Records { records, .. } = store
        .read_feed(session_id, FeedSeq::new(1), NonZeroUsize::MIN)
        .await?
    else {
        return Err("the commit record fell behind retention".into());
    };
    assert_eq!(records.len(), 1);
    assert!(matches!(
        records[0].header().change,
        FeedChange::Advanced { checkpoint, .. } if checkpoint == checkpoint_id
    ));
    Ok(())
}

/// Reopens after a cut as exactly the old or the new commit, with the
/// creation lease still the active grant.
#[cfg(unix)]
async fn assert_old_or_new_reopen(
    database: &CrashDatabase,
    seed: &CrashSeed,
    created: &CreateReceipt,
    commit: &CrashCommit,
    checkpoint_id: CheckpointId,
    baseline: SqliteStoreStats,
) -> TestResult<bool> {
    let reopened = SqliteSessionStore::open(&database.path)?;
    let granted = created.lease();
    // The same owner and duration read the live grant back without a write.
    let active = reopened
        .acquire(AcquireBranch::new(
            seed.selector,
            granted.owner(),
            granted.lease_seconds(),
        ))
        .await?;
    assert_eq!(&active, granted);
    let head = reopened.load_branch(seed.selector, "test").await?.head();
    let committed = if head.checkpoint().checkpoint_id() == checkpoint_id {
        assert_eq!(head.revision().get(), 1);
        let recovered = reopened.recover_commit(checkpoint_id).await?;
        assert_eq!(
            reopened.commit(commit.request.clone()).await?,
            recovered.receipt()
        );
        assert_eq!(recovered.operation().lease(), commit.request.lease());
        assert_eq!(recovered.operation().expected(), commit.request.expected());
        assert_eq!(
            recovered.operation().checkpoint_commit_identity(),
            commit.checkpoint.checkpoint_commit_identity()
        );
        let loaded = reopened.load_checkpoint(checkpoint_id).await?;
        assert_eq!(loaded.reference(), recovered.receipt().checkpoint());
        assert_eq!(loaded.checkpoint().as_ref(), &commit.checkpoint);
        assert_new_stats(reopened.stats().await?, baseline, &commit.request);
        assert_commit_record(&reopened, seed, checkpoint_id, &recovered.receipt()).await?;
        true
    } else {
        assert_eq!(head, created.branch());
        assert_eq!(
            reopened.recover_commit(checkpoint_id).await,
            Err(SessionStoreError::NotFound)
        );
        assert_eq!(
            reopened.load_checkpoint(checkpoint_id).await,
            Err(SessionStoreError::NotFound)
        );
        assert_eq!(
            reopened
                .load_checkpoint(seed.checkpoint_id)
                .await?
                .checkpoint()
                .as_ref(),
            &seed.checkpoint
        );
        let before_retry = reopened.stats().await?;
        assert_eq!(before_retry, baseline);
        assert_eq!(
            reopened.feed_tail(seed.selector.session_id()).await?.tail(),
            created.feed_seq(),
            "a cut before commit leaves no record"
        );
        let receipt = reopened.commit(commit.request.clone()).await?;
        assert_eq!(reopened.commit(commit.request.clone()).await?, receipt);
        let recovered = reopened.recover_commit(checkpoint_id).await?;
        assert_eq!(
            recovered.operation().checkpoint_commit_identity(),
            commit.checkpoint.checkpoint_commit_identity()
        );
        assert_eq!(recovered.receipt(), receipt);
        assert_eq!(
            reopened.load_branch(seed.selector, "test").await?.head(),
            receipt.head()
        );
        let loaded = reopened.load_checkpoint(checkpoint_id).await?;
        assert_eq!(loaded.checkpoint().as_ref(), &commit.checkpoint);
        assert_new_stats(reopened.stats().await?, before_retry, &commit.request);
        assert_commit_record(&reopened, seed, checkpoint_id, &receipt).await?;
        false
    };
    Ok(committed)
}

#[test]
fn actor_readiness_timeout_keeps_its_stage_after_late_completion() {
    let (_sender, receiver) = mpsc::sync_channel(1);
    let progress = StartupProgress(Mutex::new(StartupStage::Schema));
    let failure =
        wait_for_actor(&receiver, Duration::ZERO, &progress).expect_err("readiness expires");
    progress.set(StartupStage::Ready);
    assert_eq!(failure.stage, StartupStage::Schema);
    assert_eq!(failure.category, "readiness_timeout");
    assert_eq!(failure.report(), SessionStoreError::BackendUnavailable);
}

#[test]
fn sqlite_full_and_busy_keep_distinct_safe_diagnostics() {
    assert_eq!(
        super::map_io(std::io::Error::from_raw_os_error(
            rustix::io::Errno::NOSPC.raw_os_error()
        )),
        SessionStoreError::StorageFull
    );
    let connection = Connection::open_in_memory().expect("memory SQLite");
    connection
        .execute_batch("CREATE TABLE full_test(value BLOB);")
        .expect("table");
    let pages: i64 = connection
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .expect("pages");
    connection
        .pragma_update(None, "max_page_count", pages)
        .expect("fixed page budget");
    let error = connection
        .execute("INSERT INTO full_test VALUES(zeroblob(1048576))", [])
        .expect_err("the physical page budget is full");
    assert_eq!(map_sqlite(error), SessionStoreError::StorageFull);
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM full_test", [], |row| row
                .get::<_, i64>(0))
            .expect("count"),
        0
    );
    for (code, category, expected) in [
        (
            rusqlite::ffi::SQLITE_FULL,
            "disk_full",
            SessionStoreError::StorageFull,
        ),
        (
            rusqlite::ffi::SQLITE_BUSY,
            "database_busy",
            SessionStoreError::BackendBusy,
        ),
    ] {
        let sqlite = rusqlite::ffi::Error::new(code);
        assert_eq!(sqlite_failure_category(sqlite.code), category);
        let error = rusqlite::Error::SqliteFailure(
            sqlite,
            Some("private database path and SQL".to_owned()),
        );
        assert_eq!(map_sqlite(error), expected);
    }
}

#[test]
fn startup_timeout_detaches_wedged_actor_without_hanging() {
    let (_ready_sender, ready_receiver) = mpsc::sync_channel::<Result<(), SessionStoreError>>(1);
    let (job_sender, _job_receiver) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let worker_finished = Arc::new(AtomicBool::new(false));
    let worker_finished_flag = Arc::clone(&worker_finished);
    let worker = std::thread::spawn(move || {
        // Simulate a wedged SQLite startup call that ignores channel closure.
        let _ = release_rx.recv();
        worker_finished_flag.store(true, Ordering::SeqCst);
    });

    let progress = StartupProgress(Mutex::new(StartupStage::Connection));
    let started = Instant::now();
    let result = super::open::wait_for_actor_or_join_with_grace(
        ready_receiver,
        job_sender,
        worker,
        Duration::from_millis(15),
        Duration::from_millis(40),
        &progress,
    );
    let elapsed = started.elapsed();

    assert_eq!(
        result.map(|_| ()),
        Err(SessionStoreError::BackendUnavailable)
    );
    assert!(
        !worker_finished.load(Ordering::SeqCst),
        "waiter must return even while the wedged worker is still blocked"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "startup timeout hung for {elapsed:?}"
    );

    // Unblock the synthetic worker so the test process exits cleanly.
    let _ = release_tx.send(());
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_crash_cut_child() {
    let Some(path) = std::env::var_os(CRASH_DB_ENV).map(PathBuf::from) else {
        return;
    };
    let seed = crash_seed(50_000).expect("seed");
    let checkpoint_id = fixture::id::<CheckpointId>(50_010).expect("checkpoint id");
    let store = SqliteSessionStore::open(path).expect("open child store");
    let created = store
        .recover_create(seed.request.clone())
        .await
        .expect("recover create");
    let commit = crash_commit(&seed, &created, checkpoint_id).expect("commit request");
    let result = store.commit(commit.request).await;
    panic!("configured crash cut did not stop the child: {result:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn sigkill_commit_cuts_reopen_as_exact_old_or_new_authority() -> TestResult {
    use std::os::unix::process::ExitStatusExt as _;

    for (stage, committed) in COMMIT_CUTS {
        let database = CrashDatabase::new()?;
        let seed = crash_seed(50_000)?;
        let checkpoint_id = fixture::id::<CheckpointId>(50_010)?;
        let store = SqliteSessionStore::open(&database.path)?;
        let created = store.create(seed.request.clone()).await?;
        let commit = crash_commit(&seed, &created, checkpoint_id)?;
        let baseline = store.stats().await?;
        drop(store);

        let marker = database.directory.join(format!("{}.reached", stage.name()));
        let child = Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(CRASH_CHILD_TEST)
            .arg("--nocapture")
            .env(CRASH_DB_ENV, &database.path)
            .env(CRASH_CUT_STAGE_ENV, stage.name())
            .env(CRASH_CUT_MARKER_ENV, &marker)
            .env("RUST_TEST_THREADS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut child = KillOnDrop::new(child);
        wait_for_marker(child.child(), &marker)?;
        let status = child.sigkill()?;
        assert_eq!(status.signal(), Some(9));

        assert_eq!(
            assert_old_or_new_reopen(&database, &seed, &created, &commit, checkpoint_id, baseline)
                .await?,
            committed
        );
    }
    Ok(())
}

#[cfg(not(unix))]
#[test]
fn sigkill_commit_cuts_reopen_as_exact_old_or_new_authority() -> TestResult {
    eprintln!("skipped: Child::kill has SIGKILL semantics only on Unix");
    Ok(())
}
