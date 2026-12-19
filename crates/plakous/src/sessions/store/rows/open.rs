//! `open`: one read of everything a driver and its recovery need.

use plakous_agent::internal::CommandId;
use plakous_agent::internal::rows::{
    AttemptPhase, AttemptPhaseRow, CallIntent, CallPhase, CallPhaseRow, CommandRow, JobRow,
    OpenRoot, OpenedRows, ProviderStateRow, RootRow, SessionState,
};
use plakous_agent::internal::{FeedSeq, SessionId, SessionStoreError};

use super::codec::{
    Body, Result, all, attempt_outcome, blob_at, call_kind, call_outcome, corrupt, int_at,
    load_session, opt_blob_at, opt_int_at, opt_text_at, parse, parse_root, purpose, text_at,
    uint_at, unsigned,
};
use super::reads::live_segments;
use crate::sessions::store::sql::{Row, Sql, bind};

pub(super) const CALL_COLUMNS: &str = "op_id, phase, root_id, attempt_id, call_id, source_index,
    kind, mutating, outcome, body, body_len, seq";

pub(super) fn decode_call(c: &impl Sql, id: &str, row: &Row<'_>) -> Result<CallPhaseRow> {
    let phase = match int_at(row, 1)? {
        1 => CallPhase::Prepared(CallIntent {
            attempt: opt_text_at(row, 3)?.map(|text| parse(&text)).transpose()?,
            call: opt_text_at(row, 4)?.map(|text| parse(&text)).transpose()?,
            source_index: opt_int_at(row, 5)?
                .map(|index| u32::try_from(index).map_err(|_| corrupt()))
                .transpose()?,
            kind: call_kind(opt_int_at(row, 6)?.ok_or_else(corrupt)?)?,
            mutating: opt_int_at(row, 7)?.ok_or_else(corrupt)? != 0,
        }),
        2 => CallPhase::DecisionRequired,
        3 => CallPhase::Claimed,
        4 => CallPhase::Dispatched,
        5 => CallPhase::Unresolved,
        6 => CallPhase::Settled(call_outcome(opt_int_at(row, 8)?.ok_or_else(corrupt)?)?),
        7 => CallPhase::Folded,
        8 => CallPhase::Retired,
        _ => return Err(corrupt()),
    };
    let op = uint_at(row, 0)?;
    Ok(CallPhaseRow {
        op,
        root: parse_root(&text_at(row, 2)?)?,
        phase,
        body: Body::Call(op, i64::from(phase.number())).read(c, id, row, 9)?,
        seq: FeedSeq::new(uint_at(row, 11)?),
    })
}

pub(super) const ATTEMPT_COLUMNS: &str =
    "attempt_id, phase, root_id, op_id, purpose, round, outcome, usage, body, body_len, seq";

pub(super) fn decode_attempt(c: &impl Sql, id: &str, row: &Row<'_>) -> Result<AttemptPhaseRow> {
    let phase = match int_at(row, 1)? {
        1 => AttemptPhase::Prepared {
            op: unsigned(opt_int_at(row, 3)?.ok_or_else(corrupt)?)?,
            purpose: purpose(opt_int_at(row, 4)?.ok_or_else(corrupt)?)?,
            round: opt_int_at(row, 5)?
                .map(|round| u32::try_from(round).map_err(|_| corrupt()))
                .transpose()?,
        },
        2 => AttemptPhase::Dispatched,
        3 => AttemptPhase::Bound,
        4 => AttemptPhase::Unresolved,
        5 => AttemptPhase::Settled {
            outcome: attempt_outcome(opt_int_at(row, 6)?.ok_or_else(corrupt)?)?,
            usage: opt_blob_at(row, 7)?,
        },
        6 => AttemptPhase::Folded,
        7 => AttemptPhase::Retired,
        _ => return Err(corrupt()),
    };
    let attempt = text_at(row, 0)?;
    let seq = int_at(row, 10)?;
    Ok(AttemptPhaseRow {
        attempt: parse(&attempt)?,
        root: parse_root(&text_at(row, 2)?)?,
        body: Body::Attempt(&attempt, i64::from(phase.number()), seq).read(c, id, row, 8)?,
        phase,
        seq: FeedSeq::new(unsigned(seq)?),
    })
}

pub(in crate::sessions::store) fn open<C: Sql>(
    c: &mut C,
    session: SessionId,
) -> Result<OpenedRows> {
    c.write(|c| {
        let row = load_session(c, session, true)?.ok_or(SessionStoreError::NotFound)?;
        match row.state {
            SessionState::Live => {}
            SessionState::Archived => return Err(SessionStoreError::Archived),
            SessionState::Deleted => return Err(SessionStoreError::NotFound),
        }
        let id = session.to_string();
        let open_root = all(
            c,
            "SELECT root_id, command_id, admitted_seq FROM turns
             WHERE session_id = ?1 AND terminal_seq IS NULL",
            bind![id],
            |r| {
                Ok((
                    RootRow {
                        root: parse_root(&text_at(r, 0)?)?,
                        command: CommandId::new(text_at(r, 1)?).map_err(|_| corrupt())?,
                        admitted: FeedSeq::new(uint_at(r, 2)?),
                    },
                    text_at(r, 0)?,
                ))
            },
        )?
        .into_iter()
        .next();
        let open_root = match open_root {
            None => None,
            Some((root, text)) => Some(OpenRoot {
                root,
                calls: all(
                    c,
                    &format!(
                        "SELECT {CALL_COLUMNS} FROM tool_calls WHERE session_id = ?1
                         AND root_id = ?2 ORDER BY op_id, phase"
                    ),
                    bind![id, text],
                    |r| decode_call(c, &id, r),
                )?,
                attempts: all(
                    c,
                    // Every bound row is read, in commit order: each is one
                    // relay retry the attempt recorded.
                    &format!(
                        "SELECT {ATTEMPT_COLUMNS} FROM attempts WHERE session_id = ?1
                     AND root_id = ?2 ORDER BY attempt_id, seq, phase"
                    ),
                    bind![id, text],
                    |r| decode_attempt(c, &id, r),
                )?,
            }),
        };
        let history = live_segments(c, session, row.history_epoch, u64::MAX, 0, u64::MAX)?
            .ok_or_else(corrupt)?;
        let provider_state = all(
            c,
            "SELECT kind, version, epoch, covered, state FROM provider_state
             WHERE session_id = ?1 ORDER BY kind",
            bind![id],
            |r| {
                Ok(ProviderStateRow {
                    kind: text_at(r, 0)?,
                    version: u32::try_from(int_at(r, 1)?).map_err(|_| corrupt())?,
                    epoch: uint_at(r, 2)?,
                    covered: uint_at(r, 3)?,
                    state: blob_at(r, 4)?,
                })
            },
        )?;
        let commands = all(
            c,
            "SELECT command_id, op_id, record, record_len FROM commands
             WHERE session_id = ?1 ORDER BY seq, command_id",
            bind![id],
            |r| {
                Ok(CommandRow {
                    command: text_at(r, 0)?,
                    op: opt_int_at(r, 1)?.map(unsigned).transpose()?,
                    record: Body::Command(&text_at(r, 0)?)
                        .read(c, &id, r, 2)?
                        .ok_or_else(corrupt)?,
                })
            },
        )?;
        let jobs = all(
            c,
            "SELECT job, record, terminal FROM jobs WHERE session_id = ?1 ORDER BY job",
            bind![id],
            |r| {
                Ok(JobRow {
                    job: u32::try_from(int_at(r, 0)?).map_err(|_| corrupt())?,
                    record: blob_at(r, 1)?,
                    terminal: opt_blob_at(r, 2)?,
                })
            },
        )?;
        let named_state = all(
            c,
            "SELECT key, value FROM named_state WHERE session_id = ?1 ORDER BY key",
            bind![id],
            |r| Ok((text_at(r, 0)?, blob_at(r, 1)?)),
        )?;
        Ok(OpenedRows {
            session: row,
            open_root,
            history,
            provider_state,
            commands,
            jobs,
            named_state,
        })
    })
}
