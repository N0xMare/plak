//! Reclamation behind a committed deletion tombstone or prune horizon: rows
//! go in bounded batches, one transaction each under the writer fence, and
//! an open resumes what a crash left.

use plakous_agent::internal::rows::SessionState;
use plakous_agent::internal::{SessionId, StoreReclaimMode};

use super::Meta;
use super::codec::{
    Result, account, all, exactly_one, exec, int, load_session, one, parse, text_at, uint_at,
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

/// What one removed row of `table` took from the aggregate usage, as
/// `[checkpoints, objects, bytes]` sums over its rows.
fn usage_of(table: &str) -> Option<&'static str> {
    Some(match table {
        "items" => "0, count(*), sum(length(bytes))",
        "tool_calls" => "0, 0, sum(length(body))",
        "attempts" => "0, 0, sum(COALESCE(length(body), 0) + COALESCE(length(usage), 0))",
        "body_parts" => {
            "0, sum(kind IN ('call', 'attempt')),
             sum(CASE WHEN kind IN ('call', 'attempt') THEN length(bytes) ELSE 0 END)"
        }
        "feed" => "sum(checkpoint_id IS NOT NULL), 0, 0",
        _ => return None,
    })
}

/// Deletes the rows of `table` whose `key` `select` names, and takes them
/// out of the stored usage in the same transaction. Returns the count.
fn remove<C: Sql>(
    c: &C,
    table: &str,
    key: &str,
    select: &str,
    bindings: crate::sessions::store::sql::Bindings<'_>,
) -> Result<u64> {
    let chosen = format!("FROM {table} WHERE ({key}) IN ({select})");
    if let Some(usage) = usage_of(table) {
        let [checkpoints, objects, bytes] =
            one(c, &format!("SELECT {usage} {chosen}"), bindings, |r| {
                Ok([
                    r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ])
            })?
            .unwrap_or([0; 3]);
        account(c, [-checkpoints, -objects, -bytes])?;
    }
    Ok(exec(c, &format!("DELETE {chosen}"), bindings)? as u64)
}

/// Removes one batch of the rows deleted sessions left; the batch that
/// finds none left clears the store's pending mark. Returns the rows
/// removed and whether more remain.
pub(super) fn deleted_batch<C: Sql>(c: &mut C, meta: &Meta) -> Result<(u64, bool)> {
    c.write(|c| {
        fenced(c, meta)?;
        let mut left = RECLAIM_BATCH;
        for (table, key) in CHILD_TABLES {
            let removed = remove(
                c,
                table,
                key,
                &format!(
                    "SELECT {key} FROM {table}
                     WHERE session_id IN (SELECT session_id FROM sessions WHERE state = 3)
                     ORDER BY {key} LIMIT ?1"
                ),
                bind![int(left)?],
            )?;
            // A table with rows left takes the whole batch; later tables
            // wait, so no row outlives one it references.
            left -= removed.min(left);
            if left == 0 {
                return Ok((RECLAIM_BATCH, true));
            }
        }
        exactly_one(exec(
            c,
            "UPDATE store_meta SET deleting = 0 WHERE id = 1",
            bind![],
        )?)?;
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
fn prune_batch<C: Sql>(c: &mut C, meta: &Meta, session: SessionId) -> Result<(Pruned, bool)> {
    c.write(|c| {
        fenced(c, meta)?;
        let mut pruned = Pruned::default();
        let row = match load_session(c, session, false)? {
            Some(row) if row.state != SessionState::Deleted => row,
            _ => return Ok((pruned, false)),
        };
        let Some(below) = one(
            c,
            "SELECT prune_below FROM sessions WHERE session_id = ?1",
            bind![session.to_string()],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .flatten() else {
            return Ok((pruned, false));
        };
        let below = u64::try_from(below).map_err(|_| super::codec::corrupt())?;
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
            let removed = remove(
                c,
                table,
                key,
                &format!("{select} LIMIT ?4"),
                bind![id, horizon, epoch, int(left)?],
            )?;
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
        // The last batch settles what the horizon owed.
        exactly_one(exec(
            c,
            "UPDATE sessions SET prune_below = NULL WHERE session_id = ?1",
            bind![id],
        )?)?;
        exactly_one(exec(
            c,
            "UPDATE store_meta SET pruning = pruning - 1 WHERE id = 1",
            bind![],
        )?)?;
        Ok((pruned, false))
    })
}

/// Runs batches of the session's committed prune until none remain.
pub(super) fn reclaim_pruned<C: Sql>(c: &mut C, meta: &Meta, session: SessionId) -> Result<Pruned> {
    let mut total = Pruned::default();
    loop {
        let (pruned, pending) = prune_batch(c, meta, session)?;
        total.items += pruned.items;
        total.calls += pruned.calls;
        total.attempts += pruned.attempts;
        if !pending {
            return Ok(total);
        }
    }
}

/// Finishes reclamation a crash interrupted. The tombstone and horizon
/// transactions mark what they owe and the last batch clears it, so a
/// store with nothing owed costs one row read.
pub(in crate::sessions::store) fn resume<C: Sql>(c: &mut C, meta: &Meta) -> Result<()> {
    let (deleting, pruning) = c.write(|c| {
        one(
            c,
            "SELECT deleting, pruning FROM store_meta WHERE id = 1",
            bind![],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, i64>(1)? > 0)),
        )?
        .ok_or_else(super::codec::corrupt)
    })?;
    if deleting {
        reclaim_deleted(c, meta, StoreReclaimMode::Drain)?;
    }
    if pruning {
        let sessions = c.write(|c| {
            all(
                c,
                "SELECT session_id FROM sessions WHERE prune_below IS NOT NULL",
                bind![],
                |r| parse::<SessionId>(&text_at(r, 0)?),
            )
        })?;
        for session in sessions {
            reclaim_pruned(c, meta, session)?;
        }
    }
    Ok(())
}
