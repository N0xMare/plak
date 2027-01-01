//! The hosted line object: commands from its tree, the line's committed
//! state, and the committed feed it publishes back through the outbox.
//!
//! Every transition here is one synchronous local transaction. The actor in
//! [`actor`] drives the facade session between transactions and records each
//! durable step before acting on the next one. Message bodies are the
//! tree contracts in [`super::tree`].

pub mod actor;
pub mod cell_heap;
pub mod codemode;
pub mod composition;
pub mod construct;
pub mod history;
pub mod jobs;
pub mod link;
pub mod ops;
pub mod policy;
mod routes;
pub mod runner;
pub mod setup;
pub mod sources;
pub mod tools;
pub mod topology;

use plakous::sessions::feed::{FeedChange, FeedFact, FeedRecord, FeedSeq, FeedTurnOutcome};
use std::collections::BTreeMap;

use plakd_wire_types::notice_remedy::AccountTarget;
use plakd_wire_types::topology::AttemptId;
use plakd_wire_types::v14::{TimingPhase, TurnMark, TurnTiming};
use plakous::model::{HistorySegment, ModelId};
use plakous::sessions::{
    AgentSessions, PortableJobNotice, PortableSessionHistory, SessionLocator, SessionOperationId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sql::{
    Bind::{I64, Null, Text},
    Row, SchemaStep, Sql, sql_i64,
};
use super::tree::{
    CreatedLine, FactsGap, HeldInput, HistorySeed, HoldOutcome, LineControl, LineFacts,
    MAX_LINE_FACT_ANSWERS, MAX_LINE_FACT_NESTED, MAX_LINE_FACT_READS, MAX_LINE_FACT_RECORDS,
    MAX_LINE_NOTICES, MovedSession, NestedCallFact, TopologyCall, TopologyReply, TopologyTool,
    TreeRequest, UnfinishedReply,
};
use super::{
    Delivery, Envelope, Error, Expectations, LocalTimerKind, Object, ObjectTransaction, Receipt,
    Result, RevisionCodec, Settlement, Timer,
};
use crate::hosted::product::{CommandEffect, EffectOutcome, QueueStep, line_object};
use crate::hosted::sessions::projector::{
    ProjectorReads as _, ReadCache, SubmissionKind, plan_reads,
};
use crate::hosted::sessions::{MAX_PENDING_PROMPTS, MAX_PENDING_QUEUE_BYTES, MAX_PROMPT_BYTES};
use crate::orchestration::protocol::TopologyErrorCode;
use crate::orchestration::tree::tool_surface::ToolContract;
use crate::orchestration::tree::{AgentCommandKind, NodeLineId};
use plakd_wire_types::topology::Tier;
use plakous::agent::CommandId;
use plakous::model::TextBlock;

/// Revision of the line's message bodies.
pub const LINE_REVISION: u32 = 1;
/// Oldest line storage revision this build reads in place (the SQLite-only
/// format cut floor); a line stored at an earlier revision is refused.
pub const OLDEST_LINE_STORE_REVISION: u64 = 10;
/// Revision of the line's storage written on create and in-place migration.
pub const LINE_STORE_REVISION: u64 = 10;
/// Highest line storage revision this build reads in place.
pub const READABLE_LINE_STORE_REVISION: u64 = LINE_STORE_REVISION;
/// Reserve space for the serialization envelope below the 32 MiB RPC cap.
pub const HISTORY_RPC_BYTES: usize = 32 * 1024 * 1024 - 1024;
/// The single drive timer's key.
const DRIVE: &str = "line";
/// The `line_instruction` row of an open line whose recovery is not done. No
/// turn has this command, so a build that does not know the row ignores it.
const RECOVERING: &str = "line-recover";
/// The `line_instruction` row of a line holding or held for an in-place
/// build-upgrade continuation (rather than an account move). Uses the same
/// zero-schema-bump pattern as [`RECOVERING`].
const HOLDING_UPGRADE: &str = "line-hold-upgrade";
/// The command id prefix of mail from the user that joins a running turn:
/// `user-mail:<message>:<turn>`.
pub(crate) const USER_MAIL: &str = "user-mail:";
/// How often an unsettled line wakes to keep its work alive or retry it.
pub const DRIVE_INTERVAL_MS: i64 = 20_000;
/// First redelivery delay for a newly queued fact.
pub const FIRST_RETRY_MS: i64 = 2_000;
/// Settled turns kept to answer interrupts and resent commands.
const SETTLED_TURNS_KEPT: i64 = 64;
/// Settled manual compactions kept to answer a resent request.
const SETTLED_COMPACTIONS_KEPT: i64 = 8;
/// Feed records per facts message: the tree's per-message record limit.
pub const FACTS_RECORDS: usize = MAX_LINE_FACT_RECORDS;
/// Serialized bytes per facts message, below the SQL row budget. A batch
/// splits early only when its records and reads would exceed it.
const FACTS_BYTES: usize = 1536 * 1024;

/// The line's protocol revisions.
#[must_use]
pub const fn codec() -> RevisionCodec {
    RevisionCodec::initial(LINE_REVISION)
}

/// The model route a line runs, taken from its tree node, and the
/// settings inputs the tree recorded at create.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LineBinding {
    /// Exact gateway account.
    pub account: String,
    /// Exact model literal on the account's route.
    pub model: String,
    /// Home's settings revision the tree was created under.
    pub settings_revision: u64,
    /// Settings template the line binds from, if any.
    pub template: Option<String>,
    /// The session's paired runner name.
    pub runner: Option<String>,
    /// Whether the line serves a spawned child rather than the root.
    pub spawned_child: bool,
    /// Reasoning effort named by the node's binding.
    pub effort: Option<String>,
    /// Profile override on a root line, absent on legacy creates.
    pub composition: Option<plakd_wire_types::CompositionSelection>,
    /// The node's occupancy tier: a `read_only` or `execute` node cannot
    /// write files through the coding tools.
    pub tier: Tier,
    /// Granted topology tools; the owning tree executes them.
    pub tools: Vec<ToolContract>,
    /// The line's tree and agent, as the gateway audit records its relays.
    pub label: String,
}

impl LineBinding {
    fn from_create(tree: &str, account: String, model: String, request: &str) -> Result<Self> {
        let Ok(LineControl::Create {
            node,
            composition,
            settings_revision,
            template,
            runner,
            tools,
            ..
        }) = serde_json::from_str::<LineControl>(request)
        else {
            return Err(Error::Protocol("stored line create is unreadable"));
        };
        Ok(Self {
            account,
            model,
            settings_revision,
            template,
            runner,
            spawned_child: node.parent_agent_id.is_some(),
            effort: node.effort,
            composition,
            tier: node.tier,
            tools,
            label: format!("{tree}/agent:{}", node.agent_id),
        })
    }
}

/// The fields that identify a create. A repeated create must match them
/// exactly; node status and other mutable tree fields are not compared.
fn create_identity(control: &LineControl) -> Option<impl PartialEq + '_> {
    let LineControl::Create {
        line,
        composition,
        operation_id,
        node,
        home_id,
        settings_revision,
        seed,
        template,
        runner,
        tools,
        ..
    } = control
    else {
        return None;
    };
    Some((
        line,
        composition,
        operation_id,
        (&node.agent_id, &node.attempt_id),
        (&node.account, &node.tuple_id, &node.effort),
        home_id,
        settings_revision,
        seed,
        template,
        runner,
        tools,
    ))
}

/// Line lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// Accepting turns.
    Open,
    /// Settling for this account move of the session, before the line tells
    /// the tree that it stands still.
    Holding(u64),
    /// Standing still for that move, until it is released or retired.
    Held(u64),
    /// Settling the running turn before release.
    Closing,
    /// Released.
    Closed,
    /// The recorded seed could not be installed; nothing was created.
    SeedRefused,
    /// The line could not start or reopen its session within its bound;
    /// the tree was told and holds the node for recovery.
    Refused,
}

impl Phase {
    fn name(self) -> String {
        match self {
            Self::Holding(move_no) => return format!("holding:{move_no}"),
            Self::Held(move_no) => return format!("held:{move_no}"),
            Self::Open => "open",
            Self::Closing => "closing",
            Self::Closed => "closed",
            Self::SeedRefused => "seed_refused",
            Self::Refused => "refused",
        }
        .to_owned()
    }

    fn parse(name: &str) -> Result<Self> {
        if let Some((held, move_no)) = name.split_once(':')
            && let Ok(move_no) = move_no.parse()
        {
            match held {
                "holding" => return Ok(Self::Holding(move_no)),
                "held" => return Ok(Self::Held(move_no)),
                _ => {}
            }
        }
        match name {
            "open" => Ok(Self::Open),
            "closing" => Ok(Self::Closing),
            "closed" => Ok(Self::Closed),
            "seed_refused" => Ok(Self::SeedRefused),
            "refused" => Ok(Self::Refused),
            _ => Err(Error::Protocol("unknown line phase")),
        }
    }
}

/// The admitted, unsettled turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveTurn {
    /// The tree's runtime command ID.
    pub command: String,
    /// User text.
    pub text: String,
    /// Runtime turn, once the runtime acknowledged the start.
    pub turn: Option<String>,
    /// Whether cancellation was requested.
    pub interrupt: bool,
    /// The published feed fact that names this command, if any.
    pub fact: Option<TurnFact>,
    /// A host-authored instruction (a root wake or a child's corrective
    /// round), started as an instruction rather than operator input.
    pub instruction: bool,
    /// A queued follow-up the paused drain holds until the operator resumes
    /// it: not started and not admitted while the pause stood.
    pub held: bool,
}

/// A published feed fact naming the active command. A turn settles only on
/// one of these, never on a refusal the runtime did not record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnFact {
    /// `CommandRejected`: nothing was admitted.
    Rejected,
    /// `TurnTerminal`: the admitted turn's single terminal.
    Terminal,
}

impl TurnFact {
    const fn name(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::Terminal => "terminal",
        }
    }

    fn parse(name: &str) -> Result<Self> {
        match name {
            "rejected" => Ok(Self::Rejected),
            "terminal" => Ok(Self::Terminal),
            _ => Err(Error::Protocol("unknown turn fact")),
        }
    }
}

/// The committed line state the actor works from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LineState {
    /// Owning tree object.
    pub tree: String,
    /// This line.
    pub line: NodeLineId,
    /// Facade create identity.
    pub operation: String,
    /// The attempt this line serves; roots have none.
    pub attempt: Option<AttemptId>,
    /// Model route.
    pub binding: LineBinding,
    /// Genesis locator, derived from the create identity.
    pub genesis: SessionLocator,
    /// The recorded source of a seeded fork or rebind.
    pub seed: Option<HistorySeed>,
    /// Whether the facade create committed.
    pub created: bool,
    /// Published head.
    pub head: SessionLocator,
    /// Last published feed sequence.
    pub feed_seq: u64,
    /// Lifecycle.
    pub phase: Phase,
    /// Whether a recovery still has to reopen the open line's session and tell
    /// the tree.
    pub recovering: bool,
    /// Unsettled turn.
    pub turn: Option<ActiveTurn>,
    /// The operation of a requested manual compaction that has no outcome.
    pub compaction: Option<String>,
    /// Whether queued follow-ups wait for the operator's resume.
    pub paused: bool,
}

impl LineState {
    /// Whether the line has work that must resume after a reset.
    #[must_use]
    pub fn unsettled(&self) -> bool {
        match self.phase {
            Phase::Open => {
                // The tree learns of the line from its first record.
                !self.created
                    || self.feed_seq == 0
                    || self.recovering
                    || self.turn.as_ref().is_some_and(|turn| !turn.held)
                    || self.compaction.is_some()
            }
            Phase::Closing | Phase::Holding(_) => true,
            Phase::Held(_) | Phase::Closed | Phase::SeedRefused | Phase::Refused => false,
        }
    }

    /// Whether the line's session was created and nothing runs or starts on it.
    /// A turn whose end is recorded only waits to be settled.
    #[must_use]
    pub fn idle(&self) -> bool {
        let ended = |turn: &ActiveTurn| turn.held || turn.fact.is_some();
        self.phase == Phase::Open
            && self.created
            && self.compaction.is_none()
            && self.turn.as_ref().is_none_or(ended)
    }

    /// What the line's own feed sequences are added to where the tree and
    /// Home read them: a line that took over a session goes on from there.
    #[must_use]
    pub fn feed_base(&self) -> u64 {
        self.moved().map_or(0, |moved| moved.feed_base)
    }

    fn moved(&self) -> Option<&MovedSession> {
        self.seed.as_ref()?.moved.as_ref()
    }
}

/// Every line table. `line_topology`'s `command` names the turn whose
/// model call a receipt answers, and is null for a Code Mode cell's nested
/// call: a model call's receipt is reaped when its turn settles, a cell's
/// once the cell stored its answer, and every one when the line closes.
/// `line_queue` keeps a queued follow-up's revision once an operator changed
/// it (absent means 1); `line_drain` holds a row while queued follow-ups
/// wait for the operator, naming a fresh prompt admitted ahead of them.
/// `line_runner_part` keeps the ordered parts of an unsettled call's large
/// request or answer, whose `line_runner_effect` column holds its stand-in.
/// `line_composition` and `line_mcp` freeze what a line resolved when it was
/// first built, `line_code_cells` keeps the Code Mode cell session's
/// records, and `line_delivery_retry` the consecutive failed outbox
/// deliveries, so the redelivery backoff outlives an activation.
const SCHEMA: &[(&str, &str)] = &[
    (
        "line_state",
        "CREATE TABLE line_state(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), tree TEXT NOT NULL, line TEXT NOT NULL,
        operation TEXT NOT NULL, attempt TEXT, account TEXT NOT NULL, model TEXT NOT NULL,
        genesis TEXT NOT NULL, seed TEXT, request TEXT NOT NULL, created INTEGER NOT NULL,
        head TEXT NOT NULL,
        feed_seq INTEGER NOT NULL, phase TEXT NOT NULL)",
    ),
    (
        "line_wait",
        "CREATE TABLE line_wait(
        call TEXT PRIMARY KEY, result TEXT NOT NULL) WITHOUT ROWID",
    ),
    (
        "line_failure",
        "CREATE TABLE line_failure(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), count INTEGER NOT NULL)",
    ),
    (
        "line_configure_retry",
        "CREATE TABLE line_configure_retry(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), attempts INTEGER NOT NULL,
        not_before INTEGER NOT NULL)",
    ),
    (
        "line_turn",
        "CREATE TABLE line_turn(
        command TEXT PRIMARY KEY, ord INTEGER NOT NULL UNIQUE, text TEXT NOT NULL,
        turn TEXT, interrupt INTEGER NOT NULL, fact TEXT, settled INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "line_command",
        "CREATE TABLE line_command(
        command TEXT PRIMARY KEY, text_sha TEXT NOT NULL) WITHOUT ROWID",
    ),
    (
        "line_topology",
        "CREATE TABLE line_topology(
        call TEXT PRIMARY KEY, reply TEXT, command TEXT) WITHOUT ROWID",
    ),
    (
        "line_runner",
        "CREATE TABLE line_runner(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), runner TEXT NOT NULL,
        root TEXT NOT NULL, cwd TEXT NOT NULL)",
    ),
    (
        "line_steer",
        "CREATE TABLE line_steer(
        command TEXT PRIMARY KEY, ord INTEGER NOT NULL UNIQUE, target_turn TEXT NOT NULL,
        text TEXT NOT NULL, applied INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "line_queue",
        "CREATE TABLE line_queue(
        command TEXT PRIMARY KEY, revision INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "line_compact",
        "CREATE TABLE line_compact(
        operation TEXT PRIMARY KEY, ord INTEGER NOT NULL UNIQUE, source TEXT,
        outcome TEXT) WITHOUT ROWID",
    ),
    (
        "line_drain",
        "CREATE TABLE line_drain(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), admit TEXT)",
    ),
    (
        "line_instruction",
        "CREATE TABLE line_instruction(command TEXT PRIMARY KEY) WITHOUT ROWID",
    ),
    (
        "line_runner_effect",
        "CREATE TABLE line_runner_effect(
        call TEXT NOT NULL, attempt TEXT NOT NULL, verb TEXT NOT NULL, request TEXT NOT NULL,
        runner TEXT NOT NULL, claimed_at INTEGER NOT NULL, answer TEXT, acked INTEGER NOT NULL,
        consumed INTEGER NOT NULL, claim TEXT, PRIMARY KEY(call,attempt,verb)) WITHOUT ROWID",
    ),
    (
        "line_runner_host",
        "CREATE TABLE line_runner_host(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), descriptor TEXT, sources TEXT,
        accepted TEXT, watched TEXT NOT NULL, woken TEXT NOT NULL, watch_ms INTEGER NOT NULL,
        watch_since INTEGER NOT NULL, watch_failures INTEGER NOT NULL)",
    ),
    (
        "line_runner_part",
        "CREATE TABLE line_runner_part(
        call TEXT NOT NULL, attempt TEXT NOT NULL, verb TEXT NOT NULL, slot TEXT NOT NULL,
        part INTEGER NOT NULL, bytes BLOB NOT NULL,
        PRIMARY KEY(call,attempt,verb,slot,part)) WITHOUT ROWID",
    ),
    (
        "line_composition",
        "CREATE TABLE line_composition(
        singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'),
        composition TEXT NOT NULL) STRICT",
    ),
    (
        "line_mcp",
        "CREATE TABLE line_mcp(
        singleton TEXT PRIMARY KEY NOT NULL CHECK(singleton='line'),
        listings TEXT NOT NULL) STRICT",
    ),
    (
        "line_code_cells",
        "CREATE TABLE line_code_cells(
        call TEXT NOT NULL, part INTEGER NOT NULL, bytes BLOB NOT NULL,
        PRIMARY KEY(call, part)) STRICT",
    ),
    (
        "line_delivery_retry",
        "CREATE TABLE line_delivery_retry(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), failures INTEGER NOT NULL) STRICT",
    ),
];

/// The line tables expected at `revision`.
fn tables(revision: u64) -> Result<&'static [(&'static str, &'static str)]> {
    if !(OLDEST_LINE_STORE_REVISION..=READABLE_LINE_STORE_REVISION).contains(&revision) {
        return Err(Error::Protocol("unsupported line store revision"));
    }
    Ok(SCHEMA)
}

fn validate_schema<S: Sql>(tx: &S, revision: u64) -> Result<()> {
    let expected = tables(revision)?;
    if !super::sql::has_schema(tx, expected)? {
        return Err(Error::Protocol("unexpected line schema"));
    }
    Ok(())
}

fn migrate<S: Sql>(_tx: &S, _target: u64) -> Result<()> {
    Err(Error::Protocol("unsupported line store revision"))
}

fn schema<S: Sql>(tx: &S, step: SchemaStep) -> Result<()> {
    match step {
        SchemaStep::Create(LINE_STORE_REVISION) => {
            for (_, ddl) in tables(LINE_STORE_REVISION)? {
                tx.run(ddl, &[])?;
            }
        }
        SchemaStep::Validate(revision) => validate_schema(tx, revision)?,
        SchemaStep::MigrateTo(target) => migrate(tx, target)?,
        SchemaStep::Create(_) => return Err(Error::Protocol("unsupported line store revision")),
    }
    Ok(())
}

/// Storage admission identity shared by every line object.
pub const LINE_APP: &str = "line";

/// Admits this activation under the line class's single storage admission:
/// one generation advance covering the line tables and the object protocol
/// kernel, then the drive timer derived from committed state. `id` names the
/// object's streams. Open the session store only after this commits, and
/// publish the object after both succeed.
///
/// # Errors
/// Returns an error for a foreign or newer store, or a failed SQL operation.
pub fn admit<S: Sql>(tx: &S, id: String, now: i64) -> Result<Object> {
    refuse_legacy_runtime(tx)?;
    let admission = super::sql::admit_in(
        tx,
        LINE_APP,
        LINE_STORE_REVISION,
        READABLE_LINE_STORE_REVISION,
        |tx, step| {
            super::sql::refuse_older(step, OLDEST_LINE_STORE_REVISION)?;
            Object::schema(tx, step)?;
            schema(tx, step)
        },
    )?;
    let object = Object::attach(tx, id, admission, codec(), now)?;
    let protocol = object.bind(tx)?;
    if state(&protocol)?.is_some_and(|state| state.unsettled()) {
        protocol.set_timer(LocalTimerKind::LineDrive, DRIVE, now)?;
    }
    // Admission drops the job timer; jobs that outlived the last turn, and
    // those the user stopped, are asked for again at once.
    let host = runner::host(&protocol)?;
    if host.user_stopped || !host.watched.is_empty() {
        runner::arm_job_watch(&protocol, now)?;
    }
    Ok(object)
}

/// Tables only an epoch-41 session store holds, as the facade's store
/// names them. The session store refuses such a store when it opens.
const EPOCH_41_TABLES: &str = "'session_sql_proof', 'runtime_writer', 'runtime_objects',
    'runtime_object_bytes', 'runtime_object_chunks'";

/// The refusal of a line whose session store is from an earlier runtime
/// format epoch than this build reads in place.
pub const LEGACY_RUNTIME_REFUSAL: &str = "this line's session store is from an earlier runtime \
                                          format epoch, which this build does not read; the \
                                          session must be deleted";

/// The sentence of a line whose storage [`admit`] refused for good: a
/// session store from an earlier runtime epoch, or line storage below
/// [`OLDEST_LINE_STORE_REVISION`]. Such a line serves nothing, but its tree
/// may still erase it. `None` for any other failure.
#[must_use]
pub fn refusal(error: &Error) -> Option<String> {
    match error {
        Error::Protocol(reason) if *reason == LEGACY_RUNTIME_REFUSAL => Some((*reason).to_owned()),
        Error::Sql(super::sql::Error::OlderRevision { stored, supported }) => Some(
            super::sql::older_revision_refusal("line", *stored, *supported),
        ),
        _ => None,
    }
}

/// What a line whose storage [`admit`] refused answers each delivery,
/// having written nothing: fenced, so its sender settles the message as
/// refused instead of retrying it forever, and a deleted session's tree
/// can erase it.
#[must_use]
pub fn refused_delivery(envelope: &Envelope) -> Delivery {
    super::protocol::fenced_delivery(envelope, LINE_REVISION)
}

/// Refuses an object whose session store is from an earlier runtime format
/// epoch before admission changes anything: the store's own refusal comes
/// only after the line was admitted, its timers rebuilt and its cells swept.
/// An epoch-41 store is known by its tables, a later one by its recorded
/// epoch. Reads only.
fn refuse_legacy_runtime<S: Sql>(tx: &S) -> Result<()> {
    let found = |sql: &str, binds: &[super::sql::Bind<'_>]| tx.optional(sql, binds, |_| Ok(()));
    let epoch_41 = found(
        &format!(
            "SELECT name FROM sqlite_schema WHERE type='table'
             AND name IN ({EPOCH_41_TABLES}) LIMIT 1"
        ),
        &[],
    )?;
    let stored = found(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name='store_meta'",
        &[],
    )?;
    let earlier = if stored.is_some() {
        found(
            "SELECT 'earlier' FROM store_meta WHERE format_epoch<?1",
            &[I64(i64::from(
                plakous::sessions::OLDEST_RUNTIME_FORMAT_EPOCH,
            ))],
        )?
    } else {
        None
    };
    if epoch_41.is_some() || earlier.is_some() {
        return Err(Error::Protocol(LEGACY_RUNTIME_REFUSAL));
    }
    Ok(())
}

/// The runner host instance for this activation: `<key>:<generation>`.
#[must_use]
pub fn host_instance(object: &Object) -> String {
    format!("{}:{}", object.id(), object.generation())
}

fn locator(text: &str) -> Result<SessionLocator> {
    text.parse()
        .map_err(|_| Error::Protocol("invalid stored locator"))
}

/// The line identity a tree derives for a facade create identity: the
/// genesis branch of `genesis_locator_for(operation)`.
///
/// # Errors
/// Refuses an invalid operation identifier.
pub fn line_for_operation(
    operation: &str,
) -> std::result::Result<String, plakous::sessions::AgentSessionsError> {
    let operation = SessionOperationId::new(operation)?;
    let genesis = AgentSessions::genesis_locator_for(&operation)?;
    Ok(genesis.branch_id().to_string())
}

fn genesis_of(operation: &str) -> Option<SessionLocator> {
    let operation = SessionOperationId::new(operation).ok()?;
    AgentSessions::genesis_locator_for(&operation).ok()
}

fn optional_text(
    row: &Row,
    index: usize,
) -> std::result::Result<Option<String>, super::sql::Error> {
    (!row.is_null(index)?)
        .then(|| row.text(index).map(str::to_owned))
        .transpose()
}

// Keep protocol errors from decoding a singleton distinct from SQL shape errors.
fn singleton<T>(
    tx: &impl Sql,
    query: &str,
    decode: impl FnOnce(&Row) -> Result<T>,
) -> Result<Option<T>> {
    tx.optional(query, &[], |row| Ok(decode(row)))?.transpose()
}

/// Reads the committed line state, if the line was created.
///
/// # Errors
/// Returns an error for unreadable rows.
pub fn state<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Option<LineState>> {
    let tx = protocol.sql();
    let pause = drain_pause(tx)?;
    let recovering = "SELECT command FROM line_instruction WHERE command=?1";
    let recovering = tx
        .optional(recovering, &[Text(RECOVERING)], |_| Ok(()))?
        .is_some();
    let mut state = singleton(
        tx,
        concat!(
            "SELECT tree,line,s.operation,attempt,account,model,genesis,seed,request,",
            sql_i64!("created"),
            ",head,",
            sql_i64!("feed_seq"),
            ",phase,c.operation FROM line_state s LEFT JOIN line_compact c ON c.outcome IS NULL
             WHERE s.singleton=1"
        ),
        |row| {
            let tree = row.text(0)?;
            Ok(LineState {
                tree: tree.to_owned(),
                line: NodeLineId::parse(row.text(1)?)
                    .map_err(|_| Error::Protocol("invalid stored line"))?,
                operation: row.text(2)?.to_owned(),
                attempt: optional_text(row, 3)?.map(AttemptId::from_persisted),
                binding: LineBinding::from_create(
                    tree,
                    row.text(4)?.to_owned(),
                    row.text(5)?.to_owned(),
                    row.text(8)?,
                )?,
                genesis: locator(row.text(6)?)?,
                seed: optional_text(row, 7)?
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?,
                created: row.i64(9)? != 0,
                head: locator(row.text(10)?)?,
                feed_seq: u64::try_from(row.i64(11)?)
                    .map_err(|_| Error::Protocol("negative feed sequence"))?,
                phase: Phase::parse(row.text(12)?)?,
                recovering,
                compaction: optional_text(row, 13)?,
                paused: pause.is_some(),
                turn: None,
            })
        },
    )?;
    if let Some(state) = &mut state {
        state.turn = active_turn(tx, pause.as_ref())?;
    }
    Ok(state)
}

/// A paused drain, holding queued follow-ups for the operator.
struct DrainPause {
    /// The fresh prompt admitted ahead of the held queue, if any.
    admit: Option<String>,
}

fn drain_pause<S: Sql>(tx: &S) -> Result<Option<DrainPause>> {
    Ok(tx.optional("SELECT admit FROM line_drain", &[], |row| {
        Ok(DrainPause {
            admit: optional_text(row, 0)?,
        })
    })?)
}

/// Whether the drain pause holds this unsettled turn: it neither started
/// nor was admitted while the pause stood.
fn held(pause: Option<&DrainPause>, command: &str, started: bool) -> bool {
    pause.is_some_and(|pause| !started && pause.admit.as_deref() != Some(command))
}

fn active_turn(tx: &impl Sql, pause: Option<&DrainPause>) -> Result<Option<ActiveTurn>> {
    singleton(
        tx,
        concat!(
            "SELECT t.command,t.text,t.turn,",
            sql_i64!("t.interrupt"),
            ",t.fact,",
            sql_i64!("(SELECT count(*) FROM line_instruction i WHERE i.command=t.command)"),
            " FROM line_turn t WHERE t.settled=0 ORDER BY t.ord ASC LIMIT 1"
        ),
        |row| {
            let command = row.text(0)?;
            let turn = optional_text(row, 2)?;
            let fact = optional_text(row, 4)?
                .as_deref()
                .map(TurnFact::parse)
                .transpose()?;
            Ok(ActiveTurn {
                held: held(pause, command, turn.is_some() || fact.is_some()),
                command: command.to_owned(),
                text: row.text(1)?.to_owned(),
                turn,
                interrupt: row.i64(3)? != 0,
                fact,
                instruction: row.i64(5)? != 0,
            })
        },
    )
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum LineReply {
    Created(CreatedLine),
    Outcome(EffectOutcome),
}

const ACCEPTED: LineReply = LineReply::Outcome(EffectOutcome::Accepted);
const REJECTED: LineReply = LineReply::Outcome(EffectOutcome::Rejected);

/// Command-effect discriminator keys that never belong on a [`LineControl`] body.
const COMMAND_ONLY_KEYS: &[&str] = &[
    "line_id",
    "expected_locator",
    "expected_attempt",
    "command",
    "command_id",
    "root",
];

fn is_hybrid_control_command(body: &Value) -> bool {
    body.as_object().is_some_and(|map| {
        map.contains_key("op") && COMMAND_ONLY_KEYS.iter().any(|key| map.contains_key(*key))
    })
}

/// Applies one tree command exactly once and stores its receipt. A failed
/// line-head or attempt expectation stores a fenced receipt.
///
/// # Errors
/// Returns an error if SQL fails; the sequence then stays pending.
pub fn receive<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    envelope: &Envelope,
    ack: i64,
    now: i64,
) -> Result<Delivery> {
    // The protocol checks expectations and applies a fresh message in one
    // transaction. Reuse the checked snapshot; duplicates never read it.
    let checked = std::cell::Cell::new(None);
    protocol.receive(
        envelope,
        ack,
        |_, expect| {
            let current = state(protocol)?;
            let matches = expect.attempt.as_ref().is_none_or(|attempt| {
                current.as_ref().and_then(|s| s.attempt.as_ref()) == Some(attempt)
            }) && expect.line_head.as_ref().is_none_or(|head| {
                current
                    .as_ref()
                    .is_some_and(|s| s.head.to_string() == *head)
            });
            checked.set(current);
            Ok(matches)
        },
        |protocol, envelope, _| {
            let current = checked.take();
            let tree = &envelope.stream.src;
            // Revision one sends commands bare and tags only controls with `op`.
            // Route explicitly on `op` and refuse hybrid control+command bodies so
            // neither an unknown control nor a mixed payload can cross paths.
            let reply = if current.as_ref().is_some_and(|s| s.tree != *tree)
                || is_hybrid_control_command(&envelope.body)
            {
                REJECTED
            } else if envelope.body.get("op").is_some() {
                match LineControl::deserialize(&envelope.body) {
                    Ok(control) => control_line(protocol, tree, current, control, now)?,
                    Err(_) => REJECTED,
                }
            } else {
                match CommandEffect::deserialize(&envelope.body) {
                    Ok(effect) => apply_command(protocol, current, &effect, now)?,
                    Err(_) => REJECTED,
                }
            };
            Ok(serde_json::to_value(reply)?)
        },
    )
}

fn apply_command<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    current: Option<LineState>,
    effect: &CommandEffect,
    now: i64,
) -> Result<LineReply> {
    let Some(state) = current else {
        return Ok(REJECTED);
    };
    let tx = protocol.sql();
    let command = &effect.command;
    let id = command.command_id.as_str();
    if effect.line_id != state.line
        || CommandId::new(id).is_err()
        // Home lets a user's message have no text only if it has images.
        || !(command.text.is_empty() && effect.root.is_some())
            && TextBlock::new(command.text.as_str(), None).is_err()
    {
        return Ok(REJECTED);
    }
    let text_sha = plakous::model::sha256_hex(&[command.text.as_bytes()]);
    // A command ID is never recycled; a resend under a new sequence gets the
    // original acceptance, however long ago the turn settled.
    let known = tx.optional(
        "SELECT text_sha FROM line_command WHERE command=?1",
        &[Text(id)],
        |row| Ok(row.text(0)? == text_sha),
    )?;
    if let Some(same) = known {
        return Ok(if same { ACCEPTED } else { REJECTED });
    }
    let awaiting_upgrade = state.phase == Phase::Refused && is_upgrade_hold(protocol)?;
    if (state.phase != Phase::Open && !awaiting_upgrade) || !queue_fits(tx, None, &command.text)? {
        return Ok(REJECTED);
    }
    // A root send-now steers its exact turn. A wake is mail for whichever
    // turn the line is running and is refused when it runs none, so the mail
    // stays unread in the tree. The user's mail joins only the turn its id
    // names, unless that was told to stop: the tree stages it again for the
    // next one, which would read it twice.
    let steers = effect
        .root
        .as_ref()
        .map_or(command.kind == AgentCommandKind::Wake, |root| {
            root.kind == SubmissionKind::SendNowSteer
        });
    if steers {
        let Some(target) = state
            .turn
            .as_ref()
            .filter(|t| t.fact.is_none())
            .and_then(|t| t.turn.as_deref())
        else {
            return Ok(REJECTED);
        };
        let stopping = state.turn.as_ref().is_some_and(|turn| turn.interrupt);
        if effect
            .root
            .as_ref()
            .is_some_and(|root| target.is_empty() || root.target_turn_id.as_deref() != Some(target))
            || id
                .strip_prefix(USER_MAIL)
                .and_then(|mail| mail.split_once(':'))
                .is_some_and(|(_, turn)| stopping || turn != target)
        {
            return Ok(REJECTED);
        }
        tx.run(
            "INSERT INTO line_steer SELECT ?1,coalesce(max(ord),0)+1,?2,?3,0 FROM line_steer",
            &[Text(id), Text(target), Text(&command.text)],
        )?;
    } else if !queue_turn(tx, &state, effect)? {
        return Ok(REJECTED);
    }
    if awaiting_upgrade {
        tx.run(
            "INSERT INTO line_command VALUES(?1,?2)",
            &[Text(id), Text(&text_sha)],
        )?;
    } else {
        remember_command(protocol, id, &text_sha, now)?;
    }
    Ok(ACCEPTED)
}

fn remember_command<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    id: &str,
    sha: &str,
    now: i64,
) -> Result<()> {
    protocol.sql().run(
        "INSERT INTO line_command VALUES(?1,?2)",
        &[Text(id), Text(sha)],
    )?;
    arm_drive(protocol, now)
}

// Reserve promotion space at admission: settlement cannot refuse a steer
// already accepted by Tree. An edit replaces its row, not its reservation.
fn queue_fits(tx: &impl Sql, replacing: Option<&str>, text: &str) -> Result<bool> {
    let limit = |n| {
        i64::try_from(n)
            .map(I64)
            .map_err(|_| Error::CounterExhausted)
    };
    Ok(tx.optional("SELECT CAST(count(*) AS TEXT) FROM (
        SELECT length(CAST(text AS BLOB)) AS size FROM line_turn WHERE settled=0 AND command IS NOT ?1
        UNION ALL SELECT length(CAST(text AS BLOB)) FROM line_steer WHERE applied=0 AND command NOT LIKE 'recovered:%')
        HAVING count(*) < ?2 AND coalesce(sum(size),0) + ?3 <= ?4",
        &[replacing.map_or(Null, Text), limit(MAX_PENDING_PROMPTS)?, limit(text.len())?, limit(MAX_PENDING_QUEUE_BYTES)?], |_| Ok(()))?.is_some())
}

fn queue_turn(tx: &impl Sql, state: &LineState, effect: &CommandEffect) -> Result<bool> {
    let command = &effect.command;
    let id = command.command_id.as_str();
    // Root follow-ups and a child's corrective or follow-up round queue
    // behind the turn still settling, as does a host wake the tree staged
    // once the root went idle, unless the operator paused the drain; any
    // other start needs an idle line.
    let step = effect.root.as_ref().and_then(|root| root.queue);
    let running = state
        .turn
        .as_ref()
        .is_some_and(|turn| !turn.held && turn.fact.is_none());
    let queued_behind = match &effect.root {
        Some(root) if root.queue == Some(QueueStep::Resume) => running,
        Some(root) => match root.kind {
            SubmissionKind::RootStart => root.target_turn_id.is_some(),
            SubmissionKind::HostWake => !state.paused && state.turn.is_some(),
            SubmissionKind::SendNowSteer => false,
        },
        None => matches!(
            command.kind,
            AgentCommandKind::Corrective | AgentCommandKind::Followup
        ),
    };
    if !queued_behind && running {
        return Ok(false);
    }
    if !running {
        // The backoff is that of an earlier prompt, or of a line that opened
        // before it had one. This one learns at once whether it can start.
        tx.run("DELETE FROM line_configure_retry", &[])?;
    }
    tx.run(
        "INSERT INTO line_turn SELECT ?1,coalesce(max(ord),0)+1,?2,NULL,0,NULL,0 FROM line_turn",
        &[Text(id), Text(&command.text)],
    )?;
    if state.paused && !queued_behind && state.turn.is_some() {
        // Run this fresh prompt ahead of the held queue, keeping its order.
        tx.run("UPDATE line_drain SET admit=?1", &[Text(id)])?;
        tx.run(
            "WITH held AS MATERIALIZED (
                SELECT command, (SELECT max(ord) FROM line_turn) + row_number() OVER (ORDER BY ord) AS next
                FROM line_turn WHERE settled=0 AND fact IS NULL AND command<>?1)
             UPDATE line_turn SET ord=held.next FROM held WHERE line_turn.command=held.command",
            &[Text(id)],
        )?;
    } else if step == Some(QueueStep::Hold) {
        pause_drain_now(tx)?;
    } else if state.paused {
        // Start a live batch when no earlier follow-up is still held.
        tx.run(
            "DELETE FROM line_drain WHERE NOT EXISTS (
                SELECT 1 FROM line_turn WHERE settled=0 AND turn IS NULL AND fact IS NULL
                AND command<>?1 AND command<>coalesce(line_drain.admit,''))",
            &[Text(id)],
        )?;
    }
    if step == Some(QueueStep::Resume) {
        tx.run("DELETE FROM line_drain", &[])?;
    }
    let instruction = match &effect.root {
        Some(root) => root.kind == SubmissionKind::HostWake,
        None => command.kind == AgentCommandKind::Corrective,
    };
    if instruction {
        tx.run("INSERT INTO line_instruction VALUES(?1)", &[Text(id)])?;
    }
    // A follow-up re-tasks the child on its next attempt: the line serves
    // that attempt from here on, so its topology calls name it.
    if effect.root.is_none()
        && command.kind == AgentCommandKind::Followup
        && let Some(attempt) = &command.attempt_id
    {
        tx.run(
            "UPDATE line_state SET attempt=?1 WHERE singleton=1",
            &[Text(attempt.as_str())],
        )?;
    }
    Ok(true)
}

/// Holds queued follow-ups for the operator after a root interrupt,
/// failure, incomplete terminal or recovery. Child lines never pause: the
/// tree drives their turns.
fn pause_drain<S: Sql>(protocol: &ObjectTransaction<'_, S>, state: &LineState) -> Result<()> {
    if !state.binding.spawned_child {
        pause_drain_now(protocol.sql())?;
    }
    Ok(())
}

fn pause_drain_now(tx: &impl Sql) -> Result<()> {
    tx.run("INSERT OR IGNORE INTO line_drain VALUES(1,NULL)", &[])?;
    Ok(())
}

fn control_line<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    tree: &str,
    current: Option<LineState>,
    control: LineControl,
    now: i64,
) -> Result<LineReply> {
    let tx = protocol.sql();
    match (&control, current) {
        (
            LineControl::Create {
                line,
                operation_id,
                node,
                seed,
                runner,
                pinned_composition,
                pinned_mcp,
                ..
            },
            current,
        ) => {
            if let Some(state) = current {
                let stored = singleton(tx, "SELECT request FROM line_state", |row| {
                    Ok(serde_json::from_str::<LineControl>(row.text(0)?)?)
                })?;
                if stored.as_ref().and_then(create_identity) != create_identity(&control) {
                    return Ok(REJECTED);
                }
                return Ok(LineReply::Created(CreatedLine {
                    line: state.line,
                    head: state.genesis.to_string(),
                    seed: state.seed,
                }));
            }
            let Some(genesis) = genesis_of(operation_id) else {
                return Ok(REJECTED);
            };
            // A seeded line installs only the recorded source history.
            if genesis.branch_id().to_string() != line.as_str()
                || line_object(line) != protocol.object.id()
                || seed.as_ref().is_some_and(|seed| {
                    seed.source_line == *line || seed.source_head.parse::<SessionLocator>().is_err()
                })
            {
                return Ok(REJECTED);
            }
            if let Some(composition) = pinned_composition {
                tx.run(
                    "INSERT OR IGNORE INTO line_composition VALUES('line',?1)",
                    &[Text(composition.as_str())],
                )?;
            }
            if let Some(listings) = pinned_mcp {
                let mut bounded = BTreeMap::new();
                for (server, listing) in listings {
                    let _ = composition::pin_listing(&mut bounded, server, listing.clone());
                }
                if !bounded.is_empty() {
                    let encoded = serde_json::to_string(&bounded)?;
                    tx.run(
                        "INSERT OR REPLACE INTO line_mcp VALUES('line',?1)",
                        &[Text(&encoded)],
                    )?;
                }
            }
            let mut stored_control = control.clone();
            if let LineControl::Create {
                pinned_composition,
                pinned_mcp,
                ..
            } = &mut stored_control
            {
                *pinned_composition = None;
                *pinned_mcp = None;
            }
            let genesis_text = genesis.to_string();
            let seed_text = seed.as_ref().map(serde_json::to_string).transpose()?;
            tx.run(
                "INSERT INTO line_state VALUES(1,?1,?2,?3,?4,?5,?6,?7,?8,?9,0,?7,0,'open')",
                &[
                    Text(tree),
                    Text(line.as_str()),
                    Text(operation_id),
                    node.attempt_id.as_ref().map_or(Null, |a| Text(a.as_str())),
                    Text(&node.account),
                    Text(&node.tuple_id),
                    Text(&genesis_text),
                    seed_text.as_deref().map_or(Null, Text),
                    Text(&serde_json::to_string(&stored_control)?),
                ],
            )?;
            runner::record_placement(protocol, runner.as_deref(), node)?;
            arm_drive(protocol, now)?;
            return Ok(LineReply::Created(CreatedLine {
                line: line.clone(),
                head: genesis_text,
                seed: seed.clone(),
            }));
        }
        // The session's previous line hands its input over before this line
        // is created.
        (LineControl::Adopt { input }, None) => adopt(tx, input)?,
        (_, None) | (LineControl::Adopt { .. }, Some(_)) => return Ok(REJECTED),
        (
            LineControl::Hold {
                move_no,
                allow_refused,
                discard_unstarted,
            },
            Some(state),
        ) => {
            let next = Phase::Holding(*move_no);
            if state.phase == next {
                return Ok(ACCEPTED);
            }
            if *allow_refused {
                // In-place build-upgrade continuation may hold an open or
                // previously refused quiescent root line, including one with
                // unstarted turns or a turn whose terminal fact already landed
                // (`BeforeSettle`), but never a child or an uncreated/closed line.
                if !matches!(state.phase, Phase::Open | Phase::Refused)
                    || !state.created
                    || state.binding.spawned_child
                {
                    return Ok(REJECTED);
                }
                if state
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.turn.is_some() && turn.fact.is_none())
                {
                    // Confirmed non-quiescent mid-turn state on an updated line:
                    // accept the control and emit an explicit `unrecoverable: true`
                    // refusal so the tree strips dead-end `RecoverSession` remedies
                    // without breaking mixed-version rejection semantics for older lines.
                    set_phase(protocol, Phase::Refused)?;
                    protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
                    let outcome = HoldOutcome::Refused {
                        reason: "the session stopped mid-turn on an incompatible build and cannot be recovered in place; start a new session".to_owned(),
                        unrecoverable: true,
                    };
                    match enqueue(
                        protocol,
                        &state.tree,
                        &format!("line-held:{move_no}"),
                        TreeRequest::LineHeld {
                            move_no: *move_no,
                            outcome,
                        },
                        now + FIRST_RETRY_MS,
                    ) {
                        Ok(()) | Err(Error::MessageIdInUse) => return Ok(ACCEPTED),
                        Err(error) => return Err(error),
                    }
                }
                if *discard_unstarted {
                    discard_unstarted_inputs(protocol, now)?;
                }
                set_phase(protocol, next)?;
                protocol.sql().run(
                    "INSERT OR IGNORE INTO line_instruction VALUES(?1)",
                    &[Text(HOLDING_UPGRADE)],
                )?;
                arm_drive(protocol, now)?;
            } else {
                // Whatever would still move the head or start a turn refuses it.
                if state.phase != Phase::Open
                    || !state.created
                    || state.recovering
                    || state.compaction.is_some()
                    || state.turn.as_ref().is_some_and(|turn| !turn.held)
                {
                    return Ok(REJECTED);
                }
                set_phase(protocol, next)?;
                arm_drive(protocol, now)?;
            }
        }
        (
            LineControl::Release {
                move_no,
                resume_adopted,
                admit,
            },
            Some(state),
        ) => {
            if *resume_adopted {
                if state.phase != Phase::Open {
                    return Ok(REJECTED);
                }
                match admit {
                    None => {
                        tx.run("DELETE FROM line_drain", &[])?;
                    }
                    Some(command) => {
                        let exists = tx
                            .optional(
                                "SELECT command FROM line_turn WHERE settled=0 AND command=?1",
                                &[Text(command)],
                                |_| Ok(()),
                            )?
                            .is_some();
                        if exists {
                            tx.run(
                                "UPDATE line_drain SET admit=?1 WHERE admit IS NULL",
                                &[Text(command)],
                            )?;
                        }
                    }
                }
                arm_drive(protocol, now)?;
            } else if [Phase::Holding(*move_no), Phase::Held(*move_no)].contains(&state.phase) {
                if is_upgrade_hold(protocol)? {
                    // The tree already withdrew unresolved commands on the
                    // failed continuation; stay refused without re-arming drive.
                    discard_unstarted_inputs(protocol, now)?;
                    set_phase(protocol, Phase::Refused)?;
                    protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
                } else {
                    set_phase(protocol, Phase::Open)?;
                    arm_drive(protocol, now)?;
                }
            } else if *move_no == 0 && state.phase == Phase::Refused && is_upgrade_hold(protocol)? {
                // Tree explicitly declined a reseed request (`move_no == 0`,
                // never an unrelated account-move `Release { move_no >= 1 }`):
                // clear `HOLDING_UPGRADE` so future `Recover` requests are not
                // suppressed.
                discard_unstarted_inputs(protocol, now)?;
                set_phase(protocol, Phase::Refused)?;
                protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
            }
        }
        (LineControl::Recover { after }, Some(state)) => {
            if state.phase != Phase::Open || !state.created {
                return Ok(REJECTED);
            }
            rewind(protocol, &state, *after)?;
            reopen(protocol, now)?;
        }
        (LineControl::Interrupt { turn }, Some(state)) => {
            let active = state
                .turn
                .as_ref()
                .is_some_and(|active| active.turn.as_deref() == Some(turn.as_str()));
            if active {
                tx.run(
                    "UPDATE line_turn SET interrupt=1 WHERE settled=0 AND turn=?1",
                    &[Text(turn)],
                )?;
                pause_drain(protocol, &state)?;
            } else if tx
                .optional(
                    "SELECT turn FROM line_turn WHERE turn=?1 AND settled=1",
                    &[Text(turn)],
                    |_| Ok(()),
                )?
                .is_none()
            {
                return Ok(REJECTED);
            }
        }
        (LineControl::Close | LineControl::Retire, Some(state)) => {
            let retired = matches!(control, LineControl::Retire);
            if !retired && state.phase == Phase::Open && state.paused {
                edit_queue(protocol, &QueueEdit::DiscardHeld, now)?;
            }
            // Nothing to release when no session was created.
            let next = match (state.phase, state.created) {
                (Phase::Open | Phase::Holding(_) | Phase::Held(_), true) => Some(Phase::Closing),
                (Phase::Open | Phase::Holding(_) | Phase::Held(_), false)
                | (Phase::SeedRefused | Phase::Refused, _) => Some(Phase::Closed),
                (Phase::Closing | Phase::Closed, _) => None,
            };
            if let Some(next) = next {
                set_phase(protocol, next)?;
                let mut discarded = Vec::new();
                tx.visit(
                    "SELECT command FROM line_turn WHERE settled=0 AND turn IS NULL",
                    &[],
                    |row| {
                        discarded.push(row.text(0)?.to_owned());
                        Ok(())
                    },
                )?;
                // The line that took the session over still needs the images
                // of what waits.
                for command in discarded.iter().filter(|_| !retired) {
                    protocol.set_timer(LocalTimerKind::ImageRelease, command, now)?;
                }
                tx.run(
                    "UPDATE line_turn SET settled=1 WHERE settled=0 AND turn IS NULL",
                    &[],
                )?;
                tx.run("UPDATE line_steer SET applied=1 WHERE applied=0", &[])?;
                // A compaction not yet dispatched never runs; one in
                // flight keeps its facade receipt.
                tx.run(
                    "UPDATE line_compact SET outcome='closed' WHERE outcome IS NULL",
                    &[],
                )?;
                tx.run("DELETE FROM line_configure_retry", &[])?;
                tx.run("DELETE FROM line_failure", &[])?;
                if next == Phase::Closing {
                    tx.run(
                        "UPDATE line_turn SET interrupt=1 WHERE settled=0 AND turn IS NOT NULL",
                        &[],
                    )?;
                    arm_drive(protocol, now)?;
                } else {
                    protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
                }
            }
        }
        // The tree's committed outcome for a parked topology wait. It is
        // kept by call identity until the parked tool call consumes it; a
        // call whose receipt was reaped has nothing waiting for it.
        (LineControl::WaitResult { call, result }, Some(_)) => {
            let recorded = tx
                .optional(
                    "SELECT call FROM line_topology WHERE call=?1",
                    &[Text(call)],
                    |_| Ok(()),
                )?
                .is_some();
            if recorded
                && tx.run(
                    "INSERT INTO line_wait VALUES(?1,?2) ON CONFLICT(call) DO UPDATE
                 SET result=excluded.result WHERE result=excluded.result",
                    &[Text(call), Text(&serde_json::to_string(result)?)],
                )? == 0
            {
                return Ok(REJECTED);
            }
        }
        // The tree retired a cell's parked wait when the turn that sent it
        // ended. The call keeps a result that already arrived; otherwise its
        // pending or not yet received reply becomes the refusal, which a
        // parked or replayed call reads like any recorded reply. A `Pending`
        // receipt that arrives later only fills an unanswered call, so it
        // cannot reopen the retired wait.
        (
            LineControl::WaitRefused {
                call,
                code,
                message,
            },
            Some(_),
        ) => {
            let pending = serde_json::to_string(&TopologyReply::Pending)?;
            let refused = serde_json::to_string(&TopologyReply::Refused {
                code: *code,
                message: message.clone(),
            })?;
            tx.run(
                "UPDATE line_topology SET reply=?2 WHERE call=?1
                 AND (reply IS NULL OR reply=?3) AND NOT EXISTS (SELECT 1 FROM line_wait WHERE call=?1)",
                &[Text(call), Text(&refused), Text(&pending)],
            )?;
        }
    }
    Ok(ACCEPTED)
}

/// Queues input the session's previous line held, behind what it already
/// handed over. Every adopted turn waits behind a paused drain until the tree
/// commits the move to this line's genesis and (when runnable input was
/// transferred) sends [`LineControl::Release`] with `resume_adopted: true`.
fn adopt<S: Sql>(tx: &S, input: &HeldInput) -> Result<()> {
    let (command, revision, text, instruction) = match input {
        HeldInput::Steer { command, text } => {
            tx.run(QUEUE_STEER, &[Text(command), Text(text)])?;
            return Ok(());
        }
        HeldInput::Turn {
            command,
            revision,
            text,
            instruction,
            ..
        } => (command, revision, text, instruction),
    };
    let sha = plakous::model::sha256_hex(&[text.as_bytes()]);
    if tx.run(
        "INSERT OR IGNORE INTO line_command VALUES(?1,?2)",
        &[Text(command), Text(&sha)],
    )? == 0
    {
        return Ok(());
    }
    tx.run(
        "INSERT INTO line_turn
         SELECT ?1,coalesce(max(ord),0)+1,?2,NULL,0,NULL,0 FROM line_turn",
        &[Text(command), Text(text)],
    )?;
    if *revision > 1 {
        let revision = i64::try_from(*revision).map_err(|_| Error::CounterExhausted)?;
        tx.run(
            "INSERT INTO line_queue VALUES(?1,?2)",
            &[Text(command), I64(revision)],
        )?;
    }
    if *instruction {
        tx.run("INSERT INTO line_instruction VALUES(?1)", &[Text(command)])?;
    }
    pause_drain_now(tx)
}

/// Whether the current hold is for an in-place build-upgrade continuation.
///
/// # Errors
/// Returns an error if SQL fails.
pub(in crate::hosted::cloud::line) fn is_upgrade_hold<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
) -> Result<bool> {
    Ok(protocol
        .sql()
        .optional(
            "SELECT command FROM line_instruction WHERE command=?1",
            &[Text(HOLDING_UPGRADE)],
            |_| Ok(()),
        )?
        .is_some())
}

/// Answers the hold of move `move_no`, once. A held line hands over
/// every queued follow-up and recovered answer first, and keeps its own
/// copies, so a failed move loses none. A turn admitted while the line
/// settled refuses an account move's hold; an upgrade hold refuses only if a
/// turn actually started in the runtime. Any other phase answers nothing: the
/// hold ended.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn answer_hold<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    move_no: u64,
    outcome: HoldOutcome,
    now: i64,
) -> Result<()> {
    let state = require_state(protocol)?;
    if state.phase != Phase::Holding(move_no) {
        return Ok(());
    }
    let upgrade = is_upgrade_hold(protocol)?;
    let started = if upgrade {
        state
            .turn
            .as_ref()
            .is_some_and(|turn| turn.turn.is_some() && turn.fact.is_none())
    } else {
        state.turn.as_ref().is_some_and(|turn| !turn.held)
    };
    let outcome = if started {
        HoldOutcome::Refused {
            reason: if upgrade {
                "the session stopped mid-turn on an incompatible build and cannot be recovered in place; start a new session".to_owned()
            } else {
                "the session started a turn".to_owned()
            },
            unrecoverable: upgrade,
        }
    } else {
        outcome
    };
    let retry = now + FIRST_RETRY_MS;
    if matches!(outcome, HoldOutcome::Held { .. }) {
        // Settle any operator withdrawal (`interrupt=1`) already recorded on
        // an unstarted turn before exporting inputs, so the successor line
        // never resurrects a prompt the operator withdrew.
        settle_interrupted_unstarted(protocol, &state, now)?;
        let pause = drain_pause(protocol.sql())?;
        for (index, input) in held_input(protocol.sql(), pause.as_ref())?
            .into_iter()
            .enumerate()
        {
            enqueue(
                protocol,
                &state.tree,
                &format!("line-held:{move_no}:{index}"),
                TreeRequest::HeldInput { move_no, input },
                retry,
            )?;
        }
        set_phase(protocol, Phase::Held(move_no))?;
        protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
    } else if upgrade {
        set_phase(protocol, Phase::Refused)?;
        protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
    } else {
        set_phase(protocol, Phase::Open)?;
        arm_drive(protocol, now)?;
    }
    enqueue(
        protocol,
        &state.tree,
        &format!("line-held:{move_no}"),
        TreeRequest::LineHeld { move_no, outcome },
        retry,
    )
}

/// Every follow-up and recovered runner answer no turn took yet, in order.
fn held_input(tx: &impl Sql, pause: Option<&DrainPause>) -> Result<Vec<HeldInput>> {
    let mut inputs = Vec::new();
    tx.visit(
        concat!(
            "SELECT t.command,t.text,",
            sql_i64!("coalesce(q.revision,1)"),
            ",",
            sql_i64!("(SELECT count(*) FROM line_instruction i WHERE i.command=t.command)"),
            " FROM line_turn t LEFT JOIN line_queue q ON q.command=t.command
             WHERE t.settled=0 AND t.interrupt=0 ORDER BY t.ord ASC"
        ),
        &[],
        |row| {
            let command = row.text(0)?.to_owned();
            let is_held = held(pause, &command, false);
            inputs.push(HeldInput::Turn {
                command,
                text: row.text(1)?.to_owned(),
                revision: u64::try_from(row.i64(2)?).map_err(|_| super::sql::Error::Shape)?,
                instruction: row.i64(3)? != 0,
                held: is_held,
            });
            Ok(())
        },
    )?;
    tx.visit(
        "SELECT command,text FROM line_steer WHERE applied=0 ORDER BY ord ASC",
        &[],
        |row| {
            inputs.push(HeldInput::Steer {
                command: row.text(0)?.to_owned(),
                text: row.text(1)?.to_owned(),
            });
            Ok(())
        },
    )?;
    Ok(inputs)
}

/// What `command`'s turn starts with: its text and, on the first turn of a
/// line that took over a session, the notice of the move. A restart asks
/// again for the same command, so the answer is the same after the start.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn turn_text<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    state: &LineState,
    turn: &ActiveTurn,
) -> Result<String> {
    let Some(moved) = state.moved() else {
        return Ok(turn.text.clone());
    };
    let later = protocol
        .sql()
        .optional(
            "SELECT command FROM line_turn WHERE turn IS NOT NULL AND command<>?1 LIMIT 1",
            &[Text(&turn.command)],
            |_| Ok(()),
        )?
        .is_some();
    Ok(if later {
        turn.text.clone()
    } else {
        format!("{}{}", turn.text, moved.notice)
    })
}

/// Portable line history carried from a source line to a seeded fork or
/// rebind. This is only the transfer encoding: the destination admits it by
/// the facade's seed commitment, never by digesting this document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineHistory {
    /// Committed segments, oldest first.
    pub segments: Vec<HistorySegment>,
    /// Source account reference replay is bound to.
    pub account: String,
    /// Source model replay is bound to.
    pub model: ModelId,
    /// Session-owned named values, ordered by key.
    pub named: BTreeMap<String, Value>,
    /// Settled background-process notices awaiting delivery, ordered by job number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_notices: Vec<PortableJobNotice>,
}

impl LineHistory {
    /// Captures an exported history.
    ///
    /// # Errors
    /// Returns an error if named state cannot be decoded.
    pub fn from_portable(history: &PortableSessionHistory) -> Result<Self> {
        Ok(Self {
            segments: history.segments().to_vec(),
            account: history.replay_account().to_owned(),
            model: history.replay_model().clone(),
            named: history
                .named_state()
                .map_err(|error| Error::Operation(error.to_string().into()))?,
            job_notices: history.job_notices().to_vec(),
        })
    }

    /// The history to seed from.
    ///
    /// # Errors
    /// Refuses invalid named state or job notices.
    pub fn into_portable(self) -> Result<PortableSessionHistory> {
        PortableSessionHistory::new(self.segments, self.account, self.model)
            .with_named_state(self.named)
            .and_then(|history| history.with_job_notices(self.job_notices))
            .map_err(|error| Error::Operation(error.to_string().into()))
    }
}

/// A source line's export at one exact head, with the facade's seed
/// commitment for that line, head and history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineExport {
    /// The exporting line.
    pub line: NodeLineId,
    /// The exact head exported.
    pub head: String,
    /// The history.
    pub history: LineHistory,
    /// The commitment a tree records as `HistorySeed::history_digest`.
    pub history_digest: String,
}

impl LineExport {
    /// The source head, when the export names the recorded source line and
    /// head. The history itself is checked by the facade against the
    /// recorded commitment.
    ///
    /// # Errors
    /// Refuses another line or head.
    pub fn admit(&self, seed: &HistorySeed) -> Result<SessionLocator> {
        if self.line != seed.source_line || self.head != seed.source_head {
            return Err(Error::Protocol(
                "export does not name the recorded source line and head",
            ));
        }
        locator(&self.head)
    }
}

/// A source line's answer to an export request. Externally tagged: an
/// internally tagged enum buffers its content, and that buffer cannot hold
/// the raw provider replay payloads a history carries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportReply {
    /// The exact export.
    Export(Box<LineExport>),
    /// The head cannot be exported: stale, unknown, unsettled or pruned.
    Refused {
        /// Redacted reason.
        reason: String,
        /// The head has background processes whose outcomes are not yet
        /// settled; a later head may export once they end.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        processes: bool,
    },
}

/// A fixed history and source for the cross-build seed commitment test.
///
/// # Errors
/// Returns an error if the fixture cannot be built.
#[doc(hidden)]
pub fn seed_fixture() -> Result<(
    PortableSessionHistory,
    plakous::model::LineId,
    SessionLocator,
)> {
    use plakous::model::{Actor, ContentBlock, ConversationItem, HistorySegmentKind, Provenance};
    let fail = |error: &dyn std::fmt::Display| Error::Operation(error.to_string().into());
    let item = |id: &str, actor, text: &str, provenance| -> Result<ConversationItem> {
        ConversationItem::new(
            id.parse().map_err(|error| fail(&error))?,
            actor,
            vec![ContentBlock::Text(
                TextBlock::new(text, None).map_err(|error| fail(&error))?,
            )],
            provenance,
        )
        .map_err(|error| fail(&error))
    };
    let segment = HistorySegment::new(
        HistorySegmentKind::Conversation,
        vec![
            item(
                "00000000-0000-4000-8000-000000000001",
                Actor::User,
                "seed question",
                Provenance::UserInput,
            )?,
            item(
                "00000000-0000-4000-8000-000000000002",
                Actor::Assistant,
                "seed café",
                Provenance::ModelOutput,
            )?,
        ],
    )
    .map_err(|error| fail(&error))?;
    let history = PortableSessionHistory::new(
        vec![segment],
        "seed-account".to_owned(),
        ModelId::new("gpt-5.6-luna").map_err(|error| fail(&error))?,
    )
    .with_named_state(BTreeMap::from([(
        "imported".to_owned(),
        serde_json::json!({"value": 42}),
    )]))
    .map_err(|error| fail(&error))?;
    let source =
        genesis_of("seed-fixture-source").ok_or(Error::Protocol("seed fixture locator"))?;
    let line = source
        .branch_id()
        .to_string()
        .parse()
        .map_err(|error| fail(&error))?;
    Ok((history, line, source))
}

fn arm_drive<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<()> {
    protocol.set_timer(LocalTimerKind::LineDrive, DRIVE, now)
}

fn enqueue<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    tree: &str,
    id: &str,
    request: TreeRequest,
    retry: i64,
) -> Result<()> {
    protocol.enqueue(tree, id, Expectations::default(), retry, |_| {
        Ok(serde_json::to_value(&request)?)
    })?;
    Ok(())
}

fn set_phase<S: Sql>(protocol: &ObjectTransaction<'_, S>, phase: Phase) -> Result<()> {
    let tx = protocol.sql();
    tx.run(
        "UPDATE line_state SET phase=?1 WHERE singleton=1",
        &[Text(&phase.name())],
    )?;
    tx.run(
        "DELETE FROM line_instruction WHERE command=?1",
        &[Text(RECOVERING)],
    )?;
    if !matches!(phase, Phase::Holding(_) | Phase::Held(_)) {
        tx.run(
            "DELETE FROM line_instruction WHERE command=?1",
            &[Text(HOLDING_UPGRADE)],
        )?;
    }
    Ok(())
}

/// Moves the drive timer to `at`, for a timed retry the runtime asked for
/// or a backoff.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn defer_drive<S: Sql>(protocol: &ObjectTransaction<'_, S>, at: i64) -> Result<()> {
    if require_state(protocol)?.unsettled() {
        protocol.set_timer(LocalTimerKind::LineDrive, DRIVE, at)?;
    }
    Ok(())
}

/// Consecutive refused starts or reopens after which a line gives up.
pub const MAX_LINE_FAILURES: u32 = 8;
/// Bounds for the backoff between those attempts.
pub const LINE_RETRY_MS: (i64, i64) = (2_000, 300_000);
/// The longest backoff of a prompt that waits for a sign-in. Nothing changes
/// until somebody signs in, and Home tells the line of a sign-in through it
/// ([`QueueEdit::SignedIn`]): this only finds one made at the gateway.
pub const LOGIN_RETRY_MS: i64 = 3_600_000;

/// What a failed start or reopen does next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backoff {
    /// The drive timer was moved to this time.
    RetryAt(i64),
    /// The bound was reached and the line refused.
    Refused,
}

/// Counts one refused start or reopen durably and either moves the drive
/// timer by an exponential backoff or, at the bound, refuses the line.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn back_off<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    now: i64,
) -> Result<Backoff> {
    if let Some(at) = retry_failure(protocol, now)? {
        return Ok(Backoff::RetryAt(at));
    }
    refuse_line(protocol, reason, now)?;
    Ok(Backoff::Refused)
}

fn retry_failure<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<Option<i64>> {
    let failures = protocol
        .sql()
        .optional(
            concat!(
                "INSERT INTO line_failure VALUES(1,1) ON CONFLICT(singleton)
                     DO UPDATE SET count=count+1 RETURNING ",
                sql_i64!("count")
            ),
            &[],
            |row| row.i64(0),
        )?
        .ok_or(Error::Protocol("missing failure count"))?;
    if !(1..i64::from(MAX_LINE_FAILURES)).contains(&failures) {
        return Ok(None);
    }
    let at = retry_at(now, failures, LINE_RETRY_MS.1);
    defer_drive(protocol, at)?;
    Ok(Some(at))
}

fn retry_at(now: i64, attempts: i64, cap: i64) -> i64 {
    let (first, _) = LINE_RETRY_MS;
    now.saturating_add((first << (attempts - 1).clamp(0, 16)).min(cap))
}

/// Backs a transient configure failure off without counting it toward the
/// refusal bound: an outage of the settings read, gateway or discovery never
/// ends a line. The delay doubles up to `LINE_RETRY_MS.1`, or
/// `LOGIN_RETRY_MS` while an unstarted turn waits for a sign-in, and the
/// drive timer and the earliest next attempt move together. An unstarted
/// turn that waits on it is reported to the tree, with `reason` and the
/// account whose sign-in ends it, unless the tree was last told the same.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn defer_configure<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    login: Option<AccountTarget>,
    now: i64,
) -> Result<i64> {
    let tx = protocol.sql();
    let attempts = tx
        .optional(
            concat!(
                "SELECT ",
                sql_i64!("attempts"),
                " FROM line_configure_retry"
            ),
            &[],
            |row| row.i64(0),
        )?
        .unwrap_or(0)
        .saturating_add(1);
    let state = require_state(protocol)?;
    let cap = if login.is_some() && state.turn.as_ref().is_some_and(waiting_to_start) {
        LOGIN_RETRY_MS
    } else {
        LINE_RETRY_MS.1
    };
    let at = retry_at(now, attempts, cap);
    tx.run(
        "INSERT INTO line_configure_retry VALUES(1,?1,?2)
         ON CONFLICT(singleton) DO UPDATE SET attempts=excluded.attempts,
         not_before=excluded.not_before",
        &[I64(attempts), I64(at)],
    )?;
    notify_deferred(protocol, reason, login, now, at)
}

/// How soon a line configures again after its runner had no free channel.
pub const RUNNER_BUSY_RETRY_MS: i64 = 1_000;

/// Paces the next configure after the line's runner refused a channel
/// because every one is in use: the drive tries again after
/// `RUNNER_BUSY_RETRY_MS`. The refusal is no configure failure: it counts no
/// attempt and leaves the configure backoff as it was. An unstarted turn
/// that waits on it is reported to the tree as in [`defer_configure`].
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn defer_busy<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    now: i64,
) -> Result<i64> {
    notify_deferred(
        protocol,
        reason,
        None,
        now,
        now.saturating_add(RUNNER_BUSY_RETRY_MS),
    )
}

/// Tells the tree that the unstarted turn waits until `at`, with `reason`,
/// unless that is what it was last told of the turn. While it has yet to take
/// one report of the turn no other is queued, so that an unreachable tree
/// piles up none: [`recheck_reported`] then finds what holds by then.
fn notify_deferred<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    login: Option<AccountTarget>,
    now: i64,
    at: i64,
) -> Result<i64> {
    let state = require_state(protocol)?;
    if state.unsettled() {
        arm_drive(protocol, at)?;
    }
    let Some(turn) = state.turn.filter(waiting_to_start) else {
        return Ok(at);
    };
    let told = format!("line-deferred:{}:", turn.command);
    let request = TreeRequest::LineDeferred {
        line: state.line,
        command: turn.command,
        reason: reason.to_owned(),
        login,
    };
    let said = plakous::model::sha256_hex(&[&serde_json::to_vec(&request)?]);
    if (protocol.last_sent(&state.tree, &told)?)
        .is_some_and(|(last, pending)| pending || last.ends_with(&said))
    {
        return Ok(at);
    }
    let msg_id = format!("{told}{at}:{said}");
    enqueue(
        protocol,
        &state.tree,
        &msg_id,
        request,
        now + FIRST_RETRY_MS,
    )?;
    Ok(at)
}

/// Has the line try now when the tree took a report of its unstarted turn and a
/// later try failed too: the reason may be another by now, and the backoff
/// would keep it from the tree for as long as an hour.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn recheck_reported<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    taken: &str,
    now: i64,
) -> Result<()> {
    if taken.starts_with("line-deferred:")
        && let Some(next) = configure_not_before(protocol)?
        && let Some(turn) = require_state(protocol)?.turn.filter(waiting_to_start)
        && let Some(told) = taken.strip_prefix(&format!("line-deferred:{}:", turn.command))
        && !told.starts_with(&format!("{next}:"))
    {
        end_backoff(protocol, now)?;
    }
    Ok(())
}

/// Has the line configure now if it backs off from that, and tells whether it
/// did. A failure after it counts as the first again.
fn end_backoff<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<bool> {
    let waits = configure_not_before(protocol)?.is_some();
    if waits {
        clear_configure_retry(protocol)?;
        arm_drive(protocol, now)?;
    }
    Ok(waits)
}

/// Whether the runtime has not started `turn` as far as the line knows: no
/// start was acknowledged, no feed fact names it, and no operator holds or
/// withdrew it.
const fn waiting_to_start(turn: &ActiveTurn) -> bool {
    turn.turn.is_none() && turn.fact.is_none() && !turn.held && !turn.interrupt
}

/// Withdraws the active turn the operator interrupted before it started,
/// once the published feed shows the runtime recorded no start for it, and
/// tells the tree. Returns false when the turn is not that turn.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn withdraw_unstarted<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    command: &str,
    now: i64,
) -> Result<bool> {
    let state = require_state(protocol)?;
    let withdrawing = state.turn.as_ref().is_some_and(|turn| {
        turn.command == command && turn.interrupt && turn.turn.is_none() && turn.fact.is_none()
    });
    if !withdrawing {
        return Ok(false);
    }
    withdraw_queued(protocol, &state, command, now)?;
    clear_failures(protocol)?;
    if (require_state(protocol)?.turn).is_some_and(|next| waiting_to_start(&next)) {
        // As for a new prompt, see `queue_turn`.
        clear_configure_retry(protocol)?;
    }
    Ok(true)
}

/// The earliest time the next configure may run after a transient failure.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn configure_not_before<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<Option<i64>> {
    Ok(protocol.sql().optional(
        concat!(
            "SELECT ",
            sql_i64!("not_before"),
            " FROM line_configure_retry"
        ),
        &[],
        |row| row.i64(0),
    )?)
}

/// Clears the transient configure backoff, after a configure succeeds or for
/// a turn that has not waited yet.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn clear_configure_retry<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<()> {
    protocol
        .sql()
        .run("DELETE FROM line_configure_retry", &[])?;
    Ok(())
}

/// One activation's view of the line's stored delivery failure count, which
/// a host's [`actor::LineHost::delivery_failed`] and
/// [`actor::LineHost::delivery_settled`] keep.
#[derive(Debug, Default)]
pub struct DeliveryRetry {
    /// No delivery failure is stored, as far as this activation knows.
    settled: std::cell::Cell<bool>,
}

impl DeliveryRetry {
    /// Counts one failed due redelivery in `database` and returns the consecutive
    /// failures so far, 1 when the count cannot be read.
    pub fn failed(&self, database: &impl super::sql::Database) -> u32 {
        self.settled.set(false);
        database
            .transaction(|tx| {
                tx.run(
                    "INSERT INTO line_delivery_retry VALUES(1,1) \
                     ON CONFLICT(singleton) DO UPDATE SET failures=failures+1",
                    &[],
                )?;
                tx.optional(
                    "SELECT CAST(failures AS TEXT) FROM line_delivery_retry",
                    &[],
                    |row| Ok(row.text(0)?.parse::<u32>().ok()),
                )
            })
            .ok()
            .flatten()
            .flatten()
            .unwrap_or(1)
    }

    /// Clears the stored count once a delivery settled, once per activation
    /// until the next failure.
    pub fn settled(&self, database: &impl super::sql::Database) {
        if self.settled.replace(true) {
            return;
        }
        let _ = database.transaction(|tx| {
            tx.run("DELETE FROM line_delivery_retry", &[])?;
            Ok::<_, super::sql::Error>(())
        });
    }
}

/// Clears the consecutive-failure count after the operation makes progress.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn clear_failures<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<()> {
    protocol.sql().run("DELETE FROM line_failure", &[])?;
    Ok(())
}

/// Records that the recorded seed cannot be installed and queues
/// `SeedRefused` for the tree once. Returns false when already refused.
///
/// # Errors
/// Returns an error if the line was created or SQL fails.
pub fn refuse_seed<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    now: i64,
) -> Result<bool> {
    let state = require_state(protocol)?;
    if state.phase == Phase::SeedRefused {
        return Ok(false);
    }
    if state.created || state.seed.is_none() {
        return Err(Error::Protocol(
            "only an uncreated seeded line can refuse its seed",
        ));
    }
    set_phase(protocol, Phase::SeedRefused)?;
    protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
    enqueue(
        protocol,
        &state.tree,
        "seed-refused",
        TreeRequest::SeedRefused {
            line: state.line,
            reason: reason.to_owned(),
        },
        now + FIRST_RETRY_MS,
    )?;
    Ok(true)
}

/// Records a model topology call for the tree, or returns its committed
/// reply. A parked wait completes with the tree's later wait result.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn topology_call<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    call: &str,
    tool: &TopologyTool,
    nested: bool,
    now: i64,
) -> Result<Option<TopologyReply>> {
    let state = require_state(protocol)?;
    let tx = protocol.sql();
    let recorded = tx.optional(
        "SELECT reply FROM line_topology WHERE call=?1",
        &[Text(call)],
        |row| optional_text(row, 0),
    )?;
    match recorded {
        Some(Some(reply)) => match serde_json::from_str(&reply)? {
            TopologyReply::Pending => {
                let result = tx.optional(
                    "SELECT result FROM line_wait WHERE call=?1",
                    &[Text(call)],
                    |row| Ok(row.text(0)?.to_owned()),
                )?;
                result
                    .map(|result| {
                        Ok(TopologyReply::Completed {
                            result: serde_json::from_str(&result)?,
                        })
                    })
                    .transpose()
            }
            reply => Ok(Some(reply)),
        },
        Some(None) => Ok(None),
        None => {
            // A cell's call names no turn: a parked cell may consume its
            // reply in a later turn.
            let command = state
                .turn
                .as_ref()
                .filter(|_| !nested)
                .map(|turn| turn.command.as_str());
            tx.run(
                "INSERT INTO line_topology VALUES(?1,NULL,?2)",
                &[Text(call), command.map_or(Null, Text)],
            )?;
            let request = TreeRequest::Topology(TopologyCall {
                call: call.to_owned(),
                attempt: state.attempt.clone(),
                tool: tool.clone(),
                nested,
            });
            enqueue(protocol, &state.tree, call, request, now + FIRST_RETRY_MS)?;
            Ok(None)
        }
    }
}

/// Reaps the receipt of a cell's call once the cell stored its answer: a
/// restored cell answers from its own journal and never sends it again.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn reap_cell_answer<S: Sql>(protocol: &ObjectTransaction<'_, S>, call: &str) -> Result<()> {
    let tx = protocol.sql();
    let answered = "SELECT call FROM line_topology WHERE call=?1 AND command IS NULL
                    AND reply IS NOT NULL";
    if tx.optional(answered, &[Text(call)], |_| Ok(()))?.is_some() {
        tx.run("DELETE FROM line_wait WHERE call=?1", &[Text(call)])?;
        tx.run("DELETE FROM line_topology WHERE call=?1", &[Text(call)])?;
    }
    Ok(())
}

/// Stores the tree's reply to a topology call when its receipt settles.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn record_topology_receipt<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    envelope: &Envelope,
    receipt: &Receipt,
) -> Result<()> {
    let Ok(TreeRequest::Topology(call)) = serde_json::from_value(envelope.body.clone()) else {
        return Ok(());
    };
    let reply = match &receipt.settlement {
        Settlement::Applied(body) => {
            serde_json::from_value(body.clone()).unwrap_or_else(|_| TopologyReply::Refused {
                code: TopologyErrorCode::SchemaMismatch,
                message: "the tree's reply was unreadable".to_owned(),
            })
        }
        Settlement::Fenced | Settlement::AlreadyApplied => TopologyReply::Refused {
            code: TopologyErrorCode::AttemptMismatch,
            message: "the tree fenced this call".to_owned(),
        },
    };
    protocol.sql().run(
        "UPDATE line_topology SET reply=?2 WHERE call=?1 AND reply IS NULL",
        &[Text(&call.call), Text(&serde_json::to_string(&reply)?)],
    )?;
    Ok(())
}

/// Clears a pending `HOLDING_UPGRADE` marker (and any unstarted inputs queued
/// behind it) when a `LineRefused { reseed: true }` receipt settles without
/// the tree confirming an in-place build upgrade (`{"kind":"reseeding"}`),
/// such as an older tree build during a deferred Cloudflare rollout that
/// ignored `reseed` and sent neither `Hold` nor `Release`. Without this,
/// subsequent `Recover` actions stay wedged.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn clear_unaccepted_upgrade_hold<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    envelope: &Envelope,
    receipt: &Receipt,
    now: i64,
) -> Result<()> {
    let Ok(TreeRequest::LineRefused { reseed: true, .. }) =
        serde_json::from_value(envelope.body.clone())
    else {
        return Ok(());
    };
    let confirmed = matches!(
        &receipt.settlement,
        Settlement::Applied(body) if body.get("kind").and_then(Value::as_str) == Some("reseeding")
    );
    if !confirmed
        && state(protocol)?.is_some_and(|line| line.phase == Phase::Refused)
        && is_upgrade_hold(protocol)?
    {
        discard_unstarted_inputs(protocol, now)?;
        set_phase(protocol, Phase::Refused)?;
        protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
    }
    Ok(())
}

/// Gives up on a line whose session could not start or reopen within the
/// actor's bound, and records one typed `LineRefused` for the tree. Returns
/// false when the line already ended.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn refuse_line<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    now: i64,
) -> Result<bool> {
    refuse_line_with(protocol, reason, false, false, now)
}

/// Refuses an open quiescent root line whose session cannot reopen on this
/// build and asks its tree to continue the session in place on a seeded
/// successor line.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn refuse_line_for_reseed<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    now: i64,
) -> Result<bool> {
    refuse_line_with(protocol, reason, true, false, now)
}

/// Refuses a line permanently when retrying or `RecoverSession` in place
/// cannot succeed (for example a non-quiescent incompatible-build checkpoint).
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn refuse_line_unrecoverable<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    now: i64,
) -> Result<bool> {
    refuse_line_with(protocol, reason, false, true, now)
}

fn refuse_line_with<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    reason: &str,
    reseed: bool,
    unrecoverable: bool,
    now: i64,
) -> Result<bool> {
    let state = require_state(protocol)?;
    if state.phase != Phase::Open {
        return Ok(false);
    }
    if reseed {
        settle_interrupted_unstarted(protocol, &state, now)?;
    }
    set_phase(protocol, Phase::Refused)?;
    if reseed {
        // Accept follow-ups already in flight on `tree -> line` ahead of the
        // tree's build-upgrade `Hold` so they hand over onto the seeded line
        // in order without re-arming drive on this refused build.
        protocol.sql().run(
            "INSERT OR IGNORE INTO line_instruction VALUES(?1)",
            &[Text(HOLDING_UPGRADE)],
        )?;
    }
    protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
    let request = TreeRequest::LineRefused {
        line: state.line,
        reason: reason.to_owned(),
        reseed,
        unrecoverable,
    };
    // A recovered line may refuse again, under a new message identity.
    let base = format!("line-refused:{now}");
    let mut id = base.clone();
    let mut again = 0_u32;
    while let Err(error) = enqueue(
        protocol,
        &state.tree,
        &id,
        request.clone(),
        now + FIRST_RETRY_MS,
    ) {
        if !matches!(error, Error::MessageIdInUse) {
            return Err(error);
        }
        again += 1;
        id = format!("{base}:{again}");
    }
    Ok(true)
}

fn require_state<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<LineState> {
    state(protocol)?.ok_or(Error::Protocol("line is not created"))
}

/// Records that the facade create committed.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn record_created<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<()> {
    require_state(protocol)?;
    protocol
        .sql()
        .run("UPDATE line_state SET created=1 WHERE singleton=1", &[])?;
    Ok(())
}

/// Queues committed feed records not yet published, in order, in facts
/// messages of at most [`FACTS_RECORDS`] records with the reads each record
/// needs, and moves the published head with each record of the line's
/// branch. The call identities whose answers the line's cells stored ride
/// ahead of the records, at most [`MAX_LINE_FACT_ANSWERS`] per message.
/// Each message names the line's `presentation` once it has one, and the
/// one with the active turn's terminal carries the timing in `end` with the
/// terminal's commit as its end, and the reply that turn left unfinished,
/// unless they do not fit together. Returns how many records and how many of
/// `cell_answers` were queued.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn publish_feed<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    records: &[FeedRecord],
    reads: &ReadCache,
    cell_answers: &[String],
    presentation: Option<&str>,
    end: Option<(&TurnTiming, Option<&UnfinishedReply>)>,
    now: i64,
) -> Result<(usize, usize)> {
    let state = require_state(protocol)?;
    let genesis = state.genesis;
    let active = state.turn.as_ref().map(|turn| turn.command.as_str());
    let mut fact = None;
    let mut accepted = None;
    let mut incomplete = false;
    let mut head = state.head;
    let mut seq = state.feed_seq;
    // Records missing between the published position and these are gone from
    // the feed, so asking for them again would not help the tree.
    let resends = records
        .iter()
        .find(|record| record.header().seq.get() > seq)
        .is_some_and(|record| record.header().seq.get() == seq + 1);
    let empty_batch = || LineFacts {
        presentation: presentation.map(str::to_owned),
        resends,
        ..LineFacts::default()
    };
    let mut batch = empty_batch();
    let mut bytes = 0;
    let mut queued = 0;
    let mut answered = 0;
    let mut answers = |batch: &mut LineFacts| {
        let next = (answered + MAX_LINE_FACT_ANSWERS).min(cell_answers.len());
        batch.cell_answers = cell_answers[answered..next].to_vec();
        answered = next;
    };
    for record in records {
        let header = record.header();
        let record_seq = header.seq.get();
        if header.session_id != genesis.session_id() || record_seq <= seq {
            continue;
        }
        let mut ended = None;
        let mut left = None;
        if header.branch_id == genesis.branch_id() {
            let checkpoint = match header.change {
                FeedChange::Created { genesis, .. } => Some(genesis),
                FeedChange::Advanced { checkpoint, .. } => Some(checkpoint),
                _ => None,
            };
            if let Some(checkpoint) = checkpoint {
                head = SessionLocator::new(genesis.session_id(), genesis.branch_id(), checkpoint);
            }
        }
        for item in record.facts() {
            match item {
                // A start an earlier activation sent: the turn is the
                // runtime's now, even if its acknowledgement was lost.
                FeedFact::CommandAccepted {
                    command_id,
                    turn_id: Some(turn_id),
                    ..
                } if Some(command_id.as_str()) == active => {
                    accepted = Some(turn_id.to_string());
                }
                FeedFact::CommandRejected { command_id, .. }
                    if Some(command_id.as_str()) == active =>
                {
                    fact = Some(TurnFact::Rejected);
                    incomplete = true;
                }
                FeedFact::TurnTerminal {
                    command_id,
                    outcome,
                    ..
                } if Some(command_id.as_str()) == active => {
                    fact = Some(TurnFact::Terminal);
                    incomplete = !matches!(outcome, FeedTurnOutcome::Completed { .. });
                    left = end.and_then(|end| end.1).filter(|_| incomplete);
                    ended = end.map(|end| end.0.clone()).map(|mut timing| {
                        timing.push(TurnMark {
                            phase: TimingPhase::TurnEnded,
                            at_ms: header.committed_at_ms,
                            detail: None,
                        });
                        timing
                    });
                }
                _ => {}
            }
        }
        let record_reads: Vec<_> = plan_reads(record)
            .into_iter()
            .filter_map(|request| {
                let value = reads.read(&request)?.clone();
                Some((request, value))
            })
            .collect();
        let mut size = serde_json::to_vec(record)?.len() + serde_json::to_vec(&record_reads)?.len();
        // The terminal goes either way.
        if let Some(reply) = left {
            let reply = serde_json::to_vec(reply)?.len();
            left = left.filter(|_| size + reply <= FACTS_BYTES);
            size += if left.is_some() { reply } else { 0 };
        }
        if !batch.records.is_empty()
            && (batch.records.len() == FACTS_RECORDS
                || batch.reads.len() + record_reads.len() > MAX_LINE_FACT_READS
                || bytes + size > FACTS_BYTES)
        {
            answers(&mut batch);
            queue_facts(
                protocol,
                &state.tree,
                genesis,
                std::mem::replace(&mut batch, empty_batch()),
                now,
            )?;
            bytes = 0;
        }
        bytes += size;
        if ended.is_some() {
            batch.timing = ended;
        }
        if left.is_some() {
            batch.unfinished = left.cloned();
        }
        batch.records.push(rebased(record, state.feed_base()));
        batch.reads.extend(record_reads);
        seq = record_seq;
        queued += 1;
    }
    if !batch.records.is_empty() {
        answers(&mut batch);
        queue_facts(protocol, &state.tree, genesis, batch, now)?;
    }
    if let (Some(turn), Some(command)) = (accepted, active) {
        protocol.sql().run(
            "UPDATE line_turn SET turn=?2 WHERE command=?1 AND settled=0 AND turn IS NULL",
            &[Text(command), Text(&turn)],
        )?;
    }
    if let (Some(fact), Some(command)) = (fact, active) {
        protocol.sql().run(
            "UPDATE line_turn SET fact=?2 WHERE command=?1 AND settled=0",
            &[Text(command), Text(fact.name())],
        )?;
    }
    if incomplete {
        pause_drain(protocol, &state)?;
    }
    if queued > 0 {
        protocol.sql().run(
            "UPDATE line_state SET head=?1,feed_seq=?2 WHERE singleton=1",
            &[
                Text(&head.to_string()),
                I64(i64::try_from(seq).map_err(|_| Error::CounterExhausted)?),
            ],
        )?;
    }
    Ok((queued, answered))
}

/// Whether `record` ends the turn that `command` started.
fn ends_turn(record: &FeedRecord, command: &str) -> bool {
    let ends = |fact: &FeedFact| matches!(fact, FeedFact::TurnTerminal { command_id, .. } if command_id.as_str() == command);
    record.facts().iter().any(ends)
}

/// `record` where the session's feed continues past `base`.
fn rebased(record: &FeedRecord, base: u64) -> FeedRecord {
    let mut header = *record.header();
    header.seq = FeedSeq::new(header.seq.get().saturating_add(base));
    FeedRecord::from_store(header, record.facts().to_vec())
}

/// Queues one facts message without records under `msg_id`: at most
/// [`MAX_LINE_FACT_NESTED`] of `nested`, the line's cells' nested call steps,
/// and at most [`MAX_LINE_FACT_ANSWERS`] of `cell_answers`. The caller
/// queues every committed record first, so each step follows the record
/// that gave its cell's call a row. Returns how many of each were queued.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn publish_cells<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    nested: &[NestedCallFact],
    cell_answers: &[String],
    presentation: Option<&str>,
    msg_id: &str,
    now: i64,
) -> Result<(usize, usize)> {
    let state = require_state(protocol)?;
    let nested = &nested[..nested.len().min(MAX_LINE_FACT_NESTED)];
    let cell_answers = &cell_answers[..cell_answers.len().min(MAX_LINE_FACT_ANSWERS)];
    if nested.is_empty() && cell_answers.is_empty() {
        return Ok((0, 0));
    }
    let request = TreeRequest::Facts(LineFacts {
        cell_answers: cell_answers.to_vec(),
        nested_calls: nested.to_vec(),
        presentation: presentation.map(str::to_owned),
        ..LineFacts::default()
    });
    enqueue(protocol, &state.tree, msg_id, request, now + FIRST_RETRY_MS)?;
    Ok((nested.len(), cell_answers.len()))
}

/// Tells the tree once why the line's skills listing left skills out, at
/// most [`MAX_LINE_NOTICES`], the last naming how many more there were.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn publish_skill_notices<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    notices: &[String],
    now: i64,
) -> Result<()> {
    let mut notices = notices.to_vec();
    if notices.len() > MAX_LINE_NOTICES {
        let more = notices.len() - (MAX_LINE_NOTICES - 1);
        notices.truncate(MAX_LINE_NOTICES - 1);
        notices.push(format!("{more} more skills were not listed"));
    }
    publish_notices(protocol, "line-skill-notices", notices, now)
}

/// The session warning of a compaction that failed with `diagnostic`,
/// told to the tree once under the compaction's `workflow` identity.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn publish_compaction_failure<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    workflow: &str,
    diagnostic: &str,
    now: i64,
) -> Result<()> {
    publish_notices(
        protocol,
        &format!("line-compaction-failed:{workflow}"),
        vec![format!("compaction failed: {diagnostic}")],
        now,
    )
}

/// The session's line for a process the user stopped, told to the tree once
/// per process. It names the command as the transcript shows it, redacted. A
/// line that is not created has no session to tell.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn publish_user_stop<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    job: &plakous::runner::protocol::TerminalJob,
    now: i64,
) -> Result<()> {
    if state(protocol)?.is_none() {
        return Ok(());
    }
    let command = crate::hosted::sessions::process_subject(&job.command);
    publish_notices(
        protocol,
        &format!("line-user-stop:{}", job.session.as_str()),
        vec![format!("You stopped a background process: {command}")],
        now,
    )
}

/// One facts message without records that carries `notices` for the
/// line's session, once under `msg_id`.
fn publish_notices<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    msg_id: &str,
    notices: Vec<String>,
    now: i64,
) -> Result<()> {
    if notices.is_empty() {
        return Ok(());
    }
    let state = require_state(protocol)?;
    let request = TreeRequest::Facts(LineFacts {
        notices,
        ..LineFacts::default()
    });
    match enqueue(protocol, &state.tree, msg_id, request, now + FIRST_RETRY_MS) {
        Ok(()) | Err(Error::MessageIdInUse) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Tells the tree once when the usage limit that failed `turn` resets.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn publish_limit_reset<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    turn: &str,
    resets_at: u64,
    now: i64,
) -> Result<()> {
    let state = require_state(protocol)?;
    let request = TreeRequest::LimitReset {
        turn: turn.to_owned(),
        resets_at,
    };
    let msg_id = format!("line-limit-reset:{turn}");
    match enqueue(
        protocol,
        &state.tree,
        &msg_id,
        request,
        now + FIRST_RETRY_MS,
    ) {
        Ok(()) | Err(Error::MessageIdInUse) => Ok(()),
        Err(error) => Err(error),
    }
}

fn queue_facts<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    tree: &str,
    genesis: SessionLocator,
    facts: LineFacts,
    now: i64,
) -> Result<()> {
    let last = facts
        .records
        .last()
        .map_or(0, |record| record.header().seq.get());
    let request = TreeRequest::Facts(facts);
    let base = format!("facts:{}:{last}", genesis.session_id());
    let mut id = base.clone();
    let mut again = 0_u32;
    // Records the tree asked for again take the next free name.
    while let Err(error) = enqueue(protocol, tree, &id, request.clone(), now + FIRST_RETRY_MS) {
        if !matches!(error, Error::MessageIdInUse) {
            return Err(error);
        }
        again += 1;
        id = format!("{base}:{again}");
    }
    Ok(())
}

/// Moves the published position back to the last record the tree has when the
/// tree answers facts with a gap. Returns whether records must be sent again.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn rewind_feed<S: Sql>(protocol: &ObjectTransaction<'_, S>, receipt: &Receipt) -> Result<bool> {
    let Settlement::Applied(body) = &receipt.settlement else {
        return Ok(false);
    };
    let Ok(FactsGap { resend_after }) = FactsGap::deserialize(body) else {
        return Ok(false);
    };
    rewind(protocol, &require_state(protocol)?, resend_after)
}

/// Moves the published position back to session record `after`. Returns
/// whether it moved.
fn rewind<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    state: &LineState,
    after: u64,
) -> Result<bool> {
    // Records before a line took the session over are not this line's.
    let Some(seq) = after
        .checked_sub(state.feed_base())
        .filter(|seq| *seq < state.feed_seq)
    else {
        return Ok(false);
    };
    protocol.sql().run(
        "UPDATE line_state SET feed_seq=?1 WHERE singleton=1",
        &[I64(i64::try_from(seq).map_err(|_| Error::CounterExhausted)?)],
    )?;
    Ok(true)
}

/// Records the runtime turn the start acknowledged.
///
/// # Errors
/// Returns an error if the command is not the active turn or SQL fails.
pub fn record_turn<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    command: &str,
    turn: &str,
) -> Result<()> {
    let changed = protocol.sql().run(
        "UPDATE line_turn SET turn=?2 WHERE command=?1 AND settled=0
         AND (turn IS NULL OR turn=?2)",
        &[Text(command), Text(turn)],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Protocol("turn is not active or changed identity"))
    }
}

/// Settles the active turn once a published feed fact names its command:
/// its `CommandRejected` or its single `TurnTerminal`. Returns false when it
/// was already settled.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn settle_turn<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    command: &str,
    turn: Option<&str>,
) -> Result<bool> {
    let tx = protocol.sql();
    let fact = tx.optional(
        "SELECT fact FROM line_turn WHERE command=?1 AND settled=0",
        &[Text(command)],
        |row| row.is_null(0).map(|null| !null),
    )?;
    match fact {
        None => return Ok(false),
        Some(false) => {
            return Err(Error::Protocol(
                "a turn settles only on a published fact naming its command",
            ));
        }
        Some(true) => {}
    }
    let changed = tx.run(
        "UPDATE line_turn SET settled=1,turn=coalesce(turn,?2) WHERE command=?1 AND settled=0",
        &[Text(command), turn.map_or(Null, Text)],
    )?;
    clear_failures(protocol)?;
    // The settled turn's model calls are never replayed: their receipts go.
    tx.run(
        "DELETE FROM line_wait WHERE call IN (SELECT call FROM line_topology WHERE command=?1)",
        &[Text(command)],
    )?;
    tx.run(
        "DELETE FROM line_topology WHERE command=?1",
        &[Text(command)],
    )?;
    tx.run(
        "DELETE FROM line_turn WHERE settled=1 AND ord <=
         (SELECT max(ord) FROM line_turn) - ?1",
        &[I64(SETTLED_TURNS_KEPT)],
    )?;
    // A child's undispatched mail steer is not promoted: the tree withdraws
    // it at the turn's terminal and the mail stays unread for the child's
    // next command or wait.
    let promote = state(protocol)?.is_some_and(|state| !state.binding.spawned_child);
    if let Some(turn_id) = turn.filter(|_| promote) {
        // Any steer admitted for this turn that was not dispatched before the turn ended
        // is promoted into a queued follow-up turn so the user's message is never dropped.
        // A recovered runner answer was never admitted by the tree, so it never starts a
        // turn: it stays queued for the next admitted turn. Nor does the notice of a
        // message to a sub-agent: like a child's mail, the tree withdraws it.
        tx.run(
            "INSERT OR IGNORE INTO line_turn
             SELECT command, (SELECT coalesce(max(ord),0) FROM line_turn) + row_number() OVER (ORDER BY ord),
                    text,NULL,0,NULL,0 FROM line_steer
             WHERE applied=0 AND (target_turn='' OR target_turn=?1)
             AND command NOT LIKE 'recovered:%' AND substr(command,1,length(?2))<>?2",
            &[Text(turn_id), Text(USER_MAIL)],
        )?;
    }
    if turn.is_some() {
        tx.run(
            "UPDATE line_steer SET applied=1
             WHERE applied=0 AND command NOT LIKE 'recovered:%'",
            &[],
        )?;
    }
    tx.run(
        "DELETE FROM line_steer WHERE applied=1 AND ord <=
         (SELECT max(ord) FROM line_steer) - ?1",
        &[I64(SETTLED_TURNS_KEPT)],
    )?;
    Ok(changed == 1)
}

/// One queued mid-turn steer waiting to be injected into the active turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingSteer {
    /// Stable command id.
    pub command: String,
    /// Targeted turn id (or empty if submitted before turn_id was recorded).
    pub target_turn: String,
    /// Operator text.
    pub text: String,
}

/// Returns unapplied steers targeting `turn_id` (or the active turn), in FIFO order.
pub fn pending_steers<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    turn_id: &str,
) -> Result<Vec<PendingSteer>> {
    let mut rows = Vec::new();
    protocol.sql().visit(
        "SELECT command,target_turn,text FROM line_steer
         WHERE applied=0 AND (target_turn='' OR target_turn=?1)
         ORDER BY ord ASC",
        &[Text(turn_id)],
        |row| {
            rows.push(PendingSteer {
                command: row.text(0)?.to_owned(),
                target_turn: row.text(1)?.to_owned(),
                text: row.text(2)?.to_owned(),
            });
            Ok(())
        },
    )?;
    Ok(rows)
}

const QUEUE_STEER: &str = "INSERT OR IGNORE INTO line_steer
         SELECT ?1,coalesce(max(ord),0)+1,'',?2,0 FROM line_steer";

/// Queues a recovered runner answer as a steer for whatever turn is active,
/// or for the next admitted turn if none takes it. `command`, prefixed
/// `recovered:`, keys it, so it is queued once; it never starts a turn.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn queue_line_steer<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    command: &str,
    text: &str,
    now: i64,
) -> Result<()> {
    protocol
        .sql()
        .run(QUEUE_STEER, &[Text(command), Text(text)])?;
    arm_drive(protocol, now)
}

/// Admits the host's own wake turn once: `command` keys it, so a repeated
/// wake is one turn. It starts as a host instruction, queued behind any
/// unsettled turn, and the drive timer runs it. Returns whether it was
/// admitted now.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn admit_host_wake<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    command: &str,
    text: &str,
    now: i64,
) -> Result<bool> {
    let tx = protocol.sql();
    let known = tx.optional(
        "SELECT command FROM line_command WHERE command=?1",
        &[Text(command)],
        |_| Ok(()),
    )?;
    // A job that ends while the line settles for an account move keeps its
    // wake, which refuses the hold. A paused line gets none: the user's next
    // prompt tells the model of the job.
    if known.is_some()
        || state(protocol)?.is_none_or(|state| {
            state.paused || !matches!(state.phase, Phase::Open | Phase::Holding(_))
        })
    {
        return Ok(false);
    }
    let text_sha = plakous::model::sha256_hex(&[text.as_bytes()]);
    tx.run(
        "INSERT INTO line_turn
         SELECT ?1,coalesce(max(ord),0)+1,?2,NULL,0,NULL,0 FROM line_turn",
        &[Text(command), Text(text)],
    )?;
    tx.run("INSERT INTO line_instruction VALUES(?1)", &[Text(command)])?;
    remember_command(protocol, command, &text_sha, now)?;
    Ok(true)
}

/// Marks one mid-turn steer as dispatched to the agent runtime.
pub fn mark_steer_applied<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    command: &str,
) -> Result<()> {
    protocol.sql().run(
        "UPDATE line_steer SET applied=1 WHERE command=?1",
        &[Text(command)],
    )?;
    Ok(())
}

/// One queued follow-up: an unsettled turn behind the active one.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct QueuedTurn {
    /// The follow-up's command id, which is also its queue item id.
    pub id: String,
    /// Starts at 1 and advances with each applied operator change.
    pub revision: u64,
    /// The text the turn will start with.
    pub text: String,
}

/// The queued follow-ups and whether their drain waits for the operator.
/// The Line writes it and Home's viewport reads it.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct QueueView {
    /// Queued follow-ups in delivery order.
    pub items: Vec<QueuedTurn>,
    /// Whether the queue is paused until the operator resumes it.
    pub paused: bool,
}

/// Queued follow-ups in delivery order. The first unsettled turn is the
/// active one and is never listed, unless the paused drain holds it.
///
/// # Errors
/// Returns an error if SQL fails.
fn queue<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<QueueView> {
    let tx = protocol.sql();
    let pause = drain_pause(tx)?;
    let mut first = true;
    let mut items = Vec::new();
    tx.visit(
        concat!(
            "SELECT t.command,t.text,",
            sql_i64!("coalesce(q.revision,1)"),
            ",",
            sql_i64!("t.turn IS NOT NULL OR t.fact IS NOT NULL"),
            " FROM line_turn t LEFT JOIN line_queue q ON q.command=t.command
             WHERE t.settled=0 AND t.interrupt=0 ORDER BY t.ord ASC"
        ),
        &[],
        |row| {
            let id = row.text(0)?;
            if !first || held(pause.as_ref(), id, row.i64(3)? != 0) {
                items.push(QueuedTurn {
                    id: id.to_owned(),
                    text: row.text(1)?.to_owned(),
                    revision: u64::try_from(row.i64(2)?).map_err(|_| super::sql::Error::Shape)?,
                });
            }
            first = false;
            Ok(())
        },
    )?;
    Ok(QueueView {
        paused: !items.is_empty() && pause.is_some(),
        items,
    })
}

/// Whether the line is waiting out a transient configure, runner-busy, or
/// start/reopen backoff.
fn is_deferred<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<bool> {
    let backing_off = protocol
        .sql()
        .optional(
            "SELECT 'failure' FROM line_failure UNION ALL SELECT 'configure' FROM line_configure_retry LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_some();
    if backing_off {
        return Ok(true);
    }
    Ok(protocol
        .timer_deadline(LocalTimerKind::LineDrive, DRIVE)?
        .is_some_and(|deadline| deadline > now))
}

/// Unsettled root commands on this line that a session delete may close
/// without dropping work that is running or starting: follow-ups held behind
/// a paused drain, and (when `idle` is true and the line is deferred on a
/// transient failure or busy runner) unstarted turns (`turn IS NULL` and
/// `fact IS NULL`).
///
/// # Errors
/// Returns an error if SQL fails.
pub fn closable_for_delete<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    idle: bool,
    now: i64,
) -> Result<Vec<String>> {
    let Some(state) = state(protocol)? else {
        return Ok(Vec::new());
    };
    if state.phase != Phase::Open {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    let queued = queue(protocol)?;
    if queued.paused {
        ids.extend(queued.items.into_iter().map(|item| item.id));
    }
    if idle
        && state
            .turn
            .as_ref()
            .is_some_and(|turn| turn.turn.is_none() && turn.fact.is_none() && !turn.held)
        && is_deferred(protocol, now)?
    {
        protocol.sql().visit(
            "SELECT command FROM line_turn
             WHERE settled=0 AND turn IS NULL AND fact IS NULL
             ORDER BY ord ASC",
            &[],
            |row| {
                let id = row.text(0)?.to_owned();
                if !ids.contains(&id) {
                    ids.push(id);
                }
                Ok(())
            },
        )?;
    }
    Ok(ids)
}

/// An operator change to one queued follow-up, named by its id and the
/// revision the operator saw. Home writes it from a client's queue op and
/// the Line applies it.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QueueEdit {
    /// Replace its text.
    Edit {
        /// Queue item id.
        id: String,
        /// Observed revision.
        revision: u64,
        /// Replacement text.
        text: String,
    },
    /// Remove it; the tree withdraws its command.
    Delete {
        /// Queue item id.
        id: String,
        /// Observed revision.
        revision: u64,
    },
    /// Deliver it next, when the active turn ends.
    SendNow {
        /// Queue item id.
        id: String,
        /// Observed revision.
        revision: u64,
    },
    /// Move it to a zero-based position in the queue.
    Move {
        /// Queue item id.
        id: String,
        /// Observed revision.
        revision: u64,
        /// Requested position, clamped to the queue.
        new_index: usize,
    },
    /// The operator's `ResumeQueueDrain`: queued follow-ups drain again.
    Resume,
    /// The operator's `Recover`: reopen a refused line in place, retry a line
    /// backing off a failed start or reopen now, or reopen the session of an
    /// idle one, whose last turn may need it.
    Recover,
    /// Somebody signed in to the line's account, or may have: end only its
    /// configure backoff, and leave a line without one alone.
    SignedIn,
    /// The operator's interrupt of a prompt the line has not started:
    /// withdraw it instead of starting it.
    Withdraw,
    /// The session is being deleted: drop every follow-up the paused drain
    /// holds, as a delete of each.
    DiscardHeld,
}

/// Has the drive reopen the open line's session now, which closes a turn that
/// needs it, and tell the tree once that is done.
fn reopen<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<()> {
    protocol.sql().run(
        "INSERT OR IGNORE INTO line_instruction VALUES(?1)",
        &[Text(RECOVERING)],
    )?;
    retry_now(protocol, now)
}

fn retry_now<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<()> {
    let tx = protocol.sql();
    tx.run("DELETE FROM line_failure", &[])?;
    tx.run("DELETE FROM line_configure_retry", &[])?;
    arm_drive(protocol, now)
}

/// Ends the recovery of a line whose session is open again and whose records
/// are all on their way: tells the tree that its node can run.
///
/// # Errors
/// Returns an error if the line is not created or SQL fails.
pub fn finish_recovery<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<()> {
    let state = require_state(protocol)?;
    if !state.recovering {
        return Ok(());
    }
    set_phase(protocol, Phase::Open)?;
    let request = TreeRequest::LineRecovered {
        line: state.line.clone(),
        attempt: state.attempt,
    };
    let id = format!("line-recovered:{now}");
    match enqueue(protocol, &state.tree, &id, request, now) {
        Ok(()) | Err(Error::MessageIdInUse) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Discards unstarted queued turns and steers whose commands the tree already
/// rejected when the line refused, scheduling image release for each.
fn discard_unstarted_inputs<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<()> {
    let tx = protocol.sql();
    let mut discarded = Vec::new();
    tx.visit(
        "SELECT command FROM line_turn WHERE settled=0 AND turn IS NULL AND fact IS NULL
         UNION SELECT command FROM line_steer WHERE applied=0",
        &[],
        |row| {
            discarded.push(row.text(0)?.to_owned());
            Ok(())
        },
    )?;
    for command in discarded {
        protocol.set_timer(LocalTimerKind::ImageRelease, &command, now)?;
    }
    tx.run(
        "UPDATE line_turn SET settled=1
         WHERE settled=0 AND turn IS NULL AND fact IS NULL",
        &[],
    )?;
    tx.run("UPDATE line_steer SET applied=1 WHERE applied=0", &[])?;
    Ok(())
}

/// Reopens a refused or idle line in place, as the native `Recover`: the
/// failure count and configure backoff reset, the drive opens the session now
/// and then the tree learns the node can run. A refused line first drops the
/// follow-ups the tree already rejected and pauses its queue. Another open line
/// that backs off retries now. Returns false when there is nothing to recover.
fn recover_line<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    state: LineState,
    now: i64,
) -> Result<bool> {
    let tx = protocol.sql();
    let backing_off = tx
        .optional(
            "SELECT 'failure' FROM line_failure UNION ALL SELECT 'configure' FROM line_configure_retry LIMIT 1",
            &[],
            |_| Ok(()),
        )?
        .is_some();
    match state.phase {
        Phase::Open if state.idle() => reopen(protocol, now)?,
        Phase::Open if backing_off => retry_now(protocol, now)?,
        Phase::Refused => {
            if is_upgrade_hold(protocol)? {
                // In-place build continuation is already awaiting the tree's
                // `Hold`; coalesce without clearing `HOLDING_UPGRADE` or
                // discarding in-flight prompts/steers/images.
                return Ok(false);
            }
            set_phase(protocol, Phase::Open)?;
            // The tree rejected every command the line had not started when
            // it refused; only a started turn still runs to its terminal.
            discard_unstarted_inputs(protocol, now)?;
            pause_drain(protocol, &state)?;
            reopen(protocol, now)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Drops any unstarted turn the operator already marked for withdrawal
/// (`interrupt=1`, `turn IS NULL`, `fact IS NULL`) and notifies the tree,
/// so an in-place hold or build-upgrade continuation never resurrects a
/// withdrawn prompt on the successor line.
fn settle_interrupted_unstarted<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    state: &LineState,
    now: i64,
) -> Result<()> {
    let mut interrupted = Vec::new();
    protocol.sql().visit(
        "SELECT command FROM line_turn
         WHERE settled=0 AND turn IS NULL AND fact IS NULL AND interrupt=1
         ORDER BY ord ASC",
        &[],
        |row| {
            interrupted.push(row.text(0)?.to_owned());
            Ok(())
        },
    )?;
    for command in interrupted {
        withdraw_queued(protocol, state, &command, now)?;
    }
    Ok(())
}

/// Drops queued follow-up `id` and withdraws its command from the tree.
fn withdraw_queued<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    state: &LineState,
    id: &str,
    now: i64,
) -> Result<()> {
    let tx = protocol.sql();
    tx.run("DELETE FROM line_turn WHERE command=?1", &[Text(id)])?;
    tx.run("DELETE FROM line_queue WHERE command=?1", &[Text(id)])?;
    protocol.set_timer(LocalTimerKind::ImageRelease, id, now)?;
    let request = TreeRequest::QueueWithdrawn {
        line: state.line.clone(),
        command: id.to_owned(),
    };
    enqueue(
        protocol,
        &state.tree,
        &format!("queue-withdrawn:{id}"),
        request,
        now + FIRST_RETRY_MS,
    )
}

/// Applies one queue change only when the item is still queued at the
/// revision the operator saw. Returns whether it applied. A deleted item's
/// command is withdrawn from the tree through the outbox.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn edit_queue<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    edit: &QueueEdit,
    now: i64,
) -> Result<bool> {
    let Some(state) = state(protocol)? else {
        return Ok(false);
    };
    let tx = protocol.sql();
    let (id, revision) = match edit {
        QueueEdit::Recover => return recover_line(protocol, state, now),
        QueueEdit::Withdraw
            if is_upgrade_hold(protocol)?
                && matches!(state.phase, Phase::Refused | Phase::Holding(_)) =>
        {
            // An operator stop while an in-place build continuation is holding
            // cancels an unstarted prompt before `answer_hold` exports it.
            let Some(turn) = state.turn.filter(waiting_to_start) else {
                return Ok(false);
            };
            tx.run(
                "UPDATE line_turn SET interrupt=1 WHERE command=?1",
                &[Text(&turn.command)],
            )?;
            return Ok(true);
        }
        _ if state.phase != Phase::Open => return Ok(false),
        QueueEdit::Resume => {
            tx.run("DELETE FROM line_drain", &[])?;
            arm_drive(protocol, now)?;
            if !runner::host(protocol)?.watched.is_empty() {
                runner::arm_job_watch(protocol, now)?;
            }
            return Ok(true);
        }
        QueueEdit::SignedIn => return end_backoff(protocol, now),
        QueueEdit::Withdraw => {
            // Only the drive can withdraw, once the feed confirms no start.
            let Some(turn) = state.turn.filter(waiting_to_start) else {
                return Ok(false);
            };
            tx.run(
                "UPDATE line_turn SET interrupt=1 WHERE command=?1",
                &[Text(&turn.command)],
            )?;
            arm_drive(protocol, now)?;
            return Ok(true);
        }
        QueueEdit::DiscardHeld => {
            let Some(pause) = drain_pause(tx)? else {
                return Ok(false);
            };
            let mut dropped = false;
            for item in queue(protocol)?.items {
                if pause.admit.as_ref() != Some(&item.id) {
                    withdraw_queued(protocol, &state, &item.id, now)?;
                    dropped = true;
                }
            }
            return Ok(dropped);
        }
        QueueEdit::Edit { id, revision, .. }
        | QueueEdit::Delete { id, revision }
        | QueueEdit::SendNow { id, revision }
        | QueueEdit::Move { id, revision, .. } => (id, *revision),
    };
    let mut queued = queue(protocol)?.items;
    let Some(index) = queued
        .iter()
        .position(|item| item.id == *id && item.revision == revision)
    else {
        return Ok(false);
    };
    let order = match edit {
        QueueEdit::Edit { text, .. } => {
            if text.trim().is_empty()
                || text.len() > MAX_PROMPT_BYTES
                || !queue_fits(tx, Some(id), text)?
                || TextBlock::new(text.as_str(), None).is_err()
            {
                return Ok(false);
            }
            tx.run(
                "UPDATE line_turn SET text=?2 WHERE command=?1 AND settled=0",
                &[Text(id), Text(text)],
            )?;
            None
        }
        QueueEdit::Delete { .. } => {
            withdraw_queued(protocol, &state, id, now)?;
            return Ok(true);
        }
        QueueEdit::SendNow { .. } => Some(0),
        QueueEdit::Move { new_index, .. } => Some((*new_index).min(queued.len() - 1)),
        QueueEdit::Resume
        | QueueEdit::Recover
        | QueueEdit::SignedIn
        | QueueEdit::Withdraw
        | QueueEdit::DiscardHeld => {
            return Ok(false);
        }
    };
    if let Some(position) = order {
        let item = queued.remove(index);
        queued.insert(position, item);
        // Renumber behind the active turn, keeping `ord` unique throughout.
        for item in &queued {
            tx.run(
                "UPDATE line_turn SET ord=(SELECT max(ord) FROM line_turn)+1 WHERE command=?1",
                &[Text(&item.id)],
            )?;
        }
    }
    tx.run(
        "INSERT INTO line_queue VALUES(?1,2)
         ON CONFLICT(command) DO UPDATE SET revision=revision+1",
        &[Text(id)],
    )?;
    Ok(true)
}

/// Whether a manual compaction was admitted, or why not.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactAdmission {
    /// Recorded; the actor runs it once the line is idle. A repeated
    /// operation gets this answer again.
    Accepted,
    /// A turn is running or queued.
    Busy,
    /// Another manual compaction has no outcome yet.
    InFlight,
    /// The line has no session or no committed turn to compact.
    Nothing,
}

/// Records one manual compaction of the line's head, before anything is
/// dispatched. The actor runs it under `operation`, so a reset resumes the
/// same paid operation instead of dispatching another.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn request_compaction<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    operation: &str,
    now: i64,
) -> Result<CompactAdmission> {
    let tx = protocol.sql();
    if tx
        .optional(
            "SELECT operation FROM line_compact WHERE operation=?1",
            &[Text(operation)],
            |_| Ok(()),
        )?
        .is_some()
    {
        return Ok(CompactAdmission::Accepted);
    }
    let Some(state) = state(protocol)? else {
        return Ok(CompactAdmission::Nothing);
    };
    if state.phase != Phase::Open || !state.created || state.head == state.genesis {
        return Ok(CompactAdmission::Nothing);
    }
    if state.compaction.is_some() {
        return Ok(CompactAdmission::InFlight);
    }
    if state.turn.as_ref().is_some_and(|turn| !turn.held) {
        return Ok(CompactAdmission::Busy);
    }
    if SessionOperationId::new(operation).is_err() || operation.ends_with(":placeholders") {
        return Err(Error::Protocol("invalid compaction operation"));
    }
    tx.run(
        "INSERT INTO line_compact
         SELECT ?1,coalesce(max(ord),0)+1,NULL,NULL FROM line_compact",
        &[Text(operation)],
    )?;
    tx.run(
        "DELETE FROM line_compact WHERE outcome IS NOT NULL AND ord <=
         (SELECT max(ord) FROM line_compact) - ?1",
        &[I64(SETTLED_COMPACTIONS_KEPT)],
    )?;
    arm_drive(protocol, now)?;
    Ok(CompactAdmission::Accepted)
}

/// The source a pending compaction was first dispatched from, recording
/// `head` as that source when none is recorded yet. A resumed compaction
/// always names the same operation and source.
///
/// # Errors
/// Returns an error if the compaction is not pending or SQL fails.
pub fn compaction_source<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    operation: &str,
    head: SessionLocator,
) -> Result<SessionLocator> {
    protocol
        .sql()
        .optional(
            "UPDATE line_compact SET source=coalesce(source,?2)
             WHERE operation=?1 AND outcome IS NULL RETURNING source",
            &[Text(operation), Text(&head.to_string())],
            |row| Ok(locator(row.text(0)?)),
        )?
        .ok_or(Error::Protocol("compaction is not pending"))?
}

/// Recorded manual compactions, oldest first, with their outcome once
/// settled: what the facade answered for each operation.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn compactions<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
) -> Result<Vec<(String, Option<String>)>> {
    let mut rows = Vec::new();
    protocol.sql().visit(
        "SELECT operation,outcome FROM line_compact ORDER BY ord ASC",
        &[],
        |row| {
            rows.push((row.text(0)?.to_owned(), optional_text(row, 1)?));
            Ok(())
        },
    )?;
    Ok(rows)
}

/// Records a manual compaction's outcome; the line may then run turns.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn settle_compaction<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    operation: &str,
    outcome: &str,
) -> Result<()> {
    let tx = protocol.sql();
    tx.run(
        "UPDATE line_compact SET outcome=?2 WHERE operation=?1 AND outcome IS NULL",
        &[Text(operation), Text(outcome)],
    )?;
    tx.run("DELETE FROM line_failure", &[])?;
    Ok(())
}

/// Bounds transient compaction retries (`Busy` / `OutcomeUnknown`) with the
/// line failure counter so a stuck compaction never holds turns forever.
/// Returns `Some(retry_at)` to back off, or `None` once settled as `"failed"`.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn back_off_compaction<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    operation: &str,
    now: i64,
) -> Result<Option<i64>> {
    let retry = retry_failure(protocol, now)?;
    if retry.is_none() {
        settle_compaction(protocol, operation, "failed")?;
    }
    Ok(retry)
}

/// Marks a closing line released. Returns false unless it was closing.
///
/// # Errors
/// Returns an error if a turn is still unsettled or SQL fails.
pub fn settle_close<S: Sql>(protocol: &ObjectTransaction<'_, S>) -> Result<bool> {
    let state = require_state(protocol)?;
    if state.phase != Phase::Closing {
        return Ok(false);
    }
    if state.turn.is_some() {
        return Err(Error::Protocol("close with an unsettled turn"));
    }
    set_phase(protocol, Phase::Closed)?;
    protocol.cancel_timer(LocalTimerKind::LineDrive, DRIVE)?;
    // A closed line runs no cell again.
    protocol.sql().run("DELETE FROM line_wait", &[])?;
    protocol.sql().run("DELETE FROM line_topology", &[])?;
    Ok(true)
}

/// Work due at an alarm.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct AlarmWork {
    /// Run the actor.
    pub drive: bool,
    /// Renew this generation's runner owner lease.
    pub renew: bool,
    /// Ask the runner whether a promoted job ended.
    pub job_watch: bool,
    /// A Line has one outbound stream, to its Tree.
    retry_head: Option<(String, i64)>,
    /// Commands whose staged attachments Home can reclaim.
    pub release_images: Vec<String>,
}

/// Claims due timers. A due drive timer is consumed and, while the line is
/// unsettled, replaced by the next keepalive in the same transaction.
///
/// # Errors
/// Returns an error if SQL fails.
pub fn take_due<S: Sql>(protocol: &ObjectTransaction<'_, S>, now: i64) -> Result<AlarmWork> {
    let mut work = AlarmWork::default();
    for timer in protocol.due_timers(now, 64)? {
        match &timer.effect {
            super::DueTimer::Redelivery { dst, seq } => {
                // The alarm always flushes. Move the due head out of the way
                // now, but leave a retry in case the activation dies mid-RPC.
                if protocol.retry_at(dst, *seq, now + FIRST_RETRY_MS)? {
                    work.retry_head = Some((dst.clone(), *seq));
                }
            }
            super::DueTimer::Local {
                kind: LocalTimerKind::ImageRelease,
                key,
            } => {
                protocol.set_timer(LocalTimerKind::ImageRelease, key, now + DRIVE_INTERVAL_MS)?;
                work.release_images.push(key.clone());
            }
            super::DueTimer::Local {
                kind: LocalTimerKind::LineDrive,
                ..
            } => work.drive |= drive(protocol, &timer, now)?,
            super::DueTimer::Local {
                kind: LocalTimerKind::OwnerRenewal,
                ..
            } => work.renew |= protocol.take_timer(&timer, now)?,
            super::DueTimer::Local {
                kind: LocalTimerKind::JobWatch,
                ..
            } => work.job_watch |= protocol.take_timer(&timer, now)?,
            super::DueTimer::Local { .. } => {}
        }
    }
    Ok(work)
}

fn drive<S: Sql>(protocol: &ObjectTransaction<'_, S>, timer: &Timer, now: i64) -> Result<bool> {
    if !protocol.take_timer(timer, now)? {
        return Ok(false);
    }
    let unsettled = state(protocol)?.is_some_and(|state| state.unsettled());
    if unsettled {
        protocol.set_timer(LocalTimerKind::LineDrive, DRIVE, now + DRIVE_INTERVAL_MS)?;
    }
    Ok(unsettled)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod migration_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
