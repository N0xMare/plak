use std::collections::BTreeMap;

use plakous::sessions::feed::FeedFact;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hosted::product::line_object;
use crate::hosted::sessions::projector::{SessionViews, SubmissionKind, ViewWrites, append_notice};
use crate::hosted::sessions::{NoticeScope, TranscriptRow};
use crate::orchestration::protocol::TopologyErrorCode;
use crate::orchestration::store::{DoTreeStore, is_deleted_refused};
use crate::orchestration::tree::hosted::HostedRunners;
use crate::orchestration::tree::{
    AgentCommand, AgentCommandKind, NodeLineId, PersistedTree, ProductAgentTree, TreeStoreError,
};

use super::{
    ControlReply, FactsGap, LineControl, Submission, TopologyReply, TreeDelivery, TreeFrame,
    TreeRequest,
};
use crate::hosted::cloud::redelivery::{self, RedeliveryTable};
use crate::hosted::cloud::sql::{Bind, Database, Sql as _, sql_i64};
use crate::hosted::cloud::{
    Acknowledgement, Delivery, DueTimer, Envelope, Error, Expectations, LocalTimerKind, Object,
    Receipt, RevisionCodec, Settlement, Stream,
};

mod account;
mod clone;
mod genesis;
mod navigator;
mod projection;
mod rows;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod topology;
mod user_mail;
mod vcs;
mod waits;

pub use genesis::{DirectoryUpdate, ForkSource};
pub use vcs::VcsHost;

/// One committed node row returned by [`TreeCoordinator::process_targets`],
/// including nodes that have no Line yet.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessTarget {
    /// Agent identifier within the tree.
    pub agent_id: String,
    /// Parent agent identifier, or `None` for the root node.
    pub parent_agent_id: Option<String>,
    /// Runner machine identifier where the node is placed, if any.
    pub runner_id: Option<String>,
    /// Node line identifier if a session head has been recorded.
    pub line_id: Option<String>,
}

type Result<T> = std::result::Result<T, TreeStoreError>;
const BATCH_LIMIT: usize = 32;
/// The tree object's wire revision.
const TREE_REVISION: u32 = 1;
/// The identity prefix of a line's session notices; the rest is the SHA-256
/// of the message ID and the text, so one message posts each text once.
const LINE_NOTICE: &str = "plak:line-notice:";
/// The redelivery-failure destination key for directory publications to Home.
const PUBLICATION_DST: &str = "home";

/// A directory snapshot revision Home has not acknowledged yet and when the
/// alarm should next publish it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OwedPublication {
    /// Directory revision owed to Home.
    pub revision: u64,
    /// Unix timestamp in milliseconds when the alarm should next publish it.
    pub due_at: i64,
}

/// Read-only check of whether a refused older-revision tree was already marked
/// for deletion before the deploy, so its alarm can finish erasing it without
/// writing to the refused store.
pub fn refused_forgetting<D: Database>(database: &D) -> Result<bool> {
    is_deleted_refused(database)
}

/// What a tree whose store [`TreeCoordinator::open`] refused as
/// [`TreeStoreErrorKind::OlderRevision`] answers each delivery, having
/// written nothing: fenced, so its sender settles the message instead of
/// retrying it forever.
///
/// [`TreeStoreErrorKind::OlderRevision`]: crate::orchestration::tree::TreeStoreErrorKind::OlderRevision
#[must_use]
pub fn refused_delivery(envelope: &Envelope) -> Delivery {
    crate::hosted::cloud::protocol::fenced_delivery(envelope, TREE_REVISION)
}

/// Whether a tree has a sub-agent's line recover before its next message. A
/// line from before `LineControl::Recover` refuses it, so a rollout first
/// deploys a build with this off, and one with it on once every line can take
/// it.
const SENDS_RECOVER: bool = true;

/// Coordinator held only for the current Durable Object activation.
pub struct TreeCoordinator<D> {
    store: DoTreeStore<D>,
    object: Object,
    /// The paired runners Home proved, by name with each stable runner id,
    /// as the host last read them: a spawn onto another machine must name
    /// one. `None` until read pairs nothing.
    machines: std::sync::Mutex<Option<BTreeMap<String, String>>>,
    /// [`SENDS_RECOVER`], which a test can turn off.
    sends_recover: bool,
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Admit one generation, rebuild timers and reconcile durable state
    /// before accepting work. A Tree wake does not imply a Line owner died.
    pub fn open(tree_id: String, database: D, now: i64) -> Result<Self> {
        let (store, object) = DoTreeStore::open_object(
            tree_id.clone(),
            database,
            format!("tree:{tree_id}"),
            RevisionCodec::initial(TREE_REVISION),
            now,
        )?;
        let coordinator = Self {
            store,
            object,
            machines: std::sync::Mutex::new(None),
            sends_recover: SENDS_RECOVER,
        };
        if coordinator.store.exists(&tree_id)? {
            coordinator.store.update_with(|tx, tree| {
                tree.reopen_coordinator();
                // An older host kept no word of these refusals.
                for command in rows::refused_starts(tx, tree)? {
                    tree.hosted_command_refused(&command);
                }
                // A build that sends no recovery left the user's mail behind
                // such a start.
                if coordinator.sends_recover {
                    coordinator.deliver_user_mail(tx, tree, now)?;
                }
                coordinator.rebuild_wait_timers(tx, tree)?;
                coordinator.rebuild_child_start_timers(tx, tree)?;
                coordinator.rebuild_vcs_timers(tx, tree, now)?;
                coordinator.rebuild_account_timers(tx, tree)?;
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

    /// The stable tree identifier.
    #[must_use]
    pub fn tree_id(&self) -> &str {
        self.store.tree_id()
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
            let delivery = self.store.coordinate_if_applied(|tx, baseline, tree| {
                let protocol = self.object.bind(tx)?;
                let revision = baseline.map(|tree| tree.rows().revision);
                let delivery = protocol.receive(
                    envelope,
                    ack,
                    |_, expect| {
                        Ok(expect
                            .tree_revision
                            .is_none_or(|value| Some(value) == revision))
                    },
                    |_, frame, _| {
                        *tree = baseline.map(|old| old.rows().clone());
                        self.apply(tx, tree, frame, now).map_err(operation)
                    },
                )?;
                // What the frame committed may owe the runner a seal or a
                // reclamation; it is recorded in the same transaction.
                if let Some(tree) = tree.as_mut() {
                    self.settle_vcs(tx, tree, now)?;
                    self.deliver_user_mail(tx, tree, now)?;
                    self.settle_root_account(tx, tree, now)?;
                    date_refusal(tx, baseline, tree, now)?;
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
            let close = matches!(request, TreeRequest::CloseNode { .. });
            return match request {
                TreeRequest::Submit { submission } => self.submit(tx, tree, &submission, now),
                TreeRequest::InterruptRoot { turn } => {
                    self.interrupt_root(tx, tree, turn, &frame.msg_id, now)
                }
                TreeRequest::CloseNode { caller, target }
                | TreeRequest::InterruptNode { caller, target } => {
                    let ids = match tree.hosted_control_scope(&caller, &target, close) {
                        Ok(ids) => ids,
                        Err(error) => return refusal(error.code, error.message),
                    };
                    self.apply_control_ids(tx, tree, &ids, &frame.msg_id, close, now)?;
                    encode(ControlReply::Accepted)
                }
                TreeRequest::StopAll { caller } => {
                    self.stop_all(tx, tree, &caller, &frame.msg_id, now)
                }
                TreeRequest::MessageNode {
                    target,
                    text,
                    sent_at_ms,
                } => Self::message_node(tx, tree, &target, &text, sent_at_ms),
                TreeRequest::RootAccount(request) => self.root_account(tx, tree, request, now),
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
                self.finish_move(tx, tree, &line, &facts, now)?;
                if !facts.notices.is_empty() {
                    self.post_line_notices(tx, tree, &line, &frame.msg_id, &facts.notices)?;
                    if facts.records.is_empty()
                        && facts.cell_answers.is_empty()
                        && facts.nested_calls.is_empty()
                    {
                        return encode(ControlReply::Accepted);
                    }
                }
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
                reseed,
                unrecoverable,
            } => {
                if line != refusing_line {
                    return refusal(
                        TopologyErrorCode::GrantDenied,
                        "line refusal names another line",
                    );
                }
                self.refuse_line(
                    tx,
                    tree,
                    &line,
                    &reason,
                    reseed,
                    unrecoverable,
                    &frame.msg_id,
                    now,
                )
            }
            TreeRequest::LineRecovered {
                line: recovered_line,
                attempt,
            } => {
                if line != recovered_line {
                    return refusal(
                        TopologyErrorCode::GrantDenied,
                        "line recovery names another line",
                    );
                }
                let node = tree.hosted_line_node(&line);
                let Some(node) = node.map(|node| node.agent_id.clone()) else {
                    return encode(ControlReply::Accepted);
                };
                if node != tree.root_agent_id {
                    let attempt = attempt.as_ref();
                    self.start_recovered(tx, tree, &node, attempt, &frame.msg_id, now)?;
                    return encode(ControlReply::Accepted);
                }
                if tree.hosted_line_recovered(&node) {
                    self.settle_waits(tx, tree, now)?;
                }
                encode(FactsGap {
                    resend_after: Self::projected(tx, tree, &node)?,
                })
            }
            TreeRequest::QueueWithdrawn {
                line: withdrawing,
                command,
            } => {
                if Self::line_command_node(tree, &line, &withdrawing, &command).is_none() {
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
                login,
            } => {
                let row = TranscriptRow::prompt_waiting(&reason, login);
                Self::line_deferred(tx, tree, &line, &waiting, &command, row)
            }
            TreeRequest::LimitReset { turn, resets_at } => {
                self.limit_reset(tx, tree, &line, turn, resets_at)
            }
            TreeRequest::HeldInput { move_no, input } => {
                self.hand_over(tx, tree, &line, move_no, input, now)
            }
            TreeRequest::LineHeld { move_no, outcome } => {
                self.line_held(tx, tree, &line, move_no, outcome, now)
            }
            _ => refusal(TopologyErrorCode::GrantDenied, "Line sent a Home request"),
        }?;
        // A refusal, withdrawal or fact may have ended a prompt's wait.
        Self::clear_prompt_waiting(tx, tree, &[])?;
        Ok(reply)
    }

    /// Posts the warnings of `line`'s session, once each per message
    /// `msg_id`: a redelivered page finds its notices posted. The root's are
    /// operator notices. A sub-agent has no session row to hold those, so its
    /// own are rows of its transcript, and the message's receipt alone keeps a
    /// redelivered page from posting them again.
    fn post_line_notices(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        msg_id: &str,
        notices: &[String],
    ) -> Result<()> {
        let Some(node) = tree.hosted_line_node(line).cloned() else {
            return Ok(());
        };
        let warning = |text: &String| TranscriptRow::warning(NoticeScope::Session, text.clone());
        let Some(session) = Self::conversation(tx, tree, &node.agent_id)? else {
            // A line can warn before the tree has the answer that it was
            // created, also when the child was stopped since. The page then
            // comes again. A refused creation leaves no transcript to warn in.
            let creation = format!("create:{line}");
            let pending = self.object.bind(tx)?.pending(&line_object(line), 1)?;
            return if pending.iter().any(|frame| frame.msg_id == creation) {
                Err(TreeStoreError::unavailable(
                    "the line's creation is not settled",
                ))
            } else {
                Ok(())
            };
        };
        if node.agent_id == tree.root_agent_id {
            let mut posted = rows::notice_ids(tx, &session, LINE_NOTICE)?;
            for text in notices {
                let digest = <sha2::Sha256 as sha2::Digest>::digest(
                    [msg_id.as_bytes(), &[0], text.as_bytes()].concat(),
                );
                let id = format!("{LINE_NOTICE}{}", plakous::tools::runner::hex(&digest));
                if !posted.contains(&id) {
                    posted.push(id.clone());
                    rows::post_notice(tx, &session, Some(id), warning(text))?;
                    tree.hosted_transcript_changed();
                }
            }
            return Ok(());
        }
        let mut views = rows::views(tx, &session)?.unwrap_or_else(SessionViews::empty);
        let mut writes = ViewWrites::new(views.cursor);
        for (at, text) in notices.iter().enumerate() {
            if !notices[..at].contains(text) {
                append_notice(&mut views, warning(text), &mut writes);
            }
        }
        rows::save_views(tx, &session, &node, &writes, &views, true)?;
        tree.hosted_transcript_changed();
        Ok(())
    }

    /// Whether the root is held in `RecoveryRequired` from a prior
    /// incompatible-build refusal that still offered `RecoverSession` (e.g.
    /// from a build before automatic quiescent re-seeding), so a fresh prompt
    /// should trigger the authoritative quiescent export check and in-place
    /// continuation instead of dead-ending.
    fn can_reseed_prior_incompatible_refusal(
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        session: &str,
    ) -> Result<bool> {
        let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
        if root.status != crate::orchestration::protocol::NodeStatus::RecoveryRequired
            || root.line_id.is_none()
            || root.session_locator.is_none()
            || account::moving(tree)?
        {
            return Ok(false);
        }
        let cursor = rows::view_state(tx, session)?.map_or(0, |(cursor, _)| cursor.get());
        if cursor == 0 {
            return Ok(false);
        }
        let latest = rows::notices(tx, session, "plak:host-notice:")?
            .into_iter()
            .rev()
            .find_map(|notice| match notice.row {
                TranscriptRow::Notice(row)
                    if row.scope == NoticeScope::Turn
                        && row.tone == plakd_wire_types::views::transcript::NoticeTone::Error =>
                {
                    Some((notice.anchor, row))
                }
                _ => None,
            });
        Ok(latest.is_some_and(|(anchor, row)| {
            anchor == cursor
                && row.remedy
                    == Some(plakd_wire_types::notice_remedy::NoticeRemedy::RecoverSession {})
                && row.text.contains("was created by an incompatible build")
        }))
    }

    fn submit(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        submission: &Submission,
        now: i64,
    ) -> Result<Value> {
        let id = rows::root_session_id(tx, tree)?;
        let node = tree.root_agent_id.clone();
        let status = tree.node(&node).map_err(topology_error)?.status;
        let mut reseed_prior = false;
        if matches!(
            status,
            crate::orchestration::protocol::NodeStatus::Closed
                | crate::orchestration::protocol::NodeStatus::RecoveryRequired
        ) {
            let upgrading = status == crate::orchestration::protocol::NodeStatus::RecoveryRequired
                && submission.kind == SubmissionKind::RootStart
                && account::upgrading(tree)?;
            if !upgrading {
                reseed_prior = status
                    == crate::orchestration::protocol::NodeStatus::RecoveryRequired
                    && submission.kind == SubmissionKind::RootStart
                    && Self::can_reseed_prior_incompatible_refusal(tx, tree, &id)?;
                if !reseed_prior {
                    return refusal(
                        TopologyErrorCode::RecipientRecoveryRequired,
                        "root line cannot accept submissions",
                    );
                }
            }
        }
        if let Some(prior) = rows::submission(tx, &id, &submission.command_id)? {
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
            Some(stored) if rows::carries_submission(stored, &submission.canonical_command) => {
                (stored.text.clone(), stored.message_ids.clone())
            }
            _ if submission.kind == SubmissionKind::SendNowSteer
                || submission.target_turn_id.is_some() =>
            {
                (submission.canonical_command.clone(), Vec::new())
            }
            _ => topology::framed_mail(tree, &node, &submission.canonical_command, None),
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

        rows::submit(tx, &id, submission)?;
        self.prompted(tx, tree, submission)?;
        if !known && reseed_prior {
            self.start_upgrade_move(tx, tree, true, now)?;
        }
        if !known
            && tree
                .node(&node)
                .map_err(topology_error)?
                .session_locator
                .is_some()
            && !account::keep_for_move(tree, &submission.command_id)?
        {
            let effect = rows::command_effect(tx, tree, &submission.command_id)?;
            rows::enqueue_effect(tx, &self.object, &effect, now)?;
        }
        encode(&submission.command_id)
    }

    /// Reconcile the exact outbox head and its product effect receipt in
    /// one publication. A fenced command is never queued again.
    pub fn acknowledge(&self, receipt: &Receipt, now: i64) -> Result<Acknowledgement> {
        self.store.coordinate_if_applied(|tx, baseline, draft| {
            let baseline = baseline
                .ok_or_else(|| TreeStoreError::unavailable("tree genesis is not published"))?;
            let protocol = self.object.bind(tx)?;
            let ack = protocol.acknowledge(receipt, now, |_, frame, receipt| {
                let tree = draft.get_or_insert_with(|| baseline.rows().clone());
                if frame.body.get("op").is_some() {
                    return self
                        .reconcile_control(tx, tree, frame, receipt, now)
                        .map_err(operation);
                }
                let (effect, outcome) =
                    rows::settle_effect(tx, tree, frame, receipt).map_err(operation)?;
                if outcome != ControlReply::Accepted {
                    // Its refusal says more than that it waits.
                    let ended = [effect.command.command_id.as_str()];
                    Self::clear_prompt_waiting(tx, tree, &ended).map_err(operation)?;
                    let withdrawn = tree.withdraw_command(&effect.command.command_id);
                    // The client was told its prompt is accepted, and no
                    // feed fact will name a command the line refused.
                    if withdrawn && let Some(root) = &effect.root {
                        let command = &effect.command.command_id;
                        Self::refuse_root_command(tx, tree, command, root, outcome, receipt)
                            .map_err(operation)?;
                    }
                    if outcome == ControlReply::OutcomeUnknown
                        || tree.hosted_stranded(&effect.command)
                    {
                        tree.hosted_line_refused(&effect.command.recipient);
                        self.settle_waits(tx, tree, now).map_err(operation)?;
                    }
                    // No feed fact will name it, and without one its attempt
                    // looks as if it could still start.
                    if outcome == ControlReply::Rejected && effect.root.is_none() {
                        tree.hosted_command_refused(&effect.command.command_id);
                        // Mail that came meanwhile waits for it no longer.
                        // Without a recovery its start would be refused too.
                        if self.sends_recover {
                            self.deliver_user_mail(tx, tree, now).map_err(operation)?;
                        }
                    }
                }
                Ok(())
            })?;
            if let Some(tree) = draft.as_mut() {
                self.settle_root_account(tx, tree, now)?;
                date_refusal(tx, Some(baseline), tree, now)?;
            }
            if ack == Acknowledgement::Settled {
                redelivery::clear_failure(tx, RedeliveryTable::Tree, &receipt.stream.dst)?;
            }
            Ok(ack)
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
                DueTimer::Local {
                    kind: LocalTimerKind::LimitReset,
                    key,
                } => self.account_timer(&timer, key, now)?,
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
            .read_with(|tx| Ok(self.object.bind(tx)?.retry_at(dst, seq, deadline)?))
    }

    /// Counts one failed redelivery to `dst` and returns the consecutive failure count.
    pub fn delivery_failed(&self, dst: &str) -> Result<u32> {
        self.store
            .read_with(|tx| Ok(redelivery::record_failure(tx, RedeliveryTable::Tree, dst)?))
    }

    /// Clears `dst`'s consecutive redelivery failure count after a settled delivery.
    pub fn delivery_settled(&self, dst: &str) -> Result<()> {
        self.store
            .read_with(|tx| Ok(redelivery::clear_failure(tx, RedeliveryTable::Tree, dst)?))
    }

    /// Every destination's consecutive redelivery failure count.
    pub fn redelivery_failure_counts(&self) -> Result<BTreeMap<String, u32>> {
        self.store
            .read_with(|tx| Ok(redelivery::failure_counts(tx, RedeliveryTable::Tree)?))
    }

    /// Marks this tree as deleted once Home commits deletion, so its alarm
    /// finishes erasing its lines and then itself.
    pub fn mark_forgetting(&self) -> Result<()> {
        self.store.mark_deleted()
    }

    /// Whether this tree was marked deleted and is waiting to erase itself.
    pub fn forgetting(&self) -> Result<bool> {
        self.store.is_deleted()
    }

    /// Records that directory `revision` is owed to Home by `due_at`.
    /// When `failed` is true, sets the backoff deadline to `due_at`; otherwise
    /// a newer revision is owed no later than `due_at`. Returns `true` if stored
    /// state changed.
    pub fn owe_publication(&self, revision: u64, due_at: i64, failed: bool) -> Result<bool> {
        self.store.read_with(|tx| {
            let current = owed_publication_in(tx)?;
            if !failed && current.is_some_and(|owed| owed.revision >= revision) {
                return Ok(false);
            }
            let next = OwedPublication {
                revision: current.map_or(revision, |owed| owed.revision.max(revision)),
                due_at: if failed {
                    due_at
                } else {
                    current.map_or(due_at, |owed| owed.due_at.min(due_at))
                },
            };
            if current == Some(next) {
                return Ok(false);
            }
            tx.run(
                "INSERT INTO tree_publication_owed(singleton,revision,due_at) VALUES(1,?1,?2)
                 ON CONFLICT(singleton) DO UPDATE SET revision=excluded.revision,due_at=excluded.due_at",
                &[Bind::U64(next.revision), Bind::I64(next.due_at)],
            )?;
            Ok(true)
        })
    }

    /// Marks any owed directory publication at or below `revision` as paid and
    /// clears Home publication redelivery failures atomically. Returns `true`
    /// when a stored debt was cleared.
    pub fn paid_publication(&self, revision: u64) -> Result<bool> {
        self.store.read_with(|tx| {
            let Some(owed) = owed_publication_in(tx)? else {
                return Ok(false);
            };
            if owed.revision > revision {
                return Ok(false);
            }
            tx.run("DELETE FROM tree_publication_owed WHERE singleton=1", &[])?;
            redelivery::clear_failure(tx, RedeliveryTable::Tree, PUBLICATION_DST)?;
            Ok(true)
        })
    }

    /// The currently owed directory publication, if any.
    pub fn owed_publication(&self) -> Result<Option<OwedPublication>> {
        self.store.read_with(|tx| owed_publication_in(tx))
    }

    /// Time to program the platform alarm after the transaction commits,
    /// folding in any owed directory publication deadline.
    pub fn next_alarm(&self) -> Result<Option<i64>> {
        self.store.read_with(|tx| {
            let protocol = self.object.bind(tx)?.next_alarm()?;
            let owed = owed_publication_in(tx)?.map(|owed| owed.due_at);
            Ok(match (protocol, owed) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            })
        })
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
        self.store.inspect(|_, tree| {
            Ok(tree
                .and_then(|tree| tree.hosted_line_node(&line))
                .is_some_and(|node| {
                    node.status != NodeStatus::Closed && node.session_locator.is_some()
                }))
        })
    }

    /// Attachments need the visible rows and summary, not the command journal
    /// or the projector's call, process and open-turn indexes.
    fn attachment(tx: &D::Tx<'_>, tree: &ProductAgentTree, node: &str) -> Result<SessionViews> {
        let Some(id) = Self::conversation(tx, tree, node)? else {
            return Ok(SessionViews::empty());
        };
        let views = match rows::view_state(tx, &id)? {
            Some((cursor, state)) => {
                let (rows, origins) = rows::transcript(tx, &id)?;
                SessionViews {
                    cursor,
                    state,
                    rows,
                    origins,
                }
            }
            None => SessionViews::empty(),
        };
        let notices = if node == tree.root_agent_id {
            rows::notices(tx, &id, "")?
        } else {
            Vec::new()
        };
        Ok(views.transcript(notices))
    }

    /// Latest committed attachment baseline. An exact cursor needs no frame.
    pub fn attach(&self, node: &str, cursor: Option<u64>) -> Result<Option<TreeFrame>> {
        self.store.inspect(|tx, tree| {
            let tree =
                tree.ok_or_else(|| TreeStoreError::unavailable("tree genesis is not published"))?;
            tree.node(node).map_err(topology_error)?;
            if cursor == Some(tree.revision) {
                return Ok(None);
            }
            let transcript = Self::attachment(tx, tree, node)?
                .rows
                .into_values()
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
        use crate::hosted::cloud::home::wire::{HistoryRead, Viewport};
        use plakd_wire_types::views::transcript::TranscriptScope;
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
                return Ok(None);
            };
            let Ok(record) = tree.node(node) else {
                return Ok(None);
            };
            let history = read.history();
            let session = Self::conversation(tx, tree, node)?;
            let active = tree.hosted_active_turn(node);
            let position = Self::position(tx, record, session.as_deref(), active)?;
            let baseline = read.needs_baseline(&position);
            let SessionViews {
                cursor,
                state,
                rows,
                origins,
            } = if baseline || matches!(history, Some(HistoryRead::Older { .. })) {
                Self::attachment(tx, tree, node)?
            } else {
                let mut views = SessionViews::empty();
                if let Some(id) = session {
                    if let Some((_, state)) = rows::view_state(tx, &id)? {
                        views.state = state;
                    }
                    if let Some(HistoryRead::Row { row, .. }) = history
                        && let Some(body) = rows::transcript_row(
                            tx,
                            &id,
                            *row,
                            node == tree.root_agent_id,
                            views.state.truncated,
                        )?
                    {
                        views.rows.insert(*row, body);
                    }
                }
                views
            };
            let root_account =
                if history.is_none() && read.root_account() && node == tree.root_agent_id {
                    account::view(tree, &state)?
                } else {
                    None
                };
            Viewport {
                scope: if node == tree.root_agent_id {
                    TranscriptScope::Root
                } else {
                    TranscriptScope::Agent(node.to_owned())
                },
                revision: tree.revision,
                position: &position,
                line: record.line_id.as_ref().map(line_object),
                node_key: &format!("{}:{node}", tree.tree_id),
                active,
                latest: state.last_root_turn.as_ref(),
                rows,
                origins: if read.row_origins() {
                    origins
                } else {
                    BTreeMap::new()
                },
                cursor: cursor.get(),
                binding: state
                    .effective_presentation
                    .as_deref()
                    .and_then(|presentation| binding(record, presentation)),
                usage: (baseline || read.usage)
                    .then(|| Self::session_usage(tx, tree, node))
                    .transpose()?,
                account: root_account,
            }
            .render(read)
            .map(Some)
            .map_err(|error| TreeStoreError::corrupt(error.to_string()))
        })
    }

    /// Where the attached `node`'s own transcript stands, digested: its
    /// session's projector position as [`AgentCursor`] names it, the notices
    /// shown among its rows, the turn it runs and the binding it presents.
    /// Nothing else a commit changes needs its transcript sent again.
    ///
    /// [`AgentCursor`]: crate::hosted::cloud::home::wire::AgentCursor
    fn position(
        tx: &D::Tx<'_>,
        node: &crate::orchestration::tree::NodeRecord,
        session: Option<&str>,
        active: Option<&str>,
    ) -> Result<String> {
        let view = session
            .map(|id| rows::view_state(tx, id))
            .transpose()?
            .flatten();
        let mut parts = vec![
            session.unwrap_or_default().to_owned(),
            active.unwrap_or_default().to_owned(),
        ];
        if let Some((cursor, state)) = view {
            let presentation = state.effective_presentation.as_deref();
            let binding = presentation.and_then(|presentation| binding(node, presentation));
            parts.push(cursor.get().to_string());
            parts.push(state.nested_revision.to_string());
            parts.push(encode(binding)?.to_string());
        }
        if let Some(session) = session {
            parts.extend(rows::notice_ids(tx, session, "")?);
            // Of all notices, only the row of one that a prompt waits changes
            // under its id.
            for waiting in rows::notices(tx, session, topology::PROMPT_WAITING_NOTICE)? {
                parts.push(encode(&waiting.row)?.to_string());
            }
        }
        let parts: Vec<_> = parts.iter().map(String::as_str).collect();
        Ok(crate::hosted::sessions::digest_parts(&parts))
    }

    /// The last feed record of `node`'s conversation that this tree has.
    fn projected(tx: &D::Tx<'_>, tree: &ProductAgentTree, node: &str) -> Result<u64> {
        let view = Self::conversation(tx, tree, node)?
            .map(|id| rows::view_state(tx, &id))
            .transpose()?
            .flatten();
        Ok(view.map_or(0, |(cursor, _)| cursor.get()))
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

        let mut view = SessionUsageView::default();
        for id in tree.subtree_ids(node) {
            let (recorded, last_turn) = Self::conversation(tx, tree, &id)?
                .map(|session| rows::view_state(tx, &session))
                .transpose()?
                .flatten()
                .map(|(_, state)| (state.usage, state.last_turn))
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
                agent_id: id,
                usage,
                last_turn,
            });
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
        use plakd_wire_types::views::transcript::TranscriptRow;
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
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
                Self::conversation(tx, tree, node)?
                    .map(|id| rows::call_preview(tx, &id, call_id))
                    .transpose()?
                    .flatten()
                    .and_then(|row| match row {
                        TranscriptRow::Tool(tool) if tool.call_id == call_id => {
                            Some(Box::new(tool))
                        }
                        _ => None,
                    })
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
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
                return Ok(None);
            };
            if agent == tree.root_agent_id {
                return Ok(None);
            }
            let Ok(record) = tree.node(agent) else {
                return Ok(None);
            };
            let session = Self::conversation(tx, tree, agent)?;

            let position = session
                .as_deref()
                .map(|id| rows::view_state(tx, id))
                .transpose()?
                .flatten();
            let line = record.line_id.as_ref().map(line_object);
            let at = AgentCursor {
                session: session.as_deref().unwrap_or_default(),
                cursor: position.as_ref().map_or(0, |(cursor, _)| cursor.get()),
                nested: position
                    .as_ref()
                    .map_or(0, |(_, state)| state.nested_revision),
                line: line.as_deref(),
                turn: tree.hosted_active_turn(agent),
            };
            // An agent that did not move is answered from its cursor alone.
            if let Some(unmoved) = read.unmoved(at) {
                return Ok(Some(unmoved));
            }
            let rows = if position.is_some() {
                rows::transcript(tx, at.session)?.0
            } else {
                BTreeMap::new()
            };
            Viewport {
                scope: TranscriptScope::Agent(agent.to_owned()),
                revision: tree.revision,
                position: "",
                line: line.clone(),
                node_key: &format!("{}:{agent}", tree.tree_id),
                active: None,
                latest: None,
                rows,
                origins: BTreeMap::new(),
                cursor: at.cursor,
                binding: None,
                usage: None,
                account: None,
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
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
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
        self.store.inspect(|_, tree| {
            Ok(tree.and_then(|tree| {
                tree.hosted_active_turn(&tree.root_agent_id)
                    .map(str::to_owned)
            }))
        })
    }

    /// The root's line object, for flushing facts before a delete.
    pub fn root_line(&self) -> Result<Option<String>> {
        self.store.inspect(|_, tree| {
            Ok(tree.and_then(|tree| {
                let root = tree.node(&tree.root_agent_id).ok()?;
                root.line_id.as_ref().map(line_object)
            }))
        })
    }

    /// One committed snapshot of nodes for runner process/workspace queries,
    /// including nodes that have no Line yet.
    pub fn process_targets(&self, node: Option<&str>) -> Result<Vec<ProcessTarget>> {
        self.store.read_with(|tx| {
            let mut targets = Vec::new();
            tx.visit(
                "SELECT n.agent_id, n.parent_agent_id, n.runner_id, h.line_id
                 FROM agent_nodes n LEFT JOIN node_session_heads h USING(tree_id, agent_id)
                 WHERE n.tree_id = (SELECT tree_id FROM coordinator_tree WHERE singleton = 1)
                 AND (?1 IS NULL OR n.agent_id = ?1)
                 ORDER BY n.depth, n.agent_id LIMIT 258",
                &[match node {
                    Some(node) => Bind::Text(node),
                    None => Bind::Null,
                }],
                |row| {
                    let optional_text = |index: usize| -> std::result::Result<Option<String>, _> {
                        if row.is_null(index)? {
                            Ok(None)
                        } else {
                            Ok(Some(row.text(index)?.to_owned()))
                        }
                    };
                    targets.push(ProcessTarget {
                        agent_id: row.text(0)?.to_owned(),
                        parent_agent_id: optional_text(1)?,
                        runner_id: optional_text(2)?,
                        line_id: optional_text(3)?,
                    });
                    Ok(())
                },
            )?;
            Ok(targets)
        })
    }

    /// Atomically checks that every node and root command is quiescent and, if so,
    /// enqueues `LineControl::Close` for every non-closed node line so Home can delete
    /// the session without leaving active turns or runner leases behind.
    /// `held` names only root commands the root Line reports closable under
    /// Home's delete reservation: follow-ups held behind a paused drain or
    /// unstarted turns deferred on a transient outage or busy runner.
    pub fn close_for_delete(&self, now: i64, held: &[String]) -> Result<bool> {
        if self.close_cloning(now)? {
            return Ok(true);
        }
        self.store.inspect(|tx, tree| {
            let Some(tree) = tree else {
                return Ok(true);
            };
            let busy = account::moving(tree)?
                || tree.nodes().values().any(|node| node.active_turn)
                || tree.commands().values().any(|command| {
                    command.unresolved()
                        && !(command.recipient == tree.root_agent_id
                            && command.kind == AgentCommandKind::RootBatch
                            && held.contains(&command.command_id))
                });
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
            let Some(tree) = tree.as_ref() else {
                return Ok(Some(Vec::new()));
            };
            Ok(Some(
                tree.nodes()
                    .values()
                    .filter_map(|node| node.line_id.as_ref().map(line_object))
                    .chain(account::retired_lines(tree)?)
                    .collect(),
            ))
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
        self.object.bind(tx).and_then(|protocol| {
            protocol.enqueue(&line_object(line), id, expect, now, |_| {
                Ok(serde_json::to_value(control)?)
            })
        })?;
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

/// Dates the refusal of the root's line that this transaction recorded,
/// whichever path refused it.
fn date_refusal(
    tx: &impl crate::hosted::cloud::sql::Sql,
    baseline: Option<&PersistedTree>,
    tree: &ProductAgentTree,
    now: i64,
) -> Result<()> {
    use crate::orchestration::protocol::NodeStatus;

    let refused = |tree: &ProductAgentTree| {
        tree.node(&tree.root_agent_id)
            .is_ok_and(|root| root.status == NodeStatus::RecoveryRequired)
    };
    if refused(tree) && !baseline.is_some_and(|held| refused(held.rows())) {
        rows::active_at(tx, tree, now.max(0).unsigned_abs())?;
    }
    Ok(())
}

fn owed_publication_in(
    tx: &impl crate::hosted::cloud::sql::Sql,
) -> Result<Option<OwedPublication>> {
    Ok(tx.optional(
        concat!(
            "SELECT revision,",
            sql_i64!("due_at"),
            " FROM tree_publication_owed WHERE singleton=1"
        ),
        &[],
        |row| {
            Ok(OwedPublication {
                revision: row.u64(0)?,
                due_at: row.i64(1)?,
            })
        },
    )?)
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
