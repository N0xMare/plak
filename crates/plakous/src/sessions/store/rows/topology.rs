//! `fork`, `archive`, `delete`, `prune` and `reclaim`, behind the writer
//! fence. `delete` and `prune` commit their tombstone or horizon in one
//! transaction and reclaim the rows behind it in bounded batches.

use plakous_agent::internal::rows::{
    Committed, ForkSession, Head, PruneReceipt, PruneSession, SessionRow, SessionState,
};
use plakous_agent::internal::{
    ArchiveReceipt, ArchiveSession, BranchRevision, DeleteReceipt, DeleteSession,
    FeedBranchTransition, FeedChange, FeedLocator, FeedSeq, FeedTail, SessionHead, SessionId,
    SessionRevision, SessionStoreError, StoreAdmission, StoreCapacityBound, StoreInvalidReason,
    StoreReclaimMode, StoreReclaimReport,
};
use plakous_model::LineId;

use super::Meta;
use super::admission::{admit, usage_counts};
use super::codec::{
    Result, account, all, corrupt, exactly_one, exec, insert_session, int, load_session, one,
    session_head, superseded, text_at, uint_at, unsigned,
};
use super::commit::{
    advance_tail, append_feed, fenced, forked_origin, receipt_of, reclaiming,
    require_session_capacity, seed_rows,
};
use super::reclaim::{reclaim_deleted, reclaim_pruned};
use crate::sessions::store::sql::{Sql, bind};

fn has_open_root<C: Sql>(c: &C, session: SessionId) -> Result<bool> {
    Ok(one(
        c,
        "SELECT EXISTS(SELECT 1 FROM turns WHERE session_id = ?1 AND terminal_seq IS NULL)",
        bind![session.to_string()],
        |row| row.get::<_, bool>(0),
    )? == Some(true))
}

/// A live session, or the refusal its state earns.
fn live<C: Sql>(c: &C, session: SessionId, blobs: bool) -> Result<SessionRow> {
    match load_session(c, session, blobs)? {
        Some(row) if row.state == SessionState::Live => Ok(row),
        Some(row) if row.state == SessionState::Archived => Err(SessionStoreError::Archived),
        _ => Err(SessionStoreError::NotFound),
    }
}

pub(in crate::sessions::store) fn fork<C: Sql>(
    c: &mut C,
    meta: &Meta,
    request: &ForkSession,
) -> Result<Committed> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("fork");
    reclaiming(c, meta, |c| fork_once(c, meta, request))
}

fn fork_once<C: Sql>(c: &mut C, meta: &Meta, request: &ForkSession) -> Result<Committed> {
    c.write(|c| {
        fenced(c, meta)?;
        if let Some((record, receipt)) = receipt_of(c, request.target, request.genesis)? {
            if !matches!(record.header().change, FeedChange::Created { .. }) {
                return Err(SessionStoreError::IdentityConflict);
            }
            return Ok(receipt);
        }
        if request.target == request.source || load_session(c, request.target, false)?.is_some() {
            return Err(SessionStoreError::IdentityConflict);
        }
        let source = live(
            c,
            request.source,
            request.binding.is_none() || request.context.is_none(),
        )?;
        if source.head != request.expected {
            return Err(SessionStoreError::Conflict);
        }
        if has_open_root(c, request.source)? {
            return Err(SessionStoreError::Invalid(
                StoreInvalidReason::ForkSourceNotQuiescent,
            ));
        }
        if request.continue_line && superseded(c, &source)? {
            return Err(SessionStoreError::NotLineHead);
        }
        require_session_capacity(c, meta)?;
        let before = usage_counts(c)?;
        let (line, generation, origin) = if request.continue_line {
            let generation = source.line_generation.checked_add(1).ok_or_else(corrupt)?;
            (source.line, generation, source.origin.clone())
        } else {
            (
                LineId::started_by(request.branch),
                1,
                forked_origin(&source, request.expected.checkpoint),
            )
        };
        let head = Head {
            revision: BranchRevision::INITIAL,
            checkpoint: request.genesis,
        };
        let target = SessionRow {
            session: request.target,
            state: SessionState::Live,
            durability: source.durability,
            created_at: request.created_at,
            branch: request.branch,
            line,
            line_generation: generation,
            origin,
            head,
            topology: SessionRevision::INITIAL,
            feed: FeedTail::from_store(FeedSeq::new(1), FeedSeq::new(1)),
            history_epoch: 0,
            next_op: 1,
            binding: request.binding.clone().unwrap_or(source.binding),
            context: request.context.clone().unwrap_or(source.context),
        };
        insert_session(c, &target)?;
        let (target_id, source_id) = (request.target.to_string(), request.source.to_string());
        // The live epoch at its highest revision becomes the target's
        // epoch 0, committed by the target's genesis record.
        exec(
            c,
            "INSERT INTO items (session_id, epoch, ordinal, rev, part, seq, count, kind, byte_len,
                root_id, bytes, first_entry)
             SELECT ?1, 0, i.ordinal, 0, i.part, 1, i.count, i.kind, i.byte_len, NULL, i.bytes, i.first_entry
             FROM items i WHERE i.session_id = ?2 AND i.epoch = ?3
               AND i.rev = (SELECT max(j.rev) FROM items j WHERE j.session_id = i.session_id
                   AND j.epoch = i.epoch AND j.ordinal = i.ordinal AND j.part = 0)",
            bind![target_id, source_id, int(source.history_epoch)?],
        )?;
        let copied = one(
            c,
            "SELECT count(*), COALESCE(sum(length(bytes)), 0) FROM items WHERE session_id = ?1",
            bind![target_id],
            |r| Ok([0, r.get::<_, i64>(0)?, r.get::<_, i64>(1)?]),
        )?
        .ok_or_else(corrupt)?;
        account(c, copied)?;
        exec(
            c,
            "INSERT INTO named_state (session_id, key, value)
             SELECT ?1, key, value FROM named_state WHERE session_id = ?2",
            bind![target_id, source_id],
        )?;
        seed_rows(c, &target, &request.rows)?;
        append_feed(
            c,
            &target,
            1,
            FeedChange::Created {
                genesis: request.genesis,
                revision: BranchRevision::INITIAL,
                line,
                generation,
            },
            Some(request.genesis),
            request.facts.clone(),
        )?;
        exactly_one(exec(
            c,
            "UPDATE sessions SET topology_rev = topology_rev + 1 WHERE session_id = ?1",
            bind![source_id],
        )?)?;
        let seq = advance_tail(c, request.source)?;
        let after = load_session(c, request.source, false)?.ok_or_else(corrupt)?;
        append_feed(
            c,
            &after,
            seq,
            FeedChange::Branched {
                source: FeedLocator {
                    session_id: request.source,
                    branch_id: source.branch,
                    checkpoint_id: request.expected.checkpoint,
                },
                target: request.genesis,
                revision: after.topology,
                transition: FeedBranchTransition::Fork,
                line,
                new_head: request.continue_line,
                generation,
            },
            None,
            Vec::new(),
        )?;
        admit(c, meta, before, StoreAdmission::Ordinary)?;
        Ok(Committed {
            session: request.target,
            branch: request.branch,
            head,
            seq: FeedSeq::new(1),
        })
    })
}

pub(in crate::sessions::store) fn archive<C: Sql>(
    c: &mut C,
    meta: &Meta,
    request: &ArchiveSession,
) -> Result<ArchiveReceipt> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("archive");
    c.write(|c| {
        fenced(c, meta)?;
        let session = request.session_id();
        let row = match load_session(c, session, false)? {
            Some(row) if row.state != SessionState::Deleted => row,
            _ => return Err(SessionStoreError::NotFound),
        };
        let expected = request.expected_revision();
        let next = expected.checked_next().ok_or(SessionStoreError::capacity(
            StoreCapacityBound::SessionRevision,
            expected.get(),
            0,
        ))?;
        let previous = SessionHead::from_store(
            row.session,
            row.branch,
            expected,
            row.created_at,
            row.durability,
            false,
        );
        if row.state == SessionState::Archived {
            // A retry of the archive that produced this revision.
            if row.topology == next {
                return Ok(ArchiveReceipt::from_store(
                    *request,
                    previous,
                    session_head(&row),
                ));
            }
            return Err(SessionStoreError::Archived);
        }
        if row.topology != expected {
            return Err(SessionStoreError::Conflict);
        }
        if let Some((branch, head)) = request.retirement_head()
            && (row.branch != branch || row.head.checkpoint != head)
        {
            return Err(SessionStoreError::Conflict);
        }
        if has_open_root(c, session)? {
            return Err(SessionStoreError::Conflict);
        }
        exactly_one(exec(
            c,
            "UPDATE sessions SET state = 2, topology_rev = topology_rev + 1
             WHERE session_id = ?1 AND state = 1 AND topology_rev = ?2",
            bind![session.to_string(), int(expected.get())?],
        )?)?;
        let seq = advance_tail(c, session)?;
        let after = load_session(c, session, false)?.ok_or_else(corrupt)?;
        append_feed(
            c,
            &after,
            seq,
            FeedChange::Archived {
                revision: after.topology,
            },
            None,
            Vec::new(),
        )?;
        Ok(ArchiveReceipt::from_store(
            *request,
            previous,
            session_head(&after),
        ))
    })
}

pub(in crate::sessions::store) fn delete<C: Sql>(
    c: &mut C,
    meta: &Meta,
    request: &DeleteSession,
) -> Result<DeleteReceipt> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("delete");
    let receipt = c.write(|c| {
        fenced(c, meta)?;
        let session = request.session_id();
        let row = load_session(c, session, false)?.ok_or(SessionStoreError::NotFound)?;
        if row.topology != request.expected_revision() {
            return Err(SessionStoreError::Conflict);
        }
        // Commits a session ever made; the tombstone keeps the head
        // revision, so a retry reports the same count.
        let reclaimed = row.head.revision.get().saturating_add(1);
        let receipt = |row: &SessionRow| {
            let mut head = session_head(row);
            if !head.is_archived() {
                head = SessionHead::from_store(
                    head.session_id(),
                    head.initial_branch(),
                    head.revision(),
                    head.created_at(),
                    head.durability(),
                    true,
                );
            }
            DeleteReceipt::from_store(*request, head, reclaimed)
        };
        match row.state {
            SessionState::Deleted => return Ok(receipt(&row)),
            SessionState::Live => {
                return Err(SessionStoreError::Invalid(
                    StoreInvalidReason::SessionNotArchived,
                ));
            }
            SessionState::Archived => {}
        }
        if has_open_root(c, session)? {
            return Err(SessionStoreError::Conflict);
        }
        // The tombstone removes the session's authority now; its rows are
        // reclaimed behind it, and an open resumes what a crash left.
        let pruning = one(
            c,
            "SELECT prune_below IS NOT NULL FROM sessions WHERE session_id = ?1",
            bind![session.to_string()],
            |r| r.get::<_, bool>(0),
        )? == Some(true);
        exactly_one(exec(
            c,
            "UPDATE sessions SET state = 3, binding = x'', context = x'', prune_below = NULL
             WHERE session_id = ?1 AND state = 2",
            bind![session.to_string()],
        )?)?;
        exactly_one(exec(
            c,
            "UPDATE store_meta SET deleting = 1, pruning = pruning - ?1 WHERE id = 1",
            bind![pruning],
        )?)?;
        Ok(receipt(&row))
    })?;
    reclaim_deleted(c, meta, StoreReclaimMode::Drain)?;
    Ok(receipt)
}

/// Branched records carry a topology revision, not the head revision.
fn revision_at<C: Sql>(c: &C, session: SessionId, below: u64) -> Result<BranchRevision> {
    let revision = one(
        c,
        "SELECT head_revision FROM feed WHERE session_id = ?1
            AND seq <= ?2 ORDER BY seq DESC LIMIT 1",
        bind![session.to_string(), int(below)?],
        |row| row.get::<_, i64>(0),
    )?
    .unwrap_or(0);
    Ok(BranchRevision::from_store(unsigned(revision)?))
}

pub(in crate::sessions::store) fn prune<C: Sql>(
    c: &mut C,
    meta: &Meta,
    request: &PruneSession,
) -> Result<PruneReceipt> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("prune");
    let (head, below) = c.write(|c| {
        fenced(c, meta)?;
        let row = live(c, request.session, false)?;
        if row.head != request.expected {
            return Err(SessionStoreError::Conflict);
        }
        let below = request.below.get().min(row.feed.tail().get());
        let horizon = revision_at(c, request.session, below)?;
        // The rows below the horizon are owed until its last batch.
        let id = request.session.to_string();
        let owed = one(
            c,
            "SELECT prune_below IS NULL FROM sessions WHERE session_id = ?1",
            bind![id],
            |r| r.get::<_, bool>(0),
        )? == Some(true);
        exactly_one(exec(
            c,
            "UPDATE sessions SET prune_below = max(COALESCE(prune_below, 0), ?2)
             WHERE session_id = ?1",
            bind![id, int(below)?],
        )?)?;
        exactly_one(exec(
            c,
            "UPDATE store_meta SET pruning = pruning + ?1 WHERE id = 1",
            bind![owed],
        )?)?;
        let seq = advance_tail(c, request.session)?;
        append_feed(
            c,
            &row,
            seq,
            FeedChange::Pruned {
                head: row.head.checkpoint,
                horizon,
            },
            None,
            Vec::new(),
        )?;
        Ok((row.head, below))
    })?;
    let pruned = reclaim_pruned(c, meta, request.session)?;
    Ok(PruneReceipt {
        head,
        below: FeedSeq::new(below),
        items: pruned.items,
        calls: pruned.calls,
        attempts: pruned.attempts,
    })
}

/// Deleted sessions' rows, then feed retention: one batch of each under
/// `Bounded`, everything under `Drain`.
pub(in crate::sessions::store) fn reclaim<C: Sql>(
    c: &mut C,
    meta: &Meta,
    mode: StoreReclaimMode,
) -> Result<StoreReclaimReport> {
    let deleted = reclaim_deleted(c, meta, mode)?;
    let feed = trim_feeds(c, meta, mode)?;
    Ok(StoreReclaimReport::from_store(
        feed.objects(),
        feed.object_bytes(),
        deleted || feed.pending(),
    ))
}

/// Feed retention: every session over a feed bound raises its floor and
/// deletes the records below it, at most one trim batch per session in a
/// bounded pass. Native vacuum runs under the same writer fence.
fn trim_feeds<C: Sql>(
    c: &mut C,
    meta: &Meta,
    mode: StoreReclaimMode,
) -> Result<StoreReclaimReport> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "test-support"))]
    let _trace = super::trace::label("feed_trim");
    let limits = meta.limits.feed_limits();
    let batch = limits.trim_batch().get();
    let (mut records, mut bytes) = (0_u64, 0_u64);
    loop {
        let (removed, removed_bytes, pending) = c.write(|c| {
            fenced(c, meta)?;
            let sessions = all(
                c,
                "SELECT s.session_id, s.feed_floor, s.feed_tail,
                    (SELECT COALESCE(sum(length(f.record)), 0) FROM feed f
                     WHERE f.session_id = s.session_id)
                 FROM sessions s WHERE s.state IN (1, 2) ORDER BY s.session_id",
                bind![],
                |r| {
                    Ok((
                        text_at(r, 0)?,
                        uint_at(r, 1)?,
                        uint_at(r, 2)?,
                        uint_at(r, 3)?,
                    ))
                },
            )?;
            let (mut removed, mut removed_bytes, mut pending) = (0_u64, 0_u64, false);
            for (id, floor, tail, total) in sessions {
                let count = tail.saturating_add(1).saturating_sub(floor);
                let Some((keep_records, keep_bytes)) = limits.trim_target(count, total) else {
                    continue;
                };
                let oldest = all(
                    c,
                    "SELECT seq, length(record) FROM feed WHERE session_id = ?1
                       AND seq < (SELECT f.seq FROM feed f JOIN sessions s ON s.session_id = f.session_id
                           AND s.head = f.checkpoint_id WHERE s.session_id = ?1)
                     ORDER BY seq LIMIT ?2",
                    bind![id, int(batch as u64)?],
                    |r| Ok((uint_at(r, 0)?, uint_at(r, 1)?)),
                )?;
                let (mut left, mut size, mut next) = (count, total, floor);
                for (seq, length) in oldest {
                    if left <= keep_records && size <= keep_bytes {
                        break;
                    }
                    if seq != next {
                        return Err(corrupt());
                    }
                    left -= 1;
                    size = size.saturating_sub(length);
                    removed_bytes = removed_bytes.saturating_add(length);
                    next += 1;
                }
                pending |= next - floor == batch as u64 && (left > keep_records || size > keep_bytes);
                removed += next - floor;
                let checkpoints = one(
                    c,
                    "SELECT count(*) FROM feed WHERE session_id = ?1 AND seq < ?2
                        AND checkpoint_id IS NOT NULL",
                    bind![id, int(next)?],
                    |r| r.get::<_, i64>(0),
                )?
                .unwrap_or(0);
                account(c, [-checkpoints, 0, 0])?;
                exec(
                    c,
                    "DELETE FROM feed WHERE session_id = ?1 AND seq < ?2",
                    bind![id, int(next)?],
                )?;
                exactly_one(exec(
                    c,
                    "UPDATE sessions SET feed_floor = ?2 WHERE session_id = ?1",
                    bind![id, int(next)?],
                )?)?;
            }
            #[cfg(not(target_arch = "wasm32"))]
            c.batch("PRAGMA incremental_vacuum;")
                .map_err(super::codec::map)?;
            Ok((removed, removed_bytes, pending))
        })?;
        records = records.saturating_add(removed);
        bytes = bytes.saturating_add(removed_bytes);
        if !pending || removed == 0 || matches!(mode, StoreReclaimMode::Bounded) {
            return Ok(StoreReclaimReport::from_store(records, bytes, pending));
        }
    }
}
