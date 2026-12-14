//! Product SQL shared by the native store and a hosted tree coordinator.
//! These operations borrow the caller's transaction and never commit it.

use crate::hosted::cloud::sql::Sql as HostedSql;
use crate::hosted::sessions::projector::{
    HostPauseCause, OperatorNotice, ProductIntents, RootLossIntent, SessionUsage, SessionViewState,
    SessionViews, Submission, ViewWrites, WorkflowRequest,
};
use crate::orchestration::tree::TreeStoreError;
use plakd_wire_types::v14::TurnTiming;

use crate::hosted::cloud::{
    Acknowledgement, Envelope, Expectations, Object, ObjectTransaction, Receipt, RevisionCodec,
    Settlement, Timer,
};
use crate::orchestration::store::{
    DoTreeStore,
    sql::{self, HostedRows, Result, Sql as _, integer_projection, projection},
};
use crate::orchestration::tree::{AgentCommandKind, CustodyClaim, ProductAgentTree, Revision};

mod effects;
mod intents;
mod session;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod views;

/// The coordinator's product rows, read and written through `ProductTransaction`.
pub use effects::{CommandEffect, EffectOutcome, RootCommandSubmission, line_object};
pub use session::SessionRow;

pub(super) fn to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| sql::Error::Shape)
}

fn encode<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| sql::invalid_json(0, error))
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|error| sql::invalid_json(0, error))
}

pub(crate) fn protocol_error(error: crate::hosted::cloud::Error) -> TreeStoreError {
    use crate::hosted::cloud::Error;
    match error {
        Error::Sql(error) => error.into(),
        Error::StaleGeneration => {
            TreeStoreError::not_in_custody("stale tree coordinator generation")
        }
        Error::MessageIdInUse => TreeStoreError {
            kind: crate::orchestration::tree::TreeStoreErrorKind::MessageIdInUse,
            detail: "command effect identity is already pending or settled".to_owned(),
        },
        Error::Operation(error) => match error.downcast::<TreeStoreError>() {
            Ok(error) => *error,
            Err(error) => {
                TreeStoreError::unavailable(format!("coordinator object operation: {error}"))
            }
        },
        error => TreeStoreError::unavailable(format!("coordinator object protocol: {error}")),
    }
}

/// Whether a root command is `submitted` as the operator wrote it, followed
/// by exactly one child-mail block per message of its batch when it has one.
pub(crate) fn carries_submission(
    command: &crate::orchestration::tree::AgentCommand,
    submitted: &str,
) -> bool {
    if command.message_ids.is_empty() {
        return command.text == submitted;
    }
    crate::hosted::projection_text::split_child_mail(&command.text)
        .is_some_and(|(own, rows)| own == submitted && rows.len() == command.message_ids.len())
}

fn tree_error(error: sql::Error) -> TreeStoreError {
    match error {
        sql::Error::Shape | sql::Error::NoRows => {
            TreeStoreError::corrupt("product row is invalid or missing")
        }
        error @ sql::Error::Hosted(_) => crate::orchestration::store::write_error(
            error,
            "could not access coordinator product rows".to_owned(),
        ),
    }
}

/// The product rows of one tree, inside the coordinator's fenced SQL transaction.
pub struct ProductTransaction<'a, T> {
    sql: HostedRows<'a, T>,
    tree: &'a ProductAgentTree,
}

impl<'a, T: HostedSql> ProductTransaction<'a, T> {
    pub(crate) fn new(tx: &'a T, tree: &'a ProductAgentTree) -> Self {
        Self {
            sql: HostedRows(tx),
            tree,
        }
    }

    /// Queues a staged effect on the coordinator's object protocol outbox
    /// in this publication, addressed to the effect's line object. The
    /// command id is the message id, and the staged line head is the
    /// receiver's expectation. Delivery happens only after commit.
    pub fn enqueue_effect(
        &self,
        outbox: &Object,
        effect: &CommandEffect,
        first_retry_at: i64,
    ) -> std::result::Result<Envelope, TreeStoreError> {
        let expect = Expectations {
            line_head: effect.expected_locator.clone(),
            attempt: effect.expected_attempt.clone(),
            ..Expectations::default()
        };
        outbox
            .bind(self.sql.0)
            .and_then(|protocol| {
                protocol.enqueue(
                    &line_object(&effect.line_id),
                    &effect.command.command_id,
                    expect,
                    first_retry_at,
                    |_| Ok(serde_json::to_value(effect)?),
                )
            })
            .map_err(protocol_error)
    }

    /// Builds an effect for the transport outbox from the proposed tree and
    /// optional root product session. Call before committing either journal.
    pub fn command_effect(
        &self,
        id: &str,
        root: Option<&str>,
    ) -> std::result::Result<CommandEffect, TreeStoreError> {
        let command = self
            .tree
            .command(id)
            .filter(|command| command.unresolved())
            .ok_or_else(|| TreeStoreError::corrupt("command effect has no pending tree intent"))?;
        let node = self
            .tree
            .node(&command.recipient)
            .map_err(|_| TreeStoreError::corrupt("command recipient is missing"))?;
        let line = node
            .line_id
            .as_ref()
            .ok_or_else(|| TreeStoreError::corrupt("command recipient has no bound line"))?;
        let (expected_locator, root) = match (command.kind, root) {
            (AgentCommandKind::RootBatch, Some(root))
                if command.recipient == self.tree.root_agent_id =>
            {
                let session = self
                    .session(root)?
                    .ok_or_else(|| TreeStoreError::corrupt("root product session is missing"))?;
                if session.node.agent_id != command.recipient {
                    return Err(TreeStoreError::corrupt(
                        "root submission names a different node",
                    ));
                }
                let submission = intents::submission(&self.sql, root, id)
                    .map_err(tree_error)?
                    .filter(|submission| carries_submission(command, &submission.canonical_command))
                    .ok_or_else(|| {
                        TreeStoreError::corrupt(
                            "root command does not match its product submission",
                        )
                    })?;
                let head = if matches!(
                    submission.kind,
                    crate::hosted::sessions::projector::SubmissionKind::SendNowSteer
                        | crate::hosted::sessions::projector::SubmissionKind::HostWake
                ) || submission.target_turn_id.is_some()
                {
                    // Mid-turn steers, queued follow-ups and host wakes are
                    // fenced by turn/queue admission in Line, not by a stale
                    // checkpoint locator that moves while a turn streams or
                    // settles.
                    None
                } else {
                    views::view_cursor_and_state(&self.sql, root)
                        .map_err(views::ReadError::into_tree_error)?
                        .map_or(session.locator, |(_, views)| {
                            views.projected_locator(session.locator)
                        })
                };
                (
                    head.map(|locator| locator.to_string()),
                    Some(RootCommandSubmission {
                        session_id: root.to_owned(),
                        kind: submission.kind,
                        target_turn_id: submission.target_turn_id,
                    }),
                )
            }
            (AgentCommandKind::RootBatch, _) | (_, Some(_)) => {
                return Err(TreeStoreError::corrupt(
                    "command effect names a different role",
                ));
            }
            (_, None) if command.recipient != self.tree.root_agent_id => {
                (node.session_locator.clone(), None)
            }
            _ => {
                return Err(TreeStoreError::corrupt(
                    "child command effect names the root",
                ));
            }
        };
        // A follow-up opens the child's next attempt, which its line adopts
        // only on accepting it: the line still serves the attempt before.
        let expected_attempt = match command.kind {
            AgentCommandKind::Followup => command
                .attempt_id
                .as_ref()
                .and_then(|attempt| self.tree.attempts().get(attempt))
                .and_then(|attempt| attempt.retry_of.clone())
                .map(Some)
                .ok_or_else(|| TreeStoreError::corrupt("followup names no previous attempt"))?,
            _ => command.attempt_id.clone(),
        };
        Ok(CommandEffect {
            line_id: line.clone(),
            expected_locator,
            expected_attempt,
            command: command.clone(),
            root,
        })
    }

    /// Records a receipt for an exact effect already matched by the
    /// transport. Returns false on identical replay; a contradictory receipt
    /// refuses the whole publication. The first recorded outcome is terminal
    /// for the effect, including `OutcomeUnknown`: a later accepted or
    /// rejected receipt for it is a contradiction.
    fn acknowledge_effect(
        &self,
        effect: &CommandEffect,
        receipt_id: &str,
        outcome: EffectOutcome,
    ) -> std::result::Result<bool, TreeStoreError> {
        effects::receipt(&self.sql, &self.tree.tree_id, effect, receipt_id, outcome)
            .map_err(tree_error)
    }

    /// Rejects a root command the line can no longer start. A command the
    /// line already acknowledged keeps that receipt.
    pub(crate) fn reject_unready_root(
        &self,
        command: &str,
        receipt_id: &str,
    ) -> std::result::Result<(), TreeStoreError> {
        let session = self.root_session_id()?;
        if effects::receipted(&self.sql, &self.tree.tree_id, command).map_err(tree_error)? {
            return Ok(());
        }
        let effect = self.command_effect(command, Some(&session))?;
        self.acknowledge_effect(&effect, receipt_id, EffectOutcome::Rejected)?;
        Ok(())
    }

    pub(crate) fn submission(
        &self,
        id: &str,
        command: &str,
    ) -> std::result::Result<Option<Submission>, TreeStoreError> {
        intents::submission(&self.sql, id, command).map_err(tree_error)
    }

    /// Acknowledge the exact command outbox head and bind its product
    /// receipt in this publication. A fenced command definitively did not
    /// start; a skipped receipt changes neither journal.
    pub fn acknowledge_receipt(
        &self,
        outbox: &Object,
        receipt: &Receipt,
        next_retry_at: i64,
    ) -> std::result::Result<
        (Acknowledgement, Option<(CommandEffect, EffectOutcome)>),
        TreeStoreError,
    > {
        use crate::hosted::cloud::Error;

        let mut acknowledged = None;
        let result = outbox
            .bind(self.sql.0)
            .and_then(|protocol| {
                protocol.acknowledge(receipt, next_retry_at, |_, envelope, receipt| {
                    let effect: CommandEffect = serde_json::from_value(envelope.body.clone())?;
                    let outcome = match &receipt.settlement {
                        Settlement::Applied(body) => serde_json::from_value(body.clone())?,
                        Settlement::Fenced => EffectOutcome::Rejected,
                        Settlement::AlreadyApplied => {
                            return Err(Error::Protocol("missing original line receipt"));
                        }
                    };
                    self.acknowledge_effect(&effect, &receipt.msg_id, outcome)
                        .map_err(|error| Error::Operation(Box::new(error)))?;
                    acknowledged = Some((effect, outcome));
                    Ok(())
                })
            })
            .map_err(protocol_error)?;
        Ok((result, acknowledged))
    }

    /// Loads the saved root session row, without opening a runtime line.
    pub fn session(&self, id: &str) -> std::result::Result<Option<SessionRow>, TreeStoreError> {
        session::load(&self.sql, id)
            .map(|row| row.filter(|row| row.node.tree_id == self.tree.tree_id))
            .map_err(tree_error)
    }

    pub(crate) fn root_session_id(&self) -> std::result::Result<String, TreeStoreError> {
        self.sql
            .one(
                "SELECT id FROM sessions WHERE node_tree_id=?1 AND node_agent_id=?2 AND archived=0",
                sql::params![self.tree.tree_id, self.tree.root_agent_id],
                |row| row.get(0),
            )
            .map_err(tree_error)
    }

    /// Writes the session row under its stored revision and immutable create identity.
    pub fn save_session(&self, row: &SessionRow) -> std::result::Result<u64, TreeStoreError> {
        if row.node.tree_id != self.tree.tree_id || row.node.agent_id != self.tree.root_agent_id {
            return Err(TreeStoreError::not_in_custody(
                "different product session tree",
            ));
        }
        session::save(&self.sql, row).map_err(tree_error)
    }

    /// Loads the view state and transcript at the last committed cursor.
    pub fn views(&self, id: &str) -> std::result::Result<Option<SessionViews>, TreeStoreError> {
        views::views_of(&self.sql, id).map_err(views::ReadError::into_tree_error)
    }

    /// Reads only the last committed projector cursor of `id`.
    pub(crate) fn view_cursor(&self, id: &str) -> std::result::Result<Option<u64>, TreeStoreError> {
        views::view_cursor(&self.sql, id).map_err(views::ReadError::into_tree_error)
    }

    /// The projector cursor and the nested revision of `id`'s views: what
    /// moves whenever its transcript rows change.
    pub(crate) fn view_position(
        &self,
        id: &str,
    ) -> std::result::Result<Option<(u64, u64)>, TreeStoreError> {
        Ok(views::view_cursor_and_state(&self.sql, id)
            .map_err(views::ReadError::into_tree_error)?
            .map(|(cursor, state)| (cursor.get(), state.nested_revision)))
    }

    /// The recorded usage of `id`'s own turns and the timing of its last,
    /// without its rows.
    pub(crate) fn view_usage(
        &self,
        id: &str,
    ) -> std::result::Result<Option<(SessionUsage, Option<TurnTiming>)>, TreeStoreError> {
        Ok(views::view_cursor_and_state(&self.sql, id)
            .map_err(views::ReadError::into_tree_error)?
            .map(|(_, state)| (state.usage, state.last_turn)))
    }

    /// Loads the root's committed intent journal in submission order.
    pub fn intents(&self, id: &str) -> std::result::Result<ProductIntents, TreeStoreError> {
        intents::read(&self.sql, id).map_err(tree_error)
    }

    /// Records an immutable submission before any command dispatch.
    pub fn submit(
        &self,
        id: &str,
        submission: &Submission,
    ) -> std::result::Result<(), TreeStoreError> {
        intents::require_active_root(&self.sql, id).map_err(tree_error)?;
        if !session::bind_identity(
            &self.sql,
            "command",
            &submission.binding_identity(),
            id,
            &submission.binding_digest(id),
            None,
            None,
        )
        .map_err(tree_error)?
        {
            return Err(TreeStoreError::corrupt(
                "submission identity binding changed",
            ));
        }
        intents::insert_submission(&self.sql, id, submission).map_err(tree_error)?;
        let stored =
            intents::submission(&self.sql, id, &submission.command_id).map_err(tree_error)?;
        if stored.as_ref() != Some(submission) {
            return Err(TreeStoreError::corrupt(
                "command id is bound to a different submission",
            ));
        }
        Ok(())
    }

    /// Records an immutable workflow against the current root binding.
    pub fn request(
        &self,
        id: &str,
        request: &WorkflowRequest,
    ) -> std::result::Result<(), TreeStoreError> {
        intents::require_active_root(&self.sql, id).map_err(tree_error)?;
        let row = self
            .session(id)?
            .ok_or_else(|| TreeStoreError::corrupt("product session is missing"))?;
        let head = self
            .views(id)?
            .map_or(row.locator, |views| views.projected_locator(row.locator));
        if head != Some(request.source_locator) {
            return Err(TreeStoreError::unavailable("workflow source binding moved"));
        }
        if intents::insert_workflow(&self.sql, id, request).map_err(tree_error)? == 0
            && self.intents(id)?.workflow_request(&request.operation_id) != Some(request)
        {
            return Err(TreeStoreError::corrupt(
                "workflow id is bound to a different request",
            ));
        }
        if !session::bind_identity(
            &self.sql,
            "workflow",
            &request.operation_id,
            id,
            &request.binding_digest(id),
            None,
            None,
        )
        .map_err(tree_error)?
        {
            return Err(TreeStoreError::corrupt("workflow identity binding changed"));
        }
        Ok(())
    }

    /// Writes an operator notice in the same commit as its local transition.
    pub fn notice(
        &self,
        id: &str,
        notice: &OperatorNotice,
    ) -> std::result::Result<(), TreeStoreError> {
        intents::insert_notice(&self.sql, id, notice).map_err(tree_error)
    }

    /// Posts a host-authored transcript row after everything the session's
    /// projection has applied, behind any notice already at that cursor.
    pub fn post_notice(
        &self,
        id: &str,
        row: crate::hosted::sessions::TranscriptRow,
    ) -> std::result::Result<(), TreeStoreError> {
        self.post_named_notice(id, None, row)
    }

    /// Posts a notice like [`Self::post_notice`] under `notice_id`, so that
    /// [`Self::remove_notice`] can find it; `None` names it by its slot.
    pub(crate) fn post_named_notice(
        &self,
        id: &str,
        notice_id: Option<&str>,
        row: crate::hosted::sessions::TranscriptRow,
    ) -> std::result::Result<(), TreeStoreError> {
        let (anchor, last) = self
            .sql
            .one(
                projection!(
                    "SELECT ", ("COALESCE(p.applied_seq,0)"), ",",
                    ("(SELECT MAX(ordinal) FROM operator_notices WHERE session_id=s.id AND anchor=COALESCE(p.applied_seq,0))"),
                    " FROM sessions s LEFT JOIN projector_cursors p ON p.session_id=s.id WHERE s.id=?1"
                ),
                sql::params![id],
                |row| Ok((row.get::<i64>(0)?, row.get::<Option<u32>>(1)?)),
            )
            .map_err(tree_error)?;
        let anchor = u64::try_from(anchor).map_err(|_| tree_error(sql::Error::Shape))?;
        let ordinal = last
            .map_or(Some(0), |last| last.checked_add(1))
            .ok_or_else(|| tree_error(sql::Error::Shape))?;
        self.notice(
            id,
            &OperatorNotice {
                notice_id: notice_id.map_or_else(
                    || format!("plak:host-notice:{anchor}:{ordinal}"),
                    str::to_owned,
                ),
                anchor,
                ordinal,
                row,
            },
        )
    }

    /// The ids of session `id`'s notices that start with `prefix`.
    pub(crate) fn notice_ids(
        &self,
        id: &str,
        prefix: &str,
    ) -> std::result::Result<Vec<String>, TreeStoreError> {
        intents::notice_ids(&self.sql, id, prefix).map_err(tree_error)
    }

    /// Removes a notice that stood only while a state lasted. The
    /// transcript merges notices when it is read, so the next attachment
    /// frame no longer shows it.
    pub(crate) fn remove_notice(
        &self,
        id: &str,
        notice_id: &str,
    ) -> std::result::Result<(), TreeStoreError> {
        intents::remove_notice(&self.sql, id, notice_id).map_err(tree_error)
    }

    /// Appends host controls only at the observed projection cursor.
    pub fn host_controls(
        &self,
        id: &str,
        expected_cursor: u64,
        suppress_wake: bool,
        pause: Option<&HostPauseCause>,
    ) -> std::result::Result<(), TreeStoreError> {
        let (anchor, ordinal) = self.host_slot(id, expected_cursor)?;
        if suppress_wake {
            intents::insert_host_intent(&self.sql, id, "wake_suppression", anchor, ordinal, "null")
                .map_err(tree_error)?;
        }
        if let Some(pause) = pause {
            let value = encode(pause).map_err(tree_error)?;
            intents::insert_host_intent(&self.sql, id, "pause_cause", anchor, ordinal, &value)
                .map_err(tree_error)?;
        }
        Ok(())
    }

    /// Appends an interrupt or continuation at the observed projection cursor.
    pub fn root_loss(
        &self,
        id: &str,
        expected_cursor: u64,
        intent: &RootLossIntent,
    ) -> std::result::Result<(), TreeStoreError> {
        let (anchor, ordinal) = self.host_slot(id, expected_cursor)?;
        let kind = match intent {
            RootLossIntent::Interrupt(_) => "interrupt_cause",
            RootLossIntent::Continuation(_) => "continuation_decision",
        };
        let value = intent.encode().map_err(TreeStoreError::corrupt)?;
        intents::insert_host_intent(&self.sql, id, kind, anchor, ordinal, &value)
            .map_err(tree_error)
    }

    fn host_slot(
        &self,
        id: &str,
        expected_cursor: u64,
    ) -> std::result::Result<(i64, u32), TreeStoreError> {
        let slot = intents::cursor_slot(&self.sql, id)
            .map_err(tree_error)?
            .ok_or_else(|| TreeStoreError::corrupt("product session is missing"))?;
        if to_i64(expected_cursor).map_err(tree_error)? != slot.0 {
            return Err(TreeStoreError::unavailable(
                "product projection cursor moved",
            ));
        }
        Ok(slot)
    }

    /// Applies keyed view and transcript writes after comparing the cursor.
    /// A miss is an error, so the tree publication and any other product
    /// writes in the same transaction are rolled back.
    pub fn save_views(
        &self,
        id: &str,
        writes: &ViewWrites,
        state: &SessionViewState,
    ) -> std::result::Result<(), TreeStoreError> {
        if !writes.successors.is_empty() {
            return Err(TreeStoreError::unavailable(
                "publish successor rows explicitly in the coordinator transaction",
            ));
        }
        if writes.cursor < writes.expected_cursor {
            return Err(TreeStoreError::corrupt(
                "product projection cursor cannot move backwards",
            ));
        }
        views::require_projectable(&self.sql, id, state, None).map_err(tree_error)?;
        self.commit_views(id, writes, state)
    }

    pub(crate) fn save_line_views(
        &self,
        id: &str,
        node: &str,
        writes: &ViewWrites,
        state: &SessionViewState,
    ) -> std::result::Result<(), TreeStoreError> {
        let node = self
            .tree
            .node(node)
            .map_err(|_| TreeStoreError::corrupt("line node missing"))?;
        // Readers compare the cursor instead of the rows (an open agent
        // view), so a row never changes under an unmoved cursor.
        let rows_change = !writes.upserts.is_empty() || !writes.deletes.is_empty();
        if !writes.successors.is_empty()
            || writes.cursor < writes.expected_cursor
            || (rows_change && writes.cursor == writes.expected_cursor)
        {
            return Err(TreeStoreError::corrupt("invalid line projection frontier"));
        }
        views::require_projectable(&self.sql, id, state, Some(node.active_turn))
            .map_err(tree_error)?;
        self.commit_views(id, writes, state)
    }

    /// Saves rows a line's Code Mode cells changed outside any record: the
    /// cursor stays where the views stand, and `state` carries the moved
    /// nested revision readers compare instead.
    pub(crate) fn save_line_nested(
        &self,
        id: &str,
        node: &str,
        writes: &ViewWrites,
        state: &SessionViewState,
    ) -> std::result::Result<(), TreeStoreError> {
        let node = self
            .tree
            .node(node)
            .map_err(|_| TreeStoreError::corrupt("line node missing"))?;
        if !writes.successors.is_empty() || writes.cursor != writes.expected_cursor {
            return Err(TreeStoreError::corrupt("invalid nested row frontier"));
        }
        views::require_projectable(&self.sql, id, state, Some(node.active_turn))
            .map_err(tree_error)?;
        self.commit_views(id, writes, state)
    }

    fn commit_views(
        &self,
        id: &str,
        writes: &ViewWrites,
        state: &SessionViewState,
    ) -> std::result::Result<(), TreeStoreError> {
        if views::commit_views(&self.sql, id, writes, state)
            .map_err(tree_error)?
            .is_none()
        {
            return Err(TreeStoreError::unavailable(
                "product projection cursor moved",
            ));
        }
        Ok(())
    }
}

impl<D: crate::hosted::cloud::sql::Database + Send + Sync> DoTreeStore<D> {
    /// Opens the tree and its object protocol kernel under one admission.
    /// `object_id` is the coordinator's stable protocol identity; the kernel
    /// shares the tree's generation fence and rebuilds its timers at `now`.
    pub fn open_object(
        tree_id: String,
        database: D,
        object_id: String,
        codec: RevisionCodec,
        now: i64,
    ) -> std::result::Result<(Self, Object), TreeStoreError> {
        let tables: Vec<&str> = Object::tables().collect();
        Self::open_with(
            tree_id,
            database,
            &tables,
            |tx, step| Object::schema(tx, step).map_err(protocol_error),
            |tx, admission| {
                Object::attach(tx, object_id, admission.clone(), codec, now).map_err(protocol_error)
            },
        )
    }

    fn with_outbox<T>(
        &self,
        object: &Object,
        run: impl FnOnce(&ObjectTransaction<'_, D::Tx<'_>>) -> crate::hosted::cloud::Result<T>,
    ) -> std::result::Result<T, TreeStoreError> {
        self.read_with(|tx| run(&object.bind(tx).map_err(protocol_error)?).map_err(protocol_error))
    }

    /// Read pending envelopes and the committed receipt-pruning watermark.
    pub fn outbox_pending(
        &self,
        object: &Object,
        dst: &str,
        limit: u32,
    ) -> std::result::Result<(i64, Vec<Envelope>), TreeStoreError> {
        self.with_outbox(object, |protocol| {
            Ok((protocol.ack_watermark(dst)?, protocol.pending(dst, limit)?))
        })
    }

    /// Read current-generation timers without claiming or deleting them.
    pub fn outbox_due(
        &self,
        object: &Object,
        now: i64,
        limit: u32,
    ) -> std::result::Result<Vec<Timer>, TreeStoreError> {
        self.with_outbox(object, |protocol| protocol.due_timers(now, limit))
    }

    /// Earliest durable timer, to be published as the platform alarm.
    #[allow(
        clippy::redundant_closure_for_method_calls,
        reason = "the method item cannot bind the database transaction lifetime"
    )]
    pub fn outbox_next_alarm(
        &self,
        object: &Object,
    ) -> std::result::Result<Option<i64>, TreeStoreError> {
        self.with_outbox(object, |protocol| protocol.next_alarm())
    }

    /// Only reschedule a still-pending outbox head; do not settle it.
    pub fn reschedule_redelivery(
        &self,
        object: &Object,
        dst: &str,
        seq: i64,
        deadline: i64,
    ) -> std::result::Result<bool, TreeStoreError> {
        self.read_with(|tx| {
            object
                .bind(tx)
                .and_then(|protocol| protocol.retry_at(dst, seq, deadline))
                .map_err(protocol_error)
        })
    }

    /// Loads a committed root row in the current coordinator generation.
    pub fn product_session(
        &self,
        id: &str,
    ) -> std::result::Result<Option<SessionRow>, TreeStoreError> {
        self.read_with(|tx| {
            session::load(&HostedRows(tx), id)
                .map(|row| row.filter(|row| row.node.tree_id == self.claim().tree_id))
                .map_err(tree_error)
        })
    }

    /// Loads committed views for a root or child conversation.
    pub fn product_views(
        &self,
        id: &str,
    ) -> std::result::Result<Option<SessionViews>, TreeStoreError> {
        self.read_with(|tx| {
            views::views_of(&HostedRows(tx), id).map_err(views::ReadError::into_tree_error)
        })
    }

    /// Loads the product intent journal after activation or a reset.
    pub fn product_intents(&self, id: &str) -> std::result::Result<ProductIntents, TreeStoreError> {
        self.read_with(|tx| intents::read(&HostedRows(tx), id).map_err(tree_error))
    }

    /// Publishes tree and product changes together. A cursor or receipt CAS
    /// refusal aborts the tree save and every product write in the closure.
    pub fn save_product_with<T>(
        &self,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
        publish: impl FnOnce(
            &ProductTransaction<'_, D::Tx<'_>>,
        ) -> std::result::Result<T, TreeStoreError>,
    ) -> std::result::Result<(Revision, T), TreeStoreError> {
        self.save_with(tree, claim, |tx| {
            publish(&ProductTransaction::new(tx, tree))
        })
    }
}
