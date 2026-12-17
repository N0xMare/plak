use super::*;
use crate::feed::{FeedChange, FeedHeader, FeedRecord, FeedSeq, FeedTail};
use crate::session::row_store::{
    Commit, Committed, FeedRows, ForkSession, ItemsRead, NewSession, PruneReceipt, PruneSession,
    RootTerminal, RowTarget, RowsAt, RowsRead,
};
use crate::session::rows::{
    AttemptPhase, CallPhase, Head, JobWrite, NamedStateWrite, OpenRoot, OpenedRows,
    ProviderStateWrite, RootRow, RowDelta, SegmentRow, SessionRow, SessionState,
};
use crate::session::{SessionRevision, StoreFuture};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Default)]
pub(super) struct CreateStoreState {
    pub(super) live: Option<OpenedRows>,
    pub(super) commits: BTreeMap<CheckpointId, Committed>,
    pub(super) changes: Vec<(FeedSeq, u64, Vec<RowDelta>)>,
    genesis: Option<OpenedRows>,
    pruned_epoch: u64,
}

impl CreateStoreState {
    fn session(&self, id: SessionId) -> Result<&OpenedRows, SessionStoreError> {
        self.live
            .as_ref()
            .filter(|rows| rows.session.session == id)
            .ok_or(SessionStoreError::NotFound)
    }

    pub(super) fn at(&self, id: CheckpointId) -> Result<OpenedRows, SessionStoreError> {
        let mut rows = self.genesis.clone().ok_or(SessionStoreError::NotFound)?;
        let seq = self
            .commits
            .get(&id)
            .ok_or(SessionStoreError::NotFound)?
            .seq;
        for (at, next_op, changes) in &self.changes {
            if *at > seq {
                break;
            }
            apply(&mut rows, *at, changes)?;
            rows.session.next_op = *next_op;
        }
        rows.session.head = self.commits[&id].head;
        rows.session.feed = FeedTail::from_store(FeedSeq::new(1), seq);
        Ok(rows)
    }
}

fn append_segments(
    history: &mut Vec<HistorySegment>,
    items: &[SegmentRow],
) -> Result<(), SessionStoreError> {
    let mut next = history
        .iter()
        .map(|segment| segment.items().len() as u64)
        .sum::<u64>();
    for item in items {
        if item.ordinal != next {
            return Err(SessionStoreError::Invalid(
                StoreInvalidReason::CheckpointCommitTopology,
            ));
        }
        next += item.segment.items().len() as u64;
        history.push(item.segment.clone());
    }
    Ok(())
}

pub(super) fn appended_texts(changes: &[RowDelta]) -> impl Iterator<Item = &str> {
    changes
        .iter()
        .filter_map(|change| match change {
            RowDelta::AppendItems(items) => Some(items),
            _ => None,
        })
        .flatten()
        .flat_map(|item| item.segment.items())
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text()),
            _ => None,
        })
}

fn apply(
    rows: &mut OpenedRows,
    seq: FeedSeq,
    changes: &[RowDelta],
) -> Result<(), SessionStoreError> {
    fn root_mut(
        rows: &mut OpenedRows,
        root: ModelOperationRoot,
    ) -> Result<&mut OpenRoot, SessionStoreError> {
        rows.open_root
            .as_mut()
            .filter(|open| open.root.root == root)
            .ok_or(SessionStoreError::Conflict)
    }
    for change in changes {
        match change {
            RowDelta::AdmitRoot { root, command } => {
                if rows.open_root.is_some() {
                    return Err(SessionStoreError::Conflict);
                }
                rows.open_root = Some(OpenRoot {
                    root: RootRow {
                        root: *root,
                        command: command.clone(),
                        admitted: seq,
                    },
                    frame: None,
                    calls: Vec::new(),
                    attempts: Vec::new(),
                });
            }
            RowDelta::CloseRoot { root, .. } => {
                root_mut(rows, *root)?;
                rows.open_root = None;
            }
            RowDelta::SetFrame { root, frame } => root_mut(rows, *root)?.frame.clone_from(frame),
            RowDelta::Call(call) => {
                let calls = &mut root_mut(rows, call.root)?.calls;
                if calls
                    .iter()
                    .any(|row| row.op == call.op && row.phase.number() == call.phase.number())
                    || !matches!(call.phase, CallPhase::Prepared(_))
                        && !calls.iter().any(|row| {
                            row.op == call.op && matches!(row.phase, CallPhase::Prepared(_))
                        })
                {
                    return Err(SessionStoreError::Conflict);
                }
                calls.push(call.clone());
                calls.sort_by_key(|row| (row.op, row.phase.number()));
            }
            RowDelta::Attempt(attempt) => {
                let attempts = &mut root_mut(rows, attempt.root)?.attempts;
                if !matches!(attempt.phase, AttemptPhase::Prepared { .. })
                    && !attempts.iter().any(|row| {
                        row.attempt == attempt.attempt
                            && matches!(row.phase, AttemptPhase::Prepared { .. })
                    })
                {
                    return Err(SessionStoreError::Conflict);
                }
                if let Some(row) = attempts.iter_mut().find(|row| {
                    row.attempt == attempt.attempt && row.phase.number() == attempt.phase.number()
                }) {
                    if attempt.phase != AttemptPhase::Bound {
                        return Err(SessionStoreError::Conflict);
                    }
                    row.clone_from(attempt);
                } else {
                    attempts.push(attempt.clone());
                    attempts.sort_by_key(|row| (row.attempt, row.phase.number()));
                }
            }
            RowDelta::ForgetCommand(command) => {
                rows.commands.retain(|row| row.command != command.as_str());
            }
            RowDelta::Command(command) => {
                if let Some(row) = rows
                    .commands
                    .iter_mut()
                    .find(|row| row.command == command.command)
                {
                    if row.op.is_none() || row.op != command.op {
                        return Err(SessionStoreError::Conflict);
                    }
                    row.clone_from(command);
                } else {
                    rows.commands.push(command.clone());
                }
            }
            RowDelta::AppendItems(items) => append_segments(&mut rows.history, items)?,
            RowDelta::RewriteItems(items) => {
                for item in items {
                    let mut ordinal = 0;
                    let segment = rows
                        .history
                        .iter_mut()
                        .find(|segment| {
                            let current = ordinal;
                            ordinal += segment.items().len() as u64;
                            current == item.ordinal
                        })
                        .ok_or(SessionStoreError::Conflict)?;
                    if segment.items().len() != item.segment.items().len() {
                        return Err(SessionStoreError::Conflict);
                    }
                    segment.clone_from(&item.segment);
                }
            }
            RowDelta::OpenEpoch { epoch, items } => {
                if *epoch != rows.session.history_epoch + 1 || items.is_empty() {
                    return Err(SessionStoreError::Conflict);
                }
                rows.session.history_epoch = *epoch;
                rows.history.clear();
                append_segments(&mut rows.history, items)?;
            }
            RowDelta::ProviderState(write) => match write {
                ProviderStateWrite::Put(row) => {
                    rows.provider_state.retain(|old| old.kind != row.kind);
                    rows.provider_state.push(row.clone());
                }
                ProviderStateWrite::Clear(kind) => {
                    rows.provider_state.retain(|old| old.kind != *kind);
                }
                ProviderStateWrite::ClearAll => rows.provider_state.clear(),
            },
            RowDelta::Job(write) => match write {
                JobWrite::Put(row) => {
                    rows.jobs.retain(|old| old.job != row.job);
                    rows.jobs.push(row.clone());
                    rows.jobs.sort_by_key(|row| row.job);
                }
                JobWrite::Remove(job) => rows.jobs.retain(|old| old.job != *job),
            },
            RowDelta::NamedState(write) => match write {
                NamedStateWrite::Put { key, value } => {
                    rows.named_state.retain(|(old, _)| old != key);
                    rows.named_state.push((key.clone(), value.clone()));
                    rows.named_state.sort_by(|a, b| a.0.cmp(&b.0));
                }
                NamedStateWrite::Remove { key } => rows.named_state.retain(|(old, _)| old != key),
            },
            RowDelta::Context(context) => rows.session.context.clone_from(context),
            RowDelta::Binding {
                binding,
                branch,
                line_generation,
            } => {
                rows.session.binding.clone_from(binding);
                rows.session.branch = *branch;
                rows.session.line_generation = *line_generation;
                rows.provider_state.clear();
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct TestCreateStore {
    pub(super) state: Mutex<CreateStoreState>,
    pub(super) feed_records: Mutex<Vec<FeedRecord>>,
    pub(super) feed_retained_from: AtomicU64,
    pub(super) feed_read_budgets: Mutex<Vec<usize>>,
    pub(super) feed_read_ranges: Mutex<Vec<(u64, usize)>>,
    /// The feed facts of every create and commit request, in call order.
    pub(super) feed_facts: Mutex<Vec<Vec<crate::feed::FeedFact>>>,
    /// Decoding and retaining every prefix of a long turn is quadratic.
    /// Only snapshot assertions opt in; the store itself keeps rows.
    record_snapshots: bool,
    pub(super) accepted_commits: Mutex<Vec<(Arc<DriverState>, Vec<crate::feed::FeedFact>)>>,
    /// Halts every commit after the n-th (1-based) accepted one, as a crash
    /// right after that commit would.
    pub(super) halt_after_accepted_commit: AtomicUsize,
    pub(super) lose_create_ack: AtomicBool,
    pub(super) lose_commit_ack_on: AtomicUsize,
    pub(super) lost_commit_acks: AtomicUsize,
    pub(super) commit_calls: AtomicUsize,
    pub(super) create_calls: AtomicUsize,
    pub(super) open_calls: AtomicUsize,
    pub(super) exact_reads: AtomicUsize,
    pub(super) releases: AtomicUsize,
    pub(super) flushes: AtomicUsize,
    pub(super) hang_release_on: AtomicUsize,
    pub(super) hang_shutdown: AtomicBool,
    pub(super) halt_after_checkpoint: Mutex<Option<CheckpointId>>,
    pub(super) block_after_promoted_hosted: AtomicBool,
    pub(super) block_after_content_filter_guidance: AtomicBool,
    pub(super) block_after_hosted_effect_count: AtomicUsize,
    pub(super) commits_blocked: AtomicBool,
    pub(super) commits_halted: AtomicBool,
    pub(super) reject_next_commit: Mutex<Option<SessionStoreError>>,
    pub(super) rejected_checkpoint: Mutex<Option<CheckpointId>>,
    #[cfg(feature = "test-hooks")]
    pub(super) reject_retirement_commit: Mutex<Option<SessionStoreError>>,
    #[cfg(feature = "test-hooks")]
    pub(super) refused_retirement: Mutex<Option<Arc<DriverState>>>,
    pub(super) full_after_completed_round: AtomicBool,
    pub(super) full_until: Mutex<Option<tokio::time::Instant>>,
    pub(super) remain_full_after_round: AtomicBool,
    pub(super) full_writes: AtomicBool,
    pub(super) full_after_tool_result: AtomicBool,
    /// Refuses the next tool-exchange promotion as invalid, once.
    pub(super) fail_tool_exchange_promotion: AtomicBool,
    pub(super) full_round_refused: Notify,
    terminal_failures: AtomicUsize,
    pub(super) block_process_notice_commits: AtomicBool,
    pub(super) refuse_process_notice: AtomicBool,
    pub(super) process_notice_commit_started: Notify,
    pub(super) fail_provider_preparation: AtomicBool,
    pub(super) fail_prune: AtomicBool,
    pub(super) prune_calls: AtomicUsize,
    pub(super) prune_log: Mutex<Vec<PruneSession>>,
    pub(super) block_terminal_at_seq: AtomicU64,
    pub(super) terminal_started: Notify,
    pub(super) terminal_release: Notify,
    pub(super) block_prune: AtomicBool,
    pub(super) prune_started: Notify,
    pub(super) prune_release: Notify,
}

impl TestCreateStore {
    pub(super) fn recording_snapshots() -> Self {
        Self {
            record_snapshots: true,
            ..Self::default()
        }
    }

    fn needs_checkpoint(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        if lock_mutex(&self.reject_retirement_commit).is_some() {
            return true;
        }
        self.record_snapshots
            || self.block_after_promoted_hosted.load(Ordering::Acquire)
            || self.block_after_hosted_effect_count.load(Ordering::Acquire) != 0
            || self.full_after_completed_round.load(Ordering::Acquire)
            || self.fail_provider_preparation.load(Ordering::Acquire)
    }

    fn capacity_refused(&self) -> bool {
        let refused = self.full_writes.load(Ordering::Acquire)
            || lock_mutex(&self.full_until)
                .is_some_and(|until| tokio::time::Instant::now() < until);
        if refused {
            self.full_round_refused.notify_one();
        }
        refused
    }

    pub(super) fn with_lost_create_ack() -> Self {
        Self {
            lose_create_ack: AtomicBool::new(true),
            ..Self::default()
        }
    }

    pub(super) fn lose_commit_ack_on(&self, call: usize) {
        self.lose_commit_ack_on.store(call, Ordering::Release);
    }

    pub(super) fn hang_release_on(&self, call: usize) {
        self.hang_release_on.store(call, Ordering::Release);
    }

    pub(super) fn halt_after_checkpoint(&self, checkpoint_id: CheckpointId) {
        *lock_mutex(&self.halt_after_checkpoint) = Some(checkpoint_id);
    }

    pub(super) fn block_after_promoted_hosted(&self) {
        self.block_after_promoted_hosted
            .store(true, Ordering::Release);
    }

    pub(super) fn block_after_hosted_effect_count(&self, completed: usize) {
        self.block_after_hosted_effect_count
            .store(completed.saturating_add(1), Ordering::Release);
    }

    pub(super) fn resume_commits(&self) {
        self.commits_halted.store(false, Ordering::Release);
        self.commits_blocked.store(false, Ordering::Release);
    }

    pub(super) fn fail_quiescent_terminal(&self) {
        // Refuse both the initial write and its idempotent acknowledgement retry.
        self.terminal_failures.store(2, Ordering::Release);
    }

    fn unsupported<T>() -> StoreFuture<'static, T> {
        Box::pin(async { Err(SessionStoreError::BackendUnavailable) })
    }

    pub(super) fn rewind(&self, id: CheckpointId) -> TestResult {
        let mut state = lock_mutex(&self.state);
        let rows = state.at(id)?;
        let seq = rows.session.feed.tail();
        state.live = Some(rows);
        state.changes.retain(|(at, ..)| *at <= seq);
        state.commits.retain(|_, receipt| receipt.seq <= seq);
        lock_mutex(&self.feed_records).retain(|record| record.header().seq <= seq);
        lock_mutex(&self.accepted_commits)
            .retain(|(driver, _)| state.commits.contains_key(&driver.id()));
        Ok(())
    }

    fn publish(
        &self,
        rows: &OpenedRows,
        change: FeedChange,
        facts: Vec<crate::feed::FeedFact>,
    ) -> Committed {
        let session = &rows.session;
        let seq = session.feed.tail();
        lock_mutex(&self.feed_records).push(FeedRecord::from_store(
            FeedHeader {
                session_id: session.session,
                branch_id: session.branch,
                seq,
                committed_at_ms: 0,
                change,
            },
            facts,
        ));
        Committed {
            session: session.session,
            branch: session.branch,
            head: session.head,
            seq,
        }
    }
}

impl RowStore for TestCreateStore {
    fn writer_generation(&self) -> u64 {
        1
    }
    fn create(&self, request: NewSession) -> StoreFuture<'_, Committed> {
        self.create_calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let mut state = lock_mutex(&self.state);
            if let Some(receipt) = state.commits.get(&request.genesis) {
                return Ok(*receipt);
            }
            if state.live.is_some() {
                return Err(SessionStoreError::IdentityConflict);
            }
            let seq = FeedSeq::new(1);
            let line = plakous_model::LineId::started_by(request.branch);
            let head = Head {
                revision: BranchRevision::INITIAL,
                checkpoint: request.genesis,
            };
            let mut rows = OpenedRows {
                session: SessionRow {
                    session: request.session,
                    state: SessionState::Live,
                    durability: request.durability,
                    created_at: request.created_at,
                    branch: request.branch,
                    line,
                    line_generation: 1,
                    origin: request.origin,
                    head,
                    topology: SessionRevision::INITIAL,
                    feed: FeedTail::from_store(seq, seq),
                    history_epoch: 0,
                    next_op: 1,
                    binding: request.binding,
                    context: request.context,
                },
                open_root: None,
                history: Vec::new(),
                provider_state: Vec::new(),
                jobs: Vec::new(),
                commands: Vec::new(),
                named_state: Vec::new(),
            };
            append_segments(&mut rows.history, &request.items)?;
            apply(&mut rows, seq, &request.rows)?;
            lock_mutex(&self.feed_facts).push(request.facts.clone());
            let receipt = self.publish(
                &rows,
                FeedChange::Created {
                    genesis: request.genesis,
                    revision: head.revision,
                    line,
                    generation: 1,
                },
                request.facts,
            );
            state.commits.insert(request.genesis, receipt);
            state.genesis = Some(rows.clone());
            state.live = Some(rows);
            if self.lose_create_ack.swap(false, Ordering::AcqRel) {
                return Err(SessionStoreError::BackendUnavailable);
            }
            Ok(receipt)
        })
    }

    fn open(&self, session: SessionId) -> StoreFuture<'_, OpenedRows> {
        self.open_calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let mut rows = lock_mutex(&self.state).session(session)?.clone();
            rows.session.feed = FeedTail::from_store(
                FeedSeq::new(self.feed_retained_from.load(Ordering::Acquire).max(1)),
                rows.session.feed.tail(),
            );
            Ok(rows)
        })
    }

    fn release(&self, session: SessionId, head: Head) -> StoreFuture<'_, ()> {
        let call = self
            .releases
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        Box::pin(async move {
            if self.capacity_refused() {
                return Err(SessionStoreError::StorageFull);
            }
            if self.hang_release_on.load(Ordering::Acquire) == call {
                std::future::pending::<()>().await;
            }
            let mut state = lock_mutex(&self.state);
            if state.session(session)?.session.head != head {
                return Err(SessionStoreError::Conflict);
            }
            let change = FeedChange::LeaseReleased {
                head: head.checkpoint,
                fence: self.writer_generation(),
            };
            if lock_mutex(&self.feed_records)
                .last()
                .is_some_and(|record| record.header().change == change)
            {
                return Ok(());
            }
            let rows = state.live.as_mut().ok_or(SessionStoreError::NotFound)?;
            rows.session.feed = FeedTail::from_store(
                rows.session.feed.retained_from(),
                FeedSeq::new(rows.session.feed.tail().get() + 1),
            );
            self.publish(rows, change, Vec::new());
            Ok(())
        })
    }

    fn commit(&self, request: Commit) -> StoreFuture<'_, Committed> {
        let call = self
            .commit_calls
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        Box::pin(async move {
            let mut rows = {
                let state = lock_mutex(&self.state);
                if let Some(receipt) = state.commits.get(&request.id) {
                    return Ok(*receipt);
                }
                let rows = state.session(request.session)?;
                if rows.session.head != request.expected {
                    return Err(SessionStoreError::Conflict);
                }
                rows.clone()
            };
            if self.capacity_refused() {
                return Err(SessionStoreError::StorageFull);
            }
            if let Some(error) = lock_mutex(&self.reject_next_commit).take() {
                *lock_mutex(&self.rejected_checkpoint) = Some(request.id);
                return Err(error);
            }
            if self.commits_blocked.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            if self.commits_halted.load(Ordering::Acquire) {
                return Err(SessionStoreError::BackendUnavailable);
            }
            if (self.refuse_process_notice.load(Ordering::Acquire)
                || self.block_process_notice_commits.load(Ordering::Acquire))
                && appended_texts(&request.rows).any(|text| text.contains("<process_notice"))
            {
                if self.refuse_process_notice.swap(false, Ordering::AcqRel) {
                    return Err(SessionStoreError::admission_capacity(
                        StoreCapacityBound::Checkpoints,
                        57,
                        64,
                        StoreAdmission::Ordinary,
                    ));
                }
                self.process_notice_commit_started.notify_one();
                std::future::pending::<()>().await;
            }
            let seq = FeedSeq::new(rows.session.feed.tail().get() + 1);
            rows.session.feed = FeedTail::from_store(rows.session.feed.retained_from(), seq);
            rows.session.head = Head {
                revision: BranchRevision::from_store(request.expected.revision.get() + 1),
                checkpoint: request.id,
            };
            rows.session.next_op = rows.session.next_op.max(request.next_op);
            apply(&mut rows, seq, &request.rows)?;
            let checkpoint = self.needs_checkpoint().then(|| {
                Arc::new(DriverState::from_rows(&rows).expect("committed rows must reopen"))
            });
            #[cfg(feature = "test-hooks")]
            if let Some(checkpoint) = &checkpoint
                && checkpoint.ledger().retired_counter().is_some()
                && let Some(error) = lock_mutex(&self.reject_retirement_commit).take()
            {
                *lock_mutex(&self.refused_retirement) = Some(checkpoint.clone());
                return Err(error);
            }
            if self.full_after_completed_round.load(Ordering::Acquire)
                && let Some(checkpoint) = &checkpoint
                && checkpoint.ledger().operations().iter().any(|record| {
                    matches!(record.kind(), DurableOperationKind::Provider { .. })
                        && matches!(record.state(), DurableOperationState::Completed(_))
                })
                && self
                    .full_after_completed_round
                    .swap(false, Ordering::AcqRel)
            {
                if self.remain_full_after_round.load(Ordering::Acquire) {
                    self.full_writes.store(true, Ordering::Release);
                }
                self.full_round_refused.notify_one();
                return Err(SessionStoreError::StorageFull);
            }
            let tool_exchange = rows
                .history
                .last()
                .is_some_and(|segment| segment.kind() == HistorySegmentKind::ToolExchange);
            if tool_exchange && self.full_after_tool_result.swap(false, Ordering::AcqRel) {
                self.full_round_refused.notify_one();
                return Err(SessionStoreError::StorageFull);
            }
            if tool_exchange
                && self
                    .fail_tool_exchange_promotion
                    .swap(false, Ordering::AcqRel)
            {
                return Err(SessionStoreError::Invalid(
                    StoreInvalidReason::CheckpointCommitTopology,
                ));
            }
            if self.fail_provider_preparation.load(Ordering::Acquire)
                && let Some(checkpoint) = &checkpoint
                && checkpoint.ledger().operations().iter().any(|record| {
                    matches!(record.kind(), DurableOperationKind::Provider { .. })
                        && matches!(record.state(), DurableOperationState::Prepared)
                })
            {
                self.fail_provider_preparation
                    .store(false, Ordering::Release);
                return Err(SessionStoreError::Invalid(
                    StoreInvalidReason::CheckpointCommitTopology,
                ));
            }
            let terminal_seq = self.block_terminal_at_seq.load(Ordering::Acquire);
            if terminal_seq > 0 && seq.get() >= terminal_seq && rows.open_root.is_none() {
                self.block_terminal_at_seq.store(0, Ordering::Release);
                self.terminal_started.notify_one();
                self.terminal_release.notified().await;
            }
            if rows.open_root.is_none()
                && self
                    .terminal_failures
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok()
            {
                return Err(SessionStoreError::BackendUnavailable);
            }
            let mut state = lock_mutex(&self.state);
            if let Some(receipt) = state.commits.get(&request.id) {
                return Ok(*receipt);
            }
            if state.session(request.session)?.session.head != request.expected {
                return Err(SessionStoreError::Conflict);
            }
            let receipt = self.publish(
                &rows,
                FeedChange::Advanced {
                    parent: request.expected.checkpoint,
                    checkpoint: request.id,
                    revision: rows.session.head.revision,
                    head: request.head_kind,
                },
                request.facts.clone(),
            );
            state
                .changes
                .push((seq, rows.session.next_op, request.rows));
            state.live = Some(rows);
            state.commits.insert(request.id, receipt);
            lock_mutex(&self.feed_facts).push(request.facts.clone());
            if self.record_snapshots {
                lock_mutex(&self.accepted_commits)
                    .push((checkpoint.as_ref().unwrap().clone(), request.facts));
            }
            if state.changes.len() == self.halt_after_accepted_commit.load(Ordering::Acquire)
                || *lock_mutex(&self.halt_after_checkpoint) == Some(request.id)
            {
                self.commits_halted.store(true, Ordering::Release);
            }
            let promoted_hosted = checkpoint.as_ref().is_some_and(|checkpoint| {
                matches!(
                    checkpoint.lifecycle(),
                    RuntimeLifecycle::Working {
                        recovery_phase: WorkingRecoveryPhase::HostedContinuation,
                        obligations,
                        ..
                    } if obligations.len() == 2
                )
            });
            let hosted_effect_target = self.block_after_hosted_effect_count.load(Ordering::Acquire);
            if hosted_effect_target != 0
                && let Some(checkpoint) = &checkpoint
            {
                let hosted_effect_count = checkpoint
                    .ledger()
                    .operations()
                    .into_iter()
                    .filter(|record| {
                        matches!(record.kind(), DurableOperationKind::Effect { .. })
                            && matches!(
                                record.state(),
                                DurableOperationState::Completed(_)
                                    | DurableOperationState::ProvenNotDispatched(_)
                                    | DurableOperationState::Finalized(_)
                            )
                    })
                    .count();
                let hosted_tool_prefix =
                    matches!(
                        checkpoint.lifecycle(),
                        RuntimeLifecycle::Working {
                            recovery_phase: WorkingRecoveryPhase::HostedContinuation,
                            ..
                        }
                    ) && checkpoint.ledger().operations().into_iter().any(|record| {
                        matches!(
                            record.kind(),
                            DurableOperationKind::ToolBatchContinuation { .. }
                        ) && matches!(
                            record.state(),
                            DurableOperationState::ContinuationRequired(_)
                        )
                    }) && hosted_effect_count.saturating_add(1) == hosted_effect_target;
                // One cut: a restored owner whose own commits return the
                // head to the cut frame's shape (a cancel settling before
                // its batch starts) is not cut again.
                if hosted_tool_prefix {
                    self.block_after_hosted_effect_count
                        .store(0, Ordering::Release);
                    self.commits_blocked.store(true, Ordering::Release);
                }
            }
            if self.block_after_content_filter_guidance.load(Ordering::Acquire)
                && state.session(request.session)?.history.iter().flat_map(HistorySegment::items).any(|item| {
                    item.actor() == Actor::User && item.provenance() == Provenance::Instruction
                        && matches!(item.blocks(), [ContentBlock::Text(text)] if text.text().starts_with("<content_filter_guidance>"))
                })
            {
                self.commits_blocked.store(true, Ordering::Release);
            }
            if self.block_after_promoted_hosted.load(Ordering::Acquire) && promoted_hosted {
                self.commits_blocked.store(true, Ordering::Release);
            }
            if self.lose_commit_ack_on.load(Ordering::Acquire) == call {
                self.lost_commit_acks.fetch_add(1, Ordering::Relaxed);
                Err(SessionStoreError::BackendUnavailable)
            } else {
                Ok(receipt)
            }
        })
    }

    fn fork(&self, _: ForkSession) -> StoreFuture<'_, Committed> {
        Self::unsupported()
    }

    fn items(&self, read: ItemsRead) -> StoreFuture<'_, Option<Vec<HistorySegment>>> {
        self.exact_reads.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let state = lock_mutex(&self.state);
            let live = state.session(read.session)?;
            let history = match read.at {
                Some(id) => {
                    let rows = state.at(id)?;
                    if rows.session.history_epoch < state.pruned_epoch {
                        return Ok(None);
                    }
                    rows.history
                }
                None => live.history.clone(),
            };
            let mut ordinal = 0;
            let range = read.first_ordinal..read.first_ordinal.saturating_add(read.count);
            Ok(Some(
                history
                    .into_iter()
                    .filter(|segment| {
                        let current = ordinal;
                        ordinal += segment.items().len() as u64;
                        range.contains(&current)
                    })
                    .collect(),
            ))
        })
    }

    fn rows_at(&self, read: RowsRead) -> StoreFuture<'_, RowsAt> {
        self.exact_reads.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let state = lock_mutex(&self.state);
            state.session(read.session)?;
            let at = state
                .commits
                .get(&read.at)
                .ok_or(SessionStoreError::NotFound)?
                .seq;
            let mut calls = Vec::new();
            let mut attempts = BTreeMap::new();
            for (seq, _, deltas) in &state.changes {
                if *seq > at {
                    break;
                }
                for delta in deltas {
                    match (read.target, delta) {
                        (RowTarget::Call(op), RowDelta::Call(row)) if row.op == op => {
                            calls.push(row.clone());
                        }
                        (RowTarget::Attempt(id), RowDelta::Attempt(row)) if row.attempt == id => {
                            attempts.insert(row.phase.number(), row.clone());
                        }
                        (
                            RowTarget::Terminal(id),
                            RowDelta::CloseRoot {
                                root,
                                terminal,
                                usage,
                            },
                        ) if *root == id => {
                            return Ok(RowsAt::Terminal(Some(RootTerminal {
                                seq: *seq,
                                terminal: terminal.clone(),
                                usage: usage.clone(),
                            })));
                        }
                        _ => {}
                    }
                }
            }
            Ok(match read.target {
                RowTarget::Terminal(_) => RowsAt::Terminal(None),
                RowTarget::Call(_) => RowsAt::Call(calls),
                RowTarget::Attempt(_) => RowsAt::Attempt(attempts.into_values().collect()),
            })
        })
    }

    fn feed_tail(&self, session: SessionId) -> StoreFuture<'_, FeedTail> {
        Box::pin(async move {
            let tail = lock_mutex(&self.state)
                .session(session)?
                .session
                .feed
                .tail();
            Ok(FeedTail::from_store(
                FeedSeq::new(self.feed_retained_from.load(Ordering::Acquire).max(1)),
                tail,
            ))
        })
    }

    fn list(
        &self,
        _query: crate::SessionQuery,
    ) -> StoreFuture<'_, crate::Page<crate::SessionSummary>> {
        Self::unsupported()
    }

    fn reclaim(
        &self,
        _mode: crate::session::StoreReclaimMode,
    ) -> StoreFuture<'_, crate::session::StoreReclaimReport> {
        Box::pin(async move { Ok(crate::session::StoreReclaimReport::default()) })
    }

    fn usage(&self) -> StoreFuture<'_, crate::StoreUsage> {
        Self::unsupported()
    }

    fn archive(&self, _request: crate::ArchiveSession) -> StoreFuture<'_, crate::ArchiveReceipt> {
        Self::unsupported()
    }

    fn delete(&self, _request: crate::DeleteSession) -> StoreFuture<'_, crate::DeleteReceipt> {
        Self::unsupported()
    }

    fn read_feed(
        &self,
        session_id: SessionId,
        after: FeedSeq,
        max_records: std::num::NonZeroUsize,
    ) -> StoreFuture<'_, FeedRows> {
        lock_mutex(&self.feed_read_budgets).push(max_records.get());
        lock_mutex(&self.feed_read_ranges).push((after.get(), max_records.get()));
        Box::pin(async move {
            let state = lock_mutex(&self.state);
            let head = state.session(session_id)?.session.head;
            let records = lock_mutex(&self.feed_records);
            let tail = records
                .last()
                .map_or(FeedSeq::new(1), |record| record.header().seq);
            let retained_from = self.feed_retained_from.load(Ordering::Acquire).max(1);
            let window = FeedTail::from_store(FeedSeq::new(retained_from), tail);
            if after.get() < retained_from - 1 {
                return Ok(FeedRows::BehindRetention { window, head });
            }
            Ok(FeedRows::Records {
                records: records
                    .iter()
                    .filter(|record| {
                        record.header().seq > after && record.header().seq.get() >= retained_from
                    })
                    .take(max_records.get())
                    .cloned()
                    .collect(),
                window,
            })
        })
    }

    fn flush(&self) -> StoreFuture<'_, crate::DurabilityReport> {
        self.flushes.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move {
            Ok(crate::DurabilityReport::from_store(
                RuntimeDurability::Required,
                0,
                None,
            ))
        })
    }

    fn shutdown(&self) -> StoreFuture<'_, crate::DurabilityReport> {
        Box::pin(async move {
            if self.hang_shutdown.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            Ok(crate::DurabilityReport::from_store(
                RuntimeDurability::Required,
                0,
                None,
            ))
        })
    }

    fn prune(&self, request: PruneSession) -> StoreFuture<'_, PruneReceipt> {
        Box::pin(async move {
            self.prune_calls.fetch_add(1, Ordering::AcqRel);
            self.prune_started.notify_one();
            if self.block_prune.load(Ordering::Acquire) {
                self.prune_release.notified().await;
            }
            if self.fail_prune.load(Ordering::Acquire) {
                return Err(SessionStoreError::BackendUnavailable);
            }
            let mut state = lock_mutex(&self.state);
            let session = &state.session(request.session)?.session;
            let head = session.head;
            if head != request.expected {
                return Err(SessionStoreError::Conflict);
            }
            let below = request.below.min(session.feed.tail());
            state.pruned_epoch = session.history_epoch;
            let closed: BTreeSet<_> = state
                .changes
                .iter()
                .take_while(|(seq, ..)| *seq < below)
                .flat_map(|(_, _, rows)| rows)
                .filter_map(|change| match change {
                    RowDelta::CloseRoot { root, .. } => Some(*root),
                    _ => None,
                })
                .collect();
            let mut receipt = PruneReceipt {
                head,
                below,
                items: 0,
                calls: 0,
                attempts: 0,
            };
            for (_, _, changes) in &mut state.changes {
                changes.retain(|row| match row {
                    RowDelta::Call(call) if closed.contains(&call.root) => {
                        receipt.calls += 1;
                        false
                    }
                    RowDelta::Attempt(attempt) if closed.contains(&attempt.root) => {
                        receipt.attempts += 1;
                        false
                    }
                    _ => true,
                });
            }
            let horizon = state
                .commits
                .values()
                .filter(|commit| commit.seq <= below)
                .map(|commit| commit.head.revision)
                .max()
                .unwrap_or(BranchRevision::INITIAL);
            let rows = state.live.as_mut().ok_or(SessionStoreError::NotFound)?;
            rows.session.feed = FeedTail::from_store(
                rows.session.feed.retained_from(),
                FeedSeq::new(rows.session.feed.tail().get() + 1),
            );
            self.publish(
                rows,
                FeedChange::Pruned {
                    head: head.checkpoint,
                    horizon,
                },
                Vec::new(),
            );
            lock_mutex(&self.prune_log).push(request);
            Ok(receipt)
        })
    }
}
