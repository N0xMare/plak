use super::{
    AcquireBranch, BranchLease, CheckpointId, Command, CommitCheckpoint, Connection, FeedPage,
    FeedSeq, KillOnDrop, NonZeroU64, NonZeroUsize, Path, PathBuf, RunId, RuntimeCheckpoint,
    SessionRef, SessionStore, SessionStoreError, SqliteSessionStore, Stdio, TestResult, fixture,
    fs, wait_for_marker,
};
use plakous_agent::internal::{
    LoadedBranch, RUNTIME_FORMAT_EPOCH, RuntimeCanonicalState, RuntimeCheckpointCodec,
    RuntimeManifest, RuntimeTopology,
};
use plakous_model::{Digest, DigestDomain};
use std::os::unix::{fs::PermissionsExt as _, process::ExitStatusExt as _};

const LEGACY: &[u8] =
    include_bytes!("../../../../../tests/store/fixtures/epoch-39/runtime.sqlite3");
const CRASH_TEST: &str = "sessions::store::sqlite::tests::epochs::epoch_crash_worker";
#[test]
fn constrained_epoch_39_store_requires_offline_migration() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runtime.sqlite3");
    fs::write(&path, LEGACY)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    assert_eq!(
        SqliteSessionStore::bootstrap_pending(&path),
        Err(SessionStoreError::UnsupportedRuntimeEpoch(39))
    );
    assert_eq!(fs::read(&path)?, LEGACY);
    Ok(())
}

async fn seed(directory: &Path) -> TestResult<PathBuf> {
    let path = directory.join("runtime.sqlite3");
    let store = SqliteSessionStore::open(&path)?;
    let created = store.create(super::crash_seed(85_000)?.request).await?;
    store.release(created.lease().clone()).await?;
    store.shutdown().await?;
    Ok(path)
}

fn selector() -> TestResult<SessionRef> {
    Ok(SessionRef::new(fixture::id(85_000)?, fixture::id(85_001)?))
}

fn feed(path: &Path) -> TestResult<FeedPage> {
    Ok(SqliteSessionStore::inspect_feed(
        path,
        selector()?.session_id(),
        FeedSeq::ZERO,
        NonZeroUsize::new(32).ok_or("page bound")?,
    )?)
}

async fn lease(store: &SqliteSessionStore) -> TestResult<BranchLease> {
    Ok(store
        .acquire(AcquireBranch::new(
            selector()?,
            fixture::id::<RunId>(86_000)?,
            NonZeroU64::new(600).ok_or("lease bound")?,
        ))
        .await?)
}

fn successor(
    prior: &LoadedBranch,
    topology: RuntimeTopology,
    canonical: RuntimeCanonicalState,
) -> TestResult<RuntimeCheckpoint> {
    let source = prior.checkpoint().checkpoint().manifest();
    Ok(RuntimeCheckpoint::new(RuntimeManifest::new(
        source.provenance().clone(),
        topology,
        source.lifecycle().clone(),
        source.harness_plan_component().clone(),
        source.provider_configuration().clone(),
        canonical,
        source.binding().clone(),
        source.tools().clone(),
        source.ledger().clone(),
        None,
        source.interpreter_observation().cloned(),
        source.jobs().clone(),
        source.named_state().clone(),
        source.durability(),
    )?)?)
}

fn advancing_checkpoint_id() -> TestResult<CheckpointId> {
    fixture::id(86_001)
}

fn commit_request(old: &LoadedBranch, lease: BranchLease) -> TestResult<CommitCheckpoint> {
    commit_to(old, lease, advancing_checkpoint_id()?)
}

fn commit_to(
    old: &LoadedBranch,
    lease: BranchLease,
    checkpoint_id: CheckpointId,
) -> TestResult<CommitCheckpoint> {
    let before = old.checkpoint().checkpoint().manifest();
    let mut topology = before.topology();
    topology.parent_checkpoint_id = Some(topology.checkpoint_id);
    topology.checkpoint_id = checkpoint_id;
    topology.branch_revision += 1;
    topology.lease_fence = lease.fence().get();
    topology.commit_identity = Digest::sha256(
        DigestDomain::ProviderOperation,
        1,
        &[b"epoch fixture commit"],
    )?;
    let checkpoint = successor(old, topology, before.canonical().clone())?;
    let bundle = RuntimeCheckpointCodec::advance(&checkpoint, old.checkpoint().bundle())?;
    assert_eq!(bundle.base_root(), Some(old.head().checkpoint().root()));
    Ok(CommitCheckpoint::new(lease, old.head(), bundle))
}

#[tokio::test]
async fn epoch_crash_worker() -> TestResult {
    let Some(path) = std::env::var_os(super::CRASH_DB_ENV).map(PathBuf::from) else {
        return Ok(());
    };

    let cut = std::env::var(super::CRASH_CUT_STAGE_ENV)?;
    let marker = std::env::var_os(super::CRASH_CUT_MARKER_ENV).ok_or("marker")?;
    SqliteSessionStore::bootstrap_stopped(&path, |point| {
        if point == cut {
            fs::write(&marker, point).expect("mark bootstrap cut");
            loop {
                std::thread::park();
            }
        }
    })?;
    Err("configured crash cut did not stop the child".into())
}

fn kill_at(path: &Path, cut: &str) -> TestResult {
    let marker = path.with_extension("cut");
    let child = Command::new(std::env::current_exe()?)
        .args(["--exact", CRASH_TEST, "--nocapture"])
        .env(super::CRASH_DB_ENV, path)
        .env(super::CRASH_CUT_STAGE_ENV, cut)
        .env(super::CRASH_CUT_MARKER_ENV, &marker)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut child = KillOnDrop::new(child);
    wait_for_marker(child.child(), &marker)?;
    assert_eq!(child.sigkill()?.signal(), Some(9));
    fs::remove_file(marker)?;
    Ok(())
}

#[tokio::test]
async fn sigkill_additive_admission_revision_preserves_the_current_store() -> TestResult {
    for cut in ["before-commit", "after-commit"] {
        let directory = tempfile::tempdir()?;
        let path = seed(directory.path()).await?;
        let store = SqliteSessionStore::open(&path)?;
        let initial_lease = lease(&store).await?;
        let prior = store.load_branch(selector()?, "reopen").await?;
        let committed = store
            .commit(commit_request(&prior, initial_lease.clone())?)
            .await?;
        store.release(initial_lease).await?;
        store.shutdown().await?;
        drop(store);
        super::remove_admission_revision(&Connection::open(&path)?)?;
        let before = feed(&path)?;
        assert_eq!(
            SqliteSessionStore::open(&path).err(),
            Some(SessionStoreError::BootstrapRequired)
        );
        assert_eq!(
            SqliteSessionStore::audit(&path),
            Err(SessionStoreError::BootstrapRequired)
        );
        kill_at(&path, cut)?;
        assert_eq!(
            SqliteSessionStore::bootstrap_pending(&path)?,
            cut == "before-commit"
        );
        let backup = path.with_extension("pre-admission-revision.sqlite3");
        assert!(SqliteSessionStore::bootstrap_pending(&backup)?);
        assert_eq!(feed(&backup)?, before);
        let backup_bytes = fs::read(&backup)?;
        let retry_backup = path.with_extension("pre-admission-revision-1.sqlite3");
        let old_retry = if cut == "before-commit" {
            kill_at(&path, cut)?;
            let bytes = fs::read(&retry_backup)?;
            Connection::open(&path)?.execute(
                "UPDATE store_meta SET semantic_mutations=semantic_mutations+1",
                [],
            )?;
            Some(bytes)
        } else {
            None
        };
        SqliteSessionStore::bootstrap_stopped(&path, |_| {})?;
        assert_eq!(fs::read(&backup)?, backup_bytes);
        assert!(
            !path
                .with_extension("pre-admission-revision-2.sqlite3")
                .exists()
        );
        if let Some(old_retry) = old_retry {
            assert_ne!(fs::read(&retry_backup)?, old_retry);
            assert_eq!(feed(&retry_backup)?, before);
        } else {
            assert!(!retry_backup.exists());
        }
        SqliteSessionStore::audit(&path)?;
        let store = SqliteSessionStore::open(&path)?;
        assert_eq!(
            store
                .recover_commit(advancing_checkpoint_id()?)
                .await?
                .receipt(),
            committed
        );
        let lease = lease(&store).await?;
        let next = store.load_branch(selector()?, "reopen").await?;
        store
            .commit(commit_to(&next, lease, fixture::id(86_002)?)?)
            .await?;
        store.shutdown().await?;
        drop(store);
        let post_revision = feed(&path)?;
        assert_ne!(post_revision, before);
        super::remove_admission_revision(&Connection::open(&path)?)?;
        assert!(SqliteSessionStore::bootstrap_pending(&path)?);
        assert_eq!(feed(&path)?, post_revision);
    }
    Ok(())
}

#[tokio::test]
async fn unreadable_neutral_store_refuses_twice_without_publishing_copies() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = seed(directory.path()).await?;
    super::remove_admission_revision(&Connection::open(&path)?)?;
    let future = RUNTIME_FORMAT_EPOCH + 1;
    Connection::open(&path)?.execute(
        "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(20,?1,zeroblob(32),0)",
        [future],
    )?;
    for _ in 0..2 {
        assert_eq!(
            SqliteSessionStore::bootstrap_stopped(&path, |_| panic!(
                "invalid store reached commit"
            )),
            Err(SessionStoreError::UnsupportedRuntimeEpoch(future))
        );
        assert!(SqliteSessionStore::bootstrap_pending(&path)?);
        for entry in fs::read_dir(directory.path())? {
            let name = entry?.file_name();
            assert!(!name.to_string_lossy().contains("pre-admission-revision"));
            assert!(!name.to_string_lossy().starts_with(".runtime-bootstrap-"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn indexed_admission_refuses_future_and_fractional_object_codecs() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = seed(directory.path()).await?;
    let connection = Connection::open(&path)?;
    let future = RUNTIME_FORMAT_EPOCH + 1;
    for (codec, expected) in [
        (
            rusqlite::types::Value::Integer(i64::from(future)),
            SessionStoreError::UnsupportedRuntimeEpoch(future),
        ),
        (
            rusqlite::types::Value::Real(f64::from(RUNTIME_FORMAT_EPOCH) + 0.5),
            SessionStoreError::corrupt(),
        ),
    ] {
        connection.execute(
            "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(20,?1,zeroblob(32),0)",
            [codec],
        )?;
        connection.execute("UPDATE store_meta SET objects=objects+1", [])?;
        assert_eq!(SqliteSessionStore::open(&path).err(), Some(expected));
        connection.execute(
            "DELETE FROM runtime_objects WHERE id=last_insert_rowid()",
            [],
        )?;
        connection.execute("UPDATE store_meta SET objects=objects-1", [])?;
    }
    SqliteSessionStore::audit(path)?;
    Ok(())
}

#[tokio::test]
async fn bounded_admission_refuses_feed_framing_and_count_drift() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = seed(directory.path()).await?;
    let connection = Connection::open(&path)?;
    let original: Vec<u8> =
        connection.query_row("SELECT record FROM session_feed LIMIT 1", [], |row| {
            row.get(0)
        })?;
    for (bytes, refusal) in [
        (
            b"{\"version\":2,\"record\":null}".as_slice(),
            SessionStoreError::UnsupportedFeedVersion(2),
        ),
        (b"not an envelope".as_slice(), SessionStoreError::corrupt()),
    ] {
        connection.execute("UPDATE session_feed SET record=?1", [bytes])?;
        assert_eq!(SqliteSessionStore::open(&path).err(), Some(refusal));
    }
    connection.execute("UPDATE session_feed SET record=?1", [original])?;
    let object: i64 =
        connection.query_row("SELECT id FROM runtime_objects LIMIT 1", [], |row| {
            row.get(0)
        })?;
    connection.execute(
        "UPDATE runtime_objects SET byte_len=byte_len || 'x' WHERE id=?1",
        [object],
    )?;
    assert_eq!(
        SqliteSessionStore::open(&path).err(),
        Some(SessionStoreError::corrupt())
    );
    connection.execute(
        "UPDATE runtime_objects SET byte_len=CAST(byte_len AS INTEGER) WHERE id=?1",
        [object],
    )?;
    connection.execute("UPDATE store_meta SET object_bytes=object_bytes+1", [])?;
    assert_eq!(
        SqliteSessionStore::open(&path).err(),
        Some(SessionStoreError::corrupt())
    );
    connection.execute(
        "UPDATE admission_counts SET object_bytes=object_bytes+1",
        [],
    )?;
    assert_eq!(
        SqliteSessionStore::audit(&path),
        Err(SessionStoreError::corrupt())
    );
    Ok(())
}

#[tokio::test]
async fn unsupported_retained_payload_refuses_from_a_read_only_wal_snapshot() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = seed(directory.path()).await?;
    drop(SqliteSessionStore::open(&path)?);
    let incumbent = Connection::open(&path)?;
    incumbent.execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA foreign_keys=ON")?;
    let epoch = RUNTIME_FORMAT_EPOCH - 1;
    let body = b"null";
    let digest = Digest::sha256(
        DigestDomain::Blob,
        epoch,
        &[
            b"plakous-agent/runtime-object-v3",
            &[20],
            &epoch.to_be_bytes(),
            body,
        ],
    )?;
    let tx = incumbent.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO runtime_objects(kind,codec,digest,byte_len) VALUES(20,?1,?2,4)",
        rusqlite::params![epoch, digest.bytes().as_slice()],
    )?;
    tx.execute(
        "INSERT INTO runtime_object_bytes VALUES(last_insert_rowid(),?1)",
        [body.as_slice()],
    )?;
    tx.execute(
        "INSERT INTO gc_candidates VALUES(20,?1,?2)",
        rusqlite::params![epoch, digest.bytes().as_slice()],
    )?;
    tx.execute(
        "UPDATE store_meta SET objects=objects+1,object_bytes=object_bytes+4",
        [],
    )?;
    tx.commit()?;
    let wal = path.with_file_name("runtime.sqlite3-wal");
    let database_before = fs::read(&path)?;
    let wal_before = fs::read(&wal)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
    assert_eq!(
        SqliteSessionStore::open(&path).err(),
        Some(SessionStoreError::UnsupportedRuntimeEpoch(epoch)),
    );
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::read(path)?, database_before);
    assert_eq!(fs::read(wal)?, wal_before);
    Ok(())
}

#[tokio::test]
async fn a_stale_writer_cannot_mutate_after_epoch_activation() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = seed(directory.path()).await?;
    let store = SqliteSessionStore::open(&path)?;
    let retained = store.load_branch(selector()?, "reopen").await?;
    let next = RUNTIME_FORMAT_EPOCH + 1;
    Connection::open(&path)?.execute("UPDATE runtime_writer SET epoch=?1", [next])?;
    assert!(matches!(
        store.acquire(AcquireBranch::new(selector()?, fixture::id(86_000)?, NonZeroU64::MIN)).await,
        Err(SessionStoreError::UnsupportedRuntimeEpoch(epoch)) if epoch == next
    ));
    assert_eq!(store.load_branch(selector()?, "reopen").await?, retained);
    Ok(())
}
