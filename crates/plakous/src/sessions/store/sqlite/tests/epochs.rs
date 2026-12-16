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
