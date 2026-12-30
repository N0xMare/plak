//! The line's runner placement, its keyed call journal and its frozen
//! runner facts (chapter 01 §8.4). A call is claimed, with the runner instance it goes to, in a
//! committed transaction before it is sent; its answer is recorded before it
//! is acknowledged to the runner or returned to the tool. A retried call
//! therefore reads the recorded answer, or replays its key so the runner
//! returns the retained outcome and never runs it again.

use plakous::model::Digest;
use plakous::runner::protocol::{LineOwner, Operation, Request, RunnerFrame};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::super::runner::RunnerRoute;
use super::super::sql::{
    Bind::{self, Blob, I64, Null, Text},
    Row, Sql, sql_i64,
};
use super::super::tree::LineControl;
use super::super::{Error, LocalTimerKind, ObjectTransaction, Result};
use crate::orchestration::tree::NodeRecord;

/// The renewal timer's key.
const RENEWAL: &str = "runner";
/// The job watch timer's key.
const JOB_WATCH: &str = "jobs";
/// Woken job numbers kept.
const WOKEN_KEPT: usize = 256;
/// Answered, consumed calls kept after their acknowledgement.
const SETTLED_CALLS_KEPT: i64 = 256;
/// A journaled request or answer up to this many bytes is kept whole in its
/// `line_runner_effect` column. A larger one, up to the runner frame bound,
/// is kept whole in `line_runner_part` only while its call is unsettled; its
/// column holds a stand-in, the request without its payload or a `Spent`
/// answer, which is all a settled call keeps.
const INLINE_BYTES: usize = 16 * 1024;
/// The size of one `line_runner_part`, well under the platform's value
/// bound.
const PART_BYTES: usize = 1 << 20;
/// The `line_runner_part` slot of a request.
const REQUEST: &str = "request";
/// The `line_runner_part` slot of an answer.
const ANSWER: &str = "answer";

/// Where the line's tools run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Placement {
    /// The paired runner's configured name.
    pub runner: String,
    /// The workspace root on the runner.
    pub root: String,
    /// The working directory on the runner, inside `root`.
    pub cwd: String,
    /// The stable runner id the node was placed on, from the line's stored
    /// create; `None` only for a line with no stored create.
    pub machine: Option<String>,
}

impl Placement {
    /// Whether `route` still reaches the machine the node was placed on: a
    /// runner name re-paired to another machine is refused.
    #[must_use]
    pub fn admits(&self, route: &RunnerRoute) -> bool {
        self.machine.as_deref().is_none_or(|machine| {
            route
                .pin
                .as_ref()
                .is_some_and(|pin| pin.machine_id == machine)
        })
    }
}

/// Records the line's runner placement at create: the paired runner name
/// the tree resolved for the node, at the node's workspace. A node with no
/// resolved runner or no recorded runner id has no runner tools.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn record_placement<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    runner: Option<&str>,
    node: &NodeRecord,
) -> Result<()> {
    let Some(runner) = runner.filter(|runner| !runner.is_empty()) else {
        return Ok(());
    };
    if node.placement.runner_id.is_none() {
        return Ok(());
    }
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
    super::singleton(
        protocol.sql(),
        "SELECT r.runner,r.root,r.cwd,s.request FROM line_runner r
         LEFT JOIN line_state s ON s.singleton=1 WHERE r.singleton=1",
        |row| {
            let machine = if row.is_null(3)? {
                None
            } else {
                let Ok(LineControl::Create { node, .. }) = serde_json::from_str(row.text(3)?)
                else {
                    return Err(Error::Protocol("stored line create is unreadable"));
                };
                // A stored create without a runner id names no machine a route can match.
                Some(node.placement.runner_id.unwrap_or_default())
            };
            Ok(Placement {
                runner: row.text(0)?.to_owned(),
                root: row.text(1)?.to_owned(),
                cwd: row.text(2)?.to_owned(),
                machine,
            })
        },
    )
}

/// One journaled call's key: the tool call and its attempt, or `control`
/// and the control ID for an owner control, and the verb, since one tool
/// call may run several operations (a start, then writes to what it
/// started).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Key<'a> {
    /// The tool call, or [`CONTROL`].
    pub call: &'a str,
    /// The call's attempt, or the control ID.
    pub attempt: &'a str,
    /// The runner verb.
    pub verb: &'a str,
}

/// The `call` of a journaled owner control.
pub const CONTROL: &str = "control";

/// One journaled keyed call.
#[derive(Clone, Debug, PartialEq)]
pub struct CallRecord {
    /// The tool call, or [`CONTROL`].
    pub call: String,
    /// The call's attempt, or the control ID.
    pub attempt: String,
    /// The runner verb.
    pub verb: String,
    /// The request as first sent; a replay resends it under a new request ID.
    pub request: Request,
    /// The runner instance it was dispatched to.
    pub runner: String,
    /// Wall time of the claim, in Unix milliseconds.
    pub claimed_at: i64,
    /// The recorded answer.
    pub answer: Option<RunnerFrame>,
    /// Whether the runner was told it may forget the answer.
    pub acked: bool,
    /// Whether the tool returned the answer to its turn.
    pub consumed: bool,
    /// The session's claim evidence for the tool call's effect, which
    /// recovery offers back; `None` for a control or an unclaimed call.
    pub claim: Option<Digest>,
}

impl CallRecord {
    /// The record's key.
    #[must_use]
    pub fn key(&self) -> Key<'_> {
        Key {
            call: &self.call,
            attempt: &self.attempt,
            verb: &self.verb,
        }
    }
}

const COLUMNS: &str = concat!(
    "call,attempt,verb,request,runner,",
    sql_i64!("claimed_at"),
    ",answer,",
    sql_i64!("acked"),
    ",",
    sql_i64!("consumed"),
    ",claim"
);

fn optional_json<T: DeserializeOwned>(row: &Row, column: usize) -> Result<Option<T>> {
    Ok(if row.is_null(column)? {
        None
    } else {
        Some(serde_json::from_str(row.text(column)?)?)
    })
}

fn encode_optional(value: Option<&impl Serialize>) -> Result<Option<String>> {
    Ok(value.map(serde_json::to_string).transpose()?)
}

/// Whether a read reassembles large requests and answers from their parts.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Payloads {
    /// Each call as sent and answered.
    Whole,
    /// Each call's column: whole when small, else its stand-in.
    Heads,
}

fn read_rows<S: Sql>(
    tx: &S,
    filter: &str,
    binds: &[Bind<'_>],
    payloads: Payloads,
) -> Result<Vec<CallRecord>> {
    // Whole reads select a single key. Keep each part in its own SQL row
    // so a large payload never exceeds the platform's value limit.
    let mut rows = Vec::new();
    let mut request = Vec::new();
    let mut answer = Vec::new();
    let statement = match payloads {
        Payloads::Heads => format!("SELECT {COLUMNS} FROM line_runner_effect {filter}"),
        Payloads::Whole => format!("SELECT {COLUMNS}, NULL AS slot, NULL AS part, NULL AS bytes FROM line_runner_effect {filter}
            UNION ALL SELECT NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,slot,printf('%016x',part),bytes FROM line_runner_part {filter} ORDER BY slot,part"),
    };
    tx.visit(&statement, binds, |row| {
        if payloads == Payloads::Heads || row.is_null(10)? {
            rows.push(row.clone());
        } else {
            let bytes = match row.text(10)? {
                REQUEST => &mut request,
                ANSWER => &mut answer,
                _ => return Err(super::super::sql::Error::Shape),
            };
            bytes.extend_from_slice(row.blob(12)?);
        }
        Ok(())
    })?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in rows {
        let key = Key {
            call: row.text(0)?,
            attempt: row.text(1)?,
            verb: row.text(2)?,
        };
        decoded.push(CallRecord {
            call: key.call.to_owned(),
            attempt: key.attempt.to_owned(),
            verb: key.verb.to_owned(),
            request: read_payload(row.text(3)?, &request)?,
            runner: row.text(4)?.to_owned(),
            claimed_at: row.i64(5)?,
            answer: if row.is_null(6)? {
                None
            } else {
                Some(read_payload(row.text(6)?, &answer)?)
            },
            acked: row.i64(7)? != 0,
            consumed: row.i64(8)? != 0,
            claim: optional_json(&row, 9)?,
        });
    }
    Ok(decoded)
}

/// The request a large request's column holds: itself without its payload,
/// which keeps its key, class and digest.
fn request_head(request: &Request) -> Request {
    Request {
        request_id: request.request_id.clone(),
        class: request.class.clone(),
        owner: request.owner.clone(),
        deadline_ms: request.deadline_ms,
        digest: request.digest.clone(),
        replay: request.replay,
        age_ms: request.age_ms,
        operation: Operation {
            verb: request.operation.verb.clone(),
            payload: Value::Null,
        },
    }
}

/// The answer a large answer's column holds: what a replay of the settled
/// call returns once the whole answer is dropped.
fn answer_head(answer: &RunnerFrame) -> RunnerFrame {
    let request_id = match answer {
        RunnerFrame::Result { request_id, .. } | RunnerFrame::Error { request_id, .. } => {
            request_id.clone()
        }
        _ => String::new(),
    };
    RunnerFrame::Spent { request_id }
}

/// The inline column and, only for a stand-in, the full JSON to split.
fn encode_payload<T: Serialize>(value: &T, head: fn(&T) -> T) -> Result<(String, Option<String>)> {
    let json = serde_json::to_string(value)?;
    if json.len() > INLINE_BYTES {
        Ok((serde_json::to_string(&head(value))?, Some(json)))
    } else {
        Ok((json, None))
    }
}

fn write_parts<S: Sql>(tx: &S, key: Key<'_>, slot: &str, parts: Option<&str>) -> Result<()> {
    let Some(json) = parts else { return Ok(()) };
    let [call, attempt, verb] = key_binds(key);
    for (part, bytes) in json.as_bytes().chunks(PART_BYTES).enumerate() {
        let part = i64::try_from(part).map_err(|_| Error::Protocol("too many call parts"))?;
        tx.run(
            "INSERT INTO line_runner_part VALUES(?1,?2,?3,?4,?5,?6)",
            &[call, attempt, verb, Text(slot), I64(part), Blob(bytes)],
        )?;
    }
    Ok(())
}

fn read_payload<T: DeserializeOwned>(column: &str, parts: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(if parts.is_empty() {
        column.as_bytes()
    } else {
        parts
    })?)
}

fn drop_key_parts(tx: &impl Sql, key: Key<'_>) -> Result<()> {
    tx.run("DELETE FROM line_runner_part WHERE call=?1 AND attempt=?2 AND verb=?3
        AND EXISTS(SELECT 1 FROM line_runner_effect WHERE call=?1 AND attempt=?2 AND verb=?3 AND consumed=1 AND acked=1)", &key_binds(key))?;
    Ok(())
}

/// Drops the parts of settled and pruned calls: nothing reads them again.
fn drop_settled_parts<S: Sql>(tx: &S) -> Result<()> {
    tx.run(
        "DELETE FROM line_runner_part WHERE NOT EXISTS(SELECT 1 FROM line_runner_effect e
         WHERE e.call=line_runner_part.call AND e.attempt=line_runner_part.attempt
         AND e.verb=line_runner_part.verb AND NOT (e.consumed=1 AND e.acked=1))",
        &[],
    )?;
    Ok(())
}

const WHERE_KEY: &str = "WHERE call=?1 AND attempt=?2 AND verb=?3";

fn key_binds(key: Key<'_>) -> [Bind<'_>; 3] {
    [Text(key.call), Text(key.attempt), Text(key.verb)]
}

/// The journaled call under this key, whole: the request as sent and the
/// recorded answer. A settled call's large request or answer is its
/// stand-in, so a replay of its key returns `Spent`.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn call<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    key: Key<'_>,
) -> Result<Option<CallRecord>> {
    Ok(read_rows(protocol.sql(), WHERE_KEY, &key_binds(key), Payloads::Whole)?.pop())
}

/// The journaled call under this key with a large request or answer as its
/// stand-in, for a caller that reads only its key and state.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn call_head<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    key: Key<'_>,
) -> Result<Option<CallRecord>> {
    Ok(read_rows(protocol.sql(), WHERE_KEY, &key_binds(key), Payloads::Heads)?.pop())
}

/// Calls the runner may still hold: unanswered, or answered and not yet
/// acknowledged. They are the line's runner work after a reset. A large
/// request or answer is its stand-in; [`call`] reads one whole.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn unsettled<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Vec<CallRecord>> {
    read_rows(
        protocol.sql(),
        "WHERE answer IS NULL OR acked=0 ORDER BY claimed_at",
        &[],
        Payloads::Heads,
    )
}

/// Calls no turn has taken, oldest first: what recovery finalizes. A large
/// request or answer is its stand-in; [`call`] reads one whole.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn untaken<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Vec<CallRecord>> {
    read_rows(
        protocol.sql(),
        "WHERE consumed=0 ORDER BY claimed_at",
        &[],
        Payloads::Heads,
    )
}

/// Claims a call before it is sent, with the session's claim evidence for
/// its tool call's effect. A second claim of the key is refused.
///
/// # Errors
/// Returns an error if SQL fails or the key was claimed.
pub fn claim<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    key: Key<'_>,
    request: &Request,
    runner: &str,
    now: i64,
    evidence: Option<Digest>,
) -> Result<()> {
    let evidence = encode_optional(evidence.as_ref())?;
    let (column, parts) = encode_payload(request, request_head)?;
    let [call, attempt, verb] = key_binds(key);
    protocol.sql().run(
        "INSERT INTO line_runner_effect VALUES(?1,?2,?3,?4,?5,?6,NULL,0,0,?7)",
        &[
            call,
            attempt,
            verb,
            Text(&column),
            Text(runner),
            I64(now),
            evidence.as_deref().map_or(Null, Text),
        ],
    )?;
    write_parts(protocol.sql(), key, REQUEST, parts.as_deref())
}

/// Replaces a claimed call's claim evidence with that of the session
/// operation sending it again under its key.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn reclaim<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    key: Key<'_>,
    evidence: Digest,
) -> Result<()> {
    let evidence = serde_json::to_string(&evidence)?;
    let [call, attempt, verb] = key_binds(key);
    protocol.sql().run(
        "UPDATE line_runner_effect SET claim=?4 WHERE call=?1 AND attempt=?2 AND verb=?3",
        &[call, attempt, verb, Text(&evidence)],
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
    answer(protocol, record.key(), &unknown)?;
    acked(protocol, record.key())
}

/// Records the call's answer once; a later answer leaves the first.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn answer<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    key: Key<'_>,
    answer: &RunnerFrame,
) -> Result<()> {
    let (column, parts) = encode_payload(answer, answer_head)?;
    let [call, attempt, verb] = key_binds(key);
    let recorded = protocol.sql().run(
        "UPDATE line_runner_effect SET answer=?4 WHERE call=?1 AND attempt=?2 AND verb=?3
         AND answer IS NULL",
        &[call, attempt, verb, Text(&column)],
    )?;
    if recorded == 0 {
        return Ok(());
    }
    write_parts(protocol.sql(), key, ANSWER, parts.as_deref())
}

/// Records that the runner was told it may forget the answer.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn acked<S: Sql>(protocol: &ObjectTransaction<'_, S>, key: Key<'_>) -> Result<()> {
    protocol.sql().run(
        "UPDATE line_runner_effect SET acked=1 WHERE call=?1 AND attempt=?2 AND verb=?3
         AND answer IS NOT NULL",
        &key_binds(key),
    )?;
    drop_key_parts(protocol.sql(), key)
}

/// Records that the turn took the call's outcome, answered or unknown,
/// and prunes old settled calls.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn consumed<S: Sql>(protocol: &ObjectTransaction<'_, S>, key: Key<'_>) -> Result<()> {
    protocol.sql().run(
        "UPDATE line_runner_effect SET consumed=1 WHERE call=?1 AND attempt=?2 AND verb=?3",
        &key_binds(key),
    )?;
    drop_key_parts(protocol.sql(), key)?;
    prune(protocol)
}

/// Records that recovery finalized every call the turn had not taken: an
/// answer that arrives later reaches the model as a steer.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn consume_all<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<()> {
    protocol.sql().run(
        "UPDATE line_runner_effect SET consumed=1 WHERE consumed=0",
        &[],
    )?;
    drop_settled_parts(protocol.sql())?;
    prune(protocol)
}

fn prune<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<()> {
    protocol.sql().run(
        "DELETE FROM line_runner_effect WHERE consumed=1 AND acked=1 AND claimed_at <
         coalesce((SELECT claimed_at FROM line_runner_effect WHERE consumed=1 AND acked=1
         ORDER BY claimed_at DESC LIMIT 1 OFFSET ?1), -9223372036854775808)",
        &[I64(SETTLED_CALLS_KEPT)],
    )?;
    Ok(())
}

pub(super) fn busy<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<bool> {
    Ok(
        super::state(protocol)?.is_some_and(|state| state.turn.is_some())
            || protocol
                .sql()
                .optional(
                    "SELECT call FROM line_runner_effect WHERE answer IS NULL OR acked=0 LIMIT 1",
                    &[],
                    |_| Ok(()),
                )?
                .is_some()
            || !host(protocol)?.watched.is_empty(),
    )
}

/// Arms this generation's next owner renewal.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn arm_renewal<S: Sql>(protocol: &ObjectTransaction<'_, S>, at: i64) -> Result<()> {
    protocol.arm_earlier(LocalTimerKind::OwnerRenewal, RENEWAL, at)
}

/// What the line froze about its runner and still needs across activations.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostRecord {
    /// The runner's hello descriptor, frozen at the line's first configure.
    pub descriptor: Option<Value>,
    /// The prompt sources discovered on the runner, frozen with it.
    pub sources: Option<Value>,
    /// The owner the runner last accepted for this line.
    pub accepted: Option<LineOwner>,
    /// Jobs running when the line last settled a turn, which the job watch
    /// waits on.
    pub watched: Vec<u32>,
    /// Jobs whose terminal already woke the line.
    pub woken: Vec<u32>,
    /// The job watch's current delay, in milliseconds; zero when unarmed.
    pub watch_ms: i64,
    /// When the line last armed the watch for its running jobs, in Unix
    /// milliseconds; zero when unknown.
    pub watch_since: i64,
    /// Consecutive job watch alarms whose runner read failed.
    pub watch_failures: i64,
    /// The user stopped processes whose ends the line has yet to read.
    pub user_stopped: bool,
}

/// The `line_instruction` marker row noting that the user stopped processes
/// whose ends have not yet been read from the runner. Follows the same
/// zero-schema-bump pattern as `RECOVERING` (`"line-recover"`): no turn
/// command has this id, older hosts ignore unknown `line_instruction` keys,
/// and `line_runner_host.woken` stays a pure list of real job numbers.
const USER_STOPPED: &str = "line-user-stop";

/// The line's frozen runner facts.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn host<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<HostRecord> {
    let mut record = super::singleton(
        protocol.sql(),
        concat!(
            "SELECT descriptor,sources,accepted,watched,woken,",
            sql_i64!("watch_ms"),
            ",",
            sql_i64!("watch_since"),
            ",",
            sql_i64!("watch_failures"),
            " FROM line_runner_host WHERE singleton=1"
        ),
        |row| {
            Ok(HostRecord {
                descriptor: optional_json(row, 0)?,
                sources: optional_json(row, 1)?,
                accepted: optional_json(row, 2)?,
                watched: serde_json::from_str(row.text(3)?)?,
                woken: serde_json::from_str(row.text(4)?)?,
                watch_ms: row.i64(5)?,
                watch_since: row.i64(6)?,
                watch_failures: row.i64(7)?,
                user_stopped: false,
            })
        },
    )?
    .unwrap_or_default();
    record.user_stopped = protocol
        .sql()
        .optional(
            "SELECT command FROM line_instruction WHERE command=?1",
            &[Text(USER_STOPPED)],
            |_| Ok(()),
        )?
        .is_some();
    Ok(record)
}

/// Records the line's frozen runner facts.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn set_host<S: Sql>(protocol: &ObjectTransaction<'_, S>, record: &HostRecord) -> Result<()> {
    let descriptor = encode_optional(record.descriptor.as_ref())?;
    let sources = encode_optional(record.sources.as_ref())?;
    let accepted = encode_optional(record.accepted.as_ref())?;
    // Bounded: only the newest terminals can still be unacknowledged.
    let start = record.woken.len().saturating_sub(WOKEN_KEPT);
    let woken = serde_json::to_string(&record.woken[start..])?;
    let watched = serde_json::to_string(&record.watched)?;
    let tx = protocol.sql();
    tx.run(
        "INSERT OR REPLACE INTO line_runner_host VALUES(1,?1,?2,?3,?4,?5,?6,?7,?8)",
        &[
            descriptor.as_deref().map_or(Null, Text),
            sources.as_deref().map_or(Null, Text),
            accepted.as_deref().map_or(Null, Text),
            Text(&watched),
            Text(&woken),
            I64(record.watch_ms),
            I64(record.watch_since),
            I64(record.watch_failures),
        ],
    )?;
    if record.user_stopped {
        tx.run(
            "INSERT OR IGNORE INTO line_instruction VALUES(?1)",
            &[Text(USER_STOPPED)],
        )?;
    } else {
        tx.run(
            "DELETE FROM line_instruction WHERE command=?1",
            &[Text(USER_STOPPED)],
        )?;
    }
    Ok(())
}

/// Arms the job watch at `at`, or leaves it at an earlier time.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn arm_job_watch<S: Sql>(protocol: &ObjectTransaction<'_, S>, at: i64) -> Result<()> {
    protocol.arm_earlier(LocalTimerKind::JobWatch, JOB_WATCH, at)
}

/// Every journaled call, oldest first, for diagnostics. A large request or
/// answer is its stand-in.
///
/// # Errors
/// Returns an error if SQL fails or a row does not decode.
pub fn calls<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Vec<CallRecord>> {
    read_rows(protocol.sql(), "ORDER BY claimed_at", &[], Payloads::Heads)
}
