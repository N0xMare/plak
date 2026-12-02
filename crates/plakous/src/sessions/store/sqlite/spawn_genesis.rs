//! Evidence that a deterministic spawn's genesis never admitted work.

use super::{
    BranchRevision, CheckpointId, FeedChange, FeedPage, FeedSeq, NonZeroUsize, Path, SessionRef,
    SessionRevision, SessionStoreError, SqliteSessionStore, admit_inspection_snapshot, branch_row,
    feed, id, load_checkpoint, map_sqlite, ops, retirement_head, session_head,
};
use crate::sessions::SpawnGenesis;
use plakous_agent::internal::{FeedFact, RuntimeLifecycle, RuntimeTopology};

impl SqliteSessionStore {
    pub(crate) fn inspect_spawn_genesis(
        path: &Path,
        selector: SessionRef,
        genesis: CheckpointId,
        operation: &str,
    ) -> Result<SpawnGenesis, SessionStoreError> {
        let connection = Self::open_inspection(path)?.ok_or(SessionStoreError::NotFound)?;
        let db = connection.unchecked_transaction().map_err(map_sqlite)?;
        admit_inspection_snapshot(&db)?;
        let session = selector.session_id();
        let disqualified: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM delete_tombstones WHERE session_id=?1)
                   OR EXISTS(SELECT 1 FROM archive_receipts WHERE session_id=?1)
                   OR EXISTS(SELECT 1 FROM commit_receipts WHERE session_id=?1)
                   OR EXISTS(SELECT 1 FROM pruned_checkpoints WHERE session_id=?1)
                   OR EXISTS(SELECT 1 FROM imported_sessions WHERE session_id=?1)",
                [id(session)],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        if disqualified {
            return Ok(SpawnGenesis::Other);
        }
        let Some(head) = session_head(&db, session)? else {
            let orphaned: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM create_receipts WHERE session_id=?1)
                       OR EXISTS(SELECT 1 FROM branches WHERE session_id=?1)
                       OR EXISTS(SELECT 1 FROM checkpoints WHERE session_id=?1)",
                    [id(session)],
                    |row| row.get(0),
                )
                .map_err(map_sqlite)?;
            return Ok(if orphaned {
                SpawnGenesis::Other
            } else {
                SpawnGenesis::Absent
            });
        };
        if head.is_archived()
            || head.initial_branch() != selector.branch_id()
            || head.revision() != SessionRevision::INITIAL
        {
            return Ok(SpawnGenesis::Other);
        }
        let Some(branch) = branch_row(&db, selector)? else {
            return Ok(SpawnGenesis::Other);
        };
        if branch.head.revision() != BranchRevision::INITIAL
            || branch.head.checkpoint().checkpoint_id() != genesis
        {
            return Ok(SpawnGenesis::Other);
        }
        match retirement_head(&db, session, selector.branch_id(), genesis) {
            Ok(()) => {}
            Err(
                SessionStoreError::Conflict
                | SessionStoreError::LeaseHeld
                | SessionStoreError::NotFound,
            ) => {
                return Ok(SpawnGenesis::Other);
            }
            Err(error) => return Err(error),
        }
        let Some(receipt) = ops::load_create(&db, session)? else {
            return Ok(SpawnGenesis::Other);
        };
        if receipt.branch() != branch.head || receipt.feed_seq().get() != 1 {
            return Ok(SpawnGenesis::Other);
        }
        let checkpoints: i64 = db
            .query_row(
                "SELECT count(*) FROM checkpoints WHERE session_id=?1",
                [id(session)],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        if checkpoints != 1 {
            return Ok(SpawnGenesis::Other);
        }
        let stored = load_checkpoint(&db, genesis)?;
        let manifest = stored.checkpoint().manifest();
        let topology = manifest.topology();
        if topology.parent_checkpoint_id.is_none()
            && topology.fork.is_none()
            && topology.line_generation == 1
            && manifest.canonical().history().is_empty()
            && manifest.canonical().working().segments().is_empty()
            && matches!(manifest.lifecycle(), RuntimeLifecycle::Quiescent)
            && manifest.ledger().commands().is_empty()
            && manifest.ledger().operations().is_empty()
            && manifest.jobs().rows().is_empty()
            && initial_feed(&db, topology, operation, branch.last_fence)?
        {
            Ok(SpawnGenesis::Unstarted {
                revision: head.revision().get(),
            })
        } else {
            Ok(SpawnGenesis::Other)
        }
    }
}

fn initial_feed(
    db: &super::Connection,
    topology: RuntimeTopology,
    operation: &str,
    last_fence: u64,
) -> Result<bool, SessionStoreError> {
    // The create and failed attachment each release their lease. Retries may
    // release more, but nothing may have changed the genesis or supplied facts.
    let FeedPage::Records { records, window } = feed::read(
        db,
        topology.session_id,
        FeedSeq::new(0),
        NonZeroUsize::MIN.saturating_add(32),
    )?
    else {
        return Ok(false);
    };
    if window.retained_from().get() != 1
        || window.tail().get() != records.len() as u64
        || window.tail().get().checked_sub(1) != Some(last_fence)
    {
        return Ok(false);
    }
    Ok(records.iter().enumerate().all(|(index, record)| {
        record.header().branch_id == topology.branch_id
            && match &record.header().change {
                FeedChange::Created {
                    genesis: checkpoint,
                    revision: BranchRevision::INITIAL,
                    line,
                    generation: 1,
                } if index == 0 => {
                    *checkpoint == topology.checkpoint_id
                        && *line == topology.line
                        && matches!(record.facts(), [
                    FeedFact::SessionCreated { operation_id, seeded: false }
                ] if operation_id == operation)
                }
                FeedChange::LeaseReleased { head, fence } if index != 0 => {
                    *head == topology.checkpoint_id
                        && *fence == index as u64
                        && record.facts().is_empty()
                }
                _ => false,
            }
    }))
}
