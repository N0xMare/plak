use serde::Serialize;
use serde_json::Value;

use crate::hosted::product::{self, ProductTransaction, line_object};
use crate::orchestration::protocol::TopologyErrorCode;
use crate::orchestration::store::DoTreeStore;
use crate::orchestration::tree::{
    AgentCommand, AgentCommandKind, NodeLineId, ProductAgentTree, TreeStore, TreeStoreError,
};

use super::{
    CommandEffect, EffectOutcome, LineControl, Submission, TreeDelivery, TreeFrame, TreeRequest,
};
use crate::hosted::cloud::sql::Database;
use crate::hosted::cloud::{
    Acknowledgement, Delivery, DueTimer, Envelope, Error, Expectations, LocalTimerKind, Object,
    Receipt, RevisionCodec, Settlement, Stream,
};

mod genesis;
mod projection;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod topology;

type Result<T> = std::result::Result<T, TreeStoreError>;
const BATCH_LIMIT: usize = 32;

/// Coordinator held only for the current Durable Object activation.
pub struct TreeCoordinator<D> {
    store: DoTreeStore<D>,
    object: Object,
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Admit one generation, rebuild timers and reconcile durable state
    /// before accepting work. A Tree wake does not imply a Line owner died.
    pub fn open(tree_id: String, database: D, now: i64) -> Result<Self> {
        let (store, object) = DoTreeStore::open_object(
            tree_id.clone(),
            database,
            now.max(0).unsigned_abs(),
            format!("tree:{tree_id}"),
            RevisionCodec::initial(1),
            now,
        )?;
        let coordinator = Self { store, object };
        if coordinator.store.exists(&tree_id)? {
            coordinator.store.update_with(|tx, tree| {
                tree.reopen_coordinator();
                coordinator.rebuild_wait_timers(tx, tree)?;
                Ok(())
            })?;
        }
        Ok(coordinator)
    }

    /// Object admission generation (a local custody fence, not an RPC fence).
    pub fn generation(&self) -> u64 {
        self.store.generation()
    }

    /// Apply one stream batch in order. An error leaves earlier receipts
    /// committed and retryable under their original sequence.
    pub fn deliver(
        &self,
        stream: &Stream,
        batch: &[Envelope],
        ack: i64,
        now: i64,
    ) -> Result<Vec<Delivery>> {
        if batch.len() > BATCH_LIMIT || batch.iter().any(|frame| frame.stream != *stream) {
            return Err(TreeStoreError::corrupt("invalid tree delivery batch"));
        }
        let mut replies = Vec::with_capacity(batch.len());
        for envelope in batch {
            let delivery = self.store.coordinate(|tx, tree| {
                let protocol = self.object.bind(tx).map_err(product::protocol_error)?;
                let revision = tree.as_ref().map(|tree| tree.revision);
                protocol
                    .receive(
                        envelope,
                        ack,
                        |_, expect| {
                            Ok(expect
                                .tree_revision
                                .is_none_or(|value| Some(value) == revision))
                        },
                        |_, frame, _| self.apply(tx, tree, frame, now).map_err(operation),
                    )
                    .map_err(transition_error)
            })?;
            let stop = !matches!(delivery, Delivery::Receipt(_));
            replies.push(delivery);
            if stop {
                break;
            }
        }
        Ok(replies)
    }

    fn apply(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut Option<ProductAgentTree>,
        frame: &Envelope,
        now: i64,
    ) -> Result<Value> {
        let request: TreeRequest = decode(&frame.body)?;
        if let TreeRequest::CreateTree(create) = request {
            if frame.stream.src != "home" {
                return Err(TreeStoreError::corrupt("line cannot create a tree"));
            }
            return self.create(tx, tree, &create, &frame.msg_id, now);
        }
        let tree = tree
            .as_mut()
            .ok_or_else(|| TreeStoreError::unavailable("tree genesis is not published"))?;
        if frame.stream.src == "home" {
            return match request {
                TreeRequest::Submit { submission } => self.submit(tx, tree, &submission, now),
                TreeRequest::Epoch { epoch } => match tree.append_epoch(*epoch) {
                    Ok(epoch) => encode(epoch),
                    Err(error) => refusal(error.code, error.message),
                },
                _ => Err(TreeStoreError::corrupt("Home sent a line request")),
            };
        }
        let line = frame
            .stream
            .src
            .strip_prefix("line:")
            .ok_or_else(|| TreeStoreError::corrupt("unknown tree stream source"))?;
        let line = NodeLineId::parse(line).map_err(TreeStoreError::corrupt)?;
        match request {
            TreeRequest::Topology(call) => self.topology(tx, tree, &line, &call, now),
            TreeRequest::Facts(facts) => self.project(tx, tree, &line, &facts, now),
            _ => Err(TreeStoreError::corrupt("Line sent a Home request")),
        }
    }

    fn submit(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        submission: &Submission,
        now: i64,
    ) -> Result<Value> {
        let id = ProductTransaction::new(tx, tree).root_session_id()?;
        let node = tree.root_agent_id.clone();
        let command = AgentCommand::intent(
            &submission.command_id,
            &node,
            None,
            AgentCommandKind::RootBatch,
            &submission.canonical_command,
            Vec::new(),
        );
        let known = tree.command(&command.command_id).is_some();
        tree.record_command(command).map_err(topology_error)?;
        let product = ProductTransaction::new(tx, tree);
        product.submit(&id, submission)?;
        if !known
            && tree
                .node(&node)
                .map_err(topology_error)?
                .session_locator
                .is_some()
        {
            let effect = product.command_effect(&submission.command_id, Some(&id))?;
            product.enqueue_effect(&self.object, &effect, now)?;
        }
        encode(&submission.command_id)
    }

    /// Reconcile the exact outbox head and its product effect receipt in
    /// one publication. A fenced command is never queued again.
    pub fn acknowledge(&self, receipt: &Receipt, now: i64) -> Result<Acknowledgement> {
        self.store.update_with(|tx, tree| {
            self.object
                .bind(tx)
                .map_err(product::protocol_error)?
                .acknowledge(receipt, now, |_, frame, receipt| {
                    self.reconcile(tx, tree, frame, receipt, now)
                        .map_err(operation)
                })
                .map_err(transition_error)
        })
    }

    fn reconcile(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        frame: &Envelope,
        receipt: &Receipt,
        now: i64,
    ) -> Result<()> {
        if frame.body.get("op").is_some() {
            return self.reconcile_control(tx, tree, frame, receipt, now);
        }
        let effect: CommandEffect = decode(&frame.body)?;
        let outcome = match &receipt.settlement {
            Settlement::Applied(body) => decode(body)?,
            Settlement::Fenced => EffectOutcome::Rejected,
            Settlement::AlreadyApplied => {
                return Err(TreeStoreError::corrupt("missing original line receipt"));
            }
        };
        ProductTransaction::new(tx, tree).acknowledge_effect(&effect, &receipt.msg_id, outcome)?;
        if matches!(receipt.settlement, Settlement::Fenced) {
            tree.withdraw_command(&effect.command.command_id);
            if effect.command.kind == AgentCommandKind::Start {
                tree.hosted_line_refused(&effect.command.recipient);
                self.settle_waits(tx, tree, now)?;
            }
        }
        Ok(())
    }

    /// Consume due local wait timers and read due outbox heads. The RPCs
    /// must run outside the local transaction; only their receipt acks settle.
    pub fn alarm(&self, now: i64) -> Result<Vec<TreeDelivery>> {
        let timers = self.store.with_outbox(&self.object, |protocol| {
            protocol.due_timers(now, BATCH_LIMIT as u32)
        })?;
        let mut pending = Vec::new();
        for timer in timers {
            match &timer.effect {
                DueTimer::Redelivery { dst, seq } => {
                    if let Some(delivery) = self.store.with_outbox(&self.object, |protocol| {
                        let ack = protocol.ack_watermark(dst)?;
                        Ok(protocol
                            .pending(dst, 1)?
                            .into_iter()
                            .next()
                            .filter(|frame| frame.seq == *seq)
                            .map(|envelope| TreeDelivery { envelope, ack }))
                    })? {
                        pending.push(delivery);
                    }
                }
                DueTimer::Local {
                    kind: LocalTimerKind::WaitAgent,
                    key,
                } => {
                    self.expire_wait(&timer, key, now)?;
                }
                DueTimer::Local { .. } => {
                    return Err(TreeStoreError::corrupt("unknown tree timer"));
                }
            }
        }
        Ok(pending)
    }

    /// Postpone a still-pending delivery after a transport failure.
    pub fn retry_at(&self, dst: &str, seq: i64, deadline: i64) -> Result<bool> {
        self.store.with_outbox(&self.object, |protocol| {
            protocol.retry_at(dst, seq, deadline)
        })
    }

    /// Time to program the platform alarm after the transaction commits.
    #[allow(
        clippy::redundant_closure_for_method_calls,
        reason = "the method item cannot bind the database transaction lifetime"
    )]
    pub fn next_alarm(&self) -> Result<Option<i64>> {
        self.store
            .with_outbox(&self.object, |protocol| protocol.next_alarm())
    }

    /// Verify that an ephemeral observation came from a bound Line.
    pub fn has_line(&self, source: &str) -> Result<bool> {
        let Some(line) = source
            .strip_prefix("line:")
            .and_then(|value| NodeLineId::parse(value).ok())
        else {
            return Ok(false);
        };
        Ok(self
            .store
            .load(&self.store.claim().tree_id)?
            .is_some_and(|tree| {
                tree.rows()
                    .hosted_line_node(&line)
                    .is_some_and(|node| node.session_locator.is_some())
            }))
    }

    /// Latest committed attachment baseline. An exact cursor needs no frame.
    pub fn attach(&self, node: &str, cursor: Option<u64>) -> Result<Option<TreeFrame>> {
        self.store.update_with(|tx, tree| {
            let _ = tree.node(node).map_err(topology_error)?;
            if cursor == Some(tree.revision) {
                return Ok(None);
            }
            let conversation = Self::conversation(tx, tree, node)?;
            let views = conversation
                .map(|id| ProductTransaction::new(tx, tree).views(&id))
                .transpose()?
                .flatten();
            let roster = tree
                .preorder_ids()
                .into_iter()
                .filter_map(|id| tree.nodes().get(&id).cloned())
                .collect();
            Ok(Some(TreeFrame {
                sequence: tree.revision,
                node: node.to_owned(),
                roster,
                transcript: views
                    .into_iter()
                    .flat_map(|view| view.rows.into_values())
                    .collect(),
                state: tree.state,
            }))
        })
    }

    fn enqueue_control(
        &self,
        tx: &D::Tx<'_>,
        line: &NodeLineId,
        id: &str,
        expect: Expectations,
        control: &LineControl,
        now: i64,
    ) -> Result<()> {
        self.object
            .bind(tx)
            .and_then(|protocol| {
                protocol.enqueue(&line_object(line), id, expect, now, |_| {
                    Ok(serde_json::to_value(control)?)
                })
            })
            .map_err(product::protocol_error)?;
        Ok(())
    }
}

fn encode(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

fn decode<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

fn operation(error: TreeStoreError) -> Error {
    Error::Operation(Box::new(error))
}

fn transition_error(error: Error) -> TreeStoreError {
    match error {
        Error::Operation(error) => match error.downcast::<TreeStoreError>() {
            Ok(error) => *error,
            Err(error) => product::protocol_error(Error::Operation(error)),
        },
        error => product::protocol_error(error),
    }
}

fn refusal(code: TopologyErrorCode, message: String) -> Result<Value> {
    encode(serde_json::json!({ "code": code, "message": message }))
}

fn topology_error(error: crate::orchestration::tree::TopologyError) -> TreeStoreError {
    TreeStoreError::unavailable(error.message)
}
