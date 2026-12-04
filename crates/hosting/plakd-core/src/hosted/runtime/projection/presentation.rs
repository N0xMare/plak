//! Process-local presentation follows every winning store projection.

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::hosted::session_store::SessionRecordStore;
use crate::hosted::session_store::{ProjectedSwitch, RecordStoreError};
use crate::hosted::sessions::SessionRecord;
use crate::hosted::sessions::projector::{
    ProductIntents, ProjectedAbandonment, ProjectedTurnUsage, ProjectionCommit, SessionViews,
    Submission, ViewWrites,
};
use plakous::model::{SessionId, TurnId};

#[derive(Default)]
pub(crate) struct ProcessUsage {
    pub(crate) target: Option<SessionId>,
    seen: std::collections::HashSet<TurnId>,
    pub(crate) pending: Vec<ProjectedTurnUsage>,
    abandoned: std::collections::HashSet<TurnId>,
    abandonments: Vec<ProjectedAbandonment>,
}

impl ProcessUsage {
    /// The fenced-turn abandonments this process's projector applied since
    /// the last call, each turn once.
    pub(crate) fn take_abandonments(&mut self) -> Vec<ProjectedAbandonment> {
        std::mem::take(&mut self.abandonments)
    }
}

pub(crate) struct PresentingStore {
    pub(crate) inner: Arc<dyn SessionRecordStore>,
    pub(crate) usage: Arc<Mutex<ProcessUsage>>,
}

impl SessionRecordStore for PresentingStore {
    fn with_storage_interrupt(
        self: Arc<Self>,
        probe: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<dyn SessionRecordStore> {
        Arc::new(Self {
            inner: Arc::clone(&self.inner).with_storage_interrupt(probe),
            usage: Arc::clone(&self.usage),
        })
    }
    fn storage_wait_cancelled(&self) -> bool {
        self.inner.storage_wait_cancelled()
    }
    fn recover_storage(&self) -> Result<(), RecordStoreError> {
        self.inner.recover_storage()
    }
    fn storage_outage_notice(&self) -> String {
        self.inner.storage_outage_notice()
    }

    fn storage_unavailable(&self) -> bool {
        self.inner.storage_unavailable()
    }

    fn storage_admission(&self) -> crate::hosted::session_store::StorageAdmission {
        self.inner.storage_admission()
    }

    fn load(&self, id: &str) -> Result<SessionRecord, String> {
        self.inner.load(id)
    }

    fn load_admission_archived(&self, id: &str) -> Result<bool, String> {
        self.inner.load_admission_archived(id)
    }

    fn load_tree_source(&self, id: &str) -> Result<Option<String>, String> {
        self.inner.load_tree_source(id)
    }

    fn load_queue_head(
        &self,
        id: &str,
    ) -> Result<crate::hosted::session_store::SessionQueueHead, String> {
        self.inner.load_queue_head(id)
    }

    fn save(&self, session: &mut SessionRecord) -> Result<(), RecordStoreError> {
        self.inner.save(session)
    }

    fn write_host_controls(
        &self,
        id: &str,
        suppress_wake: bool,
        pause: Option<crate::hosted::sessions::projector::HostPauseCause>,
    ) -> Result<(), RecordStoreError> {
        self.inner.write_host_controls(id, suppress_wake, pause)
    }

    fn save_submission(
        &self,
        session: &mut SessionRecord,
        submission: &Submission,
    ) -> Result<(), RecordStoreError> {
        self.inner.save_submission(session, submission)
    }

    fn compound_tree_store(&self) -> Option<Arc<dyn SessionRecordStore>> {
        self.inner.compound_tree_store()
    }

    fn pending_switch_tree(&self, workflow: &str) -> Result<Option<String>, RecordStoreError> {
        self.inner.pending_switch_tree(workflow)
    }

    fn project_switch(
        &self,
        id: &str,
        writes: &ViewWrites,
        views: &crate::hosted::sessions::projector::SessionViewState,
        switch: &ProjectedSwitch,
        live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<ProjectionCommit, RecordStoreError> {
        self.inner.project_switch(id, writes, views, switch, live)
    }

    fn submit_workflow_with_epoch(
        &self,
        session: &mut SessionRecord,
        request: &crate::hosted::sessions::projector::WorkflowRequest,
        tree_id: &str,
        snapshot: &crate::hosted::orchestration::OrchestrationSnapshot,
        live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<(), RecordStoreError> {
        self.inner
            .submit_workflow_with_epoch(session, request, tree_id, snapshot, live)
    }

    fn save_root_batch(
        &self,
        session: &mut SessionRecord,
        submission: &Submission,
        batch: &crate::hosted::sessions::ResultMailBatch,
        live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<(), RecordStoreError> {
        self.inner.save_root_batch(session, submission, batch, live)
    }

    fn write_root_loss_at(
        &self,
        id: &str,
        intent: crate::hosted::sessions::projector::RootLossIntent,
        expected: Option<u64>,
    ) -> Result<bool, RecordStoreError> {
        self.inner.write_root_loss_at(id, intent, expected)
    }

    fn discard_submission(
        &self,
        session: &mut SessionRecord,
        command_id: &str,
        pause_cause: Option<crate::hosted::sessions::projector::HostPauseCause>,
    ) -> Result<(), RecordStoreError> {
        self.inner
            .discard_submission(session, command_id, pause_cause)
    }

    fn submit_workflow_request(
        &self,
        session: &mut SessionRecord,
        request: &crate::hosted::sessions::projector::WorkflowRequest,
    ) -> Result<(), RecordStoreError> {
        self.inner.submit_workflow_request(session, request)
    }

    fn discard_unadmitted_workflow(
        &self,
        session: &mut SessionRecord,
        operation_id: &str,
    ) -> Result<(), RecordStoreError> {
        self.inner
            .discard_unadmitted_workflow(session, operation_id)
    }

    fn withdraw_unadmitted_workflows(
        &self,
        session: &mut SessionRecord,
    ) -> Result<Vec<crate::hosted::sessions::TranscriptRow>, RecordStoreError> {
        self.inner.withdraw_unadmitted_workflows(session)
    }

    fn list_for_workspace(&self, workspace: &Path) -> Result<Vec<SessionRecord>, String> {
        self.inner.list_for_workspace(workspace)
    }

    fn load_intents(&self, id: &str) -> Result<ProductIntents, String> {
        self.inner.load_intents(id)
    }

    fn load_intents_without_notices(&self, id: &str) -> Result<ProductIntents, String> {
        self.inner.load_intents_without_notices(id)
    }

    fn load_notice_ids(&self, id: &str) -> Result<std::collections::HashSet<String>, String> {
        self.inner.load_notice_ids(id)
    }

    fn load_wake_controls(
        &self,
        id: &str,
    ) -> Result<crate::hosted::session_store::WakeControls, String> {
        self.inner.load_wake_controls(id)
    }

    fn load_attention_reason(
        &self,
        id: &str,
        policy: crate::hosted::runtime::ResumeAfterLoss,
    ) -> Result<Option<crate::hosted::runtime::operator_attention::AttentionReason>, String> {
        self.inner.load_attention_reason(id, policy)
    }

    fn submission_owner(&self, command_id: &str) -> Result<Option<String>, String> {
        self.inner.submission_owner(command_id)
    }

    fn load_inherited_submissions(&self, id: &str) -> Result<Vec<Submission>, String> {
        self.inner.load_inherited_submissions(id)
    }

    fn load_views(&self, id: &str) -> Result<Option<SessionViews>, String> {
        self.inner.load_views(id)
    }

    fn load_projected_root_turn_count(&self, id: &str) -> Result<Option<u64>, String> {
        self.inner.load_projected_root_turn_count(id)
    }

    fn root_line_head(&self, tree_id: &str) -> Result<Option<SessionRecord>, String> {
        self.inner.root_line_head(tree_id)
    }

    fn load_queue_commands(
        &self,
        id: &str,
    ) -> Result<crate::hosted::sessions::QueueCommands, String> {
        self.inner.load_queue_commands(id)
    }

    fn commit_projection_views(
        &self,
        id: &str,
        writes: &ViewWrites,
        views: &crate::hosted::sessions::projector::SessionViewState,
    ) -> Result<ProjectionCommit, RecordStoreError> {
        self.inner.commit_projection_views(id, writes, views)
    }
    fn emit_projected_turn_usages(&self, id: &str, terminals: &[ProjectedTurnUsage]) {
        self.inner.emit_projected_turn_usages(id, terminals);
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for terminal in terminals {
            if usage.target == Some(terminal.session_id) && usage.seen.insert(terminal.turn_id) {
                usage.pending.push(*terminal);
            }
        }
    }

    fn emit_projected_abandonments(&self, abandonments: &[ProjectedAbandonment]) {
        self.inner.emit_projected_abandonments(abandonments);
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for abandonment in abandonments {
            if usage.target == Some(abandonment.session_id)
                && usage.abandoned.insert(abandonment.turn_id)
            {
                usage.abandonments.push(abandonment.clone());
            }
        }
    }
}
