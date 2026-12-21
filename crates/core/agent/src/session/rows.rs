//! Runtime rows: what one session's store holds and the deltas one commit
//! applies. Every value is plain data the store writes and reads back
//! without interpreting history, provider state or recovery decisions; an
//! operation phase's body is the typed phase the agent encodes.

use plakous_model::{
    AttemptId, BranchId, CallId, CheckpointId, HistorySegment, LineId, ModelOperationRoot,
    SessionId, Timestamp,
};

use super::{BranchRevision, LineOrigin, SessionRevision};
use crate::RuntimeDurability;
use crate::control::CommandId;
use crate::feed::{FeedSeq, FeedTail};

/// Runtime format epoch of the row store.
pub const ROW_FORMAT_EPOCH: u32 = 44;
/// The oldest runtime format epoch this build reads in place. A store of an
/// older epoch is refused; its settled sessions cross by export and import.
pub const OLDEST_ROW_FORMAT_EPOCH: u32 = 43;
/// Schema revision of the row store.
pub const ROW_SCHEMA_REVISION: u32 = 30;
/// Largest stored part of one history segment.
pub const ITEM_PART_BYTES: usize = 256 * 1024;
/// Largest unchunked provider state, named value or job record.
pub const MAX_ROW_BODY_BYTES: usize = 1024 * 1024;
/// Most named-state keys one session holds.
pub const MAX_NAMED_STATE_KEYS: usize = 64;

/// The compare-and-swap pair every commit checks.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Head {
    /// Revision of the head; 0 is the genesis.
    pub revision: BranchRevision,
    /// The head checkpoint.
    pub checkpoint: CheckpointId,
}

/// The root an admitted turn row names: an ordinary turn or a session
/// workflow.
pub type RootId = ModelOperationRoot;

/// Lifecycle of one session row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionState {
    /// Open to commits.
    Live,
    /// Closed to commits; may be deleted.
    Archived,
    /// Tombstone: the identity stays reserved and every child row is gone.
    Deleted,
}

/// One session's head row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRow {
    /// Session identity.
    pub session: SessionId,
    /// Lifecycle.
    pub state: SessionState,
    /// Durability contract chosen at create.
    pub durability: RuntimeDurability,
    /// Creation time.
    pub created_at: Timestamp,
    /// Current branch; a rebind replaces it.
    pub branch: BranchId,
    /// Line the session belongs to.
    pub line: LineId,
    /// Generation of this session on its line.
    pub line_generation: u64,
    /// Where the line came from.
    pub origin: LineOrigin,
    /// The commit compare-and-swap pair.
    pub head: Head,
    /// Topology revision that archive advances.
    pub topology: SessionRevision,
    /// Retained feed window.
    pub feed: FeedTail,
    /// The live history epoch.
    pub history_epoch: u64,
    /// The next unallocated operation id.
    pub next_op: u64,
    /// Canonical session binding bytes.
    pub binding: Vec<u8>,
    /// Encoded runtime context state.
    pub context: Vec<u8>,
}

/// One admitted root as stored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootRow {
    /// The root.
    pub root: RootId,
    /// The command that admitted it.
    pub command: CommandId,
    /// Feed sequence of the admitting commit.
    pub admitted: FeedSeq,
}

/// One history segment at its first entry ordinal.
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentRow {
    /// First entry ordinal of the segment in its epoch.
    pub ordinal: u64,
    /// The segment.
    pub segment: HistorySegment,
    /// The root that appended it, when turn- or workflow-owned.
    pub root: Option<RootId>,
}

/// The call-shaped operation classes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallKind {
    /// A tool effect.
    Effect,
    /// A pending decision on a tool effect.
    Decision,
    /// A process session.
    ProcessSession,
}

/// How a settled call ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallOutcome {
    /// It completed.
    Completed,
    /// It failed.
    Failed,
    /// It never ran.
    NotRun,
}

/// Identity of one call, recorded once on its `prepared` row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallIntent {
    /// Model attempt that emitted the call; none for a process session.
    pub attempt: Option<AttemptId>,
    /// Canonical call identity; none for a process session.
    pub call: Option<CallId>,
    /// Index of the call in its source response, when known.
    pub source_index: Option<u32>,
    /// Operation class.
    pub kind: CallKind,
    /// Whether running it again could repeat an effect.
    pub mutating: bool,
}

/// One phase a tool call reached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallPhase {
    /// Intent recorded; the executor has not been reached.
    Prepared(CallIntent),
    /// A pending effect decision.
    DecisionRequired,
    /// Claimed for dispatch; the executor has not run.
    Claimed,
    /// Handed to the executor; never run again.
    Dispatched,
    /// It may have run; its outcome is not known.
    Unresolved,
    /// Settled with an outcome.
    Settled(CallOutcome),
    /// Its result is in history, or its turn closed it.
    Folded,
    /// An open root's retirement dropped it; reopen skips it.
    Retired,
}

impl CallPhase {
    /// The phase number, 1 to 8.
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Prepared(_) => 1,
            Self::DecisionRequired => 2,
            Self::Claimed => 3,
            Self::Dispatched => 4,
            Self::Unresolved => 5,
            Self::Settled(_) => 6,
            Self::Folded => 7,
            Self::Retired => 8,
        }
    }
}

/// One `tool_calls` row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallPhaseRow {
    /// Operation id, allocated from the session's `next_op`.
    pub op: u64,
    /// Owning root.
    pub root: RootId,
    /// The phase reached.
    pub phase: CallPhase,
    /// The typed phase.
    pub body: Option<Vec<u8>>,
    /// Feed sequence of the commit that wrote it; zero in a delta.
    pub seq: FeedSeq,
}

/// Why a paid provider dispatch was made.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptPurpose {
    /// A model round of a turn.
    Round,
    /// Compaction inside a turn.
    InTurnCompaction,
    /// Compaction as a session workflow.
    WorkflowCompaction,
}

/// How a settled attempt ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptOutcome {
    /// It completed.
    Completed,
    /// It failed.
    Failed,
    /// Nothing was sent.
    NotDispatched,
}

/// One phase a paid provider dispatch reached.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttemptPhase {
    /// Prepared; nothing sent.
    Prepared {
        /// Operation id of the attempt.
        op: u64,
        /// Why it is made.
        purpose: AttemptPurpose,
        /// Round number inside its root, when a round.
        round: Option<u32>,
    },
    /// Sent: the dispatch fence.
    Dispatched,
    /// One relay retry. Every bound row is read, in commit order.
    Bound,
    /// It may have been sent; its outcome is not known.
    Unresolved,
    /// Settled. The single row per attempt that carries usage.
    Settled {
        /// The outcome.
        outcome: AttemptOutcome,
        /// Encoded usage, summed once per attempt.
        usage: Option<Vec<u8>>,
    },
    /// Folded into its root's history, or closed with it.
    Folded,
    /// An open root's retirement dropped it; reopen skips it.
    Retired,
}

impl AttemptPhase {
    /// The phase number, 1 to 7.
    #[must_use]
    pub const fn number(&self) -> u8 {
        match self {
            Self::Prepared { .. } => 1,
            Self::Dispatched => 2,
            Self::Bound => 3,
            Self::Unresolved => 4,
            Self::Settled { .. } => 5,
            Self::Folded => 6,
            Self::Retired => 7,
        }
    }
}

/// One `attempts` row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttemptPhaseRow {
    /// Deterministic attempt identity; a second dispatch is a key conflict.
    pub attempt: AttemptId,
    /// Owning root.
    pub root: RootId,
    /// The phase reached.
    pub phase: AttemptPhase,
    /// The typed phase.
    pub body: Option<Vec<u8>>,
    /// Feed sequence of the commit that wrote it; zero in a delta.
    pub seq: FeedSeq,
}

/// One recorded command and the reply a redelivery gets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandRow {
    /// A portable caller command ID or a private operation progress key.
    pub command: String,
    /// Operation the command recorded, when any.
    pub op: Option<u64>,
    /// Encoded durable command record.
    pub record: Vec<u8>,
}

impl CommandRow {
    /// A progress key must never collide with an admissible caller command.
    #[must_use]
    pub fn progress_key(op: u64) -> String {
        format!("@{op}")
    }
}

/// One provider-owned continuation value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderStateRow {
    /// Provider-chosen kind, 1 to 64 bytes.
    pub kind: String,
    /// Provider-owned version.
    pub version: u32,
    /// History epoch the value was produced in.
    pub epoch: u64,
    /// Entry ordinal after the items the value covers.
    pub covered: u64,
    /// Opaque bytes, at most [`MAX_ROW_BODY_BYTES`].
    pub state: Vec<u8>,
}

/// A change to provider state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProviderStateWrite {
    /// Inserts or replaces the row of its kind.
    Put(ProviderStateRow),
    /// Removes the row of one kind.
    Clear(String),
    /// Removes every row.
    ClearAll,
}

/// One background job row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobRow {
    /// Job number.
    pub job: u32,
    /// Encoded job record.
    pub record: Vec<u8>,
    /// Terminal evidence recorded outside a turn and not yet folded in.
    pub terminal: Option<Vec<u8>>,
}

/// A change to the job table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JobWrite {
    /// Inserts or replaces one job row.
    Put(JobRow),
    /// Removes one job row.
    Remove(u32),
}

/// A change to session-owned named state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NamedStateWrite {
    /// Inserts or replaces one key.
    Put {
        /// Key, 1 to 256 bytes.
        key: String,
        /// Value, at most [`MAX_ROW_BODY_BYTES`].
        value: Vec<u8>,
    },
    /// Removes one key.
    Remove {
        /// Key.
        key: String,
    },
}

/// One row change, applied in order inside one commit.
#[derive(Clone, Debug, PartialEq)]
pub enum RowDelta {
    /// Declares recovery admission for the transaction. Never persisted.
    RecoveryAdmission,
    /// Admits a root. Refused while another root is open.
    AdmitRoot {
        /// The root.
        root: RootId,
        /// The admitting command.
        command: CommandId,
    },
    /// Records an open root's one terminal.
    CloseRoot {
        /// The root.
        root: RootId,
        /// Encoded terminal.
        terminal: Vec<u8>,
        /// Encoded root usage.
        usage: Vec<u8>,
    },
    /// Appends segments at the end of the live epoch.
    AppendItems(Vec<SegmentRow>),
    /// Replaces segments at the same `(ordinal, count)` at `rev + 1`.
    RewriteItems(Vec<SegmentRow>),
    /// Opens the next history epoch with its whole history from ordinal 0.
    OpenEpoch {
        /// The new epoch: the live epoch plus one.
        epoch: u64,
        /// Summary and retained head.
        items: Vec<SegmentRow>,
    },
    /// Records one call phase.
    Call(CallPhaseRow),
    /// Records one attempt phase.
    Attempt(AttemptPhaseRow),
    /// Records a command or updates its progress for the same operation.
    Command(CommandRow),
    /// Releases an expired command identity as part of ledger retirement.
    ForgetCommand(CommandId),
    /// Deletes an operation's progress row once retention dropped it.
    ForgetOperation(u64),
    /// Changes provider state.
    ProviderState(ProviderStateWrite),
    /// Replaces the encoded runtime context state.
    Context(Vec<u8>),
    /// Changes the job table.
    Job(JobWrite),
    /// Changes named state.
    NamedState(NamedStateWrite),
}

/// The open root with every row recovery reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenRoot {
    /// The root.
    pub root: RootRow,
    /// Every phase row of its calls, by operation and phase.
    pub calls: Vec<CallPhaseRow>,
    /// Every phase row of its attempts, by attempt, then in commit order.
    pub attempts: Vec<AttemptPhaseRow>,
}

/// One session as `open` reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedRows {
    /// The head row.
    pub session: SessionRow,
    /// The root without a terminal, when one is open.
    pub open_root: Option<OpenRoot>,
    /// The live epoch's history at the highest revision of each segment.
    pub history: Vec<HistorySegment>,
    /// Provider state rows.
    pub provider_state: Vec<ProviderStateRow>,
    /// Latest command records in admission order, then by command ID.
    pub commands: Vec<CommandRow>,
    /// Job rows.
    pub jobs: Vec<JobRow>,
    /// Session-owned values in key order.
    pub named_state: Vec<(String, Vec<u8>)>,
}
