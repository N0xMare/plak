use super::{
    AcquireBranch, Connection, NonZeroU64, Path, PathBuf, SessionRef, SessionStore,
    SessionStoreError, SqliteSessionStore, TestResult, fixture, fs,
};
use plakous_agent::internal::RUNTIME_FORMAT_EPOCH;
use std::os::unix::fs::PermissionsExt as _;

const LEGACY: &[u8] =
    include_bytes!("../../../../../tests/store/fixtures/epoch-39/runtime.sqlite3");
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
