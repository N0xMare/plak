//! Epoch-42 rows: what one session's store holds and the deltas one commit
//! applies. Every value is plain data the store writes and reads back
//! without interpreting history, provider state or recovery decisions.

use plakous_model::{
    AttemptId, BranchId, CallId, CheckpointId, HistorySegment, LineId, ModelOperationRoot,
    SessionId, Timestamp,
};

use super::{BranchRevision, LineOrigin, SessionRevision};
use crate::RuntimeDurability;
use crate::control::CommandId;
use crate::feed::{FeedSeq, FeedTail};

/// Runtime format epoch of the row store.
pub const ROW_FORMAT_EPOCH: u32 = 42;
/// Schema revision of the row store.
pub const ROW_SCHEMA_REVISION: u32 = 29;
/// Largest stored part of one history segment.
pub const ITEM_PART_BYTES: usize = 256 * 1024;
/// Largest frame, call or attempt body, provider state, named value or
/// command record.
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
    /// Topology revision that archive and fork advance.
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

/// A root's single restorable continuation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameKind {
    /// A provider-programmatic tool batch.
    ToolBatch,
    /// A server pause.
    ServerPause,
}

/// One root's continuation frame: references, not payloads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    /// Continuation class.
    pub kind: FrameKind,
    /// Encoded frame, at most [`MAX_ROW_BODY_BYTES`].
    pub bytes: Vec<u8>,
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
    /// A composition evaluation.
    CompositionEvaluation,
    /// A composition continuation.
    CompositionContinuation,
    /// A composition child call.
    CompositionChild,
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
    /// It may have run; its outcome is unknown.
    OutcomeUnknown,
}

/// Identity of one call, recorded once on its `prepared` row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallIntent {
    /// Model attempt that emitted the call.
    pub attempt: AttemptId,
    /// Canonical call identity.
    pub call: CallId,
    /// Index of the call in its source response, when known.
    pub source_index: Option<u32>,
    /// Operation class.
    pub kind: CallKind,
    /// Whether running it again could repeat an effect.
    pub mutating: bool,
    /// Owning composition evaluation.
    pub parent: Option<u64>,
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
    /// Settled with an outcome.
    Settled(CallOutcome),
}

impl CallPhase {
    /// The phase number, 1 to 5.
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Prepared(_) => 1,
            Self::DecisionRequired => 2,
            Self::Claimed => 3,
            Self::Dispatched => 4,
            Self::Settled(_) => 5,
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
    /// Intent, decision request or terminal report.
    pub body: Option<Vec<u8>>,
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
    /// It may have been sent; its outcome is unknown.
    OutcomeUnknown,
    /// A compaction whose epoch was never published.
    CompactionNotApplied,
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
    /// Sent without a journal locator.
    Dispatched,
    /// Bound to a relay journal; replaced in place by a later locator.
    Bound,
    /// Settled. The single row per attempt that carries usage.
    Settled {
        /// The outcome.
        outcome: AttemptOutcome,
        /// Encoded usage, summed once per attempt.
        usage: Option<Vec<u8>>,
    },
}

impl AttemptPhase {
    /// The phase number, 1 to 4.
    #[must_use]
    pub const fn number(&self) -> u8 {
        match self {
            Self::Prepared { .. } => 1,
            Self::Dispatched => 2,
            Self::Bound => 3,
            Self::Settled { .. } => 4,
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
    /// Prepared projection or journal locator.
    pub body: Option<Vec<u8>>,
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
    /// Admits a root. Refused while another root is open.
    AdmitRoot {
        /// The root.
        root: RootId,
        /// The admitting command.
        command: CommandId,
    },
    /// Records an open root's one terminal and clears its frame.
    CloseRoot {
        /// The root.
        root: RootId,
        /// Encoded terminal.
        terminal: Vec<u8>,
        /// Encoded root usage.
        usage: Vec<u8>,
    },
    /// Sets or clears an open root's continuation frame.
    SetFrame {
        /// The root.
        root: RootId,
        /// The frame, or `None` to clear it.
        frame: Option<Frame>,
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
    /// Changes provider state.
    ProviderState(ProviderStateWrite),
    /// Replaces the encoded runtime context state.
    Context(Vec<u8>),
    /// Rebinds in place: a new binding, branch and line generation. Clears
    /// provider state and publishes the commit as a rebind.
    Binding {
        /// New canonical binding bytes.
        binding: Vec<u8>,
        /// New branch.
        branch: BranchId,
        /// The session's line generation plus one.
        line_generation: u64,
    },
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
    /// Its continuation frame.
    pub frame: Option<Frame>,
    /// Every phase row of its calls, by operation and phase.
    pub calls: Vec<CallPhaseRow>,
    /// Every phase row of its attempts, by attempt and phase.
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
