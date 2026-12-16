//! The change feed over `SQLite`: the shared conformance law, bounded trim,
//! reopen, read-only inspection, and full-verification refusals.

use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use plakous::sessions::test_support::{
    MemoryFeedLimits, MemoryStoreLimits, SqliteFeedUsage, SqliteSessionStore, SqliteStoreOptions,
};
use plakous_agent::internal::{
    FeedPage, FeedRecord, FeedSeq, LeaseClock, LeaseDomain, LeaseInstant, RuntimeDurability,
    SessionStore, SessionStoreError,
};
use plakous_model::SessionId;
use rusqlite::Connection;

use crate::conformance::{PruneChain, TestResult, extend_chain, id, prune_chain};
use crate::feed::run_feed_conformance;

const DURABILITY: RuntimeDurability = RuntimeDurability::Required;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Database {
    directory: PathBuf,
    path: PathBuf,
}

impl Database {
    fn new() -> TestResult<Self> {
        let directory = std::env::temp_dir().join(format!(
            "plakous-store-feed-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory)?;
        let path = directory.join("runtime.sqlite3");
        Ok(Self { directory, path })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// A lease clock that never advances, so no fixture lease expires.
struct FixedClock;

impl LeaseClock for FixedClock {
    fn now(&self) -> Result<LeaseInstant, SessionStoreError> {
        LeaseInstant::new(LeaseDomain::new([7; 16], [9; 32]), 100, 0)
    }
}

fn open_with_feed_limits(
    db: &Database,
    feed: MemoryFeedLimits,
) -> Result<SqliteSessionStore, Box<dyn Error>> {
    Ok(SqliteSessionStore::open_with_clock_and_options(
        &db.path,
        Arc::new(FixedClock),
        SqliteStoreOptions::new(
            MemoryStoreLimits::default().with_feed_limits(feed),
            NonZeroUsize::new(8).ok_or("nonzero queue")?,
        ),
    )?)
}

fn page(limit: usize) -> TestResult<NonZeroUsize> {
    Ok(NonZeroUsize::new(limit).ok_or("nonzero page")?)
}

async fn all_records(
    store: &dyn SessionStore,
    session_id: SessionId,
    after: u64,
) -> TestResult<Vec<FeedRecord>> {
    match store
        .read_feed(session_id, FeedSeq::new(after), page(256)?)
        .await?
    {
        FeedPage::Records { records, .. } => Ok(records),
        FeedPage::BehindRetention { .. } => Err("cursor fell behind retention".into()),
    }
}

fn encoded_bytes(records: &[FeedRecord]) -> TestResult<u64> {
    let mut total = 0_u64;
    for record in records {
        total += u64::try_from(record.encode()?.len())?;
    }
    Ok(total)
}

/// A session with a genesis and three commits, its store shut down.
async fn seeded(db: &Database, base: u128) -> TestResult<(PruneChain, Vec<FeedRecord>)> {
    let store = SqliteSessionStore::open(&db.path)?;
    let chain = prune_chain(&store, DURABILITY, base, 3, 64).await?;
    let session_id = chain.created.branch().session().session_id();
    let records = all_records(&store, session_id, 0).await?;
    store.shutdown().await?;
    drop(store);
    Ok((chain, records))
}

#[tokio::test]
async fn sqlite_feed_conformance() -> TestResult {
    let db = Database::new()?;
    let store = SqliteSessionStore::open(&db.path)?;
    run_feed_conformance(&store, DURABILITY).await?;
    store.shutdown().await?;
    drop(store);
    SqliteSessionStore::open_verified(&db.path)?;
    Ok(())
}

/// Records, their sequences and the receipts naming them survive reopen and
/// full verification, and the read-only inspection reads the same page.
#[tokio::test]
async fn sqlite_feed_survives_reopen_and_reads_read_only() -> TestResult {
    let db = Database::new()?;
    let (chain, records) = seeded(&db, 1_000).await?;
    let session_id = chain.created.branch().session().session_id();
    assert_eq!(
        records
            .iter()
            .map(|record| record.header().seq.get())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );

    let inspected =
        SqliteSessionStore::inspect_feed(&db.path, session_id, FeedSeq::ZERO, page(256)?)?;
    let FeedPage::Records {
        records: read,
        window,
    } = inspected
    else {
        return Err("inspection fell behind retention".into());
    };
    assert_eq!(read, records);
    assert_eq!((window.retained_from().get(), window.tail().get()), (1, 4));
    assert_eq!(
        SqliteSessionStore::inspect_feed(&db.path, id(1_999)?, FeedSeq::ZERO, page(1)?),
        Err(SessionStoreError::NotFound)
    );
    assert_eq!(
        SqliteSessionStore::inspect_feed_usage(&db.path)?,
        Some(SqliteFeedUsage {
            records: 4,
            bytes: encoded_bytes(&records)?,
        })
    );

    let reopened = SqliteSessionStore::open_verified(&db.path)?;
    assert_eq!(all_records(&reopened, session_id, 0).await?, records);
    assert_eq!(
        reopened
            .recover_commit(chain.ids[2])
            .await?
            .receipt()
            .feed_seq(),
        FeedSeq::new(3)
    );
    assert_eq!(
        reopened.commit(chain.commits[0].clone()).await?.feed_seq(),
        FeedSeq::new(2),
        "an exact retry returns the recorded sequence"
    );
    assert_eq!(
        reopened.feed_tail(session_id).await?.tail(),
        FeedSeq::new(4)
    );
    Ok(())
}

/// Retention trims a prefix in bounded batches after the publishing commit;
/// a trimmed store reopens under full verification.
#[tokio::test]
async fn sqlite_feed_trims_the_oldest_records_in_batches() -> TestResult {
    let db = Database::new()?;
    let store = open_with_feed_limits(&db, MemoryFeedLimits::new(16, u64::MAX, page(2)?))?;
    let mut chain = prune_chain(&store, DURABILITY, 800, 15, 8).await?;
    let session_id = chain.created.branch().session().session_id();
    let window = store.feed_tail(session_id).await?;
    assert_eq!((window.retained_from().get(), window.tail().get()), (1, 16));

    chain.ids.push(id(800 + 100 + 16)?);
    let chain = extend_chain(&store, DURABILITY, chain, 16, 8).await?;
    let window = store.feed_tail(session_id).await?;
    assert_eq!((window.retained_from().get(), window.tail().get()), (4, 17));
    match store
        .read_feed(session_id, FeedSeq::new(2), page(8)?)
        .await?
    {
        FeedPage::BehindRetention { window, heads } => {
            assert_eq!(window.retained_from(), FeedSeq::new(4));
            assert_eq!(heads, [chain.head]);
        }
        FeedPage::Records { .. } => return Err("a trimmed cursor read records".into()),
    }
    let retained = all_records(&store, session_id, 3).await?;
    assert_eq!(
        retained
            .iter()
            .map(|record| record.header().seq.get())
            .collect::<Vec<_>>(),
        (4..=17).collect::<Vec<_>>()
    );
    store.shutdown().await?;
    drop(store);

    let reopened = SqliteSessionStore::open_verified(&db.path)?;
    assert_eq!(all_records(&reopened, session_id, 3).await?, retained);
    assert_eq!(
        SqliteSessionStore::inspect_feed_usage(&db.path)?,
        Some(SqliteFeedUsage {
            records: 14,
            bytes: encoded_bytes(&retained)?,
        })
    );
    Ok(())
}

/// Full verification refuses a gap, a sequence above `feed_tail`, a row that
/// disagrees with its seal or header, wrong byte counters, and a commit
/// receipt whose record is missing at or above `feed_retained_from`.
#[tokio::test]
async fn sqlite_feed_corruption_fails_full_verification() -> TestResult {
    for corruption in [
        "DELETE FROM session_feed WHERE seq=2",
        "UPDATE sessions SET feed_tail=feed_tail+1",
        "UPDATE session_feed SET change=5,checkpoint_id=NULL WHERE seq=3",
        "UPDATE session_feed SET integrity=zeroblob(32) WHERE seq=1",
        "UPDATE sessions SET feed_bytes=feed_bytes+1",
        "UPDATE commit_receipts SET feed_seq=1 WHERE feed_seq=2",
        "UPDATE sessions SET feed_bytes=feed_bytes-(SELECT length(record) FROM session_feed
             WHERE seq=(SELECT max(seq) FROM session_feed)),feed_tail=feed_tail-1;
         DELETE FROM session_feed WHERE seq=(SELECT max(seq) FROM session_feed);",
    ] {
        let db = Database::new()?;
        seeded(&db, 1_100).await?;
        let connection = Connection::open(&db.path)?;
        connection.execute_batch(corruption)?;
        drop(connection);
        assert!(
            matches!(
                SqliteSessionStore::open_verified(&db.path),
                Err(SessionStoreError::Corrupt(_))
            ),
            "full verification admitted feed corruption: {corruption}"
        );
    }
    Ok(())
}
