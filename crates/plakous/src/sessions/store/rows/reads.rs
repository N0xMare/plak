//! Reads as of a feed checkpoint, the feed itself, listing and usage. Every
//! read runs in one transaction and writes nothing.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use plakous_agent::internal::rows::{
    FeedRows, ItemsRead, RootTerminal, RowTarget, RowsAt, RowsRead, SessionRow, SessionState,
};
use plakous_agent::internal::{
    FeedSeq, FeedTail, MAX_FEED_PAGE_BYTES, Page, SessionId, SessionQuery, SessionStoreError,
    SessionSummary, StoreUsage,
};
use plakous_model::{CheckpointId, HistorySegment};

use super::Meta;
use super::codec::{
    Body, Result, all, blob_at, borrowed_blob, corrupt, decode_record, int, load_session, map, one,
    read_segments, root_text, session_head, topology, uint_at,
};
use super::open::{ATTEMPT_COLUMNS, CALL_COLUMNS, decode_attempt, decode_call};
use crate::sessions::store::sql::{MAX_SAFE_INTEGER, Sql, bind, exact_bindings};

/// The feed sequence and history epoch a checkpoint was published at.
fn resolve<C: Sql>(c: &C, session: SessionId, at: CheckpointId) -> Result<(u64, u64)> {
    let found = one(
        c,
        "SELECT seq, history_epoch FROM feed WHERE session_id = ?1 AND checkpoint_id = ?2",
        bind![session.to_string(), at.to_string()],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )?
    .ok_or(SessionStoreError::NotFound)?;
    Ok((
        u64::try_from(found.0).map_err(|_| corrupt())?,
        u64::try_from(found.1).map_err(|_| corrupt())?,
    ))
}

fn readable<C: Sql>(c: &C, session: SessionId) -> Result<SessionRow> {
    match load_session(c, session, false)? {
        Some(row) if row.state != SessionState::Deleted => Ok(row),
        _ => Err(SessionStoreError::NotFound),
    }
}

/// Segments of `epoch` starting in `[first, end)` exactly as of feed
/// sequence `as_of`, at the highest revision each had then. `None` when a
/// revision that read needs was pruned.
pub(super) fn live_segments<C: Sql>(
    c: &C,
    session: SessionId,
    epoch: u64,
    as_of: u64,
    first: u64,
    end: u64,
) -> Result<Option<Vec<HistorySegment>>> {
    let id = session.to_string();
    let cap = MAX_SAFE_INTEGER.unsigned_abs();
    if as_of == u64::MAX {
        let mut segments = Vec::new();
        read_segments(
            c,
            "SELECT p.ordinal, p.part, p.bytes, p.count, p.kind, p.byte_len
             FROM items AS p JOIN items AS h USING (session_id, epoch, ordinal, rev)
             WHERE p.session_id = ?1 AND p.epoch = ?2 AND p.ordinal >= ?3 AND p.ordinal < ?4
               AND h.part = 0 AND h.rev = (SELECT max(rev) FROM items
                 WHERE session_id = ?1 AND epoch = ?2 AND ordinal = p.ordinal AND part = 0)
             ORDER BY p.ordinal, p.rev, p.part",
            bind![id, int(epoch)?, int(first.min(cap))?, int(end.min(cap))?],
            &mut segments,
        )?;
        return Ok(Some(segments));
    }
    let heads = all(
        c,
        "SELECT ordinal, rev, seq FROM items
         WHERE session_id = ?1 AND epoch = ?2 AND part = 0 AND ordinal >= ?3 AND ordinal < ?4
         ORDER BY ordinal, rev",
        bind![id, int(epoch)?, int(first.min(cap))?, int(end.min(cap))?],
        |r| Ok((uint_at(r, 0)?, uint_at(r, 1)?, uint_at(r, 2)?)),
    )?;
    // Per ordinal: its lowest retained revision and the highest revision
    // committed at or before `as_of`.
    let mut chosen = BTreeMap::new();
    let mut lowest = BTreeMap::new();
    for (ordinal, rev, seq) in heads {
        lowest.entry(ordinal).or_insert(rev);
        if seq <= as_of {
            chosen.insert(ordinal, rev);
        }
    }
    let mut segments = Vec::with_capacity(chosen.len());
    for (ordinal, lowest) in lowest {
        let Some(rev) = chosen.remove(&ordinal) else {
            // Revision 0 still stored and newer than `as_of`: the segment
            // did not exist yet. Otherwise the revision this read needs was
            // pruned under a later one.
            if lowest == 0 {
                continue;
            }
            return Ok(None);
        };
        read_segments(
            c,
            "SELECT ordinal, part, bytes, count, kind, byte_len FROM items WHERE session_id = ?1 AND epoch = ?2 AND ordinal = ?3
                AND rev = ?4 ORDER BY part",
            bind![id, int(epoch)?, int(ordinal)?, int(rev)?],
            &mut segments,
        )?;
    }
    Ok(Some(segments))
}

fn retained(c: &impl Sql, row: &SessionRow, epoch: u64) -> Result<bool> {
    // Prune removes an earlier epoch's ordinal-0 heads before its other rows.
    Ok(epoch == row.history_epoch
        || one(
            c,
            "SELECT EXISTS(SELECT 1 FROM items WHERE session_id = ?1 AND epoch = ?2
            AND ordinal = 0 AND part = 0)",
            bind![row.session.to_string(), int(epoch)?],
            |r| r.get::<_, bool>(0),
        )? == Some(true))
}

pub(in crate::sessions::store) fn items<C: Sql>(
    c: &mut C,
    _meta: &Meta,
    read: &ItemsRead,
) -> Result<Option<Vec<HistorySegment>>> {
    c.write(|c| {
        let row = readable(c, read.session)?;
        let (as_of, epoch) = match read.at {
            None => (u64::MAX, row.history_epoch),
            Some(at) => resolve(c, read.session, at)?,
        };
        if !retained(c, &row, epoch)? {
            return Ok(None);
        }
        live_segments(
            c,
            read.session,
            epoch,
            as_of,
            read.first_ordinal,
            read.first_ordinal.saturating_add(read.count),
        )
    })
}

fn item_range(
    c: &impl Sql,
    row: &SessionRow,
    seq: u64,
    epoch: u64,
    first: u64,
    count: u64,
) -> Result<RowsAt> {
    if !retained(c, row, epoch)? {
        return Err(SessionStoreError::Pruned);
    }
    // Seek to the segment containing the first item, even when the page
    // starts between a call and its result. Revisions keep ordinal boundaries.
    let start = one(
        c,
        "SELECT ordinal FROM items WHERE session_id = ?1 AND epoch = ?2
         AND ordinal <= ?3 AND part = 0 ORDER BY ordinal DESC LIMIT 1",
        bind![
            row.session.to_string(),
            int(epoch)?,
            int(first.min(MAX_SAFE_INTEGER.unsigned_abs()))?
        ],
        |r| r.get::<_, i64>(0),
    )?
    .unwrap_or(0);
    let start = u64::try_from(start).map_err(|_| corrupt())?;
    let segments = live_segments(
        c,
        row.session,
        epoch,
        if seq == row.feed.tail().get() {
            u64::MAX
        } else {
            seq
        },
        start,
        first.saturating_add(count),
    )?
    .ok_or(SessionStoreError::Pruned)?;
    let history = plakous_model::CanonicalHistory::new(segments).map_err(|_| corrupt())?;
    Ok(RowsAt::Items(
        history
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .skip(usize::try_from(first - start).unwrap_or(usize::MAX))
            .take(usize::try_from(count).unwrap_or(usize::MAX))
            .cloned()
            .collect(),
    ))
}

pub(in crate::sessions::store) fn rows_at<C: Sql>(
    c: &mut C,
    _meta: &Meta,
    read: &RowsRead,
) -> Result<RowsAt> {
    c.write(|c| {
        let row = readable(c, read.session)?;
        let (seq, epoch) = if let RowTarget::Items { branch, .. } = read.target {
            if row.state == SessionState::Archived {
                return Err(SessionStoreError::Archived);
            }
            if branch != row.branch {
                return Err(topology());
            }
            if read.at == row.head.checkpoint {
                (row.feed.tail().get(), row.history_epoch)
            } else {
                resolve(c, read.session, read.at).map_err(|error| match error {
                    SessionStoreError::NotFound => topology(),
                    other => other,
                })?
            }
        } else {
            resolve(c, read.session, read.at)?
        };
        let id = read.session.to_string();
        match read.target {
            RowTarget::Items { first, count, .. } => item_range(c, &row, seq, epoch, first, count),
            RowTarget::Call(op) => Ok(RowsAt::Call {
                phases: all(
                    c,
                    &format!(
                        "SELECT {CALL_COLUMNS} FROM tool_calls WHERE session_id = ?1 AND op_id = ?2
                         AND seq <= ?3 ORDER BY phase"
                    ),
                    bind![id, int(op)?, int(seq)?],
                    |r| decode_call(c, &id, r),
                )?,
                at: FeedSeq::new(seq),
            }),
            // Every bound row is read, in commit order.
            RowTarget::Attempt(attempt) => Ok(RowsAt::Attempt(all(
                c,
                &format!("SELECT {ATTEMPT_COLUMNS} FROM attempts WHERE session_id = ?1 AND attempt_id = ?2
                    AND seq <= ?3 ORDER BY seq, phase"),
                bind![id, attempt.to_string(), int(seq)?],
                |r| decode_attempt(c, &id, r),
            )?)),
            RowTarget::Terminal(root) => Ok(RowsAt::Terminal(
                all(
                    c,
                    "SELECT terminal_seq, terminal, terminal_len, usage FROM turns
                     WHERE session_id = ?1 AND root_id = ?2 AND terminal_seq <= ?3",
                    bind![id, root_text(root), int(seq)?],
                    |r| {
                        Ok(RootTerminal {
                            seq: FeedSeq::new(uint_at(r, 0)?),
                            terminal: Body::Terminal(&root_text(root)).read(c, &id, r, 1)?.ok_or_else(corrupt)?,
                            usage: blob_at(r, 3)?,
                        })
                    },
                )?
                .into_iter()
                .next(),
            )),
        }
    })
}

pub(in crate::sessions::store) fn read_feed<C: Sql>(
    c: &mut C,
    _meta: &Meta,
    session: SessionId,
    after: FeedSeq,
    limit: NonZeroUsize,
) -> Result<FeedRows> {
    c.write(|c| {
        let row = readable(c, session)?;
        let window = row.feed;
        if after.get() < window.retained_from().get() - 1 {
            return Ok(FeedRows::BehindRetention {
                window,
                head: row.head,
            });
        }
        let statement =
            "SELECT seq, record FROM feed WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3";
        let id = session.to_string();
        let start = int(after.get())?;
        let limit = int(u64::try_from(limit.get()).unwrap_or(u64::MAX))?;
        let bindings: crate::sessions::store::sql::Bindings<'_> = bind![id, start, limit];
        let statement = exact_bindings(statement, bindings);
        let mut prepared = c.select(&statement).map_err(map)?;
        let mut rows = prepared.scan(bindings).map_err(map)?;
        let mut records = Vec::new();
        let mut bytes = 0_usize;
        while let Some(row) = rows.next().map_err(map)? {
            let seq = uint_at(row, 0)?;
            let encoded = borrowed_blob(row, 1)?;
            if seq != after.get() + 1 + records.len() as u64 {
                return Err(corrupt());
            }
            if !records.is_empty() && bytes.saturating_add(encoded.len()) > MAX_FEED_PAGE_BYTES {
                break;
            }
            let record = decode_record(encoded)?;
            if record.header().session_id != session || record.header().seq.get() != seq {
                return Err(corrupt());
            }
            bytes = bytes.saturating_add(encoded.len());
            records.push(record);
        }
        if records.is_empty() && after.get() < window.tail().get() {
            return Err(corrupt());
        }
        Ok(FeedRows::Records { records, window })
    })
}

pub(in crate::sessions::store) fn feed_tail<C: Sql>(
    c: &mut C,
    _meta: &Meta,
    session: SessionId,
) -> Result<FeedTail> {
    c.write(|c| Ok(readable(c, session)?.feed))
}

pub(in crate::sessions::store) fn list<C: Sql>(
    c: &mut C,
    meta: &Meta,
    query: SessionQuery,
) -> Result<Page<SessionSummary>> {
    c.write(|c| {
        let limit = query.limit().min(meta.limits.max_page_size()).get();
        let ids = all(
            c,
            "SELECT session_id FROM sessions WHERE session_id > ?1
                AND (state = 1 OR (state = 2 AND ?2)) ORDER BY session_id LIMIT ?3",
            bind![
                query
                    .after_session()
                    .map_or_else(String::new, |id| id.to_string()),
                query.includes_archived(),
                int(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))?
            ],
            |r| super::codec::parse::<SessionId>(&super::codec::text_at(r, 0)?),
        )?;
        let more = ids.len() > limit;
        let mut items = Vec::with_capacity(limit);
        for id in ids.into_iter().take(limit) {
            let row = load_session(c, id, false)?.ok_or_else(corrupt)?;
            items.push(SessionSummary::from_store(session_head(&row), 1));
        }
        let next = if more {
            items.last().map(|summary| summary.head().session_id())
        } else {
            None
        };
        Ok(Page::from_store(items, next))
    })
}

pub(in crate::sessions::store) fn usage<C: Sql>(c: &mut C, meta: &Meta) -> Result<StoreUsage> {
    c.write(|c| {
        let [checkpoints, objects, bytes] = super::admission::usage_counts(c)?;
        let [max_checkpoints, max_objects, max_bytes] = super::admission::limits(meta);
        Ok(StoreUsage::new(
            (checkpoints, max_checkpoints),
            (objects, max_objects),
            (bytes, max_bytes),
        ))
    })
}
