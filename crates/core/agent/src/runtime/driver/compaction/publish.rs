//! Publishing a committed compaction successor.

use crate::manifest::RuntimeContextState;
use crate::runtime::compaction::continuation::{
    with_post_compaction_note, with_turn_continuation_note,
};
use crate::runtime::compaction::fold::build_compaction_success_fold;
use crate::runtime::compaction::live::LiveCompaction;
use crate::runtime::compaction::record::compaction_operation_bound;
use crate::runtime::compaction::{CompactionCompletionError, DurableCompactionIdentity};
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::driver::Driver;
use crate::runtime::operation_record::typed::{
    CompactionClose, CompactionRequest, Operation, Phase, Publication, WorkflowPhase,
};
use crate::runtime::operation_record::{compaction_success_lifecycle, working_lifecycle};
use crate::{
    AgentError, CheckpointId, DurableOperationKind, RuntimeLifecycle, RuntimeOperationLedger,
};
use plakous_model::{CanonicalHistory, ModelResponse};
use std::sync::Arc;

impl Driver {
    /// An offline pass publishes only the final checkpoint. Prepared or
    /// completed transitions would name checkpoints that never existed.
    pub(in crate::runtime::driver) fn offline_compaction_ledger(
        &mut self,
        identity: DurableCompactionIdentity,
        request: &CompactionRequest,
        evidence: Publication,
    ) -> Result<RuntimeOperationLedger, AgentError> {
        let request = request.clone().bounded()?;
        match &evidence {
            Publication::Placeholders(publication) => compaction_operation_bound(publication)?,
            Publication::Residency(publication) => compaction_operation_bound(publication)?,
            Publication::Summary(_) => {}
        }
        // Decided and published in one commit: its one phase is the close.
        let operation = Operation::new(
            self.take_operation_id()?.0,
            &DurableOperationKind::Compaction {
                workflow_id: identity.workflow_id,
            },
            request,
            vec![Phase::Workflow(WorkflowPhase::Closed(
                CompactionClose::Published(evidence),
            ))],
        )
        .map_err(runtime_manifest_error)?;
        self.authority
            .checkpoint()
            .ledger()
            .clone()
            .append_new(operation)
            .map_err(runtime_manifest_error)
    }

    pub(super) async fn publish_compaction_success(
        &mut self,
        live: &mut LiveCompaction,
        response: &ModelResponse,
    ) -> Result<(CheckpointId, Option<u64>), CompactionCompletionError> {
        let identity = live.identity;
        let turn_id = live.turn_id();
        let checkpoint = self.authority.checkpoint();
        let source_history = checkpoint.canonical().history().clone();
        let mut fold = build_compaction_success_fold(
            &checkpoint,
            identity,
            live.operations.0,
            live.operations.1,
            &live.record,
            &live.prepared_record,
            response,
            Arc::clone(&live.runtime.model),
            &live.runtime.provider_configuration,
            live.runtime.clock.as_ref(),
            live.runtime.model_operation_timeout,
        )
        .await?;
        fold.history = with_post_compaction_note(
            fold.history,
            &source_history,
            self.post_compaction_note.as_ref(),
            || self.entry_id(),
        )
        .map_err(CompactionCompletionError::semantic)?;
        if turn_id.is_some() {
            fold.history = with_turn_continuation_note(fold.history, identity.workflow_id)
                .map_err(CompactionCompletionError::semantic)?;
        }
        // A turn-fence fold is still inside its admitted root even when every
        // operation visible in the folded ledger is already finalized.  Do
        // not infer quiescence from that ledger: the post-fold steering note
        // and resent round still belong to this turn.
        let lifecycle = match turn_id {
            Some(turn_id) => working_lifecycle(turn_id, &fold.ledger),
            None => compaction_success_lifecycle(&fold.ledger),
        }
        .map_err(CompactionCompletionError::semantic)?;
        self.publish_compacted_history(
            identity,
            lifecycle,
            fold.history,
            fold.ledger,
            fold.context,
        )
        .await
        .map_err(CompactionCompletionError::recovery)?;
        Ok((identity.success_checkpoint, fold.occupancy_tokens_after))
    }

    pub(in crate::runtime::driver) async fn publish_compacted_history(
        &mut self,
        identity: DurableCompactionIdentity,
        lifecycle: RuntimeLifecycle,
        history: CanonicalHistory,
        ledger: RuntimeOperationLedger,
        context: RuntimeContextState,
    ) -> Result<(), AgentError> {
        // Every compaction changes the request binding, invalidating the
        // old anchors and provider state.
        self.context_anchor = None;
        self.request_anchor = None;
        self.publish_checkpoint(
            identity.success_checkpoint,
            lifecycle,
            history,
            ledger,
            context,
            None,
        )
        .await?;
        // Capture the actual published successor, including continuation and
        // post-compaction notes rather than just the semantic fold's target.
        self.last_compaction_successor =
            Some(self.authority.checkpoint().canonical().history().identity());
        Ok(())
    }
}
