//! The product's SQLite implementation of the hosted session-record port.
//!
//! The port itself is `crate::hosted::session_store`, re-exported here so a
//! consumer's `crate::store::session_records::…` path does not change twice.

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::hosted::sessions::projector::{
    ProductIntents, ProjectionCommit, RowKey, SessionViews, Submission, ViewWrites,
};

#[cfg(any(test, feature = "test-support"))]
pub use crate::hosted::session_store::MemoryStore;
pub use crate::hosted::session_store::SessionRecordStore;
use crate::hosted::session_store::{ProjectedSwitch, RecordStoreError};

use crate::home::paths::PlakPaths;
use crate::store::sessions::SessionRecord;

type StorageInterrupt = Arc<dyn Fn() -> bool + Send + Sync>;

/// One lazily opened product database shared by command and hosted workers.
#[derive(Clone)]
pub struct SqliteSessionStore {
    paths: PlakPaths,
    connection: Arc<Mutex<Option<crate::store::ProductStore>>>,
    storage_override: Option<crate::hosted::session_store::StorageAdmission>,
    /// This handle's operator interrupt; other handles keep their own.
    storage_interrupt: Option<StorageInterrupt>,
    storage_waiting: Arc<std::sync::atomic::AtomicBool>,
    capacity_retry_interval: std::time::Duration,
    #[cfg(test)]
    opens: Arc<std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for SqliteSessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteSessionStore").finish_non_exhaustive()
    }
}

impl SqliteSessionStore {
    /// The store behind `paths`' product database.
    #[must_use]
    pub fn new(paths: PlakPaths) -> Self {
        Self {
            paths,
            connection: Arc::new(Mutex::new(None)),
            storage_interrupt: None,
            storage_waiting: Arc::default(),
            capacity_retry_interval: std::time::Duration::from_secs(5),
            #[cfg(test)]
            storage_override: Some(crate::hosted::session_store::StorageAdmission::Available),
            #[cfg(not(test))]
            storage_override: None,
            #[cfg(test)]
            opens: Arc::default(),
        }
    }

    /// Inject capacity independently of the fixture's filesystem.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_storage_admission(
        mut self,
        admission: crate::hosted::session_store::StorageAdmission,
    ) -> Self {
        self.storage_override = Some(admission);
        self
    }

    #[cfg(test)]
    pub(crate) fn opened_connections(&self) -> usize {
        self.opens.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn with_store<T, E: From<String>>(
        &self,
        operation: impl FnOnce(&mut crate::store::ProductStore) -> Result<T, E>,
    ) -> Result<T, E> {
        // A panic rolls SQLite transactions back before the mutex unlocks.
        let mut connection = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Retirement and external replacement must never leave this service
        // writing the detached database through its old file descriptor.
        if connection
            .as_ref()
            .is_some_and(|store| !store.matches_path(&self.paths.product_database()))
        {
            *connection = None;
        }
        if connection.is_none() {
            *connection = Some(
                crate::store::ProductStore::open(&self.paths)
                    .map_err(|error| E::from(error.to_string()))?,
            );
            #[cfg(test)]
            self.opens
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let store = connection
            .as_mut()
            .ok_or_else(|| E::from("product store is unavailable".to_owned()))?;
        operation(store)
    }

    fn with_write<T>(
        &self,
        mut operation: impl FnMut(&mut crate::store::ProductStore) -> Result<T, RecordStoreError>,
    ) -> Result<T, RecordStoreError> {
        loop {
            let result = self.with_store(&mut operation);
            if result.is_ok() {
                self.storage_waiting
                    .store(false, std::sync::atomic::Ordering::Release);
            }
            if !matches!(&result, Err(error) if error.refusal() == Some(crate::hosted::error::StoreRefusal::StorageFull))
            {
                return result;
            }
            self.storage_waiting
                .store(true, std::sync::atomic::Ordering::Release);
            let next = std::time::Instant::now() + self.capacity_retry_interval;
            // No product connection or write gate is held here. Other
            // owners can read health and the operator can interrupt the wait.
            let wait = || {
                while std::time::Instant::now() < next {
                    if self.storage_wait_cancelled() {
                        return false;
                    }
                    std::thread::sleep(
                        next.saturating_duration_since(std::time::Instant::now())
                            .min(std::time::Duration::from_millis(100)),
                    );
                }
                !self.storage_wait_cancelled()
            };
            let retry = if !crate::hosted::runtime::SharedSessionWorkers::is_running_session()
                && tokio::runtime::Handle::try_current().is_ok_and(|handle| {
                    handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
                }) {
                tokio::task::block_in_place(wait)
            } else {
                wait()
            };
            if !retry {
                return result;
            }
        }
    }

    fn with_stored_tree<T>(
        &self,
        tree_id: &str,
        operation: impl FnOnce(
            crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        ) -> Result<T, RecordStoreError>,
    ) -> Result<T, RecordStoreError> {
        use crate::orchestration::tree::{
            ProductAgentTree, TreeStore as _, TreeStoreError, acquire_custody, release_custody_hold,
        };

        let trees = super::tree::open_tree_store(&self.paths)?;
        let hold = acquire_custody(trees.custody_port(), tree_id)
            .map_err(TreeStoreError::from)
            .map_err(super::tree::record_store_error)?;
        let result = (|| {
            let tree = trees
                .load(tree_id)
                .map_err(super::tree::record_store_error)?
                .map(ProductAgentTree::reopen)
                .ok_or_else(|| "compound publication tree is unavailable".to_owned())?;
            operation(tree, hold.claim())
        })();
        if release_custody_hold(trees.custody_port(), hold).is_err() {
            tracing::warn!("could not release custody after product publication");
        }
        result
    }
}

impl SessionRecordStore for SqliteSessionStore {
    fn observe_owner(&self, session_id: &str) {
        super::directory_notice::product(&self.paths, session_id);
    }

    fn with_storage_interrupt(
        self: Arc<Self>,
        probe: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<dyn SessionRecordStore> {
        Arc::new(Self {
            storage_interrupt: Some(probe),
            ..(*self).clone()
        })
    }

    fn storage_wait_cancelled(&self) -> bool {
        self.storage_interrupt.as_ref().is_some_and(|probe| probe())
    }

    fn recover_storage(&self) -> Result<(), RecordStoreError> {
        self.with_store(super::ProductStore::recover_storage)?;
        self.storage_waiting
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn storage_outage_notice(&self) -> String {
        crate::storage_space::outage_notice(self.paths.home())
    }

    fn storage_unavailable(&self) -> bool {
        self.storage_waiting
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn storage_admission(&self) -> crate::hosted::session_store::StorageAdmission {
        if let Some(admission) = &self.storage_override {
            return admission.clone();
        }
        crate::storage_space::admission(self.paths.home())
    }

    fn emit_projected_turn_usages(
        &self,
        id: &str,
        terminals: &[crate::hosted::sessions::projector::ProjectedTurnUsage],
    ) {
        if terminals.is_empty() {
            return;
        }
        let record = self
            .with_store::<_, String>(|store| store.load_turn_attribution(id))
            .ok();
        crate::telemetry_store::emit_projected_turn_usages(&self.paths, record.as_ref(), terminals);
    }
    fn write_host_controls(
        &self,
        id: &str,
        suppress_wake: bool,
        pause: Option<crate::hosted::sessions::projector::HostPauseCause>,
    ) -> Result<(), RecordStoreError> {
        self.with_write(|store| store.write_host_controls(id, suppress_wake, pause.clone()))
    }
    fn write_root_loss_at(
        &self,
        id: &str,
        intent: crate::hosted::sessions::projector::RootLossIntent,
        expected: Option<u64>,
    ) -> Result<bool, RecordStoreError> {
        crate::store::sessions::canonical_product_session_id(id)?;
        self.with_write(|store| store.write_root_loss(id, &intent, expected))
    }
    fn load(&self, id: &str) -> Result<SessionRecord, String> {
        crate::store::sessions::canonical_product_session_id(id)?;
        self.with_store(|store| store.load(id))
    }

    fn load_admission_archived(&self, id: &str) -> Result<bool, String> {
        crate::store::sessions::canonical_product_session_id(id)?;
        self.with_store(|store| store.load_admission_archived(id))
    }

    fn load_tree_source(&self, id: &str) -> Result<Option<String>, String> {
        crate::store::sessions::canonical_product_session_id(id)?;
        self.with_store(|store| store.load_tree_source(id))
    }

    fn load_queue_head(
        &self,
        id: &str,
    ) -> Result<crate::hosted::session_store::SessionQueueHead, String> {
        crate::store::sessions::canonical_product_session_id(id)?;
        self.with_store(|store| store.load_queue_head(id))
    }

    fn save(&self, session: &mut SessionRecord) -> Result<(), RecordStoreError> {
        self.with_write(|store| store.commit(session))
    }

    fn save_submission(
        &self,
        session: &mut SessionRecord,
        submission: &Submission,
    ) -> Result<(), RecordStoreError> {
        self.with_write(|store| store.commit_submission(session, submission))
    }

    fn compound_tree_store(&self) -> Option<Arc<dyn SessionRecordStore>> {
        Some(Arc::new(self.clone()))
    }

    fn pending_switch_tree(&self, workflow: &str) -> Result<Option<String>, RecordStoreError> {
        let key = crate::orchestration::tree::ProductAgentTree::pending_epoch_key(workflow);
        self.with_store(|store| {
            let connection = store.connection.lock()?;
            let mut statement = connection
                .prepare("SELECT tree_id FROM agent_operations WHERE operation_id=?1 LIMIT 2")
                .map_err(|error| {
                    super::write_error(error, "could not locate pending switch epoch")
                })?;
            let mut rows = statement.query([&key]).map_err(|error| {
                super::write_error(error, "could not locate pending switch epoch")
            })?;
            let read_error =
                |error| super::write_error(error, "could not read pending switch epoch");
            let first = rows
                .next()
                .map_err(read_error)?
                .map(|row| row.get(0))
                .transpose()
                .map_err(read_error)?;
            if rows.next().map_err(read_error)?.is_some() {
                return Err("pending switch epoch names more than one tree".into());
            }
            Ok(first)
        })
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
        if let Some((tree, claim)) = live {
            return self.with_store(|store| {
                store.commit_projection(id, writes, views, Some((switch, tree, claim)))
            });
        }
        self.with_stored_tree(&switch.tree_id, |mut tree, claim| {
            switch.apply(&mut tree).map_err(|error| error.message)?;
            self.with_store(|store| {
                store.commit_projection(id, writes, views, Some((switch, &tree, claim)))
            })
        })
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
        if let Some((tree, claim)) = live {
            return self
                .with_store(|store| store.commit_root_batch(session, submission, tree, claim));
        }
        self.with_stored_tree(&batch.tree_id, |mut tree, claim| {
            tree.record_command(
                batch.command(&submission.command_id, &submission.canonical_command),
            )
            .map_err(|error| error.message)?;
            self.with_store(|store| store.commit_root_batch(session, submission, &tree, claim))
        })
    }

    fn discard_submission(
        &self,
        session: &mut SessionRecord,
        command_id: &str,
        pause_cause: Option<crate::hosted::sessions::projector::HostPauseCause>,
    ) -> Result<(), RecordStoreError> {
        self.with_write(|store| store.discard_submission(session, command_id, pause_cause.clone()))
    }

    fn submit_workflow_request(
        &self,
        session: &mut SessionRecord,
        request: &crate::hosted::sessions::projector::WorkflowRequest,
    ) -> Result<(), RecordStoreError> {
        self.with_write(|store| store.submit_workflow_request(session, request))
    }

    fn submit_workflow_with_epoch(
        &self,
        session: &mut SessionRecord,
        request: &crate::hosted::sessions::projector::WorkflowRequest,
        tree_id: &str,
        snapshot: &crate::orchestration::epoch::OrchestrationSnapshot,
        live: Option<(
            &crate::orchestration::tree::ProductAgentTree,
            &crate::orchestration::tree::CustodyClaim,
        )>,
    ) -> Result<(), RecordStoreError> {
        if let Some(tree) = live {
            return self.with_store(|store| store.commit_workflow(session, request, Some(tree)));
        }
        self.with_stored_tree(tree_id, |mut tree, claim| {
            tree.record_epoch_pending(&request.operation_id, snapshot)
                .map_err(|error| error.message)?;
            self.with_store(|store| store.commit_workflow(session, request, Some((&tree, claim))))
        })
    }

    fn discard_unadmitted_workflow(
        &self,
        session: &mut SessionRecord,
        operation_id: &str,
    ) -> Result<(), RecordStoreError> {
        self.with_write(|store| store.discard_unadmitted_workflow(session, operation_id))
    }

    fn withdraw_unadmitted_workflows(
        &self,
        session: &mut SessionRecord,
    ) -> Result<Vec<crate::hosted::sessions::TranscriptRow>, RecordStoreError> {
        self.with_write(|store| store.withdraw_unadmitted_workflows(session))
    }

    fn list_for_workspace(&self, workspace: &Path) -> Result<Vec<SessionRecord>, String> {
        self.with_store(|store| store.list_for_workspace(workspace))
    }

    fn load_intents(&self, id: &str) -> Result<ProductIntents, String> {
        self.with_store(|store| store.load_intents(id))
    }

    fn load_intents_without_notices(&self, id: &str) -> Result<ProductIntents, String> {
        self.with_store(|store| store.load_intents_without_notices(id))
    }

    fn load_notice_ids(&self, id: &str) -> Result<std::collections::HashSet<String>, String> {
        self.with_store(|store| store.load_notice_ids(id))
    }

    fn load_notice_keys(
        &self,
        id: &str,
        notice_ids: &[String],
    ) -> Result<Vec<(String, RowKey)>, String> {
        self.with_store(|store| store.load_notice_keys(id, notice_ids))
    }

    fn load_wake_controls(
        &self,
        id: &str,
    ) -> Result<crate::hosted::session_store::WakeControls, String> {
        self.with_store(|store| store.load_wake_controls(id))
    }

    fn load_attention_reason(
        &self,
        id: &str,
        policy: crate::hosted::runtime::ResumeAfterLoss,
    ) -> Result<Option<crate::hosted::runtime::operator_attention::AttentionReason>, String> {
        self.with_store(|store| store.load_attention_reason(id, policy))
    }

    fn submission_owner(&self, command_id: &str) -> Result<Option<String>, String> {
        self.with_store(|store| store.submission_owner(command_id))
    }

    fn load_inherited_submissions(&self, id: &str) -> Result<Vec<Submission>, String> {
        self.with_store(|store| store.load_inherited_submissions(id))
    }

    fn load_views(&self, id: &str) -> Result<Option<SessionViews>, String> {
        self.with_store(|store| store.load_views(id))
    }

    fn load_child_projection(
        &self,
        tree: &str,
        node: &str,
        locator: plakous::sessions::SessionLocator,
    ) -> Result<Option<(String, SessionViews)>, String> {
        self.with_store(|store| store.load_child_projection(tree, node, locator).map(Some))
    }

    fn child_transcript_at(
        &self,
        id: &str,
        locator: plakous::sessions::SessionLocator,
        applied: plakous::sessions::feed::FeedSeq,
    ) -> Result<Option<Vec<plakous_host_protocol::views::transcript::TranscriptItem>>, String> {
        use super::transcript_history::HistoryReader;

        HistoryReader::open(&self.paths, id)
            .and_then(|reader| {
                reader.read(&self.paths, |history| {
                    if history.locator == Some(locator) && history.applied == applied {
                        history.items(0, None).map(Some)
                    } else {
                        Ok(None)
                    }
                })
            })
            .map_err(|error| format!("could not read the selected child viewport: {error:?}"))
    }

    fn commit_child_projection(
        &self,
        id: &str,
        locator: plakous::sessions::SessionLocator,
        writes: &ViewWrites,
        state: &crate::hosted::sessions::projector::SessionViewState,
    ) -> Result<crate::hosted::sessions::projector::ChildProjectionCommit, RecordStoreError> {
        self.with_write(|store| store.commit_child_projection(id, locator, writes, state))
    }

    fn load_projected_root_turn_count(&self, id: &str) -> Result<Option<u64>, String> {
        self.with_store(|store| store.load_projected_root_turn_count(id))
    }

    fn root_line_head(&self, tree_id: &str) -> Result<Option<SessionRecord>, String> {
        self.with_store(|store| store.root_line_head(tree_id))
    }

    fn load_queue_commands(
        &self,
        id: &str,
    ) -> Result<crate::hosted::sessions::QueueCommands, String> {
        self.with_store(|store| store.load_queue_commands(id))
    }

    fn commit_projection_views(
        &self,
        id: &str,
        writes: &ViewWrites,
        views: &crate::hosted::sessions::projector::SessionViewState,
    ) -> Result<ProjectionCommit, RecordStoreError> {
        self.with_write(|store| store.commit_projection_views(id, writes, views))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
#[path = "session_records/contract_tests.rs"]
mod contract;
