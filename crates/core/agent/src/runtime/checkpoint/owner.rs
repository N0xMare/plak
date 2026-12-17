//! Single owner of the live row cursor, publication and storage waits.

use crate::feed::FeedSeq;
use crate::internal::rows::{FeedRows, Head, ItemsRead, PruneReceipt, PruneSession};
use crate::runtime::StoreTimeouts;
use crate::runtime::checkpoint::candidate::{SuccessorFacts, successor_candidate};
use crate::runtime::checkpoint::io::{
    DurabilityCommitTelemetry, StoreCallError, StorePhase, cleanup_store_call, commit_rows,
    store_call,
};
use crate::runtime::cleanup::contain_cleanup_panic;
use crate::runtime::durable::turn_recovery::{
    DecisionBarrier, RecoveryVerdict, RootClosure, abandoned_turn_claim, abandonment_cause,
    recover_relay_round, recover_root_turn_publication, recovery_required_fold, recovery_verdict,
    verdict_closure_at,
};
use crate::runtime::durable::workflow_closure::{WorkflowClosureRuntime, publish_workflow_closure};
use crate::runtime::terminal::{cancelled_error, lock_mutex};
use crate::{
    AgentError, AgentErrorKind, BranchRevision, CheckpointId, DriverState, DurabilityAttemptKind,
    RowStore, RuntimeDurability, SessionStoreCapacity, SessionStoreError, StoreBoundUsage,
};
use plakous_model::{
    CallId, CancellationToken, ContentBlock, ConversationView, Digest, ToolName, TurnId,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone)]
pub(in crate::runtime) struct DurableBranchFacts {
    store: Arc<dyn RowStore>,
    head: Head,
    store_timeouts: StoreTimeouts,
}

impl DurableBranchFacts {
    pub(in crate::runtime) fn new(
        store: Arc<dyn RowStore>,
        head: Head,
        store_timeouts: StoreTimeouts,
    ) -> Self {
        Self {
            store,
            head,
            store_timeouts,
        }
    }
    pub(in crate::runtime) fn store(&self) -> &Arc<dyn RowStore> {
        &self.store
    }
    pub(in crate::runtime) fn store_timeouts(&self) -> StoreTimeouts {
        self.store_timeouts
    }
}

struct CheckpointAuthority {
    storage_interrupt: super::storage_pause::StorageInterruptSlot,
    storage_pause: super::storage_pause::StoragePause,
    checkpoint: Arc<DriverState>,
    published_feed_seq: Option<(CheckpointId, FeedSeq)>,
    durable: Option<DurableBranchFacts>,
    pruned_horizon: u64,
    abandoned: bool,
    released: bool,
    pending_line_terminals: Vec<crate::manifest::LineJobTerminal>,
}
impl CheckpointAuthority {
    fn conversation(&self) -> ConversationView {
        self.checkpoint.canonical().projection()
    }

    fn checkpoint(&self) -> Arc<DriverState> {
        Arc::clone(&self.checkpoint)
    }
}
#[derive(Clone)]
pub(in crate::runtime) struct StartAuthority {
    checkpoint: Arc<Mutex<CheckpointAuthority>>,
    shutdown: CancellationToken,
}

impl StartAuthority {
    /// Admits one start before anything is dispatched. A refusal here is
    /// definite: nothing has started, so it never leaves an unknown outcome.
    pub(in crate::runtime) async fn admit(&self) -> Result<(), AgentError> {
        let branch = lock_mutex(&self.checkpoint).durable.clone();
        if let Some(branch) = &branch {
            let pause = super::storage_pause::StoragePause::current();
            let interrupt = lock_mutex(&self.checkpoint).storage_interrupt.clone();
            lock_mutex(&self.checkpoint).storage_pause = pause.clone();
            while branch.store.storage_unavailable() {
                if super::storage_pause::interrupted(
                    &lock_mutex(&self.checkpoint).storage_interrupt,
                ) {
                    return Err(cancelled_error());
                }
                let recovered = tokio::select! {
                    () = self.shutdown.cancelled() => return Err(cancelled_error()),
                    result = store_call(StorePhase::RecoverStorage, branch.store_timeouts.operation, branch.store.recover_storage()) => result,
                };
                match recovered {
                    Ok(()) if !branch.store.storage_unavailable() => break,
                    Ok(()) | Err(StoreCallError::Store(SessionStoreError::StorageFull)) => {}
                    Err(error) => return Err(error.into_agent()),
                }
                if branch.store.storage_wait_cancelled() {
                    return Err(cancelled_error());
                }
                if !pause
                    .retry(&|| {
                        self.shutdown.is_cancelled()
                            || super::storage_pause::interrupted(&interrupt)
                    })
                    .await
                {
                    return Err(cancelled_error());
                }
            }
        }
        self.check()?;
        Ok(())
    }

    pub(in crate::runtime) async fn admit_after<E, F>(
        &self,
        revalidate: impl Fn() -> F,
        refuse: impl Fn(AgentError) -> E,
    ) -> Result<(), E>
    where
        F: Future<Output = Result<(), E>>,
    {
        loop {
            self.admit().await.map_err(&refuse)?;
            revalidate().await?;
            self.check().map_err(&refuse)?;
            if !lock_mutex(&self.checkpoint)
                .durable
                .as_ref()
                .is_some_and(|branch| branch.store.storage_unavailable())
            {
                return Ok(());
            }
        }
    }
    pub(in crate::runtime) fn check(&self) -> Result<(), AgentError> {
        if self.shutdown.is_cancelled() || lock_mutex(&self.checkpoint).abandoned {
            return Err(cancelled_error());
        }
        Ok(())
    }
}

pub(in crate::runtime) struct CheckpointOwner {
    state: Arc<Mutex<CheckpointAuthority>>,
    // Exit may record terminal job evidence after cancelling a live driver.
    publication: Arc<AsyncMutex<()>>,
}

#[derive(Clone)]
pub(in crate::runtime) struct CheckpointReader {
    state: Arc<Mutex<CheckpointAuthority>>,
    publication: Arc<AsyncMutex<()>>,
}
impl CheckpointOwner {
    pub(in crate::runtime) async fn admission_reclaimed(
        &self,
        seq: FeedSeq,
    ) -> Result<bool, AgentError> {
        let branch = lock_mutex(&self.state).durable.clone();
        let Some(branch) = branch else {
            return Ok(false);
        };
        let page = store_call(
            StorePhase::ReadFeed,
            branch.store_timeouts.operation,
            branch.store.read_feed(
                self.checkpoint().topology().session_id,
                FeedSeq::new(seq.get() - 1),
                std::num::NonZeroUsize::MIN,
            ),
        )
        .await
        .map_err(StoreCallError::into_agent)?;
        Ok(matches!(page, FeedRows::BehindRetention { .. }))
    }

    pub(in crate::runtime) fn reader(&self) -> CheckpointReader {
        CheckpointReader {
            state: Arc::clone(&self.state),
            publication: Arc::clone(&self.publication),
        }
    }
    pub(in crate::runtime) fn checkpoint(&self) -> Arc<DriverState> {
        lock_mutex(&self.state).checkpoint()
    }
    pub(in crate::runtime) fn conversation(&self) -> ConversationView {
        lock_mutex(&self.state).conversation()
    }
    /// The feed record that published `checkpoint`, when this owner committed
    /// it to a durable store.
    pub(in crate::runtime) fn feed_seq_at(&self, checkpoint: CheckpointId) -> Option<FeedSeq> {
        lock_mutex(&self.state)
            .published_feed_seq
            .and_then(|(published, seq)| (published == checkpoint).then_some(seq))
    }
    /// The feed record of the current head, when this owner committed it.
    pub(in crate::runtime) fn head_feed_seq(&self) -> Option<FeedSeq> {
        let authority = lock_mutex(&self.state);
        let head = authority.checkpoint.topology().checkpoint_id;
        authority
            .published_feed_seq
            .and_then(|(published, seq)| (published == head).then_some(seq))
    }
    pub(in crate::runtime) fn start_authority(
        &self,
        shutdown: CancellationToken,
    ) -> StartAuthority {
        StartAuthority {
            checkpoint: Arc::clone(&self.state),
            shutdown,
        }
    }
    pub(in crate::runtime) fn require_durability(&self) -> Result<(), AgentError> {
        let authority = lock_mutex(&self.state);
        authority.durable.as_ref().ok_or_else(|| {
            AgentError::new(
                AgentErrorKind::InvalidInput,
                "mutating tools require a required-durability session store",
            )
        })?;
        if authority.checkpoint.durability() != RuntimeDurability::Required {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "mutating tools require the required durability contract",
            ));
        }
        Ok(())
    }
    /// Returns the aggregate bound on which ordinary work has no headroom left.
    ///
    /// A usage read that fails or times out admits: the commit itself still
    /// enforces the threshold, this only refuses a root before it starts.
    pub(in crate::runtime) async fn ordinary_store_pressure(&self) -> Option<SessionStoreCapacity> {
        let (store, timeout) = lock_mutex(&self.state)
            .durable
            .as_ref()
            .map(|branch| (Arc::clone(&branch.store), branch.store_timeouts.operation))?;
        let mut usage = crate::executor::timeout(timeout, store.usage())
            .await
            .ok()?
            .ok()?;
        if usage.ordinary_exhausted().is_some() {
            // Pressure is exceptional; ordinary admission remains snapshot-only.
            let _ = crate::executor::timeout(
                timeout,
                store.reclaim(crate::session::StoreReclaimMode::Bounded),
            )
            .await;
            usage = crate::executor::timeout(timeout, store.usage())
                .await
                .ok()?
                .ok()?;
        }
        usage
            .ordinary_exhausted()
            .map(StoreBoundUsage::ordinary_refusal)
    }

    pub(in crate::runtime) async fn publish(
        &mut self,
        facts: SuccessorFacts,
        telemetry: &DurabilityCommitTelemetry,
    ) -> Result<Arc<DriverState>, AgentError> {
        let pause = super::storage_pause::StoragePause::current();
        let interrupt = lock_mutex(&self.state).storage_interrupt.clone();
        pause.bind_interrupt(Arc::new(move || {
            super::storage_pause::interrupted(&interrupt)
        }));
        lock_mutex(&self.state).storage_pause = pause;
        let _guard = self.publication.lock().await;
        if lock_mutex(&self.state).abandoned {
            return Err(cancelled_error());
        }
        publish_rows(&self.state, facts, Some(telemetry), Vec::new()).await
    }

    pub(in crate::runtime) fn has_pending_line_terminals(&self) -> bool {
        !lock_mutex(&self.state).pending_line_terminals.is_empty()
    }
    pub(in crate::runtime) fn recovery_id(&self) -> Result<CheckpointId, AgentError> {
        let topology = self.checkpoint().topology();
        let digest = Digest::sha256(
            plakous_model::DigestDomain::ProviderOperation,
            1,
            &[
                b"plakous-agent/recovery-successor",
                topology.session_id.as_uuid().as_bytes(),
                topology.checkpoint_id.as_uuid().as_bytes(),
            ],
        )
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
        CheckpointId::try_from(uuid::Uuid::from_bytes(crate::derived_id::bytes(digest)))
            .map_err(|e| AgentError::from_identity(&e))
    }

    pub(in crate::runtime) fn for_recovery(
        checkpoint: Arc<DriverState>,
        branch: DurableBranchFacts,
    ) -> Self {
        Self::new(checkpoint, Some(branch))
    }
    fn new(checkpoint: Arc<DriverState>, durable: Option<DurableBranchFacts>) -> Self {
        Self {
            state: Arc::new(Mutex::new(CheckpointAuthority {
                storage_interrupt: Arc::default(),
                storage_pause: super::storage_pause::StoragePause::default(),
                checkpoint,
                durable,
                published_feed_seq: None,
                pruned_horizon: 0,
                abandoned: false,
                released: false,
                pending_line_terminals: Vec::new(),
            })),
            publication: Arc::default(),
        }
    }

    pub(in crate::runtime) async fn prune_superseded(
        &self,
        minimum: u64,
    ) -> Result<Option<PruneReceipt>, AgentError> {
        let (branch, session, below) = {
            let state = lock_mutex(&self.state);
            let (Some(branch), Some((_, tail))) = (&state.durable, state.published_feed_seq) else {
                return Ok(None);
            };
            let margin = if state.checkpoint.kind() == crate::HeadKind::Working {
                crate::test_hooks::working_prune_margin(64)
            } else {
                minimum
            };
            let below = tail.get().saturating_sub(margin);
            if below.saturating_sub(state.pruned_horizon) < minimum
                || !crate::runtime::history_prunable_at(&state.checkpoint)
            {
                return Ok(None);
            }
            (
                branch.clone(),
                state.checkpoint.topology().session_id,
                below,
            )
        };
        let request = PruneSession {
            session,
            expected: branch.head,
            below: FeedSeq::new(below),
        };
        let receipt = store_call(
            StorePhase::Prune,
            branch.store_timeouts.operation,
            branch.store.prune(request),
        )
        .await
        .map_err(StoreCallError::into_agent)?;
        lock_mutex(&self.state).pruned_horizon = below;
        Ok(Some(receipt))
    }

    pub(in crate::runtime) async fn load_checkpoint(
        &self,
        id: CheckpointId,
    ) -> Result<Arc<DriverState>, AgentError> {
        let state = self.checkpoint();
        if state.id() == id {
            return Ok(state);
        }
        let branch = lock_mutex(&self.state)
            .durable
            .clone()
            .ok_or_else(|| AgentError::from_store(SessionStoreError::Pruned))?;
        let items = store_call(
            StorePhase::ReadFeed,
            branch.store_timeouts.operation,
            branch.store.items(ItemsRead {
                session: state.topology().session_id,
                at: Some(id),
                first_ordinal: 0,
                count: 9_007_199_254_740_991,
            }),
        )
        .await
        .map_err(StoreCallError::into_agent)?
        .ok_or_else(|| AgentError::from_store(SessionStoreError::Pruned))?;
        let history = plakous_model::CanonicalHistory::new(items)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
        Ok(Arc::new(state.at_history(id, history)))
    }
    pub(in crate::runtime) async fn retire(
        &mut self,
        telemetry: Option<&DurabilityCommitTelemetry>,
    ) -> [Result<(), AgentError>; 2] {
        if lock_mutex(&self.state).abandoned {
            return [Ok(()), Ok(())];
        }
        let durable = lock_mutex(&self.state).durable.clone();
        if let Some(branch) = durable {
            let release_started = crate::executor::now();
            let release = contain_cleanup_panic(async {
                cleanup_store_call(
                    StorePhase::Release,
                    branch.store_timeouts.cleanup,
                    || {
                        branch
                            .store
                            .release(self.checkpoint().topology().session_id, branch.head)
                    },
                    || branch.store.storage_wait_cancelled(),
                )
                .await
                .map_err(StoreCallError::into_agent)
            })
            .await;
            if let Some(telemetry) = telemetry {
                telemetry.emit_cleanup(
                    release_started.elapsed(),
                    DurabilityAttemptKind::CleanupRelease,
                    &release,
                );
            }
            if release.is_ok() {
                lock_mutex(&self.state).released = true;
            }
            let flush_started = crate::executor::now();
            let flush = contain_cleanup_panic(async {
                cleanup_store_call(
                    StorePhase::Flush,
                    branch.store_timeouts.cleanup,
                    || branch.store.flush(),
                    || branch.store.storage_wait_cancelled(),
                )
                .await
                .map_err(StoreCallError::into_agent)
                .and_then(|report| {
                    if report.is_complete() {
                        Ok(())
                    } else {
                        Err(AgentError::new(
                            AgentErrorKind::Session,
                            "durable session flush retained unresolved checkpoint debt",
                        ))
                    }
                })
            })
            .await;
            if let Some(telemetry) = telemetry {
                telemetry.emit_cleanup(
                    flush_started.elapsed(),
                    DurabilityAttemptKind::CleanupFlush,
                    &flush,
                );
            }
            [release, flush]
        } else {
            lock_mutex(&self.state).released = true;
            [Ok(()), Ok(())]
        }
    }
    pub(in crate::runtime) fn has_store(&self) -> bool {
        lock_mutex(&self.state).durable.is_some()
    }
}

async fn publish_rows(
    state: &Mutex<CheckpointAuthority>,
    mut facts: SuccessorFacts,
    telemetry: Option<&DurabilityCommitTelemetry>,
    recorded: Vec<crate::feed::FeedFact>,
) -> Result<Arc<DriverState>, AgentError> {
    let (prior, durable, terminals) = {
        let current = lock_mutex(state);
        (
            current.checkpoint(),
            current.durable.clone(),
            current.pending_line_terminals.clone(),
        )
    };
    facts.jobs = facts
        .jobs
        .with_line_terminals(&terminals)
        .and_then(|jobs| jobs.retaining_recorded_terminals(prior.jobs()))
        .map_err(crate::runtime::continuation::runtime_manifest_error)?;
    let topology = prior.topology();
    let expected = Head {
        revision: BranchRevision::from_store(topology.branch_revision),
        checkpoint: prior.id(),
    };
    let (next, mut request) = successor_candidate(&prior, facts, expected)?;
    request.facts.extend(recorded);
    if !terminals.is_empty() {
        request
            .facts
            .push(crate::feed::FeedFact::LineJobTerminalsConsumed {
                line: topology.line,
                generation: topology.line_generation,
                jobs: terminals.iter().map(|t| t.number).collect(),
            });
    }
    let receipt = if let Some(branch) = durable {
        Some(
            Box::pin(commit_rows(
                branch.store.as_ref(),
                branch.store_timeouts.operation,
                request,
                telemetry,
            ))
            .await?,
        )
    } else {
        None
    };
    let mut current = lock_mutex(state);
    if let (Some(receipt), Some(branch)) = (receipt, &mut current.durable) {
        if receipt.head.checkpoint != next.id()
            || Some(receipt.head.revision) != expected.revision.checked_next()
            || receipt.session != topology.session_id
            || receipt.branch != topology.branch_id
        {
            return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
        }
        branch.head = receipt.head;
        current.published_feed_seq = Some((next.id(), receipt.seq));
    }
    current.pending_line_terminals.clear();
    current.checkpoint = Arc::clone(&next);
    Ok(next)
}
impl CheckpointReader {
    pub(in crate::runtime) fn cooperative_wait_interrupted(&self) -> bool {
        let probe = lock_mutex(&self.state).storage_interrupt.clone();
        super::storage_pause::interrupted(&probe)
    }

    pub(in crate::runtime) fn set_storage_interrupt(
        &self,
        probe: super::storage_pause::StorageInterrupt,
    ) {
        *lock_mutex(&self.state)
            .storage_interrupt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(probe);
    }
    pub(in crate::runtime) fn interrupt_storage_wait(&self) {
        lock_mutex(&self.state).storage_pause.cancel();
    }

    pub(in crate::runtime) fn storage_unavailable(&self) -> bool {
        let state = lock_mutex(&self.state);
        state.storage_pause.is_waiting()
            || state
                .durable
                .as_ref()
                .is_some_and(|branch| branch.store.storage_unavailable())
    }

    pub(in crate::runtime) async fn record_abandoned_job_terminals(
        &self,
        views: &[plakous_tools::JobView],
    ) -> Result<(), AgentError> {
        if views.is_empty() {
            return Ok(());
        }
        let _guard = self.publication.lock().await;
        let prior = self.checkpoint();
        let jobs = prior
            .jobs()
            .with_terminals(views)
            .map_err(crate::runtime::continuation::runtime_manifest_error)?;
        if jobs == *prior.jobs() {
            return Ok(());
        }
        let topology = prior.topology();
        let recorded = jobs
            .rows()
            .iter()
            .filter(|job| job.terminal.is_some() && !prior.jobs().rows().contains(job))
            .map(|job| crate::feed::FeedFact::LineJobTerminalRecorded {
                line: topology.line,
                generation: topology.line_generation,
                job: job.number,
            })
            .collect();
        let checkpoint_id = CheckpointId::generate(
            &plakous_model::SystemClock,
            &plakous_model::SystemIdGenerator,
        )
        .map_err(|error| AgentError::from_identity(&error))?;
        publish_rows(
            &self.state,
            SuccessorFacts {
                checkpoint_id,
                lifecycle: prior.lifecycle().clone(),
                history: prior.canonical().history().clone(),
                ledger: prior.ledger().clone(),
                jobs,
                named_state: prior.named_state().clone(),
                context: prior.canonical().context().retained_for_exact_resume(),
                family: prior.provider_state().cloned(),
            },
            None,
            recorded,
        )
        .await?;
        Ok(())
    }
    pub(in crate::runtime) fn abandon(&self) {
        lock_mutex(&self.state).abandoned = true;
    }
    pub(in crate::runtime) async fn release_abandoned(&self) -> Result<(), AgentError> {
        let _guard = self.publication.lock().await;
        let branch = {
            let current = lock_mutex(&self.state);
            if current.released {
                return Ok(());
            }
            current.durable.clone()
        };
        if let Some(branch) = branch {
            branch
                .store
                .release(self.checkpoint().topology().session_id, branch.head)
                .await
                .map_err(AgentError::from_store)?;
        }
        lock_mutex(&self.state).released = true;
        Ok(())
    }
    pub(in crate::runtime) fn checkpoint(&self) -> Arc<DriverState> {
        lock_mutex(&self.state).checkpoint()
    }
    pub(in crate::runtime) fn conversation(&self) -> ConversationView {
        lock_mutex(&self.state).conversation()
    }
    /// Runs `observe` while no checkpoint can be published and returns the
    /// committed history, topology and immutable ledger it ran against, so
    /// all four describe one instant.
    pub(in crate::runtime) fn committed_history_with<R>(
        &self,
        observe: impl FnOnce() -> R,
    ) -> (
        plakous_model::CanonicalHistory,
        crate::manifest::RuntimeTopology,
        crate::manifest::RuntimeOperationLedger,
        R,
    ) {
        let state = lock_mutex(&self.state);
        let manifest = &state.checkpoint;
        let history = manifest.canonical().history().clone();
        let topology = manifest.topology();
        (history, topology, manifest.ledger().clone(), observe())
    }
}
pub(in crate::runtime) fn uncommitted_tool_calls(
    checkpoint: &DriverState,
    turn_id: TurnId,
) -> Result<Vec<(CallId, ToolName)>, AgentError> {
    let manifest = checkpoint;
    let mut calls = BTreeMap::new();
    for segment in manifest.canonical().working().segments() {
        for item in segment.items() {
            for block in item.blocks() {
                if let ContentBlock::ToolCall(call) = block {
                    calls.insert(call.call_id(), call.exposed_name().clone());
                }
            }
        }
    }
    // Nested calls live in the ledger, not model history. Finalized operations
    // already committed their semantic exchange and must not be rolled back.
    for record in manifest.ledger().operations() {
        if matches!(record.state(), crate::DurableOperationState::Finalized(_)) {
            continue;
        }
        match record.kind() {
            crate::DurableOperationKind::Effect {
                turn_id: root,
                call_id,
                ..
            } if *root == turn_id => {
                let request = crate::runtime::durable::effect_recovery::decode_effect_call(record)?;
                let call = request.call();
                if call.call_id() != *call_id {
                    return Err(AgentError::new(
                        AgentErrorKind::Session,
                        "abandoned tool identity conflicts",
                    ));
                }
                calls.insert(*call_id, call.exposed_name().clone());
            }
            crate::DurableOperationKind::CompositionChild {
                turn_id: root,
                call_id,
                ..
            } if *root == turn_id => {
                type ChildEdge = (String, u64, u64, String, u32, Digest, Vec<u8>);
                type ChildRequest = (String, String, String, ToolName, serde::de::IgnoredAny);
                let edge: ChildEdge =
                    serde_json::from_slice(record.request().bytes()).map_err(|_| {
                        AgentError::new(
                            AgentErrorKind::Session,
                            "abandoned nested tool identity is invalid",
                        )
                    })?;
                let request: ChildRequest = serde_json::from_slice(&edge.6).map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Session,
                        "abandoned nested tool name is invalid",
                    )
                })?;
                if edge.0 != "plakous-local-composition-child-edge-v2"
                    || request.0 != "plakous-local-composition-child-request-v1"
                {
                    return Err(AgentError::new(
                        AgentErrorKind::Session,
                        "abandoned nested tool identity conflicts",
                    ));
                }
                calls.insert(*call_id, request.3);
            }
            _ => {}
        }
    }
    Ok(calls.into_iter().collect())
}

pub(in crate::runtime) struct PreparedCheckpoint(CheckpointOwner);

impl PreparedCheckpoint {
    pub(in crate::runtime) fn new(
        checkpoint: Arc<DriverState>,
        durable: Option<DurableBranchFacts>,
    ) -> Result<Self, AgentError> {
        if durable.as_ref().is_some_and(|b| {
            b.head.checkpoint != checkpoint.id()
                || b.head.revision.get() != checkpoint.topology().branch_revision
        }) {
            return Err(AgentError::from_store(SessionStoreError::corrupt()));
        }
        Ok(Self(CheckpointOwner::new(checkpoint, durable)))
    }
    pub(in crate::runtime) fn durable_facts(&self) -> Option<DurableBranchFacts> {
        lock_mutex(&self.0.state).durable.clone()
    }
    pub(in crate::runtime) fn checkpoint(&self) -> Arc<DriverState> {
        self.0.checkpoint()
    }
    pub(in crate::runtime) fn with_line_terminals(
        self,
        terminals: Vec<crate::manifest::LineJobTerminal>,
    ) -> Self {
        lock_mutex(&self.0.state).pending_line_terminals = terminals;
        self
    }
    pub(in crate::runtime) fn start(self) -> CheckpointOwner {
        self.0
    }

    pub(in crate::runtime) async fn publish_root_turn_closure(
        &mut self,
        telemetry: &DurabilityCommitTelemetry,
        workflow: WorkflowClosureRuntime<'_>,
        barrier: DecisionBarrier,
        interrupt: &CancellationToken,
    ) -> Result<Option<RootTurnRecovery>, AgentError> {
        let owner = &mut self.0;
        let checkpoint = owner.checkpoint();
        let verdict = recovery_verdict(checkpoint.open_root(), &checkpoint, barrier);
        if let RecoveryVerdict::SettleWorkflow(closure) = verdict {
            Box::pin(publish_workflow_closure(owner, *closure, workflow)).await?;
            return Ok(Some(RootTurnRecovery {
                abandoned_turn: None,
            }));
        }
        let Some(mut closure) = verdict.into_closure()? else {
            return Ok(None);
        };
        let command_id = closure.command_id().clone();
        if Box::pin(recover_relay_round(
            owner,
            &closure,
            workflow.model,
            workflow.clock,
            barrier,
            interrupt,
        ))
        .await?
        {
            closure = verdict_closure_at(&owner.checkpoint(), barrier)?
                .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        }
        let id = owner.recovery_id()?;
        recover_root_turn_publication(owner, closure, id, telemetry).await?;
        let terminal = super::super::continuation::terminal_record_at_checkpoint(
            &owner.checkpoint(),
            &command_id,
        )?;
        Ok(Some(RootTurnRecovery {
            abandoned_turn: terminal.abandonment,
        }))
    }
}
pub(in crate::runtime) struct RootTurnRecovery {
    pub(in crate::runtime) abandoned_turn: Option<crate::runtime::AbandonedTurnReport>,
}

pub(in crate::runtime) fn root_closure_report(
    checkpoint: &DriverState,
    closure: &RootClosure,
) -> Result<Option<crate::runtime::AbandonedTurnReport>, AgentError> {
    let finished;
    let closure = match closure {
        RootClosure::Complete(terminal) => {
            let Some(fold) = recovery_required_fold(checkpoint, terminal)? else {
                return Ok(None);
            };
            finished = RootClosure::Abandon {
                claim: abandoned_turn_claim(&fold),
                fold,
            };
            &finished
        }
        closure => closure,
    };
    let (turn_id, mut abandoned, mut effects, claim, cause, completed_tool_round) = match closure {
        RootClosure::Abandon { fold, claim } => (
            fold.turn_id,
            fold.provider_operations
                .iter()
                .chain(&fold.effect_operations)
                .chain(&fold.uncommitted_effect_operations)
                .chain(&fold.unrun_effect_operations)
                .chain(&fold.process_operations)
                .chain(&fold.compaction_operations)
                .map(|operation| operation.0)
                .collect::<Vec<_>>(),
            fold.effect_operations
                .iter()
                .chain(&fold.uncommitted_effect_operations)
                .chain(&fold.process_operations)
                .map(|operation| operation.0)
                .collect::<Vec<_>>(),
            *claim,
            abandonment_cause(fold),
            fold.tool_round_completed,
        ),
        RootClosure::FinalizeRecorded { .. } | RootClosure::Complete(_) => {
            return Ok(None);
        }
    };
    abandoned.sort_unstable();
    effects.sort_unstable();
    let uncommitted_calls = uncommitted_tool_calls(checkpoint, turn_id)?;
    Ok(Some(
        crate::runtime::AbandonedTurnReport::new(
            abandoned,
            effects,
            uncommitted_calls,
            claim,
            cause,
        )
        .with_completed_tool_round(completed_tool_round)
        .with_completed_model_round(matches!(closure, RootClosure::Abandon { fold, .. }
            if fold.tool_round_completed && crate::runtime::durable::turn_recovery::model_round_boundary(checkpoint, fold))),
    ))
}

#[cfg(test)]
mod tests;
