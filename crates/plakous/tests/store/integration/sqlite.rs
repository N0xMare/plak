//! Focused fresh-schema and actor lifecycle tests.

#![allow(clippy::expect_used, reason = "test fixtures fail at exact lines")]

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use plakous::sessions::test_support::{
    BUNDLED_SQLITE_REQUIRED_COMPILE_OPTIONS, BUNDLED_SQLITE_SOURCE_ID, BUNDLED_SQLITE_VERSION,
    MemoryStoreLimits, SqliteSessionStore, SqliteStoreOptions,
};
use plakous_agent::internal::{
    CheckpointId, CheckpointObjectBundle, CommitCheckpoint, CreateSession, DeleteSession,
    LeaseClock, LeaseDomain, LeaseInstant, PruneBranch, RuntimeDurability, SessionRef,
    SessionRevision, SessionStore, SessionStoreError, StoreAdmission, Timestamp,
};
use plakous_model::{BranchId, RunId, SessionId};
use rusqlite::Connection;

use super::conformance;

static NEXT: AtomicU64 = AtomicU64::new(1);

struct SecondsLeaseClock {
    seconds: AtomicU64,
}

impl SecondsLeaseClock {
    fn new(seconds: u64) -> Self {
        Self {
            seconds: AtomicU64::new(seconds),
        }
    }

    fn set(&self, seconds: u64) {
        self.seconds.store(seconds, Ordering::SeqCst);
    }
}

impl LeaseClock for SecondsLeaseClock {
    fn now(&self) -> Result<LeaseInstant, SessionStoreError> {
        LeaseInstant::new(
            LeaseDomain::new([1; 16], [2; 32]),
            self.seconds.load(Ordering::SeqCst),
            0,
        )
    }
}

pub(super) struct Database {
    directory: PathBuf,
    pub(super) path: PathBuf,
}
impl Database {
    pub(super) fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "plakous-store-v13-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).expect("directory");
        let path = directory.join("sessions.sqlite3");
        Self { directory, path }
    }
}
impl Drop for Database {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

pub(super) struct Seed {
    pub(super) selector: SessionRef,
    pub(super) checkpoint_id: CheckpointId,
    pub(super) bundle: CheckpointObjectBundle,
    pub(super) request: CreateSession,
}

pub(super) fn seed(
    base: u128,
    durability: RuntimeDurability,
    history_len: u32,
) -> conformance::TestResult<Seed> {
    let session_id = conformance::id::<SessionId>(base)?;
    let branch_id = conformance::id::<BranchId>(base + 1)?;
    let checkpoint_id = conformance::id::<CheckpointId>(base + 2)?;
    let owner = conformance::id::<RunId>(base + 3)?;
    let selector = SessionRef::new(session_id, branch_id);
    let checkpoint = conformance::checkpoint(
        conformance::topology(session_id, branch_id, checkpoint_id, None, 0, None, 1)?,
        history_len,
        durability,
    )?;
    let bundle = conformance::bundle(&checkpoint, None)?;
    let request = CreateSession::new(
        selector,
        Timestamp::new(50, 0)?,
        owner,
        NonZeroU64::new(3_600).ok_or("nonzero lease")?,
        bundle.clone(),
    );
    Ok(Seed {
        selector,
        checkpoint_id,
        bundle,
        request,
    })
}

pub(super) fn successor(
    seed: &Seed,
    checkpoint_id: CheckpointId,
    parent: CheckpointId,
    revision: u64,
    prior: &CheckpointObjectBundle,
) -> conformance::TestResult<CheckpointObjectBundle> {
    let checkpoint = conformance::checkpoint(
        conformance::topology(
            seed.selector.session_id(),
            seed.selector.branch_id(),
            checkpoint_id,
            Some(parent),
            revision,
            None,
            1,
        )?,
        u32::try_from(revision + 1)?,
        RuntimeDurability::Required,
    )?;
    conformance::bundle(&checkpoint, Some(prior))
}

async fn seed_shared_corpus(
    db: &Database,
    durability: RuntimeDurability,
) -> Result<(), Box<dyn Error>> {
    conformance::run_semantic_conformance(durability, RuntimeDurability::Required, |clock| {
        Ok(
            Arc::new(SqliteSessionStore::open_with_clock(&db.path, clock)?)
                as Arc<dyn SessionStore>,
        )
    })
    .await
}

#[tokio::test]
async fn sqlite_backend_satisfies_shared_semantic_conformance_and_reopens()
-> Result<(), Box<dyn Error>> {
    let db = Database::new();
    seed_shared_corpus(&db, RuntimeDurability::Required).await?;
    let reopened = SqliteSessionStore::open(&db.path)?;
    let stats = reopened.stats().await?;
    assert_eq!(stats.sessions(), 1);
    assert_eq!(stats.branches(), 3);
    assert_eq!(stats.checkpoints(), 5);
    assert!(stats.objects() >= stats.checkpoints());
    assert!(stats.object_bytes() > 0);
    assert_eq!(stats.semantic_mutations(), 15);
    let committed = "00000000-0000-0000-0000-00000000000b".parse::<CheckpointId>()?;
    assert_eq!(
        reopened.load_checkpoint(committed).await?.reference(),
        reopened
            .recover_commit(committed)
            .await?
            .receipt()
            .checkpoint()
    );
    drop(reopened);
    let connection = Connection::open(&db.path)?;
    connection.execute(
        "UPDATE commit_receipts SET owner=?1 WHERE checkpoint_id=?2",
        (
            "00000000-0000-0000-0000-0000000000ff",
            committed.to_string(),
        ),
    )?;
    drop(connection);
    assert_eq!(
        SqliteSessionStore::open_verified(&db.path).expect_err("receipt corruption"),
        SessionStoreError::corrupt()
    );
    Ok(())
}

#[test]
fn unsupported_runtime_schemas_refuse_without_changing_files() -> Result<(), Box<dyn Error>> {
    for version in [
        13_i64, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 29, 100,
    ] {
        let db = Database::new();
        drop(SqliteSessionStore::open(&db.path)?);
        let connection = Connection::open(&db.path)?;
        connection.pragma_update(None, "user_version", version)?;
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")?;
        drop(connection);
        let before = fs::read(&db.path)?;
        assert_eq!(
            SqliteSessionStore::classify_persistence(&db.path),
            Err(SessionStoreError::UnsupportedSchema),
            "schema {version}"
        );
        assert_eq!(
            SqliteSessionStore::open(&db.path).expect_err("unsupported open"),
            SessionStoreError::UnsupportedSchema,
            "schema {version}"
        );
        assert_eq!(
            SqliteSessionStore::open_verified(&db.path).expect_err("unsupported verified open"),
            SessionStoreError::UnsupportedSchema,
            "schema {version}"
        );
        assert_eq!(fs::read(&db.path)?, before, "schema {version} was modified");
        assert!(!db.path.with_extension("sqlite3-wal").exists());
        assert!(!db.path.with_extension("sqlite3-shm").exists());
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_child_retirement_probe_conformance() -> Result<(), Box<dyn Error>> {
    let db = Database::new();
    let store = SqliteSessionStore::open(&db.path)?;
    conformance::run_child_retirement_conformance(&store, RuntimeDurability::Required).await
}

#[tokio::test]
async fn sqlite_semantic_deletion_reopens_and_recovers() -> Result<(), Box<dyn Error>> {
    let db = Database::new();
    let store = SqliteSessionStore::open(&db.path)?;
    conformance::run_delete_conformance(&store, RuntimeDurability::Required, 20_000).await?;
    drop(store);
    let reopened = SqliteSessionStore::open(&db.path)?;
    let session_id = conformance::id::<SessionId>(20_000)?;
    let request = DeleteSession::new(session_id, SessionRevision::from_store(1));
    let receipt = reopened.recover_delete(request).await?;
    assert_eq!(receipt.request(), request);
    let stats = reopened.stats().await?;
    assert_eq!(stats.sessions(), 0);
    assert_eq!(stats.branches(), 0);
    assert_eq!(stats.checkpoints(), 0);
    assert_eq!(stats.objects(), 0);
    assert_eq!(stats.object_bytes(), 0);
    assert_eq!(stats.tombstones(), 2);
    drop(reopened);
    let connection = Connection::open(&db.path)?;
    connection.execute(
        "UPDATE delete_tombstones SET reclaimed_checkpoints=reclaimed_checkpoints+1 WHERE session_id=?1",
        [session_id.to_string()],
    )?;
    drop(connection);
    assert_eq!(
        SqliteSessionStore::open_verified(&db.path).expect_err("tampered deletion receipt"),
        SessionStoreError::corrupt()
    );
    Ok(())
}

#[tokio::test]
async fn content_addressed_object_corruption_fails_closed_on_reopen() -> Result<(), Box<dyn Error>>
{
    let db = Database::new();
    seed_shared_corpus(&db, RuntimeDurability::Required).await?;
    let connection = Connection::open(&db.path)?;
    connection.execute(
        "UPDATE runtime_object_bytes SET bytes=zeroblob(length(bytes))
         WHERE id=(SELECT id FROM runtime_objects ORDER BY kind,codec,digest LIMIT 1)",
        [],
    )?;
    drop(connection);
    assert_eq!(
        SqliteSessionStore::open_verified(&db.path).expect_err("object corruption"),
        SessionStoreError::corrupt()
    );
    SqliteSessionStore::open(&db.path)
        .expect("ordinary attach admits shape without object rebuild");
    Ok(())
}

#[tokio::test]
async fn deleting_any_immutable_receipt_fails_closed_on_reopen() -> Result<(), Box<dyn Error>> {
    for deletion in [
        "DELETE FROM create_receipts",
        "DELETE FROM commit_receipts WHERE checkpoint_id=(SELECT checkpoint_id FROM commit_receipts LIMIT 1)",
        "DELETE FROM fork_receipts WHERE workflow_id=(SELECT workflow_id FROM fork_receipts LIMIT 1)",
        "DELETE FROM archive_receipts",
    ] {
        let db = Database::new();
        seed_shared_corpus(&db, RuntimeDurability::Required).await?;
        let connection = Connection::open(&db.path)?;
        connection.execute(deletion, [])?;
        drop(connection);
        assert_eq!(
            SqliteSessionStore::open_verified(&db.path).expect_err("missing receipt"),
            SessionStoreError::corrupt()
        );
    }
    Ok(())
}

#[tokio::test]
async fn fresh_schema_has_required_integrity_pragmas_and_reopens() {
    let db = Database::new();
    let store = SqliteSessionStore::open(&db.path).expect("open");
    assert!(store.flush().await.expect("flush").is_complete());
    drop(store);
    let connection = Connection::open(&db.path).expect("inspect");
    assert_eq!(
        connection
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .expect("version"),
        28
    );
    assert_eq!(
        connection
            .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
            .expect("auto_vacuum"),
        2,
        "new stores return pruned pages incrementally"
    );
    assert_eq!(
        connection
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .expect("wal"),
        "wal"
    );
    connection
        .execute(
            "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(1,7,zeroblob(32),1)",
            [],
        )
        .expect("codec admission is independent of the object-table constraint");
    connection
        .execute(
            "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(19,39,zeroblob(32),1)",
            [],
        )
        .expect("provider-configuration object must satisfy the current schema constraint");
    connection
        .execute(
            "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(20,39,zeroblob(32),1)",
            [],
        )
        .expect("named-state object must satisfy the current schema constraint");
    connection
        .execute(
            "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(21,39,zeroblob(32),1)",
            [],
        )
        .expect_err("unknown object kind must violate the current schema constraint");
    connection
        .execute("DELETE FROM runtime_objects WHERE digest=zeroblob(32)", [])
        .expect("remove schema probe");
    drop(connection);
    SqliteSessionStore::open(&db.path).expect("reopen");
}

#[test]
fn runtime_is_the_reviewed_fixed_bundled_sqlite() {
    let connection = Connection::open_in_memory().expect("embedded SQLite");
    let (version, source_id): (String, String) = connection
        .query_row("SELECT sqlite_version(), sqlite_source_id()", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("runtime identity");
    assert_eq!(version, BUNDLED_SQLITE_VERSION);
    assert_eq!(source_id, BUNDLED_SQLITE_SOURCE_ID);
    for option in BUNDLED_SQLITE_REQUIRED_COMPILE_OPTIONS {
        assert_eq!(
            connection
                .query_row("SELECT sqlite_compileoption_used(?1)", [option], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("compile option"),
            1,
            "missing reviewed bundled compile option {option}"
        );
    }
}

#[tokio::test]
async fn shutdown_is_stable_and_flush_closes() {
    let db = Database::new();
    let store = SqliteSessionStore::open(&db.path).expect("open");
    let report = store.shutdown().await.expect("shutdown");
    assert_eq!(store.shutdown().await, Ok(report));
    assert_eq!(store.flush().await, Err(SessionStoreError::Shutdown));
    let missing = "00000000-0000-0000-0000-000000000001"
        .parse::<CheckpointId>()
        .expect("checkpoint id");
    assert_eq!(
        store.recover_commit(missing).await,
        Err(SessionStoreError::NotFound)
    );
    assert_eq!(
        store.load_checkpoint(missing).await,
        Err(SessionStoreError::NotFound)
    );
}

fn checkpoint_options(checkpoints: usize) -> Result<SqliteStoreOptions, Box<dyn Error>> {
    let defaults = MemoryStoreLimits::default();
    Ok(SqliteStoreOptions::new(
        MemoryStoreLimits::new(
            defaults.max_sessions(),
            defaults.max_branches_per_session(),
            NonZeroUsize::new(checkpoints).ok_or("nonzero checkpoints")?,
            defaults.max_objects(),
            defaults.max_object_bytes(),
            defaults.max_page_size(),
        ),
        NonZeroUsize::new(8).ok_or("nonzero queue")?,
    ))
}

#[tokio::test]
async fn sqlite_admission_classes_stop_at_their_thresholds() -> Result<(), Box<dyn Error>> {
    let db = Database::new();
    let store = SqliteSessionStore::open_with_clock_and_options(
        &db.path,
        Arc::new(SecondsLeaseClock::new(100)),
        checkpoint_options(conformance::ADMISSION_CHECKPOINTS)?,
    )?;
    conformance::run_admission_conformance(&store, RuntimeDurability::Required, 70_000).await?;
    drop(store);
    SqliteSessionStore::open_verified(&db.path)?;
    Ok(())
}

#[tokio::test]
async fn an_over_limit_store_opens_refuses_ordinary_writes_and_deletes()
-> Result<(), Box<dyn Error>> {
    let db = Database::new();
    let store =
        SqliteSessionStore::open_with_clock(&db.path, Arc::new(SecondsLeaseClock::new(100)))?;
    let mut kept = conformance::AdmissionChain::create(
        &store,
        RuntimeDurability::Required,
        9_000,
        StoreAdmission::Ordinary,
    )
    .await??;
    let removed = conformance::AdmissionChain::create(
        &store,
        RuntimeDurability::Required,
        9_100,
        StoreAdmission::Ordinary,
    )
    .await??;
    for _ in 0..2 {
        kept.commit(&store, StoreAdmission::Ordinary).await??;
    }
    drop(store);

    // Four retained checkpoints against a bound of two: past every class.
    let reopened = SqliteSessionStore::open_with_clock_and_options(
        &db.path,
        Arc::new(SecondsLeaseClock::new(100)),
        checkpoint_options(2)?,
    )?;
    let usage = reopened.usage().await?.bounds()[0];
    assert_eq!((usage.used(), usage.limit()), (4, 2));
    assert!(usage.ordinary_exhausted());
    for admission in [
        StoreAdmission::Ordinary,
        StoreAdmission::Settlement,
        StoreAdmission::Recovery,
    ] {
        assert!(matches!(
            kept.commit(&reopened, admission).await?,
            Err(SessionStoreError::Capacity(_))
        ));
    }
    removed.delete(&reopened).await?;
    assert_eq!(reopened.usage().await?.bounds()[0].used(), 3);
    drop(reopened);
    assert_eq!(
        SqliteSessionStore::inspect_usage(&db.path)?
            .ok_or("current store")?
            .bounds()[0]
            .used(),
        3
    );
    Ok(())
}

/// A holder that outlived its lease without being replaced — a laptop asleep,
/// a stopped process — gets it back under the same fence. The moment anybody
/// else acquires, or this store no longer holds the host lock it took, the
/// same request is refused, so a revival can never overlap another owner.
#[tokio::test]
async fn an_expired_lease_revives_under_its_fence_only_when_nobody_took_it()
-> Result<(), Box<dyn Error>> {
    let db = Database::new();
    let clock = Arc::new(SecondsLeaseClock::new(100));
    let initial = seed(15_700, RuntimeDurability::Required, 1)?;
    let store = SqliteSessionStore::open_with_clock(&db.path, clock.clone())?;
    let created = store.create(initial.request.clone()).await?;
    store.release(created.lease().clone()).await?;
    let acquire = |owner: u128| -> Result<_, Box<dyn Error>> {
        Ok(plakous_agent::internal::AcquireBranch::new(
            initial.selector,
            conformance::id::<RunId>(owner)?,
            NonZeroU64::new(30).ok_or("duration")?,
        ))
    };
    let held = store.acquire(acquire(15_710)?).await?;

    // Not yet expired: revival is an ordinary renewal.
    clock.set(110);
    let renewed = store.revive(held.clone()).await?;
    assert_eq!(renewed.fence(), held.fence());

    // Expired and untouched: the same fence, a fresh interval.
    clock.set(renewed.expires_at().seconds() + 600);
    assert_eq!(
        store.renew(renewed.clone()).await,
        Err(SessionStoreError::LeaseExpired)
    );
    let revived = store.revive(renewed.clone()).await?;
    assert_eq!(revived.fence(), held.fence());
    assert_eq!(revived.owner(), held.owner());
    assert!(revived.expires_at().seconds() > store.lease_now()?.seconds());
    assert_eq!(store.renew(revived.clone()).await?, revived);

    // Expired again, but another owner acquired first: refused for good.
    clock.set(revived.expires_at().seconds() + 600);
    let other = SqliteSessionStore::open_with_clock(&db.path, clock.clone())?;
    let taken = other.acquire(acquire(15_720)?).await?;
    assert!(taken.fence() > revived.fence());
    assert_eq!(
        store.revive(revived.clone()).await,
        Err(SessionStoreError::FenceSuperseded)
    );
    other.release(taken).await?;
    drop(other);

    // A store that no longer holds the host lock it took with the lease cannot
    // prove it was only suspended.
    let lease = store.acquire(acquire(15_730)?).await?;
    clock.set(lease.expires_at().seconds() + 600);
    drop(store);
    let reopened = SqliteSessionStore::open_with_clock(&db.path, clock.clone())?;
    assert_eq!(
        reopened.revive(lease).await,
        Err(SessionStoreError::FenceSuperseded)
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_releases_expired_grants_without_releasing_replaced_grants()
-> Result<(), Box<dyn Error>> {
    let database = Database::new();
    let clock = Arc::new(conformance::DomainLeaseClock::new(
        LeaseDomain::new([1; 16], [2; 32]),
        100,
    )?);
    let store = SqliteSessionStore::open_with_clock(&database.path, clock.clone())?;
    conformance::run_expired_release_conformance(&store, RuntimeDurability::Required, &clock).await
}

#[test]
fn counter_corruption_and_unknown_tables_fail_closed_on_reopen() {
    let db = Database::new();
    drop(SqliteSessionStore::open(&db.path).expect("open"));
    let connection = Connection::open(&db.path).expect("corrupt fixture");
    connection
        .execute("UPDATE store_meta SET sessions=1 WHERE id=1", [])
        .expect("corrupt counter");
    drop(connection);
    assert_eq!(
        SqliteSessionStore::open(&db.path).expect_err("counter mismatch"),
        SessionStoreError::corrupt()
    );

    let db = Database::new();
    drop(SqliteSessionStore::open(&db.path).expect("open"));
    let connection = Connection::open(&db.path).expect("schema fixture");
    connection
        .execute("CREATE TABLE unexpected(value INTEGER)", [])
        .expect("extra table");
    drop(connection);
    assert_eq!(
        SqliteSessionStore::open(&db.path).expect_err("unknown table"),
        SessionStoreError::corrupt()
    );
}

/// A branch whose holder died is reclaimed at once; a live one still waits.
///
/// A lease exists to stop two live processes sharing a branch. When the holder
/// is gone the clock protects nothing, and making the next process wait it out
/// is what made a crashed session read as broken for half a minute. Proof is
/// the kernel releasing the holder's lock, which a recycled process identifier
/// cannot confuse. Anything short of proof keeps the clock exactly as it was.
#[tokio::test]
async fn a_dead_holder_releases_its_branch_at_once_and_a_live_one_does_not()
-> Result<(), Box<dyn Error>> {
    const CHILD_PATH: &str = "PLAK_STORE_DEAD_HOLDER_PATH";
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let store = SqliteSessionStore::open(path)?;
        let initial = seed(46_000, RuntimeDurability::Required, 1)?;
        let _lease = store
            .acquire(plakous_agent::internal::AcquireBranch::new(
                initial.selector,
                conformance::id::<RunId>(46_010)?,
                // Long enough that nothing here can pass by expiry.
                NonZeroU64::new(3_600).ok_or("duration")?,
            ))
            .await?;
        println!("held");
        std::thread::sleep(Duration::from_secs(600));
        return Ok(());
    }

    let db = Database::new();
    let store = SqliteSessionStore::open(&db.path)?;
    let initial = seed(46_000, RuntimeDurability::Required, 1)?;
    let created = store.create(initial.request).await?;
    store.release(created.lease().clone()).await?;
    let request = plakous_agent::internal::AcquireBranch::new(
        initial.selector,
        conformance::id::<RunId>(46_020)?,
        NonZeroU64::new(3_600).ok_or("duration")?,
    );

    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "sqlite::a_dead_holder_releases_its_branch_at_once_and_a_live_one_does_not",
            "--nocapture",
        ])
        .env(CHILD_PATH, &db.path)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut held = String::new();
    {
        use std::io::Read as _;
        let mut out = child.stdout.take().ok_or("child stdout")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut byte = [0_u8; 1];
        while !held.contains("held") {
            if std::time::Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Err("holder subprocess never took the branch".into());
            }
            if out.read(&mut byte)? == 0 {
                break;
            }
            held.push(char::from(byte[0]));
        }
    }
    assert!(held.contains("held"), "holder subprocess did not report");

    // The branch's record names the holder process, and that process holds
    // its lock.
    let holders = db.directory.join("sessions.sqlite3-holders");
    let recorded = fs::read_to_string(holders.join(format!(
        "{}.{}.holder",
        initial.selector.session_id(),
        initial.selector.branch_id()
    )))?;
    let identity = recorded
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("plak-holder-v3 "))
        .and_then(|line| line.rsplit_once(' '))
        .map(|(_host, identity)| identity.to_owned())
        .ok_or("holder record")?;
    assert!(
        identity.starts_with(&format!("{}-", child.id())),
        "the record names the holder process: {recorded:?}"
    );
    assert!(
        recorded.ends_with(&format!(
            "\nfence {}\nowner {}\n",
            created.lease().fence().get() + 1,
            conformance::id::<RunId>(46_010)?
        )),
        "the record names the holder's grant: {recorded:?}"
    );
    let probe = || -> Result<bool, Box<dyn Error>> {
        let lock = fs::File::open(holders.join(format!("{identity}.lock")))?;
        Ok(rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockShared).is_ok())
    };
    assert!(!probe()?, "a live holder holds its process lock");

    // A live holder is refused, exactly as before.
    assert_eq!(
        store.acquire(request).await,
        Err(SessionStoreError::LeaseHeld),
        "a live holder still owns its branch"
    );

    // A dead one is not, and the wait is none: the lease still has an hour on
    // its clock, so anything but proof of death would refuse here.
    child.kill()?;
    child.wait()?;
    assert!(probe()?, "a killed holder holds no lock");
    let reclaimed = store.acquire(request).await?;
    assert_eq!(reclaimed.owner(), conformance::id::<RunId>(46_020)?);
    assert!(reclaimed.fence().get() > created.lease().fence().get());
    store.release(reclaimed).await?;
    store.shutdown().await?;
    Ok(())
}

/// A holder's own children must not keep its branch after it dies.
///
/// A `flock` belongs to the open file description, not the process, so any
/// descriptor that outlives the holder keeps the lock. A holder spawns children
/// — process sessions, sidecars, shells — and if one of them inherited the lock
/// descriptor it would hold the branch until it exited, which under load is
/// long after the holder is gone. That is the difference between a session that
/// reopens at once and one that appears stuck.
#[tokio::test]
async fn a_holders_surviving_child_does_not_keep_its_branch() -> Result<(), Box<dyn Error>> {
    const CHILD_PATH: &str = "PLAK_STORE_HOLDER_CHILD_PATH";
    const GRANDCHILD: &str = "PLAK_STORE_HOLDER_GRANDCHILD";
    if std::env::var_os(GRANDCHILD).is_some() {
        // Outlives the holder, holding whatever it inherited. Bounded, because
        // an orphan that outlives the run would linger on the gate machine.
        std::thread::sleep(Duration::from_secs(30));
        return Ok(());
    }
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let store = SqliteSessionStore::open(path)?;
        let initial = seed(47_000, RuntimeDurability::Required, 1)?;
        let _lease = store
            .acquire(plakous_agent::internal::AcquireBranch::new(
                initial.selector,
                conformance::id::<RunId>(47_010)?,
                NonZeroU64::new(3_600).ok_or("duration")?,
            ))
            .await?;
        // Spawned while the branch is held, exactly as a session spawns a
        // process tool or a sidecar.
        std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "sqlite::a_holders_surviving_child_does_not_keep_its_branch",
                "--nocapture",
            ])
            .env(GRANDCHILD, "1")
            .env_remove(CHILD_PATH)
            // Its own stdio: an orphan holding the harness's pipes is what
            // makes a test runner see a broken pipe while listing.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        println!("held");
        std::thread::sleep(Duration::from_secs(600));
        return Ok(());
    }

    let db = Database::new();
    let store = SqliteSessionStore::open(&db.path)?;
    let initial = seed(47_000, RuntimeDurability::Required, 1)?;
    let created = store.create(initial.request).await?;
    store.release(created.lease().clone()).await?;
    let request = plakous_agent::internal::AcquireBranch::new(
        initial.selector,
        conformance::id::<RunId>(47_020)?,
        NonZeroU64::new(3_600).ok_or("duration")?,
    );

    let mut holder = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "sqlite::a_holders_surviving_child_does_not_keep_its_branch",
            "--nocapture",
        ])
        .env(CHILD_PATH, &db.path)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    {
        use std::io::Read as _;
        let mut out = holder.stdout.take().ok_or("holder stdout")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut seen = String::new();
        let mut byte = [0_u8; 1];
        while !seen.contains("held") {
            if std::time::Instant::now() >= deadline {
                holder.kill()?;
                holder.wait()?;
                return Err("holder never took the branch".into());
            }
            if out.read(&mut byte)? == 0 {
                break;
            }
            seen.push(char::from(byte[0]));
        }
        assert!(seen.contains("held"), "holder did not report");
    }

    // The holder dies; its child does not. The branch is the holder's, so it
    // goes with the holder.
    holder.kill()?;
    holder.wait()?;
    let reclaimed = store.acquire(request).await?;
    assert_eq!(reclaimed.owner(), conformance::id::<RunId>(47_020)?);
    store.release(reclaimed).await?;
    store.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_prune_conformance_reopens_exact_and_verified() -> Result<(), Box<dyn Error>> {
    let db = Database::new();
    let store =
        SqliteSessionStore::open_with_clock(&db.path, Arc::new(SecondsLeaseClock::new(100)))?;
    conformance::run_prune_conformance(&store, RuntimeDurability::Required, 40_000).await?;
    conformance::run_working_prune_conformance(&store, RuntimeDurability::Required, 42_000).await?;
    let stats = store.stats().await?;
    let usage = store.usage().await?;
    store.shutdown().await?;
    drop(store);

    SqliteSessionStore::open_verified(&db.path)?;
    let reopened =
        SqliteSessionStore::open_with_clock(&db.path, Arc::new(SecondsLeaseClock::new(100)))?;
    assert_eq!(reopened.stats().await?, stats);
    assert_eq!(reopened.usage().await?, usage);
    let pruned = conformance::id::<CheckpointId>(40_100 + 3)?;
    assert_eq!(
        reopened.load_checkpoint(pruned).await.map(|_| ()),
        Err(SessionStoreError::Pruned)
    );
    assert_eq!(
        reopened.recover_commit(pruned).await.map(|_| ()),
        Err(SessionStoreError::Pruned)
    );
    reopened
        .load_checkpoint(conformance::id::<CheckpointId>(40_100 + 13)?)
        .await?;
    reopened.shutdown().await?;
    drop(reopened);

    // A surviving checkpoint's parent that is neither present nor a recorded
    // pruned id is dangling: full verification refuses it.
    let connection = Connection::open(&db.path)?;
    let orphaned = connection.execute(
        "DELETE FROM pruned_checkpoints WHERE checkpoint_id IN
         (SELECT parent_id FROM checkpoints)",
        [],
    )?;
    assert!(orphaned > 0);
    drop(connection);
    assert_eq!(
        SqliteSessionStore::open_verified(&db.path).map(|_| ()),
        Err(SessionStoreError::corrupt())
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_prune_over_the_absolute_limit_frees_ordinary_headroom() -> Result<(), Box<dyn Error>>
{
    const COMMITS: u64 = 20;
    let db = Database::new();
    let store =
        SqliteSessionStore::open_with_clock(&db.path, Arc::new(SecondsLeaseClock::new(100)))?;
    let mut chain =
        conformance::prune_chain(&store, RuntimeDurability::Required, 41_000, COMMITS, 64).await?;
    store.shutdown().await?;
    drop(store);

    let store = SqliteSessionStore::open_with_clock_and_options(
        &db.path,
        Arc::new(SecondsLeaseClock::new(100)),
        checkpoint_options(8)?,
    )?;
    let usage = store.usage().await?.bounds()[0];
    assert_eq!((usage.used(), usage.limit()), (COMMITS + 1, 8));
    let receipt = store
        .prune(PruneBranch::new(
            chain.created.lease().clone(),
            chain.head,
            BTreeSet::new(),
            1,
        ))
        .await?;
    assert_eq!(receipt.pruned_checkpoints(), COMMITS - 2);
    let usage = store.usage().await?.bounds()[0];
    assert_eq!(usage.used(), 3);
    assert!(usage.used() < StoreAdmission::Ordinary.threshold(8));
    chain.ids.push(conformance::id::<CheckpointId>(
        41_100 + u128::from(COMMITS + 1),
    )?);
    conformance::extend_chain(&store, RuntimeDurability::Required, chain, COMMITS + 1, 64).await?;
    store.shutdown().await?;
    drop(store);
    SqliteSessionStore::open_verified(&db.path)?;
    Ok(())
}

#[tokio::test]
async fn sqlite_prune_returns_freed_pages_to_the_file_system() -> Result<(), Box<dyn Error>> {
    const COMMITS: u64 = 24;
    let db = Database::new();
    let store =
        SqliteSessionStore::open_with_clock(&db.path, Arc::new(SecondsLeaseClock::new(100)))?;
    let chain = conformance::prune_chain(
        &store,
        RuntimeDurability::Required,
        42_000,
        COMMITS,
        96 * 1024,
    )
    .await?;
    store.shutdown().await?;
    drop(store);
    let grown = fs::metadata(&db.path)?.len();
    let before = SqliteSessionStore::inspect_file_usage(&db.path)?.ok_or("current store")?;
    assert_eq!(before.file_bytes, grown);

    let inspection = Connection::open(&db.path)?;
    let page_size: u64 =
        u64::try_from(
            inspection.pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))?,
        )?;
    drop(inspection);

    let store =
        SqliteSessionStore::open_with_clock(&db.path, Arc::new(SecondsLeaseClock::new(100)))?;
    let objects = store.stats().await?.objects();
    let receipt = store
        .prune(PruneBranch::new(
            chain.created.lease().clone(),
            chain.head,
            BTreeSet::new(),
            1,
        ))
        .await?;
    assert_eq!(receipt.pruned_checkpoints(), COMMITS - 2);
    // The bound comes from the store before the prune: a free list read now
    // may precede the collection that turns pruned objects into free pages.
    // Every collection step but the last reclaims an object, and each vacuum
    // batch costs at most two steps; every 32 foreground jobs guarantees a
    // step even if the actor never becomes idle.
    let background_steps = objects + 1 + grown.div_ceil(page_size * 1024) * 2;
    for _ in 0..background_steps {
        for _ in 0..32 {
            store.stats().await?;
        }
        if SqliteSessionStore::inspect_file_usage(&db.path)?
            .ok_or("current store")?
            .free_bytes
            == 0
        {
            break;
        }
    }
    assert_eq!(
        SqliteSessionStore::inspect_file_usage(&db.path)?
            .ok_or("current store")?
            .free_bytes,
        0
    );
    store.shutdown().await?;
    drop(store);
    let shrunk = fs::metadata(&db.path)?.len();
    assert!(
        shrunk.saturating_mul(2) < grown,
        "file went from {grown} to {shrunk} bytes"
    );
    let after = SqliteSessionStore::inspect_file_usage(&db.path)?.ok_or("current store")?;
    assert_eq!(after.file_bytes, shrunk);
    SqliteSessionStore::open_verified(&db.path)?;
    Ok(())
}

#[tokio::test]
async fn batched_exit_release_fences_late_actor_commits() -> Result<(), Box<dyn Error>> {
    let database = Database::new();
    let store = SqliteSessionStore::open(&database.path)?;
    let first = seed(90_001, RuntimeDurability::Required, 1)?;
    let second = seed(90_101, RuntimeDurability::Required, 1)?;
    let a = store.create(first.request.clone()).await?;
    let b = store.create(second.request.clone()).await?;
    let later = successor(
        &first,
        conformance::id(90_010)?,
        first.checkpoint_id,
        1,
        &first.bundle,
    )?;
    let old_commit = CommitCheckpoint::new(a.lease().clone(), a.branch(), later);
    let connection = Connection::open(&database.path)?;
    let before: i64 =
        connection.query_row("SELECT semantic_mutations FROM store_meta", [], |row| {
            row.get(0)
        })?;
    store
        .release_many(vec![a.lease().clone(), b.lease().clone()])
        .await?;
    let after: i64 =
        connection.query_row("SELECT semantic_mutations FROM store_meta", [], |row| {
            row.get(0)
        })?;
    assert_eq!(
        after,
        before + 1,
        "all leases release in one store mutation"
    );
    assert!(matches!(
        store.commit(old_commit.clone()).await,
        Err(SessionStoreError::FenceSuperseded)
    ));
    let next = SqliteSessionStore::open(&database.path)?;
    let lease = next
        .acquire(plakous_agent::internal::AcquireBranch::new(
            first.selector,
            conformance::id(90_999)?,
            NonZeroU64::new(3600).ok_or("lease duration")?,
        ))
        .await?;
    assert!(lease.fence() > a.lease().fence());
    assert!(matches!(
        store.commit(old_commit).await,
        Err(SessionStoreError::FenceSuperseded)
    ));
    next.release(lease).await?;
    Ok(())
}
