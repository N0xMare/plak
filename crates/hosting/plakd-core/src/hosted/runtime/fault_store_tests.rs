//! Fault policies share one complete session-record-store delegate.
use crate::hosted::session_store::SessionRecordStore;
use crate::hosted::sessions::{self, SessionRecord, TranscriptRow};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreCall {
    WriteHostControls,
    WriteRootLoss,
    Load,
    LoadAdmissionArchived,
    LoadQueueHead,
    Save,
    SaveSubmission,
    DiscardSubmission,
    SubmitWorkflowRequest,
    DiscardUnadmittedWorkflow,
    WithdrawUnadmittedWorkflows,
    ListForWorkspace,
    LoadIntents,
    SubmissionOwner,
    LoadInheritedSubmissions,
    LoadViews,
    CommitChildProjection,
    LoadProjectedRootTurnCount,
    LoadQueueCommands,
    CommitProjectionViews,
}

pub(crate) trait StoreFaults: Send + Sync {
    fn set_storage_interrupt(&self, _probe: Arc<dyn Fn() -> bool + Send + Sync>) {}
    fn storage_wait_cancelled(&self) -> bool {
        false
    }
    fn storage_unavailable(&self) -> bool {
        false
    }
    fn storage_admission(&self) -> Option<crate::hosted::session_store::StorageAdmission> {
        None
    }

    fn before(&self, call: StoreCall, session: Option<&SessionRecord>) -> Result<(), String>;

    fn child_projection(&self) -> Option<(String, sessions::projector::SessionViews)> {
        None
    }

    /// The outcome a child projection commit reports instead of the inner
    /// store's.
    fn child_commit(&self) -> Option<sessions::projector::ChildProjectionCommit> {
        None
    }

    /// A transient refusal for the calls whose port error carries one.
    fn refusal(&self, _call: StoreCall) -> Option<crate::hosted::error::StoreRefusal> {
        None
    }

    fn before_write(
        &self,
        call: StoreCall,
        session: Option<&SessionRecord>,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        if let Some(refusal) = self.refusal(call) {
            return Err(crate::hosted::session_store::RecordStoreError::refused(
                refusal,
                "injected store write refusal",
            ));
        }
        self.before(call, session).map_err(Into::into)
    }
}

pub(crate) struct FaultStore<F> {
    pub(super) inner: Arc<dyn SessionRecordStore>,
    pub(crate) faults: Arc<F>,
}
impl<F> FaultStore<F> {
    pub(crate) fn new(inner: Arc<dyn SessionRecordStore>, faults: F) -> Self {
        Self {
            inner,
            faults: Arc::new(faults),
        }
    }
}

pub(crate) struct RefuseAll(String);
impl StoreFaults for RefuseAll {
    fn before(&self, _call: StoreCall, _session: Option<&SessionRecord>) -> Result<(), String> {
        Err(self.0.clone())
    }
}
impl FaultStore<RefuseAll> {
    pub(crate) fn refusing(reason: impl Into<String>) -> Self {
        Self::new(
            Arc::new(crate::hosted::session_store::MemoryStore::new()),
            RefuseAll(reason.into()),
        )
    }
}

impl<F: StoreFaults + 'static> SessionRecordStore for FaultStore<F> {
    fn with_storage_interrupt(
        self: Arc<Self>,
        probe: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<dyn SessionRecordStore> {
        self.faults.set_storage_interrupt(probe.clone());
        Arc::new(Self {
            inner: Arc::clone(&self.inner).with_storage_interrupt(probe),
            faults: Arc::clone(&self.faults),
        })
    }
    fn storage_wait_cancelled(&self) -> bool {
        self.faults.storage_wait_cancelled() || self.inner.storage_wait_cancelled()
    }
    fn recover_storage(&self) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.inner.recover_storage()
    }
    fn storage_unavailable(&self) -> bool {
        self.faults.storage_unavailable() || self.inner.storage_unavailable()
    }

    fn storage_admission(&self) -> crate::hosted::session_store::StorageAdmission {
        self.faults
            .storage_admission()
            .unwrap_or_else(|| self.inner.storage_admission())
    }

    fn emit_projected_turn_usages(
        &self,
        id: &str,
        usages: &[sessions::projector::ProjectedTurnUsage],
    ) {
        self.inner.emit_projected_turn_usages(id, usages);
    }
    fn emit_projected_abandonments(
        &self,
        abandonments: &[sessions::projector::ProjectedAbandonment],
    ) {
        self.inner.emit_projected_abandonments(abandonments);
    }
    fn write_host_controls(
        &self,
        id: &str,
        suppress_wake: bool,
        pause: Option<sessions::projector::HostPauseCause>,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.faults
            .before_write(StoreCall::WriteHostControls, None)?;
        self.inner.write_host_controls(id, suppress_wake, pause)
    }

    fn write_root_loss_at(
        &self,
        id: &str,
        intent: sessions::projector::RootLossIntent,
        expected: Option<u64>,
    ) -> Result<bool, crate::hosted::session_store::RecordStoreError> {
        self.faults.before_write(StoreCall::WriteRootLoss, None)?;
        self.inner.write_root_loss_at(id, intent, expected)
    }

    fn load(&self, id: &str) -> Result<SessionRecord, String> {
        self.faults.before(StoreCall::Load, None)?;
        self.inner.load(id)
    }

    fn load_admission_archived(&self, id: &str) -> Result<bool, String> {
        self.faults.before(StoreCall::LoadAdmissionArchived, None)?;
        self.inner.load_admission_archived(id)
    }

    fn load_queue_head(
        &self,
        id: &str,
    ) -> Result<crate::hosted::session_store::SessionQueueHead, String> {
        self.faults.before(StoreCall::LoadQueueHead, None)?;
        self.inner.load_queue_head(id)
    }

    fn save(
        &self,
        session: &mut SessionRecord,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.faults.before_write(StoreCall::Save, Some(session))?;
        self.inner.save(session)
    }

    fn save_submission(
        &self,
        session: &mut SessionRecord,
        submission: &sessions::projector::Submission,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.faults
            .before_write(StoreCall::SaveSubmission, Some(session))?;
        self.inner.save_submission(session, submission)
    }

    fn discard_submission(
        &self,
        session: &mut SessionRecord,
        command_id: &str,
        pause_cause: Option<sessions::projector::HostPauseCause>,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.faults
            .before_write(StoreCall::DiscardSubmission, Some(session))?;
        self.inner
            .discard_submission(session, command_id, pause_cause)
    }

    fn submit_workflow_request(
        &self,
        session: &mut SessionRecord,
        request: &sessions::projector::WorkflowRequest,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.faults
            .before_write(StoreCall::SubmitWorkflowRequest, Some(session))?;
        self.inner.submit_workflow_request(session, request)
    }

    fn discard_unadmitted_workflow(
        &self,
        session: &mut SessionRecord,
        operation_id: &str,
    ) -> Result<(), crate::hosted::session_store::RecordStoreError> {
        self.faults
            .before_write(StoreCall::DiscardUnadmittedWorkflow, Some(session))?;
        self.inner
            .discard_unadmitted_workflow(session, operation_id)
    }

    fn withdraw_unadmitted_workflows(
        &self,
        session: &mut SessionRecord,
    ) -> Result<Vec<TranscriptRow>, crate::hosted::session_store::RecordStoreError> {
        self.faults
            .before_write(StoreCall::WithdrawUnadmittedWorkflows, Some(session))?;
        self.inner.withdraw_unadmitted_workflows(session)
    }

    fn list_for_workspace(
        &self,
        workspace: &std::path::Path,
    ) -> Result<Vec<SessionRecord>, String> {
        self.faults.before(StoreCall::ListForWorkspace, None)?;
        self.inner.list_for_workspace(workspace)
    }

    fn load_intents(&self, id: &str) -> Result<sessions::projector::ProductIntents, String> {
        self.faults.before(StoreCall::LoadIntents, None)?;
        self.inner.load_intents(id)
    }

    fn load_intents_without_notices(
        &self,
        id: &str,
    ) -> Result<sessions::projector::ProductIntents, String> {
        self.faults.before(StoreCall::LoadIntents, None)?;
        self.inner.load_intents_without_notices(id)
    }

    fn load_notice_ids(&self, id: &str) -> Result<std::collections::HashSet<String>, String> {
        self.faults.before(StoreCall::LoadIntents, None)?;
        self.inner.load_notice_ids(id)
    }

    fn load_wake_controls(
        &self,
        id: &str,
    ) -> Result<crate::hosted::session_store::WakeControls, String> {
        self.faults.before(StoreCall::LoadViews, None)?;
        self.faults.before(StoreCall::LoadIntents, None)?;
        self.inner.load_wake_controls(id)
    }

    fn submission_owner(&self, command_id: &str) -> Result<Option<String>, String> {
        self.faults.before(StoreCall::SubmissionOwner, None)?;
        self.inner.submission_owner(command_id)
    }

    fn load_inherited_submissions(
        &self,
        id: &str,
    ) -> Result<Vec<sessions::projector::Submission>, String> {
        self.faults
            .before(StoreCall::LoadInheritedSubmissions, None)?;
        self.inner.load_inherited_submissions(id)
    }

    fn load_views(&self, id: &str) -> Result<Option<sessions::projector::SessionViews>, String> {
        self.faults.before(StoreCall::LoadViews, None)?;
        self.inner.load_views(id)
    }

    fn load_child_projection(
        &self,
        tree: &str,
        node: &str,
        locator: plakous::sessions::SessionLocator,
    ) -> Result<Option<(String, sessions::projector::SessionViews)>, String> {
        match self.faults.child_projection() {
            Some(child) => Ok(Some(child)),
            None => self.inner.load_child_projection(tree, node, locator),
        }
    }

    fn commit_child_projection(
        &self,
        id: &str,
        locator: plakous::sessions::SessionLocator,
        writes: &sessions::projector::ViewWrites,
        views: &sessions::projector::SessionViewState,
    ) -> Result<
        sessions::projector::ChildProjectionCommit,
        crate::hosted::session_store::RecordStoreError,
    > {
        self.faults
            .before_write(StoreCall::CommitChildProjection, None)?;
        if let Some(outcome) = self.faults.child_commit() {
            return Ok(outcome);
        }
        self.inner
            .commit_child_projection(id, locator, writes, views)
    }

    fn load_projected_root_turn_count(&self, id: &str) -> Result<Option<u64>, String> {
        self.faults
            .before(StoreCall::LoadProjectedRootTurnCount, None)?;
        self.inner.load_projected_root_turn_count(id)
    }

    fn load_tree_source(&self, id: &str) -> Result<Option<String>, String> {
        self.inner.load_tree_source(id)
    }

    fn root_line_head(&self, tree_id: &str) -> Result<Option<SessionRecord>, String> {
        self.faults.before(StoreCall::Load, None)?;
        self.inner.root_line_head(tree_id)
    }

    fn load_queue_commands(&self, id: &str) -> Result<sessions::QueueCommands, String> {
        self.faults.before(StoreCall::LoadQueueCommands, None)?;
        self.inner.load_queue_commands(id)
    }

    fn commit_projection_views(
        &self,
        id: &str,
        writes: &sessions::projector::ViewWrites,
        views: &sessions::projector::SessionViewState,
    ) -> Result<sessions::projector::ProjectionCommit, crate::hosted::session_store::RecordStoreError>
    {
        self.faults
            .before_write(StoreCall::CommitProjectionViews, None)?;
        self.inner.commit_projection_views(id, writes, views)
    }
}

#[test]
fn fault_store_delegates_cas_and_reads_without_swallowing_refusals() {
    use super::test_support::SaveFailure;
    use std::sync::atomic::{AtomicBool, Ordering};

    let inner = Arc::new(crate::hosted::session_store::MemoryStore::new());
    let store = FaultStore::new(
        inner.clone(),
        SaveFailure {
            fail: AtomicBool::new(false),
        },
    );
    let mut session = SessionRecord::new(std::path::PathBuf::from("workspace"));
    store.save(&mut session).expect("delegated save");
    let saved = session.clone();
    assert_eq!(store.load(&session.id).expect("delegated read"), saved);
    store.faults.fail.store(true, Ordering::SeqCst);
    assert!(store.save(&mut session).is_err());
    assert_eq!(session, saved);
    assert_eq!(
        inner.load(&session.id).expect("unchanged inner store"),
        saved
    );
    store.faults.fail.store(false, Ordering::SeqCst);
    store.save(&mut session).expect("retry delegates");
    assert!(session.store_revision > saved.store_revision);
    assert!(
        store.save(&mut saved.clone()).is_err(),
        "delegate retains CAS refusal"
    );
}
