//! Product submissions and their tree batches, in write-ahead order.

#[cfg(test)]
mod tests;

pub(super) async fn project_duplicate(
    sessions: &AgentSessions,
    store: &Arc<dyn SessionRecordStore>,
    product_id: &str,
    locator: plakous::sessions::SessionLocator,
    command_id: &str,
) -> Result<bool, LedgerError> {
    let views = tokio::time::timeout(
        crate::hosted::runtime::host_loop::FINAL_PROJECTION_BOUND,
        crate::hosted::runtime::projection::project_to_tail(sessions, store, product_id, locator),
    )
    .await
    .map_err(|_| {
        LedgerError::Unavailable("duplicate settlement projector pass exceeded its bound".into())
    })?
    .map_err(|error| LedgerError::Unavailable(error.to_string()))?;
    accepted_duplicate_consumed(&views, command_id)
}

fn accepted_duplicate_consumed(
    views: &crate::hosted::sessions::projector::SessionViews,
    command_id: &str,
) -> Result<bool, LedgerError> {
    crate::hosted::driver::ledger::duplicate_consumed(
        if views.state.deliveries.contains_key(command_id) {
            crate::hosted::driver::ledger::AcceptanceFact::Present
        } else {
            crate::hosted::driver::ledger::AcceptanceFact::Absent
        },
        views.state.retained_from.unwrap_or(0),
        "accepted duplicate has no acceptance fact in the unpruned feed",
    )
}

use std::sync::Arc;

use plakous::model::SessionId;
use plakous::sessions::AgentSessions;

use crate::hosted::agent_tree::{ProductAgentTree, TopologyError};
use crate::hosted::driver::ledger::{
    BatchRule, CommandIntent, CommandKind, CommandLedger, LedgerError, LedgerFuture, LedgerStep,
    Prepared, Settlement,
};
use crate::hosted::runtime::{TopologyRows, TreeWriteError};
use crate::hosted::session_store::SessionRecordStore;
use crate::hosted::sessions::projector::{Submission, SubmissionKind};
use crate::hosted::sessions::{QueueItem, ResultMailBatch, SessionRecord};
use crate::orchestration::protocol::TopologyErrorCode;

/// In-memory ports without a product transaction still exercise the ledger.
async fn record_root_batch(
    rows: &(dyn TopologyRows + Sync),
    command_id: &str,
    command: &str,
    batch: &ResultMailBatch,
) -> Result<(), TreeWriteError> {
    let command = batch.command(command_id, command);
    let record = move |tree: &mut ProductAgentTree| tree.record_command(command);
    mutate_root_batch(rows, batch, record).await
}

async fn withdraw_root_batch(
    rows: &(dyn TopologyRows + Sync),
    command_id: &str,
    batch: &ResultMailBatch,
) -> Result<(), TreeWriteError> {
    let command_id = command_id.to_owned();
    let withdraw = move |tree: &mut ProductAgentTree| {
        tree.withdraw_command(&command_id);
        Ok(())
    };
    mutate_root_batch(rows, batch, withdraw).await
}

async fn mutate_root_batch(
    rows: &(dyn TopologyRows + Sync),
    batch: &ResultMailBatch,
    work: impl FnOnce(&mut ProductAgentTree) -> Result<(), TopologyError> + Send + 'static,
) -> Result<(), TreeWriteError> {
    if let Some(runtime) = crate::hosted::topology_runtime::lookup(&batch.tree_id) {
        return Ok(runtime.mutate_then_emit_typed(false, work).await?);
    }
    let mut tree = rows
        .tree(&batch.tree_id)
        .map_err(|message| {
            TopologyError::new(TopologyErrorCode::OperationRecoveryRequired, message)
        })?
        .ok_or_else(|| {
            TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "result tree is unavailable",
            )
        })?;
    let revision = tree.revision;
    work(&mut tree)?;
    if tree.revision != revision {
        rows.save_tree(&mut tree)?;
    }
    Ok(())
}

async fn commit_live_root_batch(
    runtime: &crate::hosted::topology_runtime::ProductTopologyRuntime,
    store: Arc<dyn SessionRecordStore>,
    mut session: SessionRecord,
    submission: Submission,
    batch: ResultMailBatch,
) -> Result<SessionRecord, LedgerError> {
    let command = batch.command(&submission.command_id, &submission.canonical_command);
    runtime
        .driver()
        .publish_product(
            move |tree| tree.record_command(command),
            move |tree, claim| {
                store.save_root_batch(&mut session, &submission, &batch, Some((tree, claim)))?;
                Ok(session)
            },
        )
        .await
}

pub(super) struct RootLedger<'a> {
    rows: &'a (dyn TopologyRows + Sync),
    store: &'a dyn SessionRecordStore,
    projection_store: Option<&'a Arc<dyn SessionRecordStore>>,
    session: &'a mut SessionRecord,
    item: &'a QueueItem,
}

impl<'a> RootLedger<'a> {
    pub(super) fn new(
        rows: &'a (dyn TopologyRows + Sync),
        store: &'a dyn SessionRecordStore,
        session: &'a mut SessionRecord,
        item: &'a QueueItem,
    ) -> Self {
        Self {
            rows,
            store,
            projection_store: None,
            session,
            item,
        }
    }

    pub(super) fn with_projection(mut self, store: &'a Arc<dyn SessionRecordStore>) -> Self {
        self.projection_store = Some(store);
        self
    }
}

impl CommandLedger for RootLedger<'_> {
    fn prepare<'a>(&'a mut self, intent: CommandIntent<'a>) -> LedgerStep<'a, Prepared> {
        Box::pin(self.prepare_root(intent))
    }

    fn settle<'a>(&'a mut self, command_id: &'a str, settlement: Settlement) -> LedgerStep<'a, ()> {
        Box::pin(async move {
            match settlement {
                Settlement::Recorded => Ok(()),
                Settlement::Consumed => self
                    .store
                    .discard_submission(self.session, command_id, None)
                    .map_err(LedgerError::Store),
                Settlement::Refused { pause } => self
                    .store
                    .discard_submission(self.session, command_id, pause)
                    .map_err(LedgerError::Store),
            }
        })
    }

    fn duplicate_consumed<'a>(
        &'a self,
        sessions: &'a AgentSessions,
        session: SessionId,
        command_id: &'a str,
    ) -> LedgerFuture<'a> {
        Box::pin(async move {
            let projection_store = self.projection_store.ok_or_else(|| {
                LedgerError::Integrity("duplicate settlement requires a projection store".into())
            })?;
            let locator = self.session.plakous_locator.ok_or_else(|| {
                LedgerError::Integrity("submission has no runtime locator".into())
            })?;
            if locator.session_id() != session {
                return Err(LedgerError::Integrity(
                    "duplicate session does not match submission".into(),
                ));
            }
            project_duplicate(
                sessions,
                projection_store,
                &self.session.id,
                locator,
                command_id,
            )
            .await
        })
    }
}

impl RootLedger<'_> {
    async fn prepare_root(&mut self, intent: CommandIntent<'_>) -> Result<Prepared, LedgerError> {
        let (kind, target_turn_id) = match intent.kind {
            CommandKind::RootStart => (SubmissionKind::RootStart, None),
            CommandKind::RootSteer(turn) => (SubmissionKind::SendNowSteer, Some(turn.to_string())),
            CommandKind::HostWake | CommandKind::Resume => (SubmissionKind::HostWake, None),
            _ => {
                return Err(LedgerError::Integrity(
                    "child command passed to root ledger".into(),
                ));
            }
        };
        let batch = match intent.batch {
            BatchRule::None => None,
            BatchRule::RootResults(batch) => Some(batch),
            _ => {
                return Err(LedgerError::Integrity(
                    "child batch passed to root ledger".into(),
                ));
            }
        };
        let submission = Submission {
            command_id: intent.command_id.to_owned(),
            kind,
            queue_item_id: self.item.id.clone(),
            queue_item_revision: self.item.revision,
            target_turn_id,
            canonical_command: intent.base_text.to_owned(),
            submitted_at_ms: self.item.submitted_at_ms,
        };
        if kind == SubmissionKind::SendNowSteer {
            if batch.is_some() {
                return Err(LedgerError::Integrity(
                    "root steer cannot carry a tree batch".into(),
                ));
            }
            if self
                .session
                .queue_commands
                .pending_for(self.item)
                .is_some_and(|stored| stored != &submission)
            {
                return Err(LedgerError::Integrity(
                    "root steer differs from its stored submission".into(),
                ));
            }
            // A live steer writes in place, including an exact retry. It must
            // neither touch the session nor reject an already-pending intent.
            self.store.save_submission(self.session, &submission)?;
            return Ok(Prepared {
                prompt: intent.base_text.to_owned(),
                message_ids: Vec::new(),
                instruction: false,
            });
        }
        // Only batch preparation pre-reads and touches the record.
        let batch_preparation = batch.is_some() || kind == SubmissionKind::HostWake;
        if batch_preparation
            && self
                .store
                .load_intents(&self.session.id)
                .map_err(LedgerError::Unavailable)?
                .submission(intent.command_id)
                .is_some()
        {
            return Err(LedgerError::Integrity(
                "result delivery must reuse its existing immutable submission".into(),
            ));
        }
        let mut candidate = self.session.clone();
        if batch_preparation {
            candidate.touch();
        }
        let compound = batch
            .as_ref()
            .and_then(|batch| self.store.compound_tree_store().map(|store| (batch, store)));
        if let Some((batch, store)) = compound {
            if let Some(runtime) = crate::hosted::topology_runtime::lookup(&batch.tree_id) {
                candidate =
                    commit_live_root_batch(&runtime, store, candidate, submission, batch.clone())
                        .await?;
            } else {
                store.save_root_batch(&mut candidate, &submission, batch, None)?;
            }
        } else {
            if let Some(batch) = &batch {
                record_root_batch(self.rows, intent.command_id, intent.base_text, batch).await?;
            }
            if let Err(error) = self.store.save_submission(&mut candidate, &submission) {
                if error.refusal().is_some()
                    && let Some(batch) = &batch
                {
                    withdraw_root_batch(self.rows, intent.command_id, batch).await?;
                }
                return Err(error.into());
            }
        }
        *self.session = candidate;
        // The command is recorded: a loss notice it carries is delivered.
        if let Some(runtime) = crate::hosted::topology_runtime::lookup(
            &super::rebind::durable_tree_id(self.rows, self.session),
        ) {
            runtime.driver().confirm_loss_notice(intent.base_text);
        }
        Ok(Prepared {
            prompt: intent.base_text.to_owned(),
            message_ids: batch.map_or_else(Vec::new, |batch| batch.message_ids),
            instruction: intent.kind.is_instruction(),
        })
    }
}
