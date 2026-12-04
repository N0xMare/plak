//! The port a hosted session persists its record through.
//!
//! The runtime owns the [`crate::hosted::sessions::SessionRecord`] as data and never
//! opens a database: it asks a [`SessionRecordStore`](crate::hosted::session_store::SessionRecordStore) to load, save, prepare
//! and publish. The product implements the port over its SQLite file; tests run
//! the same contract over an in-memory one.
//!
//! The record carries its CAS token (`store_revision`) as plain data; a store
//! keeps whatever else it needs to diff a commit.

use std::collections::HashSet;
use std::path::Path;

use crate::hosted::sessions::SessionRecord;
use crate::hosted::sessions::projector::{
    ProductIntents, ProjectionCommit, RowKey, SessionViews, Submission, ViewWrites,
};

mod refusal;
pub use refusal::RecordStoreError;

/// The joined product facts and host controls for automatic wake admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WakeControls {
    /// Whether a host suppression is still in effect.
    pub suppressed: bool,
    /// Whether a fact or host decision still pauses delivery.
    pub paused: bool,
}

impl WakeControls {
    /// Join the latest facts and intents by their durable positions.
    #[must_use]
    pub fn from_join(views: &SessionViews, intents: &ProductIntents) -> Self {
        Self {
            suppressed: views.wake_suppressed(intents),
            paused: views.pause_cause(intents).is_some()
                || (views.state.last_root_turn.as_ref().is_some_and(|turn| {
                    crate::hosted::runtime::is_root_loss_command(&turn.command_id)
                }) && crate::hosted::runtime::root_standing_from_intents(intents, views)
                    == crate::hosted::runtime::RootStanding::ContinuationNeedsResume),
        }
    }
}

/// Narrow product metadata used when publishing cached projection views.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionQueueHead {
    /// Stored queue intents, before consumed submissions are filtered out.
    pub pending_queue: Vec<crate::hosted::sessions::QueueItem>,
    /// Recorded binding, before applying the projector's branch-head guard.
    pub recorded_locator: Option<plakous::sessions::SessionLocator>,
}

/// Product-volume capacity at a new-work boundary. This is advisory about
/// existing work, not a store-write result or recovery authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageAdmission {
    /// Capacity is above the warning threshold, or no volume limit applies.
    Available,
    /// New work remains admitted; show this product-authored warning.
    Warning(String),
    /// Capacity is below the admission floor; retain input without dispatch.
    Refused(String),
}

/// A feed-backed switch whose prepared epoch is still in the product file.
#[derive(Clone)]
pub struct ProjectedSwitch {
    /// The tree that prepared the epoch.
    pub tree_id: String,
    /// The permanent workflow identity.
    pub operation_id: String,
    /// The successor product identity.
    pub successor_id: String,
    /// The frozen roster digest carried by the request.
    pub roster_digest: String,
    /// The switch's exact source checkpoint.
    pub source: plakous::sessions::SessionLocator,
    /// The runtime's published successor checkpoint.
    pub target: plakous::sessions::SessionLocator,
}

impl ProjectedSwitch {
    /// Apply the fact to the tree candidate before compound publication.
    pub fn apply(
        &self,
        tree: &mut crate::orchestration::tree::ProductAgentTree,
    ) -> Result<(), crate::orchestration::protocol::TopologyError> {
        tree.install_projected_epoch(
            &self.operation_id,
            &self.roster_digest,
            self.source,
            self.target,
        )
    }
}

/// Durable product session records with compare-and-swap commits.
pub trait SessionRecordStore: Send + Sync {
    /// A runtime owner reached its initial live attachment. This is a
    /// presentation notice, not admission or a store operation.
    fn observe_owner(&self, _session_id: &str) {}

    /// This store as one session writes through it: a write parked on a
    /// storage outage through the returned handle stops waiting once `probe`
    /// reports the operator's interrupt. The probe is read-only: it cannot
    /// acknowledge an intent or authorize a write. Other handles on the same
    /// store keep their own probe.
    fn with_storage_interrupt(
        self: std::sync::Arc<Self>,
        probe: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> std::sync::Arc<dyn SessionRecordStore>;

    /// Whether the operator interrupted a write parked through this handle.
    fn storage_wait_cancelled(&self) -> bool {
        false
    }

    /// Retry a capacity-blocked store through a minimal authoritative write.
    ///
    /// # Errors
    /// Returns the write's refusal if capacity or store availability has not
    /// recovered. A failed probe does not clear the outstanding capacity debt.
    fn recover_storage(&self) -> Result<(), RecordStoreError> {
        Ok(())
    }

    /// Live capacity debt, cleared only by a successful authoritative write.
    fn storage_unavailable(&self) -> bool {
        false
    }

    /// Operator-only volume/free-space detail for a live outage notice.
    /// Never persist this text or put it into model-visible history.
    fn storage_outage_notice(&self) -> String {
        "product home volume; free space unavailable".to_owned()
    }

    /// Probe product-owned capacity before admitting a new turn or spawn.
    /// In-memory and non-filesystem stores have no product-volume limit.
    fn storage_admission(&self) -> StorageAdmission;

    /// Load one record by its exact id. Queue items and unresolved delivery or
    /// workflow journals project as paused; loading never writes that projection
    /// or advances the durable revision.
    ///
    /// # Errors
    /// `session not found`, or a message when the row is invalid.
    fn load(&self, id: &str) -> Result<SessionRecord, String>;

    /// Reads the archival guard and its identity facts from the stored session.
    /// This does not hydrate the payloads of its saved collections.
    ///
    /// # Errors
    /// A missing session, or invalid admission metadata.
    fn load_admission_archived(&self, id: &str) -> Result<bool, String>;

    /// Reads only the metadata needed to follow a product session's tree lineage.
    ///
    /// # Errors
    /// A missing session or invalid lineage metadata.
    fn load_tree_source(&self, id: &str) -> Result<Option<String>, String>;

    /// Reads queue intents and the recorded locator together, without hydrating
    /// the transcript, views, prompt history, or the rest of the record.
    ///
    /// # Errors
    /// A missing session or invalid stored metadata.
    fn load_queue_head(&self, id: &str) -> Result<SessionQueueHead, String>;

    /// Commit `session` at its `store_revision` and advance the token.
    ///
    /// # Errors
    /// A concurrent commit, an identity conflict, or an invalid record.
    fn save(&self, session: &mut SessionRecord) -> Result<(), RecordStoreError>;

    /// Writes host decisions at the current applied cursor. Runtime outcomes
    /// are never recorded here: the joined views derive them from facts.
    ///
    /// # Errors
    /// A missing session, exhausted ordinal, or store failure.
    fn write_host_controls(
        &self,
        id: &str,
        suppress_wake: bool,
        pause: Option<crate::hosted::sessions::projector::HostPauseCause>,
    ) -> Result<(), RecordStoreError>;

    /// Writes a root loss intent (the root's owner-lost interrupt or its
    /// continuation decision) at the current applied cursor, after every
    /// host intent already there, whether or not the root's tree has rows.
    ///
    /// # Errors
    /// A missing session, exhausted ordinal, an incoherent intent, or a
    /// store failure.
    fn write_root_loss(
        &self,
        id: &str,
        intent: crate::hosted::sessions::projector::RootLossIntent,
    ) -> Result<(), RecordStoreError> {
        self.write_root_loss_at(id, intent, None).map(|_| ())
    }

    /// Writes a root loss intent only at the expected applied cursor, when
    /// supplied. Returns false without writing if the projector advanced.
    ///
    /// # Errors
    /// A missing session, incoherent intent, or store failure.
    fn write_root_loss_at(
        &self,
        id: &str,
        intent: crate::hosted::sessions::projector::RootLossIntent,
        expected: Option<u64>,
    ) -> Result<bool, RecordStoreError>;

    /// Commits an immutable command submission and its queue item together,
    /// under the record's revision CAS, before dispatch.
    ///
    /// # Errors
    /// A concurrent commit, an identity conflict, or a store failure; a store
    /// that another writer holds refuses with [`crate::hosted::error::StoreRefusal::Busy`].
    fn save_submission(
        &self,
        session: &mut SessionRecord,
        submission: &Submission,
    ) -> Result<(), RecordStoreError>;

    /// An owned port for a product transaction executed by the tree's
    /// release owner. Memory-only ports have no compound durable boundary.
    fn compound_tree_store(&self) -> Option<std::sync::Arc<dyn SessionRecordStore>> {
        None
    }

    /// Commit the root submission and the exact result-mail reservation.
    /// Live trees supply the prepared rows and the driver's custody proof.
    fn save_root_batch(
        &self,
        _session: &mut SessionRecord,
        _submission: &Submission,
        _batch: &crate::hosted::sessions::ResultMailBatch,
        _live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<(), RecordStoreError> {
        Err("record store does not support compound tree publication".into())
    }

    /// Removes an unrecorded submission together with the record changes,
    /// under the record's revision CAS, and writes a pause cause when no
    /// runtime fact carries a session-wide refusal.
    ///
    /// # Errors
    /// A concurrent commit or a store failure.
    fn discard_submission(
        &self,
        session: &mut SessionRecord,
        command_id: &str,
        pause_cause: Option<crate::hosted::sessions::projector::HostPauseCause>,
    ) -> Result<(), RecordStoreError>;

    /// Writes an immutable workflow request before its runtime submission,
    /// under the session revision CAS. No workflow outcome is stored here.
    ///
    /// # Errors
    /// A stale revision, an identity conflict, or a store refusal.
    fn submit_workflow_request(
        &self,
        session: &mut SessionRecord,
        request: &crate::hosted::sessions::projector::WorkflowRequest,
    ) -> Result<(), RecordStoreError>;

    /// Commit a switch request with the tree's frozen successor epoch.
    fn submit_workflow_with_epoch(
        &self,
        _session: &mut SessionRecord,
        _request: &crate::hosted::sessions::projector::WorkflowRequest,
        _tree_id: &str,
        _snapshot: &crate::hosted::orchestration::OrchestrationSnapshot,
        _live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<(), RecordStoreError> {
        Err("record store does not support compound workflow publication".into())
    }

    /// The tree that durably prepared this workflow, if any.
    fn pending_switch_tree(&self, _workflow: &str) -> Result<Option<String>, RecordStoreError> {
        Ok(None)
    }

    /// Commit the successor and its prepared tree state under a single CAS.
    fn project_switch(
        &self,
        _id: &str,
        _writes: &ViewWrites,
        _views: &crate::hosted::sessions::projector::SessionViewState,
        _switch: &ProjectedSwitch,
        _live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<ProjectionCommit, RecordStoreError> {
        Err("record store does not support compound switch settlement".into())
    }

    /// Removes only this request after a definite synchronous answer without
    /// admission. Call after projecting to the feed tail. The identity binding
    /// is terminalized; no recovery/retry notice is authored for a live answer.
    ///
    /// # Errors
    /// A stale revision, missing views, a recorded fact, or a store refusal.
    fn discard_unadmitted_workflow(
        &self,
        session: &mut SessionRecord,
        operation_id: &str,
    ) -> Result<(), RecordStoreError>;

    /// Withdraws requests without a feed fact and writes one notice for each,
    /// atomically under the session revision CAS. Call only after exact open
    /// and a successful projector pass to the source and successor feed tails.
    /// That pass proves a withdrawn clear's reserved genesis has no runtime
    /// session; withdrawal removes only its empty, view-less reservation if it
    /// still exists (a deleted reservation needs no join),
    /// retaining permanent identity bindings.
    ///
    /// # Errors
    /// A stale revision, missing views, or a store refusal.
    fn withdraw_unadmitted_workflows(
        &self,
        session: &mut SessionRecord,
    ) -> Result<Vec<crate::hosted::sessions::TranscriptRow>, RecordStoreError>;

    /// Records rooted at `workspace`, newest first, as listing projections.
    /// Includes archived records for lineage and dependency authority; faces
    /// explicitly filter them before presenting resume choices.
    ///
    /// # Errors
    /// A message when the store cannot be read.
    fn list_for_workspace(&self, workspace: &Path) -> Result<Vec<SessionRecord>, String>;

    /// Every intent of one session the projector reads (spec 02 §2.6).
    ///
    /// # Errors
    /// A message when the store cannot be read or a row is invalid.
    fn load_intents(&self, id: &str) -> Result<ProductIntents, String>;

    /// The same authority inputs, except operator notices. A feed page with no
    /// records still joins submissions and workflows, but never folds notice rows.
    ///
    /// # Errors
    /// Unreadable store or invalid authority inputs.
    fn load_intents_without_notices(&self, id: &str) -> Result<ProductIntents, String>;

    /// The identities of all stored operator notices, without their bodies.
    ///
    /// # Errors
    /// Unreadable store or notice identity.
    fn load_notice_ids(&self, id: &str) -> Result<HashSet<String>, String>;

    /// Canonical keys of the requested operator notices that have committed.
    ///
    /// # Errors
    /// Unreadable store or invalid key.
    fn load_notice_keys(
        &self,
        id: &str,
        notice_ids: &[String],
    ) -> Result<Vec<(String, RowKey)>, String> {
        Ok(self
            .load_intents(id)?
            .notices
            .into_iter()
            .filter(|notice| notice_ids.contains(&notice.notice_id))
            .map(|notice| {
                let key = notice.key();
                (notice.notice_id, key)
            })
            .collect())
    }

    /// The joined wake suppression and pause, without transcript or notice bodies.
    ///
    /// # Errors
    /// Unreadable store or invalid wake control rows.
    fn load_wake_controls(&self, id: &str) -> Result<WakeControls, String>;

    /// Read the root blocker for operator-facing pending-work displays.
    ///
    /// # Errors
    /// Unreadable or invalid product authority.
    fn load_attention_reason(
        &self,
        id: &str,
        policy: crate::hosted::runtime::ResumeAfterLoss,
    ) -> Result<Option<crate::hosted::runtime::operator_attention::AttentionReason>, String> {
        let intents = self.load_intents_without_notices(id)?;
        let views = self.load_views(id)?.unwrap_or_else(SessionViews::empty);
        Ok(crate::hosted::runtime::operator_attention::root_reason(
            &views, &intents, policy,
        ))
    }

    /// Verified owner of an immutable product submission, across sessions.
    /// Absence is not proof of canonical runtime non-admission.
    ///
    /// # Errors
    /// Refuses unreadable or inconsistent submission authority.
    fn submission_owner(&self, command_id: &str) -> Result<Option<String>, String>;

    /// The immutable submissions of same-runtime ancestors. Reads only ancestry
    /// metadata and submissions, not full records.
    ///
    /// # Errors
    /// A missing ancestor, cyclic ancestry or invalid submission.
    fn load_inherited_submissions(&self, id: &str) -> Result<Vec<Submission>, String>;

    /// The stored views of one session, or `None` before its first projector
    /// transaction or after its views were deleted for a rebuild.
    ///
    /// # Errors
    /// A message when the store cannot be read or a row is invalid.
    fn load_views(&self, id: &str) -> Result<Option<SessionViews>, String>;

    /// The same saved view, scoped through a selected child binding instead
    /// of a root product ID. Memory-only hosts have no durable projection.
    fn load_child_projection(
        &self,
        _tree: &str,
        _node: &str,
        _locator: plakous::sessions::SessionLocator,
    ) -> Result<Option<(String, SessionViews)>, String> {
        Ok(None)
    }

    /// Read a child viewport only if the indexed snapshot covers exactly
    /// the captured head and applied frontier. No child ID is a root address.
    fn child_transcript_at(
        &self,
        _id: &str,
        _locator: plakous::sessions::SessionLocator,
        _applied: plakous::sessions::feed::FeedSeq,
    ) -> Result<Option<Vec<plakous_host_protocol::views::transcript::TranscriptItem>>, String> {
        Ok(None)
    }

    /// Publish a child page under both its selected binding and cursor CAS.
    /// This never grants a lease or settles root queue or workflow intents.
    fn commit_child_projection(
        &self,
        _id: &str,
        _locator: plakous::sessions::SessionLocator,
        _writes: &ViewWrites,
        _state: &crate::hosted::sessions::projector::SessionViewState,
    ) -> Result<crate::hosted::sessions::projector::ChildProjectionCommit, RecordStoreError> {
        Ok(crate::hosted::sessions::projector::ChildProjectionCommit::CursorMoved)
    }

    /// The root-turn count from the session's committed projector state.
    /// No projector cursor means no count. This does not load detailed views
    /// or authorize work.
    ///
    /// # Errors
    /// A message when the cursor or state is unreadable or invalid, or the
    /// state is missing under an existing cursor.
    fn load_projected_root_turn_count(&self, id: &str) -> Result<Option<u64>, String>;

    /// The record at the head of `tree_id`'s root line: the root node's
    /// record no successor on the same node supersedes. A tree's root agent
    /// is named after the tree.
    ///
    /// # Errors
    /// A message when the store cannot be read or a row is invalid.
    fn root_line_head(&self, tree_id: &str) -> Result<Option<SessionRecord>, String>;

    /// Joins stored submissions with delivery state without hydrating transcript
    /// rows or per-call views.
    ///
    /// # Errors
    /// A store refusal or invalid submission/delivery state.
    fn load_queue_commands(
        &self,
        id: &str,
    ) -> Result<crate::hosted::sessions::QueueCommands, String>;

    /// Commits one projector run under the cursor CAS: when the stored cursor
    /// is still `writes.expected_cursor`, writes `writes` and the supplied state
    /// and advances the cursor; otherwise changes nothing.
    ///
    /// # Errors
    /// A store failure; nothing is written.
    fn commit_projection_views(
        &self,
        id: &str,
        writes: &ViewWrites,
        views: &crate::hosted::sessions::projector::SessionViewState,
    ) -> Result<ProjectionCommit, RecordStoreError>;

    /// Emits one batch of disposable usage observations after the winning commit.
    /// A crash between commit and emission loses the observation, never authority.
    fn emit_projected_turn_usages(
        &self,
        id: &str,
        usages: &[crate::hosted::sessions::projector::ProjectedTurnUsage],
    );

    /// Fenced-turn abandonments of a winning projector commit, for the
    /// attached host to report. A store with no host emits nothing.
    fn emit_projected_abandonments(
        &self,
        _abandonments: &[crate::hosted::sessions::projector::ProjectedAbandonment],
    ) {
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryStore;

#[cfg(any(test, feature = "test-support"))]
mod memory {
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::Mutex;

    use super::{RecordStoreError, SessionRecordStore, StorageAdmission};
    use crate::hosted::sessions::projector::{
        ProductIntents, ProjectionCommit, SessionViews, Submission, ViewWrites,
    };
    use crate::hosted::sessions::{
        SessionRecord, SessionWorkflowKind, digest_parts, workspace_identity,
    };

    /// One stable product identity the store has bound: who owns it, the
    /// digest of the exact request it names, and its terminal disposition once
    /// the receipt compacted away.
    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Binding {
        kind: &'static str,
        owner: String,
        digest: String,
        terminal: Option<(String, Option<String>)>,
    }

    #[derive(Clone, Debug, Default)]
    struct State {
        records: HashMap<String, SessionRecord>,
        bindings: BTreeMap<String, Binding>,
        intents: HashMap<String, ProductIntents>,
        views: HashMap<String, SessionViews>,
        usage_emissions: Vec<crate::hosted::sessions::projector::ProjectedTurnUsage>,
    }

    /// An in-memory [`SessionRecordStore`] with the SQLite store's contract:
    /// CAS commits, stable identity bindings with compacted terminal
    /// dispositions, and atomic branch publication.
    #[derive(Debug, Default)]
    pub struct MemoryStore {
        state: Mutex<State>,
        #[cfg(test)]
        view_reads: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        record_reads: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        intent_reads: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        inherited_reads: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        notice_id_reads: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        wake_control_reads: std::sync::atomic::AtomicUsize,
    }

    impl MemoryStore {
        #[cfg(test)]
        #[allow(
            clippy::expect_used,
            reason = "fixture requires an already stored session"
        )]
        pub(crate) fn archive_for_test(&self, id: &str) {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .records
                .get_mut(id)
                .expect("stored test session")
                .archived = true;
        }
        /// Terminal observations emitted by winning projector transactions.
        pub fn projected_usage_emissions(
            &self,
        ) -> Vec<crate::hosted::sessions::projector::ProjectedTurnUsage> {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .usage_emissions
                .clone()
        }
        /// An empty store.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        #[cfg(test)]
        pub(crate) fn view_read_count(&self) -> usize {
            self.view_reads.load(std::sync::atomic::Ordering::Relaxed)
        }

        #[cfg(test)]
        pub(crate) fn record_read_count(&self) -> usize {
            self.record_reads.load(std::sync::atomic::Ordering::Relaxed)
        }

        #[cfg(test)]
        pub(crate) fn intent_read_count(&self) -> usize {
            self.intent_reads.load(std::sync::atomic::Ordering::Relaxed)
        }

        #[cfg(test)]
        pub(crate) fn inherited_read_count(&self) -> usize {
            self.inherited_reads
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        #[cfg(test)]
        pub(crate) fn notice_id_read_count(&self) -> usize {
            self.notice_id_reads
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        #[cfg(test)]
        pub(crate) fn wake_control_read_count(&self) -> usize {
            self.wake_control_reads
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        /// Deletes one session's views and cursor, as a rebuild does.
        pub fn delete_views(&self, id: &str) {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .views
                .remove(id);
        }

        /// Every record the store holds, by id.
        #[must_use]
        pub fn records(&self) -> Vec<SessionRecord> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .records
                .values()
                .cloned()
                .map(|record| loaded(&state, record))
                .collect()
        }
    }

    fn bind(
        bindings: &mut BTreeMap<String, Binding>,
        kind: &'static str,
        identity: &str,
        owner: &str,
        digest: String,
        terminal: Option<(String, Option<String>)>,
    ) -> Result<(), String> {
        let contradiction = "stable product identity contradicts durable state".to_owned();
        match bindings.get_mut(identity) {
            None => {
                bindings.insert(
                    identity.to_owned(),
                    Binding {
                        kind,
                        owner: owner.to_owned(),
                        digest,
                        terminal,
                    },
                );
                Ok(())
            }
            Some(existing) => {
                if existing.kind != kind || existing.owner != owner || existing.digest != digest {
                    return Err(contradiction);
                }
                match (&existing.terminal, terminal) {
                    (Some(_), None) => Err(contradiction),
                    (Some(current), Some(next)) if *current != next => Err(contradiction),
                    (_, next) => {
                        if next.is_some() {
                            existing.terminal = next;
                        }
                        Ok(())
                    }
                }
            }
        }
    }

    fn sync_queue(
        bindings: &mut BTreeMap<String, Binding>,
        previous: Option<&SessionRecord>,
        session: &SessionRecord,
    ) -> Result<(), String> {
        for item in &session.pending_queue {
            bind(
                bindings,
                "queue",
                &item.id,
                &session.id,
                session.id.clone(),
                None,
            )?;
            if let Some(old) = previous
                .and_then(|record| record.pending_queue.iter().find(|old| old.id == item.id))
                && !((old.revision == item.revision && old.text == item.text)
                    || old.revision.checked_add(1) == Some(item.revision))
            {
                return Err("queue identity contradicts durable product state".to_owned());
            }
        }
        let Some(previous) = previous else {
            return Ok(());
        };
        for item in previous
            .pending_queue
            .iter()
            .filter(|item| !session.pending_queue.iter().any(|next| next.id == item.id))
        {
            let binding = bindings
                .get_mut(&item.id)
                .filter(|binding| {
                    binding.kind == "queue"
                        && binding.owner == session.id
                        && binding.digest == session.id
                        && binding.terminal.is_none()
                })
                .ok_or_else(|| "queue tombstone contradicts durable state".to_owned())?;
            binding.digest = digest_parts(&[
                &session.id,
                &item.revision.to_string(),
                &digest_parts(&[&item.text]),
            ]);
            binding.terminal = Some(("deleted".to_owned(), None));
        }
        Ok(())
    }

    /// Records `session`'s operator notices as intents at the cursor the store
    /// applied, as the SQLite store does in the record's transaction; a
    /// carried-forward session's first commit records its imported rows
    /// first, then the notices recorded before it.
    fn persist_notices(
        state: &mut State,
        session: &SessionRecord,
        first_commit: bool,
    ) -> Result<(), RecordStoreError> {
        let anchor = state
            .views
            .get(&session.id)
            .map_or(0, |views| views.cursor.get());
        let mut intents = state.intents.get(&session.id).cloned().unwrap_or_default();
        if first_commit && session.carried_forward_from().is_some() {
            // The marker of a truncated document is imported too, as the
            // SQLite store imports it.
            for (ordinal, row) in session.transcript.imported_rows().into_iter().enumerate() {
                intents.notices.push(
                    crate::hosted::sessions::projector::OperatorNotice::imported(
                        u32::try_from(ordinal).unwrap_or(u32::MAX),
                        row.clone(),
                    ),
                );
            }
        }
        let mut ordinal = intents
            .notices
            .iter()
            .filter(|notice| notice.anchor == anchor)
            .map(|notice| notice.ordinal.saturating_add(1))
            .max()
            .unwrap_or(0);
        for (id, row) in session.transcript.pending_notice_entries() {
            if let Some(prior) =
                id.and_then(|id| intents.notices.iter().find(|notice| notice.notice_id == id))
            {
                if prior.row != *row {
                    return Err("operator notice identity changed".to_owned().into());
                }
                continue;
            }
            intents
                .notices
                .push(crate::hosted::sessions::projector::OperatorNotice {
                    notice_id: id.map_or_else(
                        || format!("memory-notice-{}", intents.notices.len()),
                        str::to_owned,
                    ),
                    anchor,
                    ordinal,
                    row: row.clone(),
                });
            ordinal = ordinal.saturating_add(1);
        }
        state.intents.insert(session.id.clone(), intents);
        Ok(())
    }

    fn inherited_submissions(state: &State, id: &str) -> Result<Vec<Submission>, String> {
        let record = state
            .records
            .get(id)
            .ok_or_else(|| "session not found".to_owned())?;
        let runtime = record
            .plakous_locator
            .map(plakous::sessions::SessionLocator::session_id);
        let mut record = record;
        let mut seen = std::collections::BTreeSet::from([id.to_owned()]);
        let mut submissions = Vec::new();
        while record.carried_forward_from().is_none() {
            let Some(source) = &record.source_product_session_id else {
                break;
            };
            if !seen.insert(source.clone()) {
                return Err("projection intent ancestry is cyclic".to_owned());
            }
            record = state
                .records
                .get(source)
                .ok_or_else(|| "session not found".to_owned())?;
            if runtime.is_none()
                || record
                    .plakous_locator
                    .map(plakous::sessions::SessionLocator::session_id)
                    != runtime
            {
                break;
            }
            if let Some(intents) = state.intents.get(source) {
                submissions.extend(intents.submissions.iter().cloned());
            }
        }
        Ok(submissions)
    }

    /// A stored record as a load returns it: its transcript and counters from
    /// the views (spec 02 §2.6).
    fn loaded(state: &State, mut record: SessionRecord) -> SessionRecord {
        record.queue_projection_debt = false;
        record.queue_drain_state = crate::hosted::sessions::QueueDrainState::LiveAutoDrain;
        let intents = state.intents.get(&record.id).cloned().unwrap_or_default();
        let views = state.views.get(&record.id);
        if let Some(views) = views {
            record.plakous_locator = views.projected_locator(record.plakous_locator);
        }
        record.queue_commands =
            crate::hosted::sessions::queue::QueueCommands::from_join(&intents, views);
        record
            .pending_queue
            .retain(|item| !record.queue_commands.is_consumed(item));
        let empty = SessionViews::empty();
        let joined = views.unwrap_or(&empty);
        record.transcript = crate::hosted::sessions::ProductTranscript::projected(joined, &intents);
        record.child_wake_suppressed = joined.wake_suppressed(&intents);
        if joined.pause_cause(&intents).is_some() {
            record.queue_drain_state = crate::hosted::sessions::QueueDrainState::RestoredPaused;
        }
        // Spec 02 §2.6: the persisted counters are the views' only.
        let counters = views.map_or_default(|views| views.state.counters);
        record.root_turn_count = counters.root_turns;
        record.tool_call_count = counters.tool_calls;
        record.compaction_count = counters.compactions;
        record
    }

    fn commit_locked(state: &mut State, session: &mut SessionRecord) -> Result<(), String> {
        session.validate_for_store()?;
        let expected = session.store_revision;
        let current = state.records.get(&session.id);
        let next = match (expected, current) {
            (0, None) => 1,
            (0, Some(_)) => {
                return Err("product session identity already exists or is invalid".to_owned());
            }
            (expected, Some(current))
                if expected == current.store_revision
                    && session.create_operation_id == current.create_operation_id
                    && session.created_at_unix == current.created_at_unix
                    && session.node == current.node
                    && (current.root_profile.is_none()
                        || session.root_profile == current.root_profile)
                    && session.runner == current.runner =>
            {
                expected
                    .checked_add(1)
                    .ok_or_else(|| "product session revision is exhausted".to_owned())?
            }
            _ => return Err("product session changed concurrently".to_owned()),
        };
        // Validate every identity in a private registry before publishing either
        // the registry or the caller's revision. A later collision must not
        // reserve identities from a save/prepare that never committed.
        let mut bindings = state.bindings.clone();
        if expected == 0 {
            bind(
                &mut bindings,
                "create",
                &session.create_operation_id,
                &session.id,
                session.id.clone(),
                None,
            )?;
        }
        let operator_fields =
            current.map(|record| (record.title_override.clone(), record.archived));
        sync_queue(&mut bindings, current, session)?;
        persist_notices(state, session, expected == 0)?;
        if let Some((title_override, archived)) = operator_fields {
            session.title_override = title_override;
            session.archived = archived;
        }
        session.transcript.mark_committed();
        let mut stored = session.clone();
        stored.store_revision = next;
        stored.queue_drain_state = crate::hosted::sessions::QueueDrainState::LiveAutoDrain;
        stored.child_wake_suppressed = false;
        state.bindings = bindings;
        session.store_revision = next;
        state.records.insert(session.id.clone(), stored);
        session.queue_commands = crate::hosted::sessions::queue::QueueCommands::from_join(
            state
                .intents
                .get(&session.id)
                .unwrap_or(&ProductIntents::default()),
            state.views.get(&session.id),
        );
        Ok(())
    }

    fn insert_submission(
        state: &mut State,
        id: &str,
        submission: &Submission,
    ) -> Result<(), String> {
        bind(
            &mut state.bindings,
            "command",
            &submission.binding_identity(),
            id,
            submission.binding_digest(id),
            None,
        )?;
        for (owner, intents) in &state.intents {
            if let Some(existing) = intents.submission(&submission.command_id) {
                return if owner == id && existing == submission {
                    Ok(())
                } else {
                    Err("submission command id is already bound to another request".to_owned())
                };
            }
        }
        let anchor = state.views.get(id).map_or(0, |views| views.cursor.get());
        let intents = state.intents.entry(id.to_owned()).or_default();
        intents
            .submission_anchors
            .insert(submission.command_id.clone(), anchor);
        intents.submissions.push(submission.clone());
        Ok(())
    }

    impl SessionRecordStore for MemoryStore {
        fn submission_owner(&self, command_id: &str) -> Result<Option<String>, String> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state
                .intents
                .iter()
                .find_map(|(owner, intents)| intents.submission(command_id).map(|_| owner.clone())))
        }
        /// Memory writes never park, so there is no wait to interrupt.
        fn with_storage_interrupt(
            self: std::sync::Arc<Self>,
            _probe: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
        ) -> std::sync::Arc<dyn SessionRecordStore> {
            self
        }

        fn storage_admission(&self) -> StorageAdmission {
            StorageAdmission::Available
        }

        fn emit_projected_turn_usages(
            &self,
            _id: &str,
            usages: &[crate::hosted::sessions::projector::ProjectedTurnUsage],
        ) {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .usage_emissions
                .extend_from_slice(usages);
        }
        fn write_host_controls(
            &self,
            id: &str,
            suppress_wake: bool,
            pause: Option<crate::hosted::sessions::projector::HostPauseCause>,
        ) -> Result<(), RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.records.contains_key(id) {
                return Err("session not found".to_owned().into());
            }
            let anchor = state.views.get(id).map_or(0, |views| views.cursor.get());
            let intents = state.intents.entry(id.to_owned()).or_default();
            let ordinal = intents
                .wake_suppressions
                .iter()
                .map(|intent| (intent.anchor, intent.ordinal))
                .chain(
                    intents
                        .pause_causes
                        .iter()
                        .map(|intent| (intent.anchor, intent.ordinal)),
                )
                .filter(|(at, _)| *at == anchor)
                .map(|(_, ordinal)| ordinal)
                .max()
                .map_or(Some(0), |ordinal| ordinal.checked_add(1))
                .ok_or_else(|| "host intent ordinal is exhausted".to_owned())?;
            if suppress_wake {
                intents.wake_suppressions.push(
                    crate::hosted::sessions::projector::AnchoredIntent {
                        anchor,
                        ordinal,
                        value: (),
                    },
                );
            }
            if let Some(value) = pause {
                intents
                    .pause_causes
                    .push(crate::hosted::sessions::projector::AnchoredIntent {
                        anchor,
                        ordinal,
                        value,
                    });
            }
            Ok(())
        }

        fn write_root_loss_at(
            &self,
            id: &str,
            intent: crate::hosted::sessions::projector::RootLossIntent,
            expected: Option<u64>,
        ) -> Result<bool, RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.records.contains_key(id) {
                return Err("session not found".to_owned().into());
            }
            intent.encode()?;
            let anchor = state.views.get(id).map_or(0, |views| views.cursor.get());
            if expected.is_some_and(|expected| expected != anchor) {
                return Ok(false);
            }
            let intents = state.intents.entry(id.to_owned()).or_default();
            let ordinal = intents
                .host_intent_positions()
                .filter(|(at, _)| *at == anchor)
                .map(|(_, ordinal)| ordinal)
                .max()
                .map_or(Some(0), |ordinal| ordinal.checked_add(1))
                .ok_or_else(|| "host intent ordinal is exhausted".to_owned())?;
            match intent {
                crate::hosted::sessions::projector::RootLossIntent::Interrupt(value) => intents
                    .root_interrupts
                    .push(crate::hosted::sessions::projector::AnchoredIntent {
                        anchor,
                        ordinal,
                        value,
                    }),
                crate::hosted::sessions::projector::RootLossIntent::Continuation(value) => intents
                    .root_continuations
                    .push(crate::hosted::sessions::projector::AnchoredIntent {
                        anchor,
                        ordinal,
                        value,
                    }),
            }
            Ok(true)
        }

        fn load(&self, id: &str) -> Result<SessionRecord, String> {
            #[cfg(test)]
            self.record_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .records
                .get(id)
                .cloned()
                .map(|record| {
                    let mut record = loaded(&state, record);
                    record.pause_restored_work();
                    record
                })
                .ok_or_else(|| "session not found".to_owned())
        }

        fn load_admission_archived(&self, id: &str) -> Result<bool, String> {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .records
                .get(id)
                .map(|record| record.archived)
                .ok_or_else(|| "session not found".to_owned())
        }

        fn load_tree_source(&self, id: &str) -> Result<Option<String>, String> {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .records
                .get(id)
                .map(|record| record.inherited_tree_source().map(str::to_owned))
                .ok_or_else(|| "session not found".to_owned())
        }

        fn root_line_head(&self, tree_id: &str) -> Result<Option<SessionRecord>, String> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let on_root = |record: &SessionRecord| {
                record.node.tree_id == tree_id && record.node.agent_id == tree_id
            };
            Ok(state
                .records
                .values()
                .filter(|record| on_root(record))
                .filter(|record| {
                    !state.records.values().any(|successor| {
                        on_root(successor)
                            && successor.source_product_session_id.as_deref()
                                == Some(record.id.as_str())
                    })
                })
                .max_by(|left, right| {
                    left.updated_at_unix
                        .cmp(&right.updated_at_unix)
                        .then_with(|| right.id.cmp(&left.id))
                })
                .cloned()
                .map(|record| {
                    let mut record = loaded(&state, record);
                    record.pause_restored_work();
                    record
                }))
        }

        fn load_queue_head(&self, id: &str) -> Result<super::SessionQueueHead, String> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let record = state
                .records
                .get(id)
                .ok_or_else(|| "session not found".to_owned())?;
            Ok(super::SessionQueueHead {
                pending_queue: record.pending_queue.clone(),
                recorded_locator: record.plakous_locator,
            })
        }

        fn save(&self, session: &mut SessionRecord) -> Result<(), RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            commit_locked(&mut state, session).map_err(Into::into)
        }

        fn save_submission(
            &self,
            session: &mut SessionRecord,
            submission: &Submission,
        ) -> Result<(), RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut next = state.clone();
            let mut candidate = session.clone();
            insert_submission(&mut next, &session.id, submission)?;
            commit_locked(&mut next, &mut candidate)?;
            *state = next;
            candidate.queue_commands = crate::hosted::sessions::queue::QueueCommands::from_join(
                state
                    .intents
                    .get(&session.id)
                    .unwrap_or(&ProductIntents::default()),
                state.views.get(&session.id),
            );
            *session = candidate;
            Ok(())
        }

        fn discard_submission(
            &self,
            session: &mut SessionRecord,
            command_id: &str,
            pause_cause: Option<crate::hosted::sessions::projector::HostPauseCause>,
        ) -> Result<(), RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut next = state.clone();
            let mut candidate = session.clone();
            commit_locked(&mut next, &mut candidate)?;
            if let Some(intents) = next.intents.get_mut(&session.id) {
                intents.submission_anchors.remove(command_id);
                intents
                    .submissions
                    .retain(|submission| submission.command_id != command_id);
            }
            if let Some(cause) = pause_cause {
                let anchor = next
                    .views
                    .get(&session.id)
                    .map_or(0, |views| views.cursor.get());
                let intents = next.intents.entry(session.id.clone()).or_default();
                let ordinal = intents
                    .pause_causes
                    .iter()
                    .filter(|intent| intent.anchor == anchor)
                    .map(|intent| intent.ordinal)
                    .max()
                    .map_or(Some(0), |ordinal| ordinal.checked_add(1))
                    .ok_or_else(|| "pause cause ordinal is exhausted".to_owned())?;
                intents
                    .pause_causes
                    .push(crate::hosted::sessions::projector::AnchoredIntent {
                        anchor,
                        ordinal,
                        value: cause,
                    });
            }
            *state = next;
            candidate.queue_commands = crate::hosted::sessions::queue::QueueCommands::from_join(
                state
                    .intents
                    .get(&session.id)
                    .unwrap_or(&ProductIntents::default()),
                state.views.get(&session.id),
            );
            *session = candidate;
            Ok(())
        }

        fn submit_workflow_request(
            &self,
            session: &mut SessionRecord,
            request: &crate::hosted::sessions::projector::WorkflowRequest,
        ) -> Result<(), RecordStoreError> {
            plakous::sessions::SessionOperationId::new(&request.operation_id)
                .map_err(|_| "workflow operation identity is invalid".to_owned())?;
            if session.plakous_locator != Some(request.source_locator) {
                return Err("workflow source is not the exact product binding"
                    .to_owned()
                    .into());
            }
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.intents.iter().any(|(id, intents)| {
                intents
                    .workflow_request(&request.operation_id)
                    .is_some_and(|existing| id != &session.id || existing != request)
            }) {
                return Err("workflow identity is bound to another request"
                    .to_owned()
                    .into());
            }
            let digest = request.binding_digest(&session.id);
            if state
                .bindings
                .get(&request.operation_id)
                .is_some_and(|binding| {
                    binding.kind != "workflow"
                        || binding.owner != session.id
                        || binding.digest != digest
                        || binding.terminal.is_some()
                })
            {
                return Err("workflow identity is bound to another request"
                    .to_owned()
                    .into());
            }
            let mut next = state.clone();
            let mut candidate = session.clone();
            candidate.touch();
            commit_locked(&mut next, &mut candidate)?;
            bind(
                &mut next.bindings,
                "workflow",
                &request.operation_id,
                &session.id,
                digest,
                None,
            )?;
            let anchor = next
                .views
                .get(&session.id)
                .map_or(0, |views| views.cursor.get());
            let intents = next.intents.entry(session.id.clone()).or_default();
            if intents.workflow_request(&request.operation_id).is_none() {
                intents
                    .workflow_anchors
                    .insert(request.operation_id.clone(), anchor);
                intents.workflow_requests.push(request.clone());
            }
            if request.kind == SessionWorkflowKind::New {
                let mut target = candidate.new_session_from_request(request)?;
                if let Some(existing) = next.records.get(&target.id) {
                    if existing.create_operation_id != target.create_operation_id
                        || existing.source_product_session_id != target.source_product_session_id
                        || existing.source_workflow_operation_id
                            != target.source_workflow_operation_id
                    {
                        return Err("clear successor identity is bound to another request".into());
                    }
                } else {
                    commit_locked(&mut next, &mut target)?;
                }
            }
            *state = next;
            *session = candidate;
            Ok(())
        }

        fn discard_unadmitted_workflow(
            &self,
            session: &mut SessionRecord,
            operation_id: &str,
        ) -> Result<(), RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let views = state
                .views
                .get(&session.id)
                .ok_or_else(|| "workflow discard requires projected views".to_owned())?;
            let intents = state.intents.get(&session.id).cloned().unwrap_or_default();
            let Some(request) = intents.workflow_request(operation_id) else {
                return Ok(());
            };
            if !crate::hosted::sessions::projector::pending_workflow_operation_ids(views, &intents)
                .iter()
                .any(|id| id == operation_id)
            {
                return Err("a recorded workflow request cannot be discarded"
                    .to_owned()
                    .into());
            }
            let mut candidate = session.clone();
            candidate.touch();
            let mut staged = state.clone();
            commit_locked(&mut staged, &mut candidate)?;
            bind(
                &mut staged.bindings,
                "workflow",
                operation_id,
                &session.id,
                request.binding_digest(&session.id),
                Some(("discarded".to_owned(), None)),
            )?;
            staged
                .intents
                .entry(session.id.clone())
                .or_default()
                .workflow_anchors
                .remove(operation_id);
            staged
                .intents
                .entry(session.id.clone())
                .or_default()
                .workflow_requests
                .retain(|request| request.operation_id != operation_id);
            *state = staged;
            *session = candidate;
            Ok(())
        }

        fn withdraw_unadmitted_workflows(
            &self,
            session: &mut SessionRecord,
        ) -> Result<Vec<crate::hosted::sessions::TranscriptRow>, RecordStoreError> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let views = state
                .views
                .get(&session.id)
                .ok_or_else(|| "workflow withdrawal requires projected views".to_owned())?;
            let intents = state.intents.get(&session.id).cloned().unwrap_or_default();
            let withdrawals =
                crate::hosted::sessions::projector::workflow_withdrawals(views, &intents);
            if withdrawals.is_empty() {
                return Ok(Vec::new());
            }
            let mut next = state.clone();
            let mut candidate = session.clone();
            candidate.touch();
            commit_locked(&mut next, &mut candidate)?;
            let mut rows = Vec::new();
            for (id, notice) in withdrawals {
                if let Some(request) = intents.workflow_request(&id)
                    && request.kind == SessionWorkflowKind::New
                {
                    let target_id = request.successor_product_id();
                    if let Some(target) = next.records.get(&target_id) {
                        if next.views.contains_key(&target_id)
                            || target.source_product_session_id.as_deref()
                                != Some(session.id.as_str())
                            || target.source_workflow_operation_id.as_deref() != Some(id.as_str())
                            || !target.prompt_history.is_empty()
                            || !target.pending_queue.is_empty()
                            || next.intents.get(&target_id).cloned().unwrap_or_default()
                                != ProductIntents::default()
                        {
                            return Err(
                                "unadmitted clear successor is not an empty reservation".into()
                            );
                        }
                        next.records.remove(&target_id);
                        next.intents.remove(&target_id);
                    }
                }
                let intents = next.intents.entry(session.id.clone()).or_default();
                intents.workflow_anchors.remove(&id);
                intents
                    .workflow_requests
                    .retain(|request| request.operation_id != id);
                rows.push(notice.row.clone());
                intents.notices.push(notice);
            }
            *state = next;
            *session = candidate;
            Ok(rows)
        }

        fn list_for_workspace(&self, workspace: &Path) -> Result<Vec<SessionRecord>, String> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let identity = workspace_identity(workspace);
            let mut records = state
                .records
                .values()
                .filter(|record| workspace_identity(&record.workspace_root) == identity)
                .cloned()
                .map(|mut record| {
                    record.store_revision = 0;
                    record.first_prompt = record.prompt_history.first().cloned();
                    record.transcript = crate::hosted::sessions::ProductTranscript::default();
                    record.prompt_history.clear();
                    record.pending_queue.clear();
                    record
                })
                .collect::<Vec<_>>();
            records.sort_by(|a, b| {
                b.updated_at_unix
                    .cmp(&a.updated_at_unix)
                    .then_with(|| a.id.cmp(&b.id))
            });
            Ok(records)
        }

        fn load_intents(&self, id: &str) -> Result<ProductIntents, String> {
            #[cfg(test)]
            self.intent_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .intents
                .get(id)
                .cloned()
                .unwrap_or_default())
        }

        fn load_intents_without_notices(&self, id: &str) -> Result<ProductIntents, String> {
            #[cfg(test)]
            self.intent_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(intents) = state.intents.get(id) else {
                return Ok(ProductIntents::default());
            };
            Ok(ProductIntents {
                notices: Vec::new(),
                submissions: intents.submissions.clone(),
                submission_anchors: intents.submission_anchors.clone(),
                workflow_requests: intents.workflow_requests.clone(),
                workflow_anchors: intents.workflow_anchors.clone(),
                wake_suppressions: intents.wake_suppressions.clone(),
                pause_causes: intents.pause_causes.clone(),
                root_interrupts: intents.root_interrupts.clone(),
                root_continuations: intents.root_continuations.clone(),
            })
        }

        fn load_notice_ids(&self, id: &str) -> Result<std::collections::HashSet<String>, String> {
            #[cfg(test)]
            self.notice_id_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(state
                .intents
                .get(id)
                .into_iter()
                .flat_map(|intents| &intents.notices)
                .map(|notice| notice.notice_id.clone())
                .collect())
        }

        fn load_wake_controls(&self, id: &str) -> Result<super::WakeControls, String> {
            #[cfg(test)]
            self.wake_control_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(super::WakeControls::from_join(
                state.views.get(id).unwrap_or(&SessionViews::empty()),
                state.intents.get(id).unwrap_or(&ProductIntents::default()),
            ))
        }

        fn load_attention_reason(
            &self,
            id: &str,
            policy: crate::hosted::runtime::ResumeAfterLoss,
        ) -> Result<Option<crate::hosted::runtime::operator_attention::AttentionReason>, String>
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(crate::hosted::runtime::operator_attention::root_reason(
                state.views.get(id).unwrap_or(&SessionViews::empty()),
                state.intents.get(id).unwrap_or(&ProductIntents::default()),
                policy,
            ))
        }

        fn load_views(&self, id: &str) -> Result<Option<SessionViews>, String> {
            #[cfg(test)]
            self.view_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .views
                .get(id)
                .cloned())
        }

        fn load_projected_root_turn_count(&self, id: &str) -> Result<Option<u64>, String> {
            Ok(self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .views
                .get(id)
                .map(|views| views.state.counters.root_turns))
        }

        fn load_queue_commands(
            &self,
            id: &str,
        ) -> Result<crate::hosted::sessions::QueueCommands, String> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let empty = ProductIntents::default();
            Ok(crate::hosted::sessions::QueueCommands::from_join(
                state.intents.get(id).unwrap_or(&empty),
                state.views.get(id),
            ))
        }

        fn load_inherited_submissions(&self, id: &str) -> Result<Vec<Submission>, String> {
            #[cfg(test)]
            self.inherited_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            inherited_submissions(
                &self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                id,
            )
        }

        fn commit_projection_views(
            &self,
            id: &str,
            writes: &ViewWrites,
            views: &crate::hosted::sessions::projector::SessionViewState,
        ) -> Result<ProjectionCommit, RecordStoreError> {
            #[cfg(test)]
            crate::hosted::runtime::observe_projector_view_write(id);
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The product store's views reference their session row.
            if !state.records.contains_key(id) {
                return Err("product session is not stored".to_owned().into());
            }
            let stored = state
                .views
                .get(id)
                .map_or(plakous::sessions::feed::FeedSeq::ZERO, |views| views.cursor);
            if stored != writes.expected_cursor {
                return Ok(ProjectionCommit::CursorMoved);
            }
            let mut next = state.clone();
            let mut joined = next
                .views
                .get(id)
                .cloned()
                .unwrap_or_else(SessionViews::empty);
            joined.cursor = writes.cursor;
            joined.state = views.clone();
            for key in &writes.deletes {
                joined.rows.remove(key);
            }
            for (key, row) in &writes.upserts {
                joined.rows.insert(*key, row.clone());
            }
            for request in next
                .intents
                .get(id)
                .cloned()
                .unwrap_or_default()
                .workflow_requests
            {
                if request.kind != SessionWorkflowKind::New {
                    continue;
                }
                let target_id = request.successor_product_id();
                if let (Some(target), Some(target_views)) =
                    (next.records.get(&target_id), next.views.get(&target_id))
                    && let Some(completion) =
                        crate::hosted::sessions::projector::new_session_completion(
                            &request,
                            target,
                            &target_views.state,
                        )
                {
                    joined
                        .state
                        .workflows
                        .insert(request.operation_id, completion);
                }
            }
            joined.consume_before_retention(&next.intents.get(id).cloned().unwrap_or_default());
            let views = &joined;
            let source = next
                .records
                .get(id)
                .cloned()
                .ok_or_else(|| "product session is not stored".to_owned())?;
            if let (Some(source_id), Some(operation)) = (
                source.source_product_session_id.as_deref(),
                source.source_workflow_operation_id.as_deref(),
            ) {
                let intents = next.intents.get(source_id).cloned().unwrap_or_default();
                if let Some(completion) = intents.workflow_request(operation).and_then(|request| {
                    crate::hosted::sessions::projector::new_session_completion(
                        request,
                        &source,
                        &views.state,
                    )
                }) {
                    let source_views = next
                        .views
                        .entry(source_id.to_owned())
                        .or_insert_with(SessionViews::empty);
                    source_views
                        .state
                        .workflows
                        .insert(operation.to_owned(), completion);
                    source_views.consume_before_retention(&intents);
                }
            }
            let intents = next.intents.get(id).cloned().unwrap_or_default();
            for successor in &writes.successors {
                let Some(request) = successor
                    .operation_id
                    .as_deref()
                    .and_then(|id| intents.workflow_request(id))
                else {
                    continue;
                };
                let mut target = source.successor_from_request(request, successor)?;
                if let Some(existing) = next.records.get(&target.id) {
                    if existing.create_operation_id != target.create_operation_id
                        || existing.source_product_session_id != target.source_product_session_id
                        || existing.source_workflow_operation_id
                            != target.source_workflow_operation_id
                    {
                        return Err("successor identity is bound to another request"
                            .to_owned()
                            .into());
                    }
                    continue;
                }
                if next
                    .bindings
                    .get(&target.create_operation_id)
                    .is_some_and(|binding| binding.kind == "create")
                {
                    continue;
                }
                commit_locked(&mut next, &mut target)?;
                if let Some(seed) = &successor.seed {
                    next.views.insert(target.id.clone(), seed.clone());
                }
                next.intents.entry(target.id.clone()).or_default().notices = intents
                    .notices
                    .iter()
                    .filter(|notice| notice.anchor < successor.published_seq.get())
                    .cloned()
                    .collect();
            }
            next.views.insert(id.to_owned(), views.clone());
            *state = next;
            Ok(ProjectionCommit::Applied)
        }
    }

    #[cfg(test)]
    mod tests;
}
