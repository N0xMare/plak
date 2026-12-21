//! The change feed's public surface (spec 01 §5.11).
//!
//! Each runtime session exposes one ordered, read-only feed of every mutation
//! the store accepted for it. A consumer pages records after its cursor,
//! waits on a coalescing tail notification, and reads the content a record
//! names through bounded reads at the record's checkpoint. Nothing here
//! writes: there is no feed write path.

mod notify;

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;

use plakous_agent::internal::SessionStoreError;
use plakous_agent::internal::facade_support::{
    FeedOperationCall, checkpoint_operation_call, row_operation_call, row_turn_terminal,
};
use plakous_agent::internal::rows::{FeedRows, ItemsRead, RootId, RowTarget, RowsAt, RowsRead};
use plakous_agent::{AbandonedTurnReport, TurnResult};
use plakous_model::{
    BranchId, CallId, CanonicalHistory, CheckpointId, ContentBlock, ConversationItem, EntryId,
    SessionId, ToolCallBlock, ToolResultBlock, TurnId,
};

use super::transcript::SessionTranscriptItem;
use super::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, DriverState, RowStore,
    SessionBranchKey, SessionLocator, runtime_error, store_error, transcript,
};
use notify::FeedChanges;
pub(super) use notify::{FeedNotifier, NotifyingStore};
pub use plakous_agent::internal::{
    FeedCallerLineage, FeedCancelCause, FeedChange, FeedCommandKind, FeedCompactPass,
    FeedCompactReason, FeedContextLimit, FeedFact, FeedHeadKind, FeedHeader, FeedLocator,
    FeedOperationKind, FeedOperationState, FeedRecord, FeedSeq, FeedTurnOutcome, FeedWorkflowKind,
    FeedWorkflowOutcome, MAX_FEED_PAGE_BYTES, MAX_FEED_RECORDS_PER_SESSION,
};

/// Most records one [`AgentSessions::feed_page`] read returns.
pub const MAX_FEED_PAGE_RECORDS: usize = 256;
/// Most items one [`AgentSessions::feed_items`] read returns.
pub const MAX_FEED_ITEMS: u64 = 4_096;

// Only immutable history is shared: the ledger always comes from the current head.
struct CachedHistory {
    key: (SessionId, CheckpointId),
    floor: FeedSeq,
    history: CanonicalHistory,
}

#[derive(Default)]
struct Histories {
    entries: VecDeque<CachedHistory>,
    generation: u64,
}

impl Histories {
    fn evict(&mut self, session: SessionId) {
        self.entries.retain(|entry| entry.key.0 != session);
        self.generation = self.generation.wrapping_add(1);
    }

    fn lookup(
        &self,
        key: (SessionId, CheckpointId),
        floor: FeedSeq,
    ) -> (u64, Option<CanonicalHistory>) {
        let cached = self
            .entries
            .iter()
            .find(|entry| entry.key == key && entry.floor == floor);
        (self.generation, cached.map(|entry| entry.history.clone()))
    }

    fn insert(
        &mut self,
        generation: u64,
        key: (SessionId, CheckpointId),
        floor: FeedSeq,
        history: &CanonicalHistory,
    ) {
        const MAX_ENTRIES: usize = 4;
        const MAX_BYTES: usize = 16 * 1024 * 1024;
        // A read racing a prune must not repopulate the evicted entry.
        if generation != self.generation || history.retained_bytes_upper_bound() > MAX_BYTES {
            return;
        }
        self.entries.retain(|entry| entry.key != key);
        self.entries.push_back(CachedHistory {
            key,
            floor,
            history: history.clone(),
        });
        while self.entries.len() > MAX_ENTRIES
            || self
                .entries
                .iter()
                .map(|entry| entry.history.retained_bytes_upper_bound())
                .sum::<usize>()
                > MAX_BYTES
        {
            self.entries.pop_front();
        }
    }
}

/// A consumer's position in one session's feed: the last applied sequence.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FeedCursor {
    session_id: SessionId,
    applied: FeedSeq,
}

impl FeedCursor {
    /// The cursor before the first record of `session_id`'s feed.
    #[must_use]
    pub const fn start(session_id: SessionId) -> Self {
        Self::new(session_id, FeedSeq::ZERO)
    }

    /// The cursor after `applied`.
    #[must_use]
    pub const fn new(session_id: SessionId, applied: FeedSeq) -> Self {
        Self {
            session_id,
            applied,
        }
    }

    /// Returns the runtime session.
    #[must_use]
    pub const fn session_id(self) -> SessionId {
        self.session_id
    }

    /// Returns the last applied sequence.
    #[must_use]
    pub const fn applied(self) -> FeedSeq {
        self.applied
    }

    /// The cursor after `record`, when it belongs to this session.
    #[must_use]
    pub fn advanced_past(self, record: &FeedRecord) -> Self {
        if record.header().session_id != self.session_id || record.header().seq <= self.applied {
            return self;
        }
        Self::new(self.session_id, record.header().seq)
    }
}

/// One bounded read of a session's feed after a cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedPageRequest {
    /// The consumer's cursor.
    pub cursor: FeedCursor,
    /// Most records to return, at most [`MAX_FEED_PAGE_RECORDS`].
    pub max_records: NonZeroUsize,
}

impl FeedPageRequest {
    /// Reads up to [`MAX_FEED_PAGE_RECORDS`] after `cursor`.
    #[must_use]
    pub const fn after(cursor: FeedCursor) -> Self {
        Self {
            cursor,
            max_records: match NonZeroUsize::new(MAX_FEED_PAGE_RECORDS) {
                Some(max) => max,
                None => NonZeroUsize::MIN,
            },
        }
    }

    fn validate(self) -> Result<Self, AgentSessionsError> {
        if self.max_records.get() > MAX_FEED_PAGE_RECORDS {
            return Err(AgentSessionsError::new(
                AgentSessionsErrorKind::InvalidInput,
                "a feed page reads at most 256 records",
            ));
        }
        Ok(self)
    }
}

/// One page of a session's feed.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FeedPage {
    /// Records after the cursor, oldest first, with the retained window
    /// observed in the same read. Empty at the tail.
    Records {
        /// The records.
        records: Vec<FeedRecord>,
        /// The oldest retained sequence.
        retained_from: FeedSeq,
        /// The newest assigned sequence.
        tail: FeedSeq,
    },
    /// The cursor is below the retained window. Nothing older is recoverable:
    /// rebuild from a current head and its history, then resume at `tail`.
    BehindRetention {
        /// The oldest retained sequence.
        retained_from: FeedSeq,
        /// The newest assigned sequence.
        tail: FeedSeq,
        /// The session's current branch heads.
        heads: Vec<SessionLocator>,
    },
}

/// An in-process, coalescing notification of one session's feed tail.
///
/// It carries no records and never backpressures the runtime: a consumer
/// reads pages after [`Self::changed`] resolves.
pub struct FeedSubscription {
    session_id: SessionId,
    store: Arc<dyn RowStore>,
    changes: FeedChanges,
    seen: FeedSeq,
}

impl std::fmt::Debug for FeedSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FeedSubscription")
            .field("session_id", &self.session_id)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl FeedSubscription {
    /// Returns the session this subscription follows.
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Returns the newest tail this subscription has reported (the tail at
    /// subscription before the first change).
    #[must_use]
    pub const fn seen(&self) -> FeedSeq {
        self.seen
    }

    /// Resolves with the newest tail once the store acknowledged a mutation
    /// that moved it past [`Self::seen`]. Changes coalesce: several commits
    /// may resolve one call. Cancelling a tail read or receiving a read
    /// error leaves the notification pending for the next call.
    ///
    /// # Errors
    ///
    /// Returns a typed lookup refusal once the session is gone, or a backend
    /// failure.
    pub async fn changed(&mut self) -> Result<FeedSeq, AgentSessionsError> {
        loop {
            let generation = self.changes.pending().await;
            let tail = self
                .store
                .feed_tail(self.session_id)
                .await
                .map_err(|error| store_error(error).for_session(self.session_id))?
                .tail();
            self.changes.acknowledge(generation);
            if tail > self.seen {
                self.seen = tail;
                return Ok(tail);
            }
        }
    }
}

/// One `HistoryAppended` range to read at the record's checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedItemsRequest {
    /// Runtime session.
    pub session: SessionId,
    /// Branch of the record.
    pub branch: BranchId,
    /// The record's checkpoint.
    pub checkpoint: CheckpointId,
    /// Ordinal of the first item in that checkpoint's canonical history.
    pub first_ordinal: u64,
    /// Item count, at most [`MAX_FEED_ITEMS`].
    pub count: u64,
    /// Entry identity of the first item, checked when named. A read without
    /// it is answered only from the named checkpoint itself: a reader that
    /// splits a longer `HistoryAppended` range names it on the first chunk
    /// only, and its other chunks are checked by ordinal continuity against
    /// that checkpoint.
    pub first_entry: Option<EntryId>,
    /// Entry identity of the last item, checked when named (on the last
    /// chunk of a split range).
    pub last_entry: Option<EntryId>,
}

/// The items a `HistoryAppended` fact names.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FeedItemsOutcome {
    /// The items as transcript presentation parts, oldest first.
    Items {
        /// The exact checkpoint they were read at.
        checkpoint: CheckpointId,
        /// The items.
        items: Vec<SessionTranscriptItem>,
    },
    /// The requested history revision was pruned.
    NotRetained,
}

/// What a [`FeedCallRequest`] names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FeedCallTarget {
    /// An operation, as an `OperationAdvanced` fact names it.
    Operation(u64),
    /// A call rejected before preparation, by its call id.
    Call(CallId),
}

/// One call to read at a record's checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedCallRequest {
    /// Runtime session.
    pub session: SessionId,
    /// Branch of the record.
    pub branch: BranchId,
    /// The record's checkpoint.
    pub checkpoint: CheckpointId,
    /// The call.
    pub call: FeedCallTarget,
}

/// A process's committed terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedJobTerminal {
    stopped: bool,
    exit_code: Option<i32>,
}

impl FeedJobTerminal {
    /// Whether the process was stopped rather than exiting on its own.
    #[must_use]
    pub const fn stopped(self) -> bool {
        self.stopped
    }

    /// The natural exit code, when reported.
    #[must_use]
    pub const fn exit_code(self) -> Option<i32> {
        self.exit_code
    }
}

/// One call as committed, returned whole: never preview-clipped or
/// redacted. The consumer's row rules bound and redact what it persists.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FeedCall {
    /// An effect call and, once committed, its result.
    Tool {
        /// The committed call block (canonical and exposed names, arguments).
        call: Box<ToolCallBlock>,
        /// The committed result, absent until it is committed.
        result: Option<Box<ToolResultBlock>>,
    },
    /// A process session.
    Job {
        /// The job number, when the ledger retains its row.
        number: Option<u32>,
        /// The command line, when the ledger retains its row.
        command: Option<String>,
        /// Its terminal, once committed.
        terminal: Option<FeedJobTerminal>,
    },
    /// A steer command's text.
    Steer {
        /// The steering text as submitted.
        text: String,
    },
}

/// One call read.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum FeedCallOutcome {
    /// The call, read at `checkpoint`.
    Call {
        /// The exact checkpoint the call was read at.
        checkpoint: CheckpointId,
        /// The call.
        call: FeedCall,
    },
    /// The named checkpoint was pruned and the call is no longer retained.
    NotRetained,
}

/// One root turn's terminal record to read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedTerminalRequest {
    /// Runtime session.
    pub session: SessionId,
    /// Branch of the record.
    pub branch: BranchId,
    /// The record's checkpoint.
    pub checkpoint: CheckpointId,
    /// The root turn.
    pub turn_id: TurnId,
}

/// A root turn's committed terminal record.
#[derive(Clone, Debug)]
pub struct FeedTerminal {
    checkpoint: CheckpointId,
    result: TurnResult,
    abandoned: Option<AbandonedTurnReport>,
}

impl FeedTerminal {
    /// The checkpoint it was read at.
    #[must_use]
    pub const fn checkpoint(&self) -> CheckpointId {
        self.checkpoint
    }

    /// The terminal result: completion, or the failure with its kind and
    /// diagnostic message.
    #[must_use]
    pub const fn result(&self) -> &TurnResult {
        &self.result
    }

    /// The abandonment report (claim, cause and closed operations) when the
    /// terminal closed an abandoned turn.
    #[must_use]
    pub const fn abandoned_turn(&self) -> Option<&AbandonedTurnReport> {
        self.abandoned.as_ref()
    }

    /// Whether queued steering was settled unapplied.
    #[must_use]
    pub fn has_unapplied_steering(&self) -> bool {
        self.result.has_unapplied_steering()
    }
}

/// One terminal read.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum FeedTerminalOutcome {
    /// The terminal record.
    Terminal(Box<FeedTerminal>),
    /// The named checkpoint was pruned and the record is no longer retained.
    NotRetained,
}

fn not_held(what: &'static str) -> AgentSessionsError {
    AgentSessionsError::new(AgentSessionsErrorKind::InvalidInput, what)
}

fn invalid_rows() -> AgentSessionsError {
    AgentSessionsError::new(
        AgentSessionsErrorKind::Integrity,
        "inconsistent session feed rows",
    )
}

pub(super) fn publication(record: &FeedRecord) -> Option<CheckpointId> {
    match record.header().change {
        FeedChange::Created { genesis, .. } => Some(genesis),
        FeedChange::Advanced { checkpoint, .. } => Some(checkpoint),
        _ => None,
    }
}

fn history_call(
    checkpoint: &DriverState,
    call_id: CallId,
) -> Option<(ToolCallBlock, Option<ToolResultBlock>)> {
    let mut call = None;
    let mut result = None;
    let history = checkpoint.canonical().history();
    for block in history
        .segments()
        .iter()
        .flat_map(plakous_model::HistorySegment::items)
        .flat_map(ConversationItem::blocks)
    {
        match block {
            ContentBlock::ToolCall(block) if block.call_id() == call_id => {
                call = Some(block.clone());
            }
            ContentBlock::ToolResult(block) if block.call_id() == call_id => {
                result = Some(block.clone());
            }
            _ => {}
        }
    }
    call.map(|call| (call, result))
}

fn read_call(
    source: &DriverState,
    resolved: Option<FeedOperationCall>,
) -> Result<FeedCallOutcome, AgentSessionsError> {
    let call = match resolved {
        Some(FeedOperationCall::Call(call_id)) => {
            history_call(source, call_id).map(|(call, result)| FeedCall::Tool {
                call: Box::new(call),
                result: result.map(Box::new),
            })
        }
        Some(FeedOperationCall::Effect { call_id, requested }) => {
            Some(match history_call(source, call_id) {
                Some((call, result)) => FeedCall::Tool {
                    call: Box::new(call),
                    result: result.map(Box::new),
                },
                None => FeedCall::Tool {
                    call: requested,
                    result: None,
                },
            })
        }
        Some(FeedOperationCall::Job(row)) => Some(FeedCall::Job {
            number: row.as_ref().map(|row| row.number),
            command: row.as_ref().map(|row| row.command.clone()),
            terminal: row
                .and_then(|row| row.terminal)
                .map(|terminal| FeedJobTerminal {
                    stopped: matches!(
                        terminal.status,
                        plakous_agent::internal::JobTerminalStatus::Stopped
                    ),
                    exit_code: terminal.exit_code,
                }),
        }),
        Some(FeedOperationCall::Steer(text)) => Some(FeedCall::Steer { text }),
        Some(_) | None => None,
    };
    match call {
        Some(call) => Ok(FeedCallOutcome::Call {
            checkpoint: source.id(),
            call,
        }),
        None => Err(not_held("the feed checkpoint does not hold this call")),
    }
}

impl AgentSessions {
    /// Reads the records after a cursor, oldest first, at most
    /// [`MAX_FEED_PAGE_RECORDS`] records or [`MAX_FEED_PAGE_BYTES`] encoded
    /// (one record always fits), with the tail observed in the same read.
    /// Takes no driver and writes nothing; available after
    /// archive and shutdown.
    ///
    /// # Errors
    ///
    /// Returns a typed lookup refusal for an unknown or deleted session, an
    /// invalid-input refusal above the page bound, or a backend failure.
    pub async fn feed_page(
        &self,
        request: FeedPageRequest,
    ) -> Result<FeedPage, AgentSessionsError> {
        let request = request.validate()?;
        let session = request.cursor.session_id();
        let page = self
            .store
            .read_feed(session, request.cursor.applied(), request.max_records)
            .await
            .map_err(|error| store_error(error).for_session(session))?;
        Ok(match page {
            FeedRows::Records { records, window } => FeedPage::Records {
                records,
                retained_from: window.retained_from(),
                tail: window.tail(),
            },
            FeedRows::BehindRetention { window, head } => {
                // Head carries only the CAS pair. Its tail record names the
                // branch at this snapshot, even after the session is archived.
                let tail = self
                    .record_at(session, window.tail())
                    .await?
                    .ok_or_else(|| store_error(SessionStoreError::Pruned))?;
                FeedPage::BehindRetention {
                    retained_from: window.retained_from(),
                    tail: window.tail(),
                    heads: vec![SessionLocator::new(
                        session,
                        tail.header().branch_id,
                        head.checkpoint,
                    )],
                }
            }
        })
    }

    async fn record_at(
        &self,
        session: SessionId,
        seq: FeedSeq,
    ) -> Result<Option<FeedRecord>, AgentSessionsError> {
        let after = FeedSeq::new(seq.get().checked_sub(1).ok_or_else(invalid_rows)?);
        match self
            .store
            .read_feed(session, after, NonZeroUsize::MIN)
            .await
            .map_err(store_error)?
        {
            FeedRows::Records { mut records, .. } => records
                .pop()
                .filter(|record| record.header().seq == seq)
                .map(Some)
                .ok_or_else(invalid_rows),
            FeedRows::BehindRetention { .. } => Ok(None),
        }
    }

    /// Subscribes to one session's feed tail. The subscription starts at the
    /// tail observed now and resolves after the store acknowledges each later
    /// mutation of that session.
    ///
    /// # Errors
    ///
    /// Returns a typed lookup refusal for an unknown or deleted session, or a
    /// backend failure.
    pub async fn subscribe_feed(
        &self,
        session_id: SessionId,
    ) -> Result<FeedSubscription, AgentSessionsError> {
        // Subscribe before reading the tail so no acknowledged mutation can
        // fall between the two.
        let changes = self.feed.subscribe(session_id);
        let seen = self
            .store
            .feed_tail(session_id)
            .await
            .map_err(|error| store_error(error).for_session(session_id))?
            .tail();
        Ok(FeedSubscription {
            session_id,
            store: Arc::clone(&self.store),
            changes,
            seen,
        })
    }

    // Limit the scan to the initial tail even if a writer keeps appending.
    pub(super) async fn find_in_feed<T>(
        &self,
        session: SessionId,
        mut find: impl FnMut(&FeedRecord) -> Option<T>,
    ) -> Result<Option<T>, AgentSessionsError> {
        let window = self.store.feed_tail(session).await.map_err(store_error)?;
        let mut after = FeedSeq::new(window.retained_from().get().saturating_sub(1));
        while after < window.tail() {
            let limit = FeedPageRequest::after(FeedCursor::new(session, after)).max_records;
            let FeedRows::Records { records, .. } = self
                .store
                .read_feed(session, after, limit)
                .await
                .map_err(store_error)?
            else {
                return Err(store_error(SessionStoreError::Pruned));
            };
            after = records.last().ok_or_else(invalid_rows)?.header().seq;
            if let Some(found) = records
                .iter()
                .take_while(|record| record.header().seq <= window.tail())
                .find_map(&mut find)
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    // A steer has no call phase rows. Its acceptance must precede the
    // feed header that published the requested checkpoint on this branch.
    async fn check_publication(
        &self,
        locator: SessionLocator,
        steer: u64,
    ) -> Result<(), AgentSessionsError> {
        let mut accepted = false;
        let valid = self.find_in_feed(locator.session_id, |record| {
            accepted |= record.facts().iter().any(|fact| matches!(fact,
                FeedFact::CommandAccepted { operation_id, kind: FeedCommandKind::Steer, .. } if *operation_id == Some(steer)));
            (publication(record) == Some(locator.checkpoint_id))
                .then_some(record.header().branch_id == locator.branch_id && accepted)
        }).await?;
        if valid != Some(true) {
            return Err(not_held(
                "the feed checkpoint does not match this branch or command",
            ));
        }
        Ok(())
    }

    async fn feed_source(
        &self,
        locator: SessionLocator,
    ) -> Result<Option<Arc<DriverState>>, AgentSessionsError> {
        // The attached driver's head is already verified and committed.
        let branch = SessionBranchKey::new(locator.session_id, locator.branch_id);
        if let Some(state) = self.drivers.checkpoint(branch) {
            if state.id() == locator.checkpoint_id {
                return Ok(Some(state));
            }
            // The attached branch is the session's head and holds only this
            // branch's checkpoints, so an earlier one needs its items, not
            // another decode of the head.
            return self.state_at(locator, &state).await;
        }
        let rows = self
            .store
            .open(locator.session_id)
            .await
            .map_err(store_error)?;
        let head = rows.session.head.checkpoint;
        if rows.session.branch != locator.branch_id {
            return Err(not_held("the feed checkpoint belongs to another branch"));
        }
        let state = DriverState::from_rows(&rows).map_err(|error| runtime_error(&error))?;
        if head == locator.checkpoint_id {
            return Ok(Some(Arc::new(state)));
        }
        self.state_at(locator, &state).await
    }

    /// `head` viewed at the earlier checkpoint `locator` names: that
    /// checkpoint's history with the head's ledger.
    async fn state_at(
        &self,
        locator: SessionLocator,
        head: &DriverState,
    ) -> Result<Option<Arc<DriverState>>, AgentSessionsError> {
        let key = (locator.session_id, locator.checkpoint_id);
        // Reclaim (including inside admission) can trim the publication even
        // without pruning its items. Re-resolve it when the feed floor moves.
        let floor = self
            .store
            .feed_tail(locator.session_id)
            .await
            .map_err(store_error)?
            .retained_from();
        let (generation, cached) = self.feed.histories().lookup(key, floor);
        if let Some(history) = cached {
            return Ok(Some(Arc::new(
                head.at_history(locator.checkpoint_id, history),
            )));
        }
        // Segment boundaries need not align with the requested item range.
        // Read the complete epoch, including any segment spanning its start.
        let segments = self
            .store
            .items(ItemsRead {
                session: locator.session_id,
                at: Some(locator.checkpoint_id),
                first_ordinal: 0,
                count: 9_007_199_254_740_991,
            })
            .await;
        let segments = match segments {
            Ok(Some(segments)) => segments,
            Ok(None) | Err(SessionStoreError::Pruned) => return Ok(None),
            Err(SessionStoreError::NotFound) => {
                return Err(not_held("the session does not hold this feed checkpoint"));
            }
            Err(error) => return Err(store_error(error)),
        };
        let history = CanonicalHistory::new(segments).map_err(|_| invalid_rows())?;
        self.feed
            .histories()
            .insert(generation, key, floor, &history);
        Ok(Some(Arc::new(
            head.at_history(locator.checkpoint_id, history),
        )))
    }

    /// Projects committed items from the exact history at the named checkpoint.
    ///
    /// # Errors
    /// Refuses a foreign checkpoint, invalid range, mismatched boundary
    /// identity, corrupt history or unavailable store.
    pub async fn feed_items(
        &self,
        request: FeedItemsRequest,
    ) -> Result<FeedItemsOutcome, AgentSessionsError> {
        if !(1..=MAX_FEED_ITEMS).contains(&request.count) {
            return Err(not_held("a feed items read names between 1 and 4096 items"));
        }
        let count = usize::try_from(request.count).map_err(|_| invalid_rows())?;
        let branch = SessionBranchKey::new(request.session, request.branch);
        let items = if let Some(head) = self
            .drivers
            .checkpoint(branch)
            .filter(|head| head.id() == request.checkpoint)
        {
            head.canonical()
                .history()
                .segments()
                .iter()
                .flat_map(plakous_model::HistorySegment::items)
                .skip(usize::try_from(request.first_ordinal).unwrap_or(usize::MAX))
                .take(count)
                .cloned()
                .collect()
        } else {
            match self
                .store
                .rows_at(RowsRead {
                    session: request.session,
                    at: request.checkpoint,
                    target: RowTarget::Items {
                        branch: request.branch,
                        first: request.first_ordinal,
                        count: request.count,
                    },
                })
                .await
            {
                Ok(RowsAt::Items(items)) => items,
                Ok(_) => return Err(invalid_rows()),
                Err(SessionStoreError::Pruned) => return Ok(FeedItemsOutcome::NotRetained),
                Err(SessionStoreError::Invalid(_)) => {
                    return Err(not_held("the branch does not hold this feed checkpoint"));
                }
                Err(error) => return Err(store_error(error)),
            }
        };
        if items.len() != count
            || request
                .first_entry
                .is_some_and(|first| items.first().map(ConversationItem::id) != Some(first))
            || request
                .last_entry
                .is_some_and(|last| items.last().map(ConversationItem::id) != Some(last))
        {
            return Err(not_held("the feed checkpoint does not hold these items"));
        }
        Ok(FeedItemsOutcome::Items {
            checkpoint: request.checkpoint,
            items: transcript::project_items(&items, request.first_ordinal),
        })
    }

    /// Reads a committed call and its result, if published by this checkpoint.
    ///
    /// # Errors
    /// Refuses invalid call or checkpoint identities and store or decoding failures.
    pub async fn feed_call(
        &self,
        request: FeedCallRequest,
    ) -> Result<FeedCallOutcome, AgentSessionsError> {
        let locator = SessionLocator::new(request.session, request.branch, request.checkpoint);
        let Some(source) = self.feed_source(locator).await? else {
            if let FeedCallTarget::Call(call) = request.call {
                return self.mask_source_call(locator, call).await;
            }
            return Ok(FeedCallOutcome::NotRetained);
        };
        let resolved = match request.call {
            FeedCallTarget::Call(call_id) => Some(FeedOperationCall::Call(call_id)),
            FeedCallTarget::Operation(op) => {
                if op == 0 || op >= source.ledger().next_op() {
                    return Err(not_held("the feed checkpoint does not hold this call"));
                }
                let RowsAt::Call { phases, .. } = self
                    .store
                    .rows_at(RowsRead {
                        session: request.session,
                        at: request.checkpoint,
                        target: RowTarget::Call(op),
                    })
                    .await
                    .map_err(store_error)?
                else {
                    return Err(invalid_rows());
                };
                let call = row_operation_call(&phases).map_err(|error| runtime_error(&error))?;
                if phases.is_empty() || matches!(call, Some(FeedOperationCall::Job(None))) {
                    let command = checkpoint_operation_call(&source, op)
                        .map_err(|error| runtime_error(&error))?;
                    if matches!(command, Some(FeedOperationCall::Steer(_))) {
                        self.check_publication(locator, op).await?;
                        command
                    } else {
                        return self.published_call(locator, &source, op).await;
                    }
                } else {
                    call
                }
            }
        };
        read_call(&source, resolved)
    }

    // A mask can supersede the entire item epoch. Only the pass source
    // authenticates an original result, never a later head or an arbitrary
    // pruned checkpoint. A prior rewrite invalidates that evidence.
    async fn mask_source_call(
        &self,
        locator: SessionLocator,
        id: CallId,
    ) -> Result<FeedCallOutcome, AgentSessionsError> {
        let mut op = None;
        let mut appended = false;
        let mut at_source = None;
        let found = self
            .find_in_feed(locator.session_id, |record| {
                for fact in record.facts() {
                    match fact {
                        FeedFact::OperationAdvanced {
                            operation_id,
                            kind: FeedOperationKind::Effect { call_id, .. },
                            ..
                        } if *call_id == id => op = Some(*operation_id),
                        FeedFact::HistoryAppended { tool_results, .. }
                            if tool_results.contains(&id) =>
                        {
                            appended = true;
                        }
                        FeedFact::HistoryRewritten { .. } => appended = false,
                        FeedFact::WorkflowSettled {
                            outcome:
                                FeedWorkflowOutcome::Compacted {
                                    source,
                                    pass: FeedCompactPass::Placeholders,
                                    ..
                                },
                            ..
                        } if source.checkpoint_id == locator.checkpoint_id
                            && source.branch_id == locator.branch_id =>
                        {
                            return Some(at_source);
                        }
                        _ => {}
                    }
                }
                if publication(record) == Some(locator.checkpoint_id) && appended {
                    at_source = op;
                }
                None
            })
            .await?;
        let Some(op) = found.flatten() else {
            return Ok(FeedCallOutcome::NotRetained);
        };
        let RowsAt::Call { phases, .. } = self
            .store
            .rows_at(RowsRead {
                session: locator.session_id,
                at: locator.checkpoint_id,
                target: RowTarget::Call(op),
            })
            .await
            .map_err(store_error)?
        else {
            return Err(invalid_rows());
        };
        let Some((call, result)) =
            plakous_agent::internal::facade_support::row_completed_effect(&phases, id)
                .map_err(|error| runtime_error(&error))?
        else {
            return Ok(FeedCallOutcome::NotRetained);
        };
        Ok(FeedCallOutcome::Call {
            checkpoint: locator.checkpoint_id,
            call: FeedCall::Tool {
                call: Box::new(call),
                result: Some(Box::new(result)),
            },
        })
    }

    // Prune can remove a closed root's phases while its feed and history
    // survive. Job details are live rows: only show an immutable job number
    // and terminal once the feed has published them at the requested point.
    async fn published_call(
        &self,
        locator: SessionLocator,
        source: &DriverState,
        op: u64,
    ) -> Result<FeedCallOutcome, AgentSessionsError> {
        let mut visible = None;
        let mut completed = false;
        let found = self
            .find_in_feed(locator.session_id, |record| {
                for fact in record.facts() {
                    if let FeedFact::OperationAdvanced {
                        operation_id,
                        kind,
                        state,
                        ..
                    } = fact
                        && *operation_id == op
                    {
                        // A single commit may also finalize the operation.
                        completed |= *state == FeedOperationState::Completed;
                        visible = Some(kind.clone());
                    }
                }
                (publication(record) == Some(locator.checkpoint_id)).then_some(())
            })
            .await?;
        let Some(kind) = found.and(visible) else {
            return Err(not_held("the feed checkpoint does not hold this call"));
        };
        match kind {
            FeedOperationKind::ProcessSession { job_number } => {
                let mut row = source
                    .jobs()
                    .rows()
                    .iter()
                    .find(|job| Some(job.number) == job_number)
                    .cloned();
                if !completed && let Some(job) = &mut row {
                    job.terminal = None;
                }
                read_call(source, Some(FeedOperationCall::Job(row)))
            }
            FeedOperationKind::Effect { call_id, .. } => {
                let Some((call, result)) = history_call(source, call_id) else {
                    return Ok(FeedCallOutcome::NotRetained);
                };
                Ok(FeedCallOutcome::Call {
                    checkpoint: locator.checkpoint_id,
                    call: FeedCall::Tool {
                        call: Box::new(call),
                        result: result.map(Box::new),
                    },
                })
            }
            _ => Err(not_held("the feed checkpoint does not hold this call")),
        }
    }

    /// Reads the terminal and its abandonment evidence at the checkpoint
    /// that published them, never from a later turn's conversation.
    ///
    /// # Errors
    /// Refuses a foreign or unrelated checkpoint, a mismatched turn or
    /// invalid stored evidence.
    pub async fn feed_terminal(
        &self,
        request: FeedTerminalRequest,
    ) -> Result<FeedTerminalOutcome, AgentSessionsError> {
        let RowsAt::Terminal(terminal) = self
            .store
            .rows_at(RowsRead {
                session: request.session,
                at: request.checkpoint,
                target: RowTarget::Terminal(RootId::Turn(request.turn_id)),
            })
            .await
            .map_err(store_error)?
        else {
            return Err(invalid_rows());
        };
        let missing = || not_held("the feed checkpoint does not publish this turn's terminal");
        let terminal = terminal.ok_or_else(missing)?;
        // rows_at also returns an earlier root's terminal. Its closing sequence
        // distinguishes the publication from every later descendant.
        let Some(record) = self.record_at(request.session, terminal.seq).await? else {
            return Ok(FeedTerminalOutcome::NotRetained);
        };
        if record.header().branch_id != request.branch
            || publication(&record) != Some(request.checkpoint)
        {
            return Err(missing());
        }
        let locator = SessionLocator::new(request.session, request.branch, request.checkpoint);
        let Some(source) = self.feed_source(locator).await? else {
            return Ok(FeedTerminalOutcome::NotRetained);
        };
        let (result, abandoned) = row_turn_terminal(&terminal.terminal, &source)
            .map_err(|error| runtime_error(&error))?
            .ok_or_else(invalid_rows)?;
        if result.turn_id() != request.turn_id || result.checkpoint_id() != request.checkpoint {
            return Err(invalid_rows());
        }
        Ok(FeedTerminalOutcome::Terminal(Box::new(FeedTerminal {
            checkpoint: request.checkpoint,
            result,
            abandoned,
        })))
    }
}
