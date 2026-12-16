use std::collections::BTreeMap;

use plakous::sessions::feed::FeedFact;
use serde::Serialize;
use serde_json::Value;

use crate::hosted::product::{self, ProductTransaction, line_object};
use crate::hosted::sessions::projector::SubmissionKind;
use crate::orchestration::protocol::TopologyErrorCode;
use crate::orchestration::store::DoTreeStore;
use crate::orchestration::tree::hosted::HostedRunners;
use crate::orchestration::tree::{
    AgentCommand, AgentCommandKind, NodeLineId, ProductAgentTree, TreeStoreError,
};

use super::{
    ControlReply, LineControl, Submission, TopologyReply, TreeDelivery, TreeFrame, TreeRequest,
};
use crate::hosted::cloud::sql::{Database, Sql as _};
use crate::hosted::cloud::{
    Acknowledgement, Delivery, DueTimer, Envelope, Error, Expectations, LocalTimerKind, Object,
    Receipt, RevisionCodec, Settlement, Stream,
};

mod genesis;
mod navigator;
mod projection;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod topology;
mod vcs;
mod waits;

pub use genesis::{DirectoryUpdate, ForkSource};
pub use vcs::{VcsCut, VcsHost};

type Result<T> = std::result::Result<T, TreeStoreError>;
const BATCH_LIMIT: usize = 32;

/// Coordinator held only for the current Durable Object activation.
pub struct TreeCoordinator<D> {
    store: DoTreeStore<D>,
    object: Object,
    /// The paired runners Home proved, by name with each stable runner id,
    /// as the host last read them: a spawn onto another machine must name
    /// one. `None` until read pairs nothing.
    machines: std::sync::Mutex<Option<BTreeMap<String, String>>>,
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Admit one generation, rebuild timers and reconcile durable state
    /// before accepting work. A Tree wake does not imply a Line owner died.
    pub fn open(tree_id: String, database: D, now: i64) -> Result<Self> {
        let (store, object) = DoTreeStore::open_object(
            tree_id.clone(),
            database,
            format!("tree:{tree_id}"),
            RevisionCodec::initial(1),
            now,
        )?;
        let coordinator = Self {
            store,
            object,
            machines: std::sync::Mutex::new(None),
        };
        if coordinator.store.exists(&tree_id)? {
            coordinator.store.update_with(|tx, tree| {
                tree.reopen_coordinator();
                coordinator.rebuild_wait_timers(tx, tree)?;
                coordinator.rebuild_child_start_timers(tx, tree)?;
                coordinator.rebuild_vcs_timers(tx, tree, now)?;
                Ok(())
            })?;
        }
        Ok(coordinator)
    }

    /// Records the paired runners the host read from Home's proven pins,
    /// by name with each stable runner id, replacing the last read. `None`
    /// (an unread or failed read) pairs nothing, so no spawn can name
    /// another machine.
    pub fn pair_machines(&self, paired: Option<BTreeMap<String, String>>) {
        *self
            .machines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = paired;
    }

    /// The paired runners as last recorded.
    fn paired(&self) -> Option<BTreeMap<String, String>> {
        self.machines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Object admission generation (a local custody fence, not an RPC fence).
    pub fn generation(&self) -> u64 {
        self.store.generation()
    }

    /// Admitted Tree storage revision, distinct from the wire codec revision.
    pub fn schema_revision(&self) -> u64 {
        self.store.schema_revision()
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
                let delivery = protocol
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
                    .map_err(product::protocol_error)?;
                // What the frame committed may owe the runner a seal or a
                // reclamation; it is recorded in the same transaction.
                if let Some(tree) = tree.as_mut() {
                    self.settle_vcs(tx, tree, now)?;
                }
                Ok(delivery)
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
        let Ok(request) = decode::<TreeRequest>(&frame.body) else {
            return refusal(TopologyErrorCode::SchemaMismatch, "invalid Tree request");
        };
        if let TreeRequest::CreateTree(create) = request {
            if frame.stream.src != "home" {
                return refusal(TopologyErrorCode::GrantDenied, "line cannot create a tree");
            }
            return self.create(tx, tree, &create, &frame.msg_id, now);
        }
        let Some(tree) = tree.as_mut() else {
            return refusal(
                TopologyErrorCode::OperationRecoveryRequired,
                "tree genesis is not published",
            );
        };
        if frame.stream.src == "home" {
            return match request {
                TreeRequest::Submit { submission } => self.submit(tx, tree, &submission, now),
                TreeRequest::InterruptRoot { turn } => {
                    self.interrupt_root(tx, tree, turn, &frame.msg_id, now)
                }
                TreeRequest::CloseNode { caller, target } => {
                    let request = crate::orchestration::protocol::AttemptScopedRequest {
                        agent_id: target,
                        expected_attempt_id: None,
                    };
                    match self.control_nodes(
                        tx,
                        tree,
                        &caller,
                        &request,
                        &frame.msg_id,
                        true,
                        now,
                    )? {
                        Ok(_) => encode(ControlReply::Accepted),
                        Err(error) => refusal(error.code, error.message),
                    }
                }
                TreeRequest::InterruptNode { caller, target } => {
                    let request = crate::orchestration::protocol::AttemptScopedRequest {
                        agent_id: target,
                        expected_attempt_id: None,
                    };
                    match self.control_nodes(
                        tx,
                        tree,
                        &caller,
                        &request,
                        &frame.msg_id,
                        false,
                        now,
                    )? {
                        Ok(_) => encode(ControlReply::Accepted),
                        Err(error) => refusal(error.code, error.message),
                    }
                }
                TreeRequest::StopAll { caller } => {
                    self.stop_all(tx, tree, &caller, &frame.msg_id, now)
                }
                TreeRequest::Epoch { epoch } => match tree.append_epoch(*epoch) {
                    Ok(epoch) => encode(epoch),
                    Err(error) => refusal(error.code, error.message),
                },
                _ => refusal(TopologyErrorCode::GrantDenied, "Home sent a line request"),
            };
        }
        let Some(line) = frame
            .stream
            .src
            .strip_prefix("line:")
            .and_then(|line| NodeLineId::parse(line).ok())
        else {
            return refusal(TopologyErrorCode::GrantDenied, "unknown tree stream source");
        };
        let reply = match request {
            // A child's result or question, or the root going idle with
            // either unread, wakes the root.
            TreeRequest::Topology(call) => {
                let reply = self.topology(tx, tree, &line, &call, now)?;
                self.wake_root(tx, tree, now)?;
                Ok(reply)
            }
            TreeRequest::Facts(facts) => {
                let starting: Vec<&str> = facts
                    .records
                    .iter()
                    .flat_map(plakous::sessions::feed::FeedRecord::facts)
                    .filter_map(|fact| match fact {
                        FeedFact::CommandAccepted { command_id, .. }
                        | FeedFact::CommandRejected { command_id, .. } => Some(command_id.as_str()),
                        _ => None,
                    })
                    .collect();
                Self::clear_prompt_waiting(tx, tree, &starting)?;
                let reply = self.project(tx, tree, &line, &facts, now)?;
                self.wake_root(tx, tree, now)?;
                Ok(reply)
            }
            TreeRequest::SeedRefused {
                line: refusing_line,
                reason,
            } => {
                if line != refusing_line {
                    return refusal(
                        TopologyErrorCode::GrantDenied,
                        "seed refusal names another line",
                    );
                }
                self.refuse_seed(tx, tree, &line, &reason, &frame.msg_id, now)
            }
            TreeRequest::LineRefused {
                line: refusing_line,
                reason,
            } => {
                if line != refusing_line {
                    return refusal(
                        TopologyErrorCode::GrantDenied,
                        "line refusal names another line",
                    );
                }
                self.refuse_line(tx, tree, &line, &reason, &frame.msg_id, now)
            }
            TreeRequest::LineRecovered {
                line: recovered_line,
            } => {
                if line != recovered_line {
                    return refusal(
                        TopologyErrorCode::GrantDenied,
                        "line recovery names another line",
                    );
                }
                let node = tree
                    .hosted_line_node(&line)
                    .map(|node| node.agent_id.clone());
                if node.is_some_and(|node| tree.hosted_line_recovered(&node)) {
                    self.settle_waits(tx, tree, now)?;
                }
                encode(ControlReply::Accepted)
            }
            TreeRequest::QueueWithdrawn {
                line: withdrawing,
                command,
            } => {
                let owned = tree.hosted_line_node(&line).is_some_and(|node| {
                    tree.command(&command)
                        .is_some_and(|known| known.recipient == node.agent_id)
                });
                if line != withdrawing || !owned {
                    return refusal(
                        TopologyErrorCode::GrantDenied,
                        "withdrawal names another line's command",
                    );
                }
                tree.withdraw_command(&command);
                encode(ControlReply::Accepted)
            }
            TreeRequest::LineDeferred {
                line: waiting,
                command,
                reason,
            } => Self::line_deferred(tx, tree, &line, &waiting, &command, &reason),
            _ => refusal(TopologyErrorCode::GrantDenied, "Line sent a Home request"),
        }?;
        // A refusal, withdrawal or fact may have ended a prompt's wait.
        Self::clear_prompt_waiting(tx, tree, &[])?;
        Ok(reply)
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
        if matches!(
            tree.node(&node).map_err(topology_error)?.status,
            crate::orchestration::protocol::NodeStatus::Closed
                | crate::orchestration::protocol::NodeStatus::RecoveryRequired
        ) {
            return refusal(
                TopologyErrorCode::RecipientRecoveryRequired,
                "root line cannot accept submissions",
            );
        }
        if let Some(prior) =
            ProductTransaction::new(tx, tree).submission(&id, &submission.command_id)?
        {
            if prior == *submission {
                return encode(&submission.command_id);
            }
            return refusal(
                TopologyErrorCode::RequestKeyConflict,
                "command id is bound to a different submission",
            );
        }
        if plakous::agent::CommandId::new(&submission.command_id).is_err()
            || submission.queue_item_revision > i64::MAX.unsigned_abs()
            || submission.submitted_at_ms > i64::MAX.unsigned_abs()
        {
            return refusal(TopologyErrorCode::SchemaMismatch, "invalid root submission");
        }
        // A start on an idle line carries the root's unread child mail, as a
        // native root prompt did. A steer joins a running turn, and a
        // follow-up queued behind one carries none: the running turn's
        // `wait_agents` still reads that mail, and the idle wake after the
        // turn delivers what is left. The batch is acknowledged only when
        // the Line accepts the command, and a withdrawn or rejected command
        // leaves it unread for the next turn. A command the tree already
        // holds keeps the batch it was bound with.
        let (text, mail) = match tree.command(&submission.command_id) {
            Some(stored) if product::carries_submission(stored, &submission.canonical_command) => {
                (stored.text.clone(), stored.message_ids.clone())
            }
            _ if submission.kind == SubmissionKind::SendNowSteer
                || submission.target_turn_id.is_some() =>
            {
                (submission.canonical_command.clone(), Vec::new())
            }
            _ => topology::framed_mail(tree, &node, &submission.canonical_command),
        };
        let command = AgentCommand::intent(
            &submission.command_id,
            &node,
            None,
            AgentCommandKind::RootBatch,
            text,
            mail,
        );
        let known = tree.command(&command.command_id).is_some();
        tree.hosted_prune_commands();
        if let Err(error) = tree.record_command(command) {
            let code = if error.code == TopologyErrorCode::OperationRecoveryRequired {
                TopologyErrorCode::RequestKeyConflict
            } else {
                error.code
            };
            return refusal(code, error.message);
        }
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
            let protocol = self.object.bind(tx).map_err(product::protocol_error)?;
            // Dispatch on the committed outbox head, not on untrusted receipt contents.
            let head = protocol
                .pending(&receipt.stream.dst, 1)
                .map_err(product::protocol_error)?;
            if head
                .first()
                .is_some_and(|frame| frame.seq == receipt.seq && frame.body.get("op").is_some())
            {
                return protocol
                    .acknowledge(receipt, now, |_, frame, receipt| {
                        self.reconcile_control(tx, tree, frame, receipt, now)
                            .map_err(operation)
                    })
                    .map_err(product::protocol_error);
            }
            let (result, effect) = ProductTransaction::new(tx, tree).acknowledge_receipt(
                &self.object,
                receipt,
                now,
            )?;
            if let Some((effect, outcome)) = effect {
                if outcome != ControlReply::Accepted {
                    tree.withdraw_command(&effect.command.command_id);
                    // A child's Start, corrective round or follow-up is the
                    // only command that runs its attempt; once refused,
                    // nothing else would, so the attempt settles instead of
                    // waiting forever.
                    let command = &effect.command;
                    let stranded =
                        tree.node(&command.recipient)
                            .is_ok_and(|node| match command.kind {
                                AgentCommandKind::Start => {
                                    node.status
                                        == crate::orchestration::protocol::NodeStatus::Pending
                                }
                                AgentCommandKind::Corrective | AgentCommandKind::Followup => {
                                    node.attempt_id == command.attempt_id
                                        && !node.status.settles_a_wait()
                                }
                                _ => false,
                            });
                    if outcome == ControlReply::OutcomeUnknown || stranded {
                        tree.hosted_line_refused(&effect.command.recipient);
                        self.settle_waits(tx, tree, now)?;
                    }
                }
            }
            Ok(result)
        })
    }

    /// Consume due local wait timers and read due outbox heads. The RPCs
    /// must run outside the local transaction; only their receipt acks settle.
    pub fn alarm(&self, now: i64) -> Result<Vec<TreeDelivery>> {
        let timers = self
            .store
            .outbox_due(&self.object, now, BATCH_LIMIT as u32)?;
        let mut pending = Vec::new();
        for timer in timers {
            match &timer.effect {
                DueTimer::Redelivery { dst, seq } => {
                    let (ack, frames) = self.store.outbox_pending(&self.object, dst, 1)?;
                    if let Some(envelope) =
                        frames.into_iter().next().filter(|frame| frame.seq == *seq)
                    {
                        pending.push(TreeDelivery { envelope, ack });
                    }
                }
                DueTimer::Local {
                    kind: LocalTimerKind::WaitAgent,
                    key,
                } => {
                    self.expire_wait(&timer, key, now)?;
                }
                DueTimer::Local {
                    kind: LocalTimerKind::ChildStart,
                    key,
                } => pending.extend(self.dispatch_child_start(&timer, key, now)?),
                // A VCS step runs from `run_vcs`, outside this transaction.
                DueTimer::Local {
                    kind: LocalTimerKind::VcsStep,
                    ..
                } => {}
                DueTimer::Local { .. } => {
                    return Err(TreeStoreError::corrupt("unknown tree timer"));
                }
            }
        }
        Ok(pending)
    }

    /// Postpone a still-pending delivery after a transport failure.
    pub fn retry_at(&self, dst: &str, seq: i64, deadline: i64) -> Result<bool> {
        self.store
            .reschedule_redelivery(&self.object, dst, seq, deadline)
    }

    /// Time to program the platform alarm after the transaction commits.
    pub fn next_alarm(&self) -> Result<Option<i64>> {
        self.store.outbox_next_alarm(&self.object)
    }

    /// Verify that an ephemeral observation came from a bound Line.
    pub fn has_line(&self, source: &str) -> Result<bool> {
        use crate::orchestration::protocol::NodeStatus;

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
                tree.rows().hosted_line_node(&line).is_some_and(|node| {
                    node.status != NodeStatus::Closed && node.session_locator.is_some()
                })
            }))
    }

    /// Latest committed attachment baseline. An exact cursor needs no frame.
    pub fn attach(&self, node: &str, cursor: Option<u64>) -> Result<Option<TreeFrame>> {
        use crate::hosted::sessions::projector::SessionViews;
        self.store.update_with(|tx, tree| {
            let _ = tree.node(node).map_err(topology_error)?;
            if cursor == Some(tree.revision) {
                return Ok(None);
            }
            let conversation = Self::conversation(tx, tree, node)?;
            let product = ProductTransaction::new(tx, tree);
            let views = conversation
                .as_deref()
                .map(|id| product.views(id))
                .transpose()?
                .flatten();
            let intents = conversation
                .as_deref()
                .filter(|_| node == tree.root_agent_id)
                .map(|id| product.intents(id))
                .transpose()?
                .unwrap_or_default();
            let transcript = views
                .unwrap_or_else(SessionViews::empty)
                .transcript(&intents)
                .into_iter()
                .map(|(_, row)| row)
                .collect();
            let roster = tree
                .preorder_ids()
                .into_iter()
                .filter_map(|id| tree.nodes().get(&id).cloned())
                .collect();
            Ok(Some(TreeFrame {
                sequence: tree.revision,
                node: node.to_owned(),
                roster,
                transcript,
                state: tree.state,
            }))
        })
    }

    /// Render a wire viewport in the same transaction as its committed cursor.
    pub fn wire_attach(
        &self,
        node: &str,
        read: &crate::hosted::cloud::home::wire::AttachmentRead,
    ) -> Result<Option<crate::hosted::cloud::home::wire::AttachmentView>> {
        use crate::hosted::cloud::home::wire::Viewport;
        use crate::hosted::sessions::projector::SessionViews;
        use plakd_wire_types::views::transcript::TranscriptScope;
        self.store.coordinate(|tx, tree| {
            let Some(tree) = tree.as_ref() else {
                return Ok(None);
            };
            let Ok(record) = tree.node(node) else {
                return Ok(None);
            };
            let id = Self::conversation(tx, tree, node)?;
            let product = ProductTransaction::new(tx, tree);
            let views = id
                .as_deref()
                .map(|id| product.views(id))
                .transpose()?
                .flatten();
            let intents = id
                .as_deref()
                .filter(|_| node == tree.root_agent_id)
                .map(|id| product.intents(id))
                .transpose()?
                .unwrap_or_default();
            let rows: BTreeMap<_, _> = views
                .as_ref()
                .map_or_else(
                    || SessionViews::empty().transcript(&intents),
                    |view| view.transcript(&intents),
                )
                .into_iter()
                .collect();
            Viewport {
                scope: if node == tree.root_agent_id {
                    TranscriptScope::Root
                } else {
                    TranscriptScope::Agent(node.to_owned())
                },
                revision: tree.revision,
                line: record.line_id.as_ref().map(line_object),
                node_key: &format!("{}:{node}", tree.tree_id),
                active: tree.hosted_active_turn(node),
                latest: views
                    .as_ref()
                    .and_then(|view| view.state.last_root_turn.as_ref()),
                rows,
                binding: views
                    .as_ref()
                    .and_then(|view| view.state.effective_presentation.as_deref())
                    .and_then(|presentation| binding(record, presentation)),
                usage: Some(Self::session_usage(tx, tree, node)?),
            }
            .render(read)
            .map(Some)
            .map_err(|error| TreeStoreError::corrupt(error.to_string()))
        })
    }

    /// The recorded usage of `node` and every agent below it: each agent's
    /// own session ledger and last turn's timing, in tree order, and their
    /// sum.
    fn session_usage(
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        node: &str,
    ) -> Result<plakd_wire_types::v14::SessionUsageView> {
        use plakd_wire_types::v14::{AgentUsage, SessionUsageView, UsageTotals};
        let product = ProductTransaction::new(tx, tree);
        let mut within = std::collections::BTreeSet::new();
        let mut view = SessionUsageView::default();
        // Preorder lists a parent before its children.
        for id in tree.preorder_ids() {
            let below = tree.node(&id).is_ok_and(|record| {
                record
                    .parent_agent_id
                    .as_ref()
                    .is_some_and(|parent| within.contains(parent))
            });
            if id != node && !below {
                continue;
            }
            let (recorded, last_turn) = Self::conversation(tx, tree, &id)?
                .map(|session| product.view_usage(&session))
                .transpose()?
                .flatten()
                .unwrap_or_default();
            let usage = UsageTotals {
                turns: recorded.turns,
                model_calls: recorded.model_calls,
                input_tokens: recorded.input_tokens,
                cached_input_tokens: recorded.cached_input_tokens,
                output_tokens: recorded.output_tokens,
                reasoning_tokens: recorded.reasoning_tokens,
                cache_write_tokens: recorded.cache_write_tokens,
                cost_micros: recorded.cost_micros,
                costed_turns: recorded.costed_turns,
            };
            view.total.add(&usage);
            view.agents.push(AgentUsage {
                agent_id: id.clone(),
                usage,
                last_turn,
            });
            within.insert(id);
        }
        Ok(view)
    }

    /// Where `call_id` is read for a call-detail request: the root's Line
    /// with its retained tool row for the call, or one child node's Line.
    /// The root names no child, and only a node of this tree is one.
    /// `None` when the tree is gone.
    pub fn call_target(
        &self,
        agent: Option<&str>,
        call_id: &str,
    ) -> Result<Option<crate::hosted::cloud::call_detail::CallTarget>> {
        use crate::hosted::cloud::call_detail::CallTarget;
        use crate::hosted::sessions::projector::SessionViews;
        use plakd_wire_types::views::transcript::TranscriptRow;
        self.store.coordinate(|tx, tree| {
            let Some(tree) = tree.as_ref() else {
                return Ok(None);
            };
            let node = agent.unwrap_or(&tree.root_agent_id);
            let record = match tree.node(node) {
                Ok(record) if agent != Some(tree.root_agent_id.as_str()) => record,
                _ => return Ok(Some(CallTarget::not_a_child())),
            };
            let Some(line) = record.line_id.as_ref() else {
                return Ok(Some(CallTarget::no_session_yet()));
            };
            let preview = if agent.is_none() {
                let id = Self::conversation(tx, tree, node)?;
                if let Some(id) = id.as_deref() {
                    let product = ProductTransaction::new(tx, tree);
                    let views = product.views(id)?.unwrap_or_else(SessionViews::empty);
                    let intents = product.intents(id)?;
                    views
                        .transcript(&intents)
                        .into_iter()
                        .find_map(|(_, row)| match row {
                            TranscriptRow::Tool(tool) if tool.call_id == call_id => {
                                Some(Box::new(tool))
                            }
                            _ => None,
                        })
                } else {
                    None
                }
            } else {
                None
            };
            Ok(Some(CallTarget::Line {
                line: line_object(line),
                preview,
            }))
        })
    }

    /// One child's transcript for the root attachment that has it open, in
    /// the same transaction as its revision. `None` when the tree is gone
    /// or `agent` is not one of its children.
    pub fn wire_agent(
        &self,
        agent: &str,
        read: &crate::hosted::cloud::home::wire::AgentRead,
    ) -> Result<Option<crate::hosted::cloud::home::wire::AgentView>> {
        use crate::hosted::cloud::home::wire::{AgentCursor, Viewport};
        use plakd_wire_types::views::transcript::TranscriptScope;
        self.store.coordinate(|tx, tree| {
            let Some(tree) = tree.as_ref() else {
                return Ok(None);
            };
            if agent == tree.root_agent_id {
                return Ok(None);
            }
            let Ok(record) = tree.node(agent) else {
                return Ok(None);
            };
            let session = Self::conversation(tx, tree, agent)?;
            let product = ProductTransaction::new(tx, tree);
            let position = session
                .as_deref()
                .map(|id| product.view_position(id))
                .transpose()?
                .flatten();
            let at = AgentCursor {
                session: session.as_deref().unwrap_or_default(),
                cursor: position.map_or(0, |(cursor, _)| cursor),
                nested: position.map_or(0, |(_, nested)| nested),
            };
            // An agent that did not move is answered from its cursor alone.
            if let Some(unmoved) = read.unmoved(at) {
                return Ok(Some(unmoved));
            }
            let rows = session
                .as_deref()
                .map(|id| product.views(id))
                .transpose()?
                .flatten()
                .map(|view| view.rows)
                .unwrap_or_default();
            Viewport {
                scope: TranscriptScope::Agent(agent.to_owned()),
                revision: tree.revision,
                line: record.line_id.as_ref().map(line_object),
                node_key: &format!("{}:{agent}", tree.tree_id),
                active: None,
                latest: None,
                rows,
                binding: None,
                usage: None,
            }
            .render_agent(read, at)
            .map(Some)
            .map_err(|error| TreeStoreError::corrupt(error.to_string()))
        })
    }

    /// The committed tree as the navigator's `TreeView`, re-read on every
    /// call so an explicit refresh answers even when nothing changed.
    pub fn topology_view(&self) -> Result<Option<plakd_wire_types::views::TreeView>> {
        let paired = self.paired();
        self.store.coordinate(|tx, tree| {
            let Some(tree) = tree.as_ref() else {
                return Ok(None);
            };
            let session = Self::runner_name(tx, tree)?;
            let runners = HostedRunners {
                session: session.as_deref(),
                paired: paired.as_ref(),
            };
            Ok(Some(navigator::tree_view(tree, runners)))
        })
    }

    /// The exact root turn used to fence a non-attached stop at Tree admission.
    pub fn root_turn(&self) -> Result<Option<String>> {
        self.store.coordinate(|_, tree| {
            Ok(tree.as_ref().and_then(|tree| {
                tree.hosted_active_turn(&tree.root_agent_id)
                    .map(str::to_owned)
            }))
        })
    }

    /// The root's line object, for a delete that first withdraws the
    /// root's unstarted prompt.
    pub fn root_line(&self) -> Result<Option<String>> {
        self.store.coordinate(|_, tree| {
            Ok(tree.as_ref().and_then(|tree| {
                let root = tree.node(&tree.root_agent_id).ok()?;
                root.line_id.as_ref().map(line_object)
            }))
        })
    }

    /// Atomically checks that every node and root command is quiescent and, if so,
    /// enqueues `LineControl::Close` for every non-closed node line so Home can delete
    /// the session without leaving active turns or runner leases behind.
    pub fn close_for_delete(&self, now: i64) -> Result<bool> {
        self.store.coordinate(|tx, tree| {
            let Some(tree) = tree.as_ref() else {
                return Ok(true);
            };
            let busy = tree.nodes().values().any(|node| node.active_turn)
                || tree
                    .commands()
                    .values()
                    .any(|cmd| cmd.fact.is_none() && !cmd.withdrawn);
            if busy {
                return Ok(false);
            }
            for node in tree.nodes().values() {
                if node.status == crate::orchestration::protocol::NodeStatus::Closed {
                    continue;
                }
                let Some(line) = node.line_id.as_ref() else {
                    continue;
                };
                let msg_id = format!("delete-close:{}", node.agent_id);
                match self.enqueue_control(
                    tx,
                    line,
                    &msg_id,
                    Expectations::default(),
                    &LineControl::Close,
                    now,
                ) {
                    Ok(()) => {}
                    Err(error)
                        if error.kind
                            == crate::orchestration::tree::TreeStoreErrorKind::MessageIdInUse => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(true)
        })
    }

    /// The line objects of a deleted tree, once its copies and candidate
    /// pins are off its runner and every control it sent its lines,
    /// including each `LineControl::Close` from [`Self::close_for_delete`],
    /// has its receipt; `None` while either is outstanding. Called only
    /// once the deletion is committed: the first call opens the removal
    /// of what the tree holds on its runner, which `run_vcs` runs, and a
    /// runner gone for good is given up on after a bounded wait.
    pub fn lines_after_close(&self, now: i64) -> Result<Option<Vec<String>>> {
        self.store.coordinate(|tx, tree| {
            if let Some(tree) = tree.as_mut()
                && !self.teardown(tx, tree, now)?
            {
                return Ok(None);
            }
            let outstanding = tx
                .optional(
                    "SELECT dst FROM object_protocol_outbox LIMIT 1",
                    &[],
                    |_| Ok(()),
                )
                .map_err(|error| TreeStoreError::unavailable(error.to_string()))?;
            if outstanding.is_some() {
                return Ok(None);
            }
            Ok(Some(tree.as_ref().map_or_else(Vec::new, |tree| {
                tree.nodes()
                    .values()
                    .filter_map(|node| node.line_id.as_ref().map(line_object))
                    .collect()
            })))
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

/// The chrome binding of `node`, whose line presents the composition
/// `presentation`. A hosted session is addressed by its tree, so the
/// binding names no session.
fn binding(
    node: &crate::orchestration::tree::NodeRecord,
    presentation: &str,
) -> Option<plakd_wire_types::SessionObservation> {
    let composition = plakd_wire_types::CompositionSelection::parse(presentation)?;
    Some(plakd_wire_types::SessionObservation::Binding {
        session_id: None,
        account: Some(node.account.clone()),
        model: Some(node.tuple_id.clone()),
        effort: node.effort.clone(),
        extra: None,
        composition,
        protocol: plakd_wire_types::ProtocolSelection::Auto,
        effective_presentation: presentation.to_owned(),
    })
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

fn refusal(code: TopologyErrorCode, message: impl Into<String>) -> Result<Value> {
    encode(TopologyReply::Refused {
        code,
        message: message.into(),
    })
}

fn topology_error(error: crate::orchestration::tree::TopologyError) -> TreeStoreError {
    TreeStoreError::unavailable(error.message)
}
