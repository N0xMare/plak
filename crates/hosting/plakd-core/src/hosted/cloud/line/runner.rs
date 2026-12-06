//! The line's runner placement and its keyed effect-call journal (chapter
//! 01 §8.4). A call is claimed, with the runner instance it goes to, in a
//! committed transaction before it is sent; its answer is recorded before it
//! is acknowledged to the runner or returned to the tool. A retried call
//! therefore reads the recorded answer, or replays its key so the runner
//! returns the retained outcome and never runs it again.

use plakous::model::Digest;
use plakous::runner::protocol::{Request, RunnerFrame};

use super::super::sql::{
    Bind::{I64, Text},
    Sql, sql_i64,
};
use super::super::{LocalTimerKind, ObjectTransaction, Result};
use crate::orchestration::tree::NodeRecord;

/// The renewal timer's key.
const RENEWAL: &str = "runner";
/// Answered, consumed calls kept after their acknowledgement.
const SETTLED_CALLS_KEPT: i64 = 256;

/// Where the line's tools run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Placement {
    /// The paired runner's configured name.
    pub runner: String,
    /// The workspace root on the runner.
    pub root: String,
    /// The working directory on the runner, inside `root`.
    pub cwd: String,
}

/// Records the line's runner placement at create: the session's paired
/// runner the tree resolved from the settings template, or else the node's
/// own placement, at the node's workspace. A line without a runner has no
/// runner tools.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn record_placement<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    runner: Option<&str>,
    node: &NodeRecord,
) -> Result<()> {
    let Some(runner) = runner
        .filter(|runner| !runner.is_empty())
        .or(node.placement.runner_id.as_deref())
    else {
        return Ok(());
    };
    let (root, cwd) = match &node.placement.workspace {
        Some(workspace) => (workspace.root.clone(), workspace.cwd.clone()),
        None => (node.path.clone(), node.path.clone()),
    };
    let (Some(root), Some(cwd)) = (root.to_str(), cwd.to_str()) else {
        return Ok(());
    };
    protocol.sql().run(
        "INSERT INTO line_runner VALUES(1,?1,?2,?3)",
        &[Text(runner), Text(root), Text(cwd)],
    )?;
    Ok(())
}

/// The line's runner placement, if its node named one.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn placement<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Option<Placement>> {
    Ok(protocol.sql().optional(
        "SELECT runner,root,cwd FROM line_runner WHERE singleton=1",
        &[],
        |row| {
            Ok(Placement {
                runner: row.text(0)?.to_owned(),
                root: row.text(1)?.to_owned(),
                cwd: row.text(2)?.to_owned(),
            })
        },
    )?)
}

/// One journaled effect call.
#[derive(Clone, Debug, PartialEq)]
pub struct CallRecord {
    /// The tool call.
    pub call: String,
    /// The call's attempt.
    pub attempt: String,
    /// The request as first sent; a replay resends it under a new request ID.
    pub request: Request,
    /// The runner instance it was dispatched to.
    pub runner: String,
    /// Wall time of the claim, in Unix milliseconds.
    pub claimed_at: i64,
    /// The session's claim evidence for the effect, which recovery binds to.
    pub claim: Option<Digest>,
    /// The recorded answer.
    pub answer: Option<RunnerFrame>,
    /// Whether the runner was told it may forget the answer.
    pub acked: bool,
    /// Whether the tool returned the answer to its turn.
    pub consumed: bool,
}

const COLUMNS: &str = concat!(
    "call,attempt,request,runner,",
    sql_i64!("claimed_at"),
    ",claim,answer,",
    sql_i64!("acked"),
    ",",
    sql_i64!("consumed")
);

fn optional(
    row: &super::super::sql::Row,
    column: usize,
) -> std::result::Result<Option<String>, super::super::sql::Error> {
    Ok(if row.is_null(column)? {
        None
    } else {
        Some(row.text(column)?.to_owned())
    })
}

fn read_rows<S: Sql>(
    tx: &S,
    filter: &str,
    binds: &[super::super::sql::Bind<'_>],
) -> Result<Vec<CallRecord>> {
    let mut rows = Vec::new();
    let mut decoded = Vec::new();
    tx.visit(
        &format!("SELECT {COLUMNS} FROM line_runner_call {filter}"),
        binds,
        |row| {
            rows.push((
                row.text(0)?.to_owned(),
                row.text(1)?.to_owned(),
                row.text(2)?.to_owned(),
                row.text(3)?.to_owned(),
                row.i64(4)?,
                [optional(row, 5)?, optional(row, 6)?],
                row.i64(7)? != 0,
                row.i64(8)? != 0,
            ));
            Ok(())
        },
    )?;
    for (call, attempt, request, runner, claimed_at, [claim, answer], acked, consumed) in rows {
        decoded.push(CallRecord {
            call,
            attempt,
            request: serde_json::from_str(&request)?,
            runner,
            claimed_at,
            claim: claim
                .map(|claim| serde_json::from_str(&claim))
                .transpose()?,
            answer: answer
                .map(|answer| serde_json::from_str(&answer))
                .transpose()?,
            acked,
            consumed,
        });
    }
    Ok(decoded)
}

/// The journaled call under this key.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn call<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    call: &str,
    attempt: &str,
) -> Result<Option<CallRecord>> {
    Ok(read_rows(
        protocol.sql(),
        "WHERE call=?1 AND attempt=?2",
        &[Text(call), Text(attempt)],
    )?
    .pop())
}

/// Calls the runner may still hold: unanswered, or answered and not yet
/// acknowledged. They are the line's runner work after a reset.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn unsettled<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Vec<CallRecord>> {
    read_rows(
        protocol.sql(),
        "WHERE answer IS NULL OR acked=0 ORDER BY claimed_at",
        &[],
    )
}

/// The answered call whose answer the turn has not taken, if any: the call
/// a reset interrupted after its answer was recorded.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn unconsumed<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Vec<CallRecord>> {
    read_rows(protocol.sql(), "WHERE consumed=0 ORDER BY claimed_at", &[])
}

/// Claims a call before it is sent. A second claim of the key is refused.
///
/// # Errors
/// Returns an error if SQL fails or the key was claimed.
pub fn claim<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    call: &str,
    attempt: &str,
    request: &Request,
    runner: &str,
    claim: Option<&Digest>,
    now: i64,
) -> Result<()> {
    let claim = claim.map(serde_json::to_string).transpose()?;
    protocol.sql().run(
        "INSERT INTO line_runner_call VALUES(?1,?2,?3,?4,?5,?6,NULL,0,0)",
        &[
            Text(call),
            Text(attempt),
            Text(&serde_json::to_string(request)?),
            Text(runner),
            I64(now),
            claim.as_deref().map_or(super::super::sql::Bind::Null, Text),
        ],
    )?;
    Ok(())
}

/// Settles a call whose outcome this host can no longer learn: it was sent
/// to another runner instance, outlived the runner's retention, or a newer
/// owner holds its line. It records an unknown answer and stops being
/// runner work.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn unlearnable<S: Sql>(protocol: &ObjectTransaction<'_, S>, record: &CallRecord) -> Result<()> {
    let unknown = RunnerFrame::Expired {
        request_id: record.request.request_id.clone(),
    };
    answer(protocol, &record.call, &record.attempt, &unknown)?;
    acked(protocol, &record.call, &record.attempt)
}

/// Records the call's answer once; a later answer leaves the first.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn answer<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    call: &str,
    attempt: &str,
    answer: &RunnerFrame,
) -> Result<()> {
    protocol.sql().run(
        "UPDATE line_runner_call SET answer=?3 WHERE call=?1 AND attempt=?2 AND answer IS NULL",
        &[
            Text(call),
            Text(attempt),
            Text(&serde_json::to_string(answer)?),
        ],
    )?;
    Ok(())
}

/// Records that the runner was told it may forget the answer.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn acked<S: Sql>(protocol: &ObjectTransaction<'_, S>, call: &str, attempt: &str) -> Result<()> {
    protocol.sql().run(
        "UPDATE line_runner_call SET acked=1 WHERE call=?1 AND attempt=?2 AND answer IS NOT NULL",
        &[Text(call), Text(attempt)],
    )?;
    Ok(())
}

/// Records that the turn took the call's outcome, answered or unknown,
/// and prunes old settled calls.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn consumed<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    call: &str,
    attempt: &str,
) -> Result<()> {
    let tx = protocol.sql();
    tx.run(
        "UPDATE line_runner_call SET consumed=1 WHERE call=?1 AND attempt=?2",
        &[Text(call), Text(attempt)],
    )?;
    tx.run(
        "DELETE FROM line_runner_call WHERE consumed=1 AND acked=1 AND claimed_at <
         coalesce((SELECT claimed_at FROM line_runner_call WHERE consumed=1 AND acked=1
         ORDER BY claimed_at DESC LIMIT 1 OFFSET ?1), -9223372036854775808)",
        &[I64(SETTLED_CALLS_KEPT)],
    )?;
    Ok(())
}

/// Arms this generation's next owner renewal.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn arm_renewal<S: Sql>(protocol: &ObjectTransaction<'_, S>, at: i64) -> Result<()> {
    protocol.set_timer(LocalTimerKind::OwnerRenewal, RENEWAL, at)
}

/// Every journaled call, oldest first, for diagnostics.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn calls<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Vec<CallRecord>> {
    read_rows(protocol.sql(), "ORDER BY claimed_at", &[])
}
