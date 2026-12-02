use std::num::NonZeroU64;
use std::path::Path;

use plakous_agent::internal::{CreateSession, RuntimeDurability, SessionStore, Timestamp};
use plakous_model::{BranchId, RunId, SessionId};
use rusqlite::params;

use super::*;
use crate::sessions::store::integrity_fixture as fixture;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const OPERATION: &str = "fixture-spawn";

async fn create_released(
    store: &SqliteSessionStore,
    base: u128,
    history_len: u32,
) -> TestResult<(SessionRef, CheckpointId)> {
    let session = fixture::id::<SessionId>(base)?;
    let branch = fixture::id::<BranchId>(base + 1)?;
    let genesis = fixture::id::<CheckpointId>(base + 2)?;
    let selector = SessionRef::new(session, branch);
    let checkpoint = fixture::checkpoint(
        fixture::topology(session, branch, genesis, None, 0, None, 1)?,
        history_len,
        RuntimeDurability::Required,
    )?;
    let request = CreateSession::new(
        selector,
        Timestamp::new(50, 0)?,
        fixture::id::<RunId>(base + 3)?,
        NonZeroU64::new(3_600).ok_or("nonzero lease")?,
        fixture::bundle(&checkpoint, None)?,
    )
    .with_feed_facts(vec![FeedFact::SessionCreated {
        operation_id: OPERATION.to_owned(),
        // Keep the feed otherwise admissible; the manifest must independently
        // rule out a canonical history that the create fact does not describe.
        seeded: false,
    }]);
    let receipt = store.create(request).await?;
    store.release(receipt.lease().clone()).await?;
    Ok((selector, genesis))
}

async fn check_both(
    store: &SqliteSessionStore,
    path: &Path,
    selector: SessionRef,
    genesis: CheckpointId,
    expected: SpawnGenesis,
) -> TestResult {
    assert_eq!(
        store
            .inspect_spawn_genesis(selector, genesis, OPERATION.to_owned())
            .await?,
        expected,
        "store actor"
    );
    assert_eq!(
        SqliteSessionStore::inspect_spawn_genesis(path, selector, genesis, OPERATION)?,
        expected,
        "offline inspector"
    );
    Ok(())
}

#[tokio::test]
async fn spawn_genesis_refuses_integrity_checked_non_genesis_feed_shapes() -> TestResult {
    for anomaly in ["lease facts", "line job terminals", "out-of-order fence"] {
        let root = tempfile::tempdir()?;
        let path = root.path().join("runtime.sqlite3");
        let store = SqliteSessionStore::open(&path)?;
        let (selector, genesis) = create_released(&store, 28_100, 0).await?;
        check_both(
            &store,
            &path,
            selector,
            genesis,
            SpawnGenesis::Unstarted(SessionRevision::INITIAL),
        )
        .await?;
        let line = fixture::id(28_101)?;
        let fact = FeedFact::LineJobTerminalRecorded {
            line,
            generation: 1,
            job: 1,
        };
        let (change, facts) = match anomaly {
            "lease facts" => (
                FeedChange::LeaseReleased {
                    head: genesis,
                    fence: 1,
                },
                vec![fact],
            ),
            "line job terminals" => (FeedChange::LineJobTerminals { head: genesis }, vec![fact]),
            _ => (
                FeedChange::LeaseReleased {
                    head: genesis,
                    fence: 2,
                },
                Vec::new(),
            ),
        };
        store
            .dispatch("replace_release_fixture", move |backend| {
                let tx = backend.connection.transaction().map_err(map_sqlite)?;
                let session = id(selector.session_id());
                tx.execute(
                    "DELETE FROM session_feed WHERE session_id=?1 AND seq=2",
                    [&session],
                )
                .map_err(map_sqlite)?;
                tx.execute(
                    "UPDATE sessions SET feed_tail=1,
                 feed_bytes=(SELECT length(record) FROM session_feed WHERE session_id=?1 AND seq=1)
                 WHERE session_id=?1",
                    [&session],
                )
                .map_err(map_sqlite)?;
                feed::append(&tx, selector, change, &facts)?;
                let FeedPage::Records { records, .. } = feed::read(
                    &tx,
                    selector.session_id(),
                    FeedSeq::new(0),
                    NonZeroUsize::MIN.saturating_add(1),
                )?
                else {
                    return Err(SessionStoreError::Conflict);
                };
                assert_eq!(records.len(), 2, "{anomaly}");
                assert_eq!(records[1].header().change, change, "{anomaly}");
                assert_eq!(records[1].facts(), facts, "{anomaly}");
                tx.commit().map_err(map_sqlite)
            })
            .await?;
        check_both(&store, &path, selector, genesis, SpawnGenesis::Other).await?;
    }
    Ok(())
}

#[tokio::test]
async fn spawn_genesis_refuses_each_other_retained_authority() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("runtime.sqlite3");
    let store = SqliteSessionStore::open(&path)?;
    let (selector, genesis) = create_released(&store, 28_200, 0).await?;
    let (history_selector, history_genesis) = create_released(&store, 28_300, 1).await?;
    check_both(
        &store,
        &path,
        history_selector,
        history_genesis,
        SpawnGenesis::Other,
    )
    .await?;

    let clean = SpawnGenesis::Unstarted(SessionRevision::INITIAL);
    check_both(&store, &path, selector, genesis, clean).await?;
    let db = Connection::open(&path)?;
    db.execute(
        "INSERT INTO commit_receipts
         SELECT checkpoint_id,session_id,branch_id,owner,fence,expires_time,expires_ns,
                duration,zeroblob(8),checkpoint_id,zeroblob(8),zeroblob(32),feed_seq
         FROM create_receipts WHERE session_id=?1",
        [id(selector.session_id())],
    )?;
    check_both(&store, &path, selector, genesis, SpawnGenesis::Other).await?;
    db.execute(
        "DELETE FROM commit_receipts WHERE session_id=?1",
        [id(selector.session_id())],
    )?;
    check_both(&store, &path, selector, genesis, clean).await?;

    // Retain an extra checkpoint under the target session without changing
    // its selected branch, receipt, or feed.
    db.execute(
        "UPDATE checkpoints SET session_id=?1 WHERE checkpoint_id=?2",
        params![id(selector.session_id()), id(history_genesis)],
    )?;
    check_both(&store, &path, selector, genesis, SpawnGenesis::Other).await?;
    Ok(())
}
