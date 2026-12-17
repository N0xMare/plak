//! Reclamation behind a committed deletion tombstone or prune horizon: rows
//! go in bounded batches, one transaction each under the writer fence, and
//! an open resumes what a crash left.

use plakous_agent::internal::rows::SessionState;
use plakous_agent::internal::{FeedChange, SessionId, StoreReclaimMode};

use super::Meta;
use super::codec::{
    Result, all, decode_record, exec, int, load_session, one, parse, text_at, uint_at,
};
use super::commit::fenced;
use crate::sessions::store::sql::{Sql, bind};

/// Most rows one reclamation transaction removes.
pub(super) const RECLAIM_BATCH: u64 = 256;

/// Child tables of a deleted session, each with its key, in an order that
/// removes every row referencing `turns` first.
const CHILD_TABLES: [(&str, &str); 10] = [
    ("body_parts", "session_id, kind, owner, phase, seq, part"),
    ("tool_calls", "session_id, op_id, phase"),
    ("attempts", "session_id, attempt_id, phase, seq"),
    ("turns", "session_id, root_id"),
    ("items", "rowid"),
    ("provider_state", "session_id, kind"),
    ("feed", "session_id, seq"),
    ("commands", "session_id, command_id"),
    ("jobs", "session_id, job"),
    ("named_state", "session_id, key"),
];

/// Removes one batch of the rows deleted sessions left. Returns the rows
/// removed and whether more remain.
pub(super) fn deleted_batch<C: Sql>(c: &mut C, meta: &Meta) -> Result<(u64, bool)> {
    c.write(|c| {
        fenced(c, meta)?;
        let mut left = RECLAIM_BATCH;
        for (table, key) in CHILD_TABLES {
            let removed = exec(
                c,
                &format!(
                    "DELETE FROM {table} WHERE ({key}) IN (SELECT {key} FROM {table}
                     WHERE session_id IN (SELECT session_id FROM sessions WHERE state = 3)
                     LIMIT ?1)"
                ),
                bind![int(left)?],
            )? as u64;
            // A table with rows left takes the whole batch; later tables
            // wait, so no row outlives one it references.
            left -= removed.min(left);
            if left == 0 {
                return Ok((RECLAIM_BATCH, true));
            }
        }
        Ok((RECLAIM_BATCH - left, false))
    })
}

/// Runs deleted-session batches: one under `Bounded`, until none remain
/// under `Drain`. Returns whether rows remain.
pub(super) fn reclaim_deleted<C: Sql>(
    c: &mut C,
    meta: &Meta,
    mode: StoreReclaimMode,
) -> Result<bool> {
    loop {
        let (removed, pending) = deleted_batch(c, meta)?;
        if !pending || removed == 0 || matches!(mode, StoreReclaimMode::Bounded) {
            return Ok(pending);
        }
    }
}

/// Rows one prune removed.
#[derive(Clone, Copy, Default)]
pub(super) struct Pruned {
    pub(super) items: u64,
    pub(super) calls: u64,
    pub(super) attempts: u64,
}

/// The horizon a prune at `below` works to and the oldest history epoch it
/// keeps. The horizon drops below the sources of the four newest compaction
/// passes (each rewrite and each epoch it opened), so a read as of the
/// checkpoint before each pass still answers. The epoch is the one every
/// read at or after the horizon needs.
fn retained<C: Sql>(c: &C, session: SessionId, below: u64, live_epoch: u64) -> Result<(u64, u64)> {
    let id = session.to_string();
    let passes = all(
        c,
        "SELECT seq FROM (
            SELECT seq FROM items WHERE session_id = ?1 AND part = 0 AND rev > 0
            UNION SELECT min(seq) FROM items WHERE session_id = ?1 AND part = 0 AND epoch > 0
                GROUP BY epoch)
         ORDER BY seq DESC LIMIT 4",
        bind![id],
        |r| uint_at(r, 0),
    )?;
    let horizon = passes
        .last()
        .map_or(below, |oldest| below.min(oldest.saturating_sub(1)));
    let epoch = one(
        c,
        "SELECT min(history_epoch) FROM feed WHERE session_id = ?1 AND seq >= ?2",
        bind![id, int(horizon)?],
        |r| r.get::<_, Option<i64>>(0),
    )?
    .flatten()
    .map_or(Ok(live_epoch), |epoch| {
        u64::try_from(epoch).map_err(|_| super::codec::corrupt())
    })?;
    Ok((horizon, epoch.min(live_epoch)))
}

/// One prune batch at `below`: at most [`RECLAIM_BATCH`] rows, owners
/// before their parts, so every boundary leaves a read either whole or
/// pruned. Returns the rows removed and whether more remain.
fn prune_batch<C: Sql>(
    c: &mut C,
    meta: &Meta,
    session: SessionId,
    below: u64,
) -> Result<(Pruned, bool)> {
    c.write(|c| {
        fenced(c, meta)?;
        let mut pruned = Pruned::default();
        let row = match load_session(c, session, false)? {
            Some(row) if row.state != SessionState::Deleted => row,
            _ => return Ok((pruned, false)),
        };
        let (horizon, epoch) = retained(c, session, below, row.history_epoch)?;
        let id = session.to_string();
        let (horizon, epoch) = (int(horizon)?, int(epoch)?);
        let closed = "SELECT root_id FROM turns WHERE session_id = ?1 AND terminal_seq < ?2";
        // A live placeholder can refer to a result many turns older than
        // the masking pass. Its original lives on the owning call.
        let unreferenced = format!(
            "{closed} EXCEPT SELECT root_id FROM items
             WHERE session_id = ?1 AND epoch >= ?3 AND part = 0 AND root_id IS NOT NULL"
        );
        // Earlier epochs, then every revision one committed at or before
        // the horizon superseded: no read at or after it selects one.
        // Part 0 of the lowest ordinal goes first, after which a read of
        // that epoch or revision answers pruned.
        let steps: [(&str, String, usize); 6] = [
            (
                "items",
                "SELECT rowid FROM items WHERE session_id = ?1 AND epoch < ?3
                 ORDER BY epoch, (ordinal = 0 AND part = 0) DESC, ordinal, rev, part"
                    .to_owned(),
                0,
            ),
            (
                "items",
                "SELECT rowid FROM items i WHERE session_id = ?1 AND EXISTS (SELECT 1 FROM items j
                    WHERE j.session_id = i.session_id AND j.epoch = i.epoch
                      AND j.ordinal = i.ordinal AND j.part = 0 AND j.rev > i.rev AND j.seq <= ?2)
                 ORDER BY epoch, ordinal, rev, part"
                    .to_owned(),
                0,
            ),
            (
                "tool_calls",
                format!(
                    "SELECT session_id, op_id, phase FROM tool_calls
                     WHERE session_id = ?1 AND root_id IN ({unreferenced})"
                ),
                1,
            ),
            (
                "body_parts",
                "SELECT session_id, kind, owner, phase, seq, part FROM body_parts p
                 WHERE session_id = ?1 AND kind = 'call' AND NOT EXISTS (SELECT 1 FROM tool_calls t
                     WHERE t.session_id = p.session_id AND CAST(t.op_id AS TEXT) = p.owner
                       AND t.phase = p.phase)"
                    .to_owned(),
                3,
            ),
            (
                "attempts",
                format!(
                    "SELECT session_id, attempt_id, phase, seq FROM attempts
                     WHERE session_id = ?1 AND root_id IN ({closed})"
                ),
                2,
            ),
            (
                "body_parts",
                "SELECT session_id, kind, owner, phase, seq, part FROM body_parts p
                 WHERE session_id = ?1 AND kind = 'attempt' AND NOT EXISTS (SELECT 1 FROM attempts a
                     WHERE a.session_id = p.session_id AND a.attempt_id = p.owner
                       AND a.phase = p.phase AND a.seq = p.seq)"
                    .to_owned(),
                3,
            ),
        ];
        let mut left = RECLAIM_BATCH;
        for (table, select, counter) in steps {
            let key = match table {
                "items" => "rowid",
                "tool_calls" => "session_id, op_id, phase",
                "attempts" => "session_id, attempt_id, phase, seq",
                _ => "session_id, kind, owner, phase, seq, part",
            };
            let removed = exec(
                c,
                &format!("DELETE FROM {table} WHERE ({key}) IN ({select} LIMIT ?4)"),
                bind![id, horizon, epoch, int(left)?],
            )? as u64;
            match counter {
                0 => pruned.items += removed,
                1 => pruned.calls += removed,
                2 => pruned.attempts += removed,
                _ => {}
            }
            left -= removed.min(left);
            if left == 0 {
                return Ok((pruned, true));
            }
        }
        Ok((pruned, false))
    })
}

/// Runs prune batches at `below` until none remain.
pub(super) fn reclaim_pruned<C: Sql>(
    c: &mut C,
    meta: &Meta,
    session: SessionId,
    below: u64,
) -> Result<Pruned> {
    let mut total = Pruned::default();
    loop {
        let (pruned, pending) = prune_batch(c, meta, session, below)?;
        total.items += pruned.items;
        total.calls += pruned.calls;
        total.attempts += pruned.attempts;
        if !pending {
            return Ok(total);
        }
    }
}

/// Finishes reclamation a crash interrupted: deleted sessions' rows, and
/// each retained session's latest prune. A prune resumes at the first
/// record of the revision its horizon names, which no commit separates
/// from the horizon itself, so it removes what the prune would have.
pub(in crate::sessions::store) fn resume<C: Sql>(c: &mut C, meta: &Meta) -> Result<()> {
    reclaim_deleted(c, meta, StoreReclaimMode::Drain)?;
    let pending = c.write(|c| {
        let latest = all(
            c,
            "SELECT f.session_id, f.record FROM feed f JOIN sessions s ON s.session_id = f.session_id
             WHERE s.state IN (1, 2) AND f.change = 5 AND f.seq = (SELECT max(g.seq) FROM feed g
                 WHERE g.session_id = f.session_id AND g.change = 5)",
            bind![],
            |r| Ok((text_at(r, 0)?, super::codec::blob_at(r, 1)?)),
        )?;
        let mut pending = Vec::new();
        for (session, record) in latest {
            let FeedChange::Pruned { horizon, .. } = decode_record(&record)?.header().change else {
                return Err(super::codec::corrupt());
            };
            let below = one(
                c,
                "SELECT min(seq) FROM feed WHERE session_id = ?1 AND head_revision = ?2",
                bind![session, int(horizon.get())?],
                |r| r.get::<_, Option<i64>>(0),
            )?
            .flatten();
            if let Some(below) = below {
                let below = u64::try_from(below).map_err(|_| super::codec::corrupt())?;
                pending.push((parse::<SessionId>(&session)?, below));
            }
        }
        Ok(pending)
    })?;
    for (session, below) in pending {
        reclaim_pruned(c, meta, session, below)?;
    }
    Ok(())
}
