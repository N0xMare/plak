//! The epoch-42 store port: one transaction per method over plain rows.
//!
//! `create`, `commit` and `fork` are idempotent on the deterministic
//! [`CheckpointId`] they carry: a retry returns the first receipt. Every
//! write checks the store's writer generation first, so a handle from an
//! earlier open is refused with `FenceSuperseded`.

use std::num::NonZeroUsize;

use plakous_model::{AttemptId, BranchId, CheckpointId, SessionId, Timestamp};

use super::rows::{AttemptPhaseRow, CallPhaseRow, Head, OpenedRows, RootId, RowDelta, SegmentRow};
use super::{
    ArchiveReceipt, ArchiveSession, DeleteReceipt, DeleteSession, DurabilityReport, LineOrigin,
    Page, SessionQuery, SessionSummary, StoreFuture, StoreReclaimMode, StoreReclaimReport,
    StoreUsage,
};
use crate::RuntimeDurability;
use crate::feed::{FeedFact, FeedHeadKind, FeedRecord, FeedSeq, FeedTail};
use plakous_model::HistorySegment;

/// A request to create one session at its genesis checkpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct NewSession {
    /// Session identity.
    pub session: SessionId,
    /// Its first branch, which also starts its line.
    pub branch: BranchId,
    /// Deterministic genesis checkpoint; the idempotence key.
    pub genesis: CheckpointId,
    /// Durability contract.
    pub durability: RuntimeDurability,
    /// Creation time.
    pub created_at: Timestamp,
    /// Where the line came from.
    pub origin: LineOrigin,
    /// Canonical binding bytes.
    pub binding: Vec<u8>,
    /// Encoded runtime context state.
    pub context: Vec<u8>,
    /// Seeded history in epoch 0, contiguous from ordinal 0.
    pub items: Vec<SegmentRow>,
    /// Initial job and named-state rows, applied atomically with genesis.
    pub rows: Vec<RowDelta>,
    /// Facts of the genesis feed record.
    pub facts: Vec<FeedFact>,
}

/// One atomic advance of a session head.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    /// Session.
    pub session: SessionId,
    /// The head this commit replaces.
    pub expected: Head,
    /// Deterministic new head; the idempotence key.
    pub id: CheckpointId,
    /// Whether the new head is Working or quiescent.
    pub head_kind: FeedHeadKind,
    /// The session's next unallocated operation id after this commit; never
    /// below the stored value.
    pub next_op: u64,
    /// Row changes, applied in order.
    pub rows: Vec<RowDelta>,
    /// Facts of the commit's feed record.
    pub facts: Vec<FeedFact>,
}

/// The receipt of an accepted create, commit or fork.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Committed {
    /// The session whose head moved.
    pub session: SessionId,
    /// Its branch after the change.
    pub branch: BranchId,
    /// Its new head.
    pub head: Head,
    /// Sequence of the publishing feed record.
    pub seq: FeedSeq,
}

/// A request to copy a quiescent session's live state into a new session.
#[derive(Clone, Debug, PartialEq)]
pub struct ForkSession {
    /// Source session.
    pub source: SessionId,
    /// The source head the fork copies.
    pub expected: Head,
    /// Target session.
    pub target: SessionId,
    /// Target branch.
    pub branch: BranchId,
    /// Deterministic target genesis; the idempotence key.
    pub genesis: CheckpointId,
    /// Target creation time.
    pub created_at: Timestamp,
    /// The target continues the source's line at the next generation, and
    /// the source becomes read-only; otherwise the target starts a new line.
    pub continue_line: bool,
    /// Target binding, or `None` to copy the source's binding.
    pub binding: Option<Vec<u8>>,
    /// Target context, or `None` to copy the source's context.
    pub context: Option<Vec<u8>>,
    /// Initial jobs and named-state changes applied after copying named state.
    pub rows: Vec<RowDelta>,
    /// Facts of the target's genesis feed record.
    pub facts: Vec<FeedFact>,
}

/// A request to drop history no reader at or after `below` needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PruneSession {
    /// Session.
    pub session: SessionId,
    /// The exact current head.
    pub expected: Head,
    /// Reads as of feed sequences below this horizon may lose rows.
    pub below: FeedSeq,
}

/// What one prune removed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PruneReceipt {
    /// The unchanged head the prune ran at.
    pub head: Head,
    /// The horizon.
    pub below: FeedSeq,
    /// Removed `items` rows (parts).
    pub items: u64,
    /// Removed `tool_calls` rows.
    pub calls: u64,
    /// Removed `attempts` rows.
    pub attempts: u64,
}

/// A history read: the live head, or exactly as of one feed checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ItemsRead {
    /// Session.
    pub session: SessionId,
    /// Checkpoint to read as of; `None` reads the live head.
    pub at: Option<CheckpointId>,
    /// First entry ordinal of the first segment.
    pub first_ordinal: u64,
    /// Entries the range spans.
    pub count: u64,
}

/// What an exact row read selects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RowTarget {
    /// Every phase of one call.
    Call(u64),
    /// Every phase of one attempt, including the then-current locator.
    Attempt(AttemptId),
    /// One root's terminal.
    Terminal(RootId),
}

/// An exact row read as of one feed checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RowsRead {
    /// Session.
    pub session: SessionId,
    /// Checkpoint to read as of.
    pub at: CheckpointId,
    /// What to read.
    pub target: RowTarget,
}

/// One root's recorded terminal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootTerminal {
    /// Feed sequence of the closing commit.
    pub seq: FeedSeq,
    /// Encoded terminal.
    pub terminal: Vec<u8>,
    /// Encoded usage.
    pub usage: Vec<u8>,
}

/// The answer to a [`RowsRead`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RowsAt {
    /// The call's phases committed at or before the checkpoint.
    Call(Vec<CallPhaseRow>),
    /// The attempt's phases committed at or before the checkpoint.
    Attempt(Vec<AttemptPhaseRow>),
    /// The root's terminal when it was committed at or before the
    /// checkpoint.
    Terminal(Option<RootTerminal>),
}

/// One bounded feed read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeedRows {
    /// Records after the cursor, oldest first, with the window observed in
    /// the same transaction. Empty at the tail.
    Records {
        /// The records.
        records: Vec<FeedRecord>,
        /// The window.
        window: FeedTail,
    },
    /// The cursor is below the retained window.
    BehindRetention {
        /// The window.
        window: FeedTail,
        /// The session's current head.
        head: Head,
    },
}

/// The epoch-42 session store.
pub trait RowStore: Send + Sync + 'static {
    /// The store activation that fences writes and owns runner jobs.
    fn writer_generation(&self) -> u64;

    /// Retry capacity-blocked colocated stores and the backend's own writer.
    fn recover_storage(&self) -> StoreFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Whether an authoritative write most recently refused for exhausted
    /// storage. A process-local observation, not commit authority.
    fn storage_unavailable(&self) -> bool {
        false
    }

    /// Whether the owning host requested shutdown while its colocated stores
    /// were unavailable.
    fn storage_wait_cancelled(&self) -> bool {
        false
    }

    /// Creates a session and its genesis feed record. A retry with the same
    /// genesis returns the first receipt.
    fn create(&self, request: NewSession) -> StoreFuture<'_, Committed>;

    /// Reads a live session's head row, its open root with every call and
    /// attempt row, its live history, provider state, commands, jobs and
    /// named state. Writes nothing.
    fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows>;

    /// Advances the head by compare-and-swap on `expected` and applies the
    /// row deltas. A retry with the same id returns the first receipt; a
    /// stale head is `Conflict`; a session whose line moved on is
    /// `NotLineHead`. Nothing is written on refusal.
    fn commit(&self, commit: Commit) -> StoreFuture<'_, Committed>;

    /// Appends `LeaseReleased` with the writer generation as its fence.
    fn release(&self, session: SessionId, head: Head) -> StoreFuture<'_, ()>;

    /// Reads segments starting in `[first_ordinal, first_ordinal + count)`.
    /// `None` when the checkpoint's epoch or a segment it read was pruned.
    fn items(&self, read: ItemsRead) -> StoreFuture<'_, Option<Vec<HistorySegment>>>;

    /// Reads call or terminal rows exactly as of one checkpoint.
    fn rows_at(&self, read: RowsRead) -> StoreFuture<'_, RowsAt>;

    /// Reads at most `limit` feed records after `after`.
    fn read_feed(
        &self,
        session: SessionId,
        after: FeedSeq,
        limit: NonZeroUsize,
    ) -> StoreFuture<'_, FeedRows>;

    /// Reads the retained feed window.
    fn feed_tail(&self, session: SessionId) -> StoreFuture<'_, FeedTail>;

    /// Lists sessions in identity order.
    fn list(&self, query: SessionQuery) -> StoreFuture<'_, Page<SessionSummary>>;

    /// Counts retained rows against the store's bounds.
    fn usage(&self) -> StoreFuture<'_, StoreUsage>;

    /// Copies a quiescent source's live epoch and named state into a new
    /// session with its target binding and context. Provider state is not copied.
    fn fork(&self, request: ForkSession) -> StoreFuture<'_, Committed>;

    /// Archives a live session without an open root at its exact topology
    /// revision. A retry returns the same receipt.
    fn archive(&self, request: ArchiveSession) -> StoreFuture<'_, ArchiveReceipt>;

    /// Removes an archived session's rows and keeps its tombstone. A retry
    /// returns the same receipt.
    fn delete(&self, request: DeleteSession) -> StoreFuture<'_, DeleteReceipt>;

    /// Removes earlier epochs and rows superseded below a horizon.
    fn prune(&self, request: PruneSession) -> StoreFuture<'_, PruneReceipt>;

    /// Applies feed retention and reclaims free pages.
    fn reclaim(&self, mode: StoreReclaimMode) -> StoreFuture<'_, StoreReclaimReport>;

    /// Waits behind accepted work and reports durability.
    fn flush(&self) -> StoreFuture<'_, DurabilityReport>;

    /// Refuses further writes after accepted work and reports durability.
    /// Reads stay available.
    fn shutdown(&self) -> StoreFuture<'_, DurabilityReport>;
}
