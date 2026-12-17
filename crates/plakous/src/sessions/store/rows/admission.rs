//! Aggregate admission: each write that grows an aggregate bound is held to
//! its class threshold inside its own transaction (spec 01 §5.2).

use std::num::NonZeroUsize;

use plakous_agent::internal::rows::{AttemptPhase, CallPhase, Commit, RowDelta};
use plakous_agent::internal::{
    FeedCancelCause, FeedFact, FeedOperationState, FeedTurnOutcome, SessionId, SessionStoreError,
    StoreAdmission, StoreCapacityBound,
};

use super::Meta;
use super::codec::{Result, corrupt, int, one};
use crate::sessions::store::sql::{Sql, bind};

/// Retained checkpoints, objects and accounted bytes: history parts, and
/// the call and attempt bodies with their overflow parts.
pub(super) fn usage_counts<C: Sql>(c: &C) -> Result<[u64; 3]> {
    let (checkpoints, objects, bytes) = one(
        c,
        "SELECT (SELECT count(*) FROM feed WHERE checkpoint_id IS NOT NULL),
            (SELECT count(*) FROM items)
              + (SELECT count(*) FROM body_parts WHERE kind IN ('call', 'attempt')),
            (SELECT COALESCE(sum(length(bytes)), 0) FROM items)
              + (SELECT COALESCE(sum(length(body)), 0) FROM tool_calls)
              + (SELECT COALESCE(sum(length(body)) + sum(length(usage)), 0) FROM attempts)
              + (SELECT COALESCE(sum(length(bytes)), 0) FROM body_parts
                 WHERE kind IN ('call', 'attempt'))",
        bind![],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )?
    .ok_or_else(corrupt)?;
    let count = |value: i64| u64::try_from(value).map_err(|_| corrupt());
    Ok([count(checkpoints)?, count(objects)?, count(bytes)?])
}

/// The configured limit of each counted bound, in [`usage_counts`] order.
pub(super) fn limits(meta: &Meta) -> [u64; 3] {
    let limit = |value: NonZeroUsize| u64::try_from(value.get()).unwrap_or(u64::MAX);
    [
        limit(meta.limits.max_checkpoints()),
        limit(meta.limits.max_objects()),
        limit(meta.limits.max_object_bytes()),
    ]
}

const BOUNDS: [StoreCapacityBound; 3] = [
    StoreCapacityBound::Checkpoints,
    StoreCapacityBound::Objects,
    StoreCapacityBound::ObjectBytes,
];

/// Refuses the write in progress when a bound it grew past `before` now
/// stands above `admission`'s threshold; the caller's transaction then
/// rolls it back.
pub(super) fn admit<C: Sql>(
    c: &C,
    meta: &Meta,
    before: [u64; 3],
    admission: StoreAdmission,
) -> Result<()> {
    let after = usage_counts(c)?;
    for ((bound, limit), (used, was)) in BOUNDS
        .into_iter()
        .zip(limits(meta))
        .zip(after.into_iter().zip(before))
    {
        if used > was && used > admission.threshold(limit) {
            return Err(SessionStoreError::admission_capacity(
                bound, used, limit, admission,
            ));
        }
    }
    Ok(())
}

/// Whether `error` is an aggregate refusal a reclaim may lift.
pub(super) const fn reclaimable(error: &SessionStoreError) -> bool {
    matches!(error, SessionStoreError::Capacity(capacity) if capacity.admission.is_some())
}

/// The class of one commit, from its rows and feed facts. Closing an
/// interrupted turn at open is recovery. A commit that begins work (a root,
/// a prepare record, or an operation's first fence out of `Prepared`) is
/// ordinary. A commit that only records outcomes of dispatched work, a
/// terminal or a compaction result is settlement; anything else is
/// ordinary.
pub(super) fn classify<C: Sql>(c: &C, commit: &Commit) -> Result<StoreAdmission> {
    let recovery = commit.facts.iter().any(|fact| {
        matches!(
            fact,
            FeedFact::TurnTerminal {
                outcome: FeedTurnOutcome::RecoveryRequired
                    | FeedTurnOutcome::Cancelled {
                        cause: FeedCancelCause::Abandoned { .. },
                    },
                ..
            }
        )
    });
    if recovery {
        return Ok(StoreAdmission::Recovery);
    }
    let mut settles = false;
    for fact in &commit.facts {
        match fact {
            FeedFact::OperationAdvanced {
                state: FeedOperationState::Dispatched,
                ..
            } => return Ok(StoreAdmission::Ordinary),
            FeedFact::OperationAdvanced { .. }
            | FeedFact::TurnTerminal { .. }
            | FeedFact::WorkflowSettled { .. } => settles = true,
            _ => {}
        }
    }
    for delta in &commit.rows {
        match delta {
            RowDelta::AdmitRoot { .. } => return Ok(StoreAdmission::Ordinary),
            RowDelta::Call(row) if matches!(row.phase, CallPhase::Prepared(_)) => {
                return Ok(StoreAdmission::Ordinary);
            }
            RowDelta::Attempt(row) if matches!(row.phase, AttemptPhase::Prepared { .. }) => {
                return Ok(StoreAdmission::Ordinary);
            }
            RowDelta::Call(row)
                if matches!(row.phase, CallPhase::Claimed | CallPhase::Dispatched) =>
            {
                if !fenced_call(c, commit.session, row.op)? {
                    return Ok(StoreAdmission::Ordinary);
                }
                settles = true;
            }
            RowDelta::Attempt(row)
                if matches!(row.phase, AttemptPhase::Dispatched | AttemptPhase::Bound) =>
            {
                if !fenced_attempt(c, commit.session, &row.attempt.to_string())? {
                    return Ok(StoreAdmission::Ordinary);
                }
                settles = true;
            }
            RowDelta::CloseRoot { .. }
            | RowDelta::Call(_)
            | RowDelta::Attempt(_)
            | RowDelta::OpenEpoch { .. }
            | RowDelta::RewriteItems(_) => settles = true,
            _ => {}
        }
    }
    Ok(if settles {
        StoreAdmission::Settlement
    } else {
        StoreAdmission::Ordinary
    })
}

/// Whether the call already crossed its first fence out of `Prepared`.
fn fenced_call<C: Sql>(c: &C, session: SessionId, op: u64) -> Result<bool> {
    Ok(one(
        c,
        "SELECT EXISTS(SELECT 1 FROM tool_calls WHERE session_id = ?1 AND op_id = ?2
            AND phase IN (3, 4))",
        bind![session.to_string(), int(op)?],
        |r| r.get::<_, bool>(0),
    )? == Some(true))
}

/// Whether the attempt was already dispatched or bound.
fn fenced_attempt<C: Sql>(c: &C, session: SessionId, attempt: &str) -> Result<bool> {
    Ok(one(
        c,
        "SELECT EXISTS(SELECT 1 FROM attempts WHERE session_id = ?1 AND attempt_id = ?2
            AND phase IN (2, 3))",
        bind![session.to_string(), attempt],
        |r| r.get::<_, bool>(0),
    )? == Some(true))
}
