//! Moves the root to another account of its provider.
//!
//! A session never changes its account in place: the old account's private
//! reasoning must not reach the new one (spec 01 §5.6). The root's line stands
//! still, and a new line seeded from its exact head takes the session over
//! with its first record. Until that record every step can be undone.

use plakous::sessions::feed::FeedChange;
use plakous::sessions::{AgentSessions, SessionOperationId};

use super::{
    ControlReply, Database, Deserialize, LocalTimerKind, NodeLineId, NoticeScope, ProductAgentTree,
    Refusal, Result, RootAccount, Serialize, SubmissionKind, TranscriptRow, TreeCoordinator,
    TreeStoreError, UNKNOWN_TURN, Value, continue_command, encode, kind_of, not_limited, read,
    refuse, rows, starts_now, topology_error, write,
};
use crate::hosted::cloud::tree::{
    CreatedLine, HeldInput, HistorySeed, HoldOutcome, LineControl, LineFacts, MovedSession,
};
use crate::hosted::cloud::{Expectations, Receipt, Settlement};
use crate::hosted::product::line_object;
use crate::orchestration::protocol::NodeStatus;
use crate::orchestration::tree::hosted::{line_create_id, line_for_node};
use crate::orchestration::tree::{AgentCommand, account_notice};

/// The key of the timer that gives up on a move.
pub(super) const MOVE: &str = "hosted:root-move";
/// How long a move may take before the session goes on where it was.
const MOVE_MS: i64 = 180_000;

/// A move under way.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Moving {
    /// The account it takes the root to.
    pub(super) account: String,
    /// The failed turn to resubmit there.
    pub(super) turn: Option<String>,
    /// The line that takes the session over.
    line: NodeLineId,
    /// That line was sent something, so a failure must close it.
    reached: bool,
    /// Root commands submitted since, in order; no line was sent them.
    waiting: Vec<String>,
    /// When the tree gives up on it.
    until: i64,
}

/// What names the line of the root's `move_no`th move.
fn moved_root(tree: &ProductAgentTree, move_no: u64) -> String {
    format!("{}#{move_no}", tree.root_agent_id)
}

/// Whether the root is on its way to another account.
pub(in super::super) fn moving(tree: &ProductAgentTree) -> Result<bool> {
    Ok(read(tree)?.moving.is_some())
}

/// The lines a move left behind, which no agent names any more.
pub(in super::super) fn retired_lines(tree: &ProductAgentTree) -> Result<Vec<String>> {
    Ok(read(tree)?.retired.iter().map(line_object).collect())
}

/// Keeps root command `id` until a move under way ends. False when no move
/// is, so the root's line takes it now.
pub(in super::super) fn keep_for_move(tree: &mut ProductAgentTree, id: &str) -> Result<bool> {
    let mut account = read(tree)?;
    let Some(moving) = &mut account.moving else {
        return Ok(false);
    };
    moving.waiting.push(id.to_owned());
    write(tree, &account)?;
    Ok(true)
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Starts the move to `to`, which resubmits the limited `turn` there.
    pub(super) fn start_move(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        mut account: RootAccount,
        to: String,
        turn: Option<String>,
        now: i64,
    ) -> Result<Value> {
        let failed = |reason: String| refuse(Refusal::Failed { reason });
        let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
        let kind = kind_of(&root.account);
        if kind.is_none() || kind_of(&to) != kind || to == root.account {
            let reason = if to == root.account {
                "the session already runs on it"
            } else {
                "it is not an account of the session's provider"
            };
            return refuse(Refusal::AccountChoiceInvalid {
                kind: kind.unwrap_or_default(),
                account: to,
                reason: reason.to_owned(),
            });
        }
        if let Some(moving) = &account.moving {
            return failed(format!("the session is moving to {}", moving.account));
        }
        if matches!(
            root.status,
            NodeStatus::Closed | NodeStatus::RecoveryRequired
        ) {
            return failed("the session stopped; recover it first".to_owned());
        }
        let session = rows::root_session_id(tx, tree)?;
        let records = rows::view_state(tx, &session)?.map_or(0, |(cursor, _)| cursor.get());
        // Its line holds only once it published its first record.
        let Some(line) = root
            .line_id
            .clone()
            .filter(|_| root.session_locator.is_some() && records > 0)
        else {
            return failed("the session is still starting".to_owned());
        };
        if tree.hosted_active_turn(&tree.root_agent_id).is_some()
            || account.wait.as_ref().is_some_and(|wait| wait.sent)
        {
            return refuse(Refusal::RootBusy);
        }
        let state = Self::root_state(tx, tree)?;
        if let Some(turn) = &turn {
            if tree.command(&continue_command(turn)).is_some() {
                return refuse(Refusal::AlreadyContinued);
            }
            // The user may have seen an earlier limit than the root's.
            if state.limited_turn() != Some(turn) {
                return refuse(not_limited(&state));
            }
        } else if state.is_limited() && state.limited_turn().is_none() {
            Self::warn(tx, tree, UNKNOWN_TURN.to_owned())?;
        }
        let move_no = account.moves + 1;
        let moving = Moving {
            account: to,
            turn,
            line: line_for_node(&tree.tree_id, &moved_root(tree, move_no))
                .map_err(topology_error)?,
            reached: false,
            waiting: Vec::new(),
            until: now.saturating_add(MOVE_MS),
        };
        self.enqueue_control(
            tx,
            &line,
            &format!("hold:{}", moving.line),
            Expectations::default(),
            &LineControl::Hold { move_no },
            now,
        )?;
        self.arm_move(tx, &moving)?;
        account.moves = move_no;
        account.moving = Some(moving);
        write(tree, &account)?;
        encode(ControlReply::Accepted)
    }

    pub(super) fn arm_move(&self, tx: &D::Tx<'_>, moving: &Moving) -> Result<()> {
        self.object
            .bind(tx)?
            .set_timer(LocalTimerKind::LimitReset, MOVE, moving.until)?;
        Ok(())
    }

    /// The account record while `line` stands still for its move `move_no`.
    fn held_for(
        tree: &ProductAgentTree,
        line: &NodeLineId,
        move_no: u64,
    ) -> Result<Option<(RootAccount, Moving)>> {
        let mut account = read(tree)?;
        let current = account.moves == move_no
            && tree
                .hosted_line_node(line)
                .is_some_and(|node| node.agent_id == tree.root_agent_id);
        Ok(account
            .moving
            .take()
            .filter(|_| current)
            .map(|moving| (account, moving)))
    }

    /// Passes one input the root's line held to the line that takes over.
    pub(in super::super) fn hand_over(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        move_no: u64,
        input: HeldInput,
        now: i64,
    ) -> Result<Value> {
        if let Some((mut account, mut moving)) = Self::held_for(tree, line, move_no)? {
            let (HeldInput::Turn { command, .. } | HeldInput::Steer { command, .. }) = &input;
            self.enqueue_control(
                tx,
                &moving.line,
                &format!("adopt:{}:{command}", moving.line),
                Expectations::default(),
                &LineControl::Adopt { input },
                now,
            )?;
            moving.reached = true;
            account.moving = Some(moving);
            write(tree, &account)?;
        }
        encode(ControlReply::Accepted)
    }

    /// The root's line stands still at its last head, or cannot. Its input
    /// arrived before this, and every record it published before that.
    pub(in super::super) fn line_held(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        move_no: u64,
        outcome: HoldOutcome,
        now: i64,
    ) -> Result<Value> {
        let Some((mut account, mut moving)) = Self::held_for(tree, line, move_no)? else {
            return encode(ControlReply::Accepted);
        };
        let root = tree
            .node(&tree.root_agent_id)
            .map_err(topology_error)?
            .clone();
        let (head, history_digest) = match outcome {
            HoldOutcome::Held {
                head,
                history_digest,
            } if root.session_locator.as_ref() == Some(&head) => (head, history_digest),
            outcome => {
                let reason = match outcome {
                    HoldOutcome::Refused { reason } => reason,
                    HoldOutcome::Held { .. } => "its history is not complete".to_owned(),
                };
                self.fail_move(tx, tree, &reason, now)?;
                return encode(ControlReply::Accepted);
            }
        };
        let session = rows::root_session_id(tx, tree)?;
        let seed = HistorySeed {
            source_line: line.clone(),
            source_head: head,
            history_digest,
            moved: Some(MovedSession {
                feed_base: rows::view_state(tx, &session)?.map_or(0, |(cursor, _)| cursor.get()),
                notice: account_notice(&root.account, &moving.account),
            }),
        };
        let mut node = root;
        node.line_id = Some(moving.line.clone());
        node.account.clone_from(&moving.account);
        node.session_locator = None;
        let operation = line_create_id(&tree.tree_id, &moved_root(tree, move_no));
        self.create_line(tx, tree, node, operation, Some(seed), now)?;
        moving.reached = true;
        account.moving = Some(moving);
        write(tree, &account)?;
        encode(ControlReply::Accepted)
    }

    /// Puts the root on the line that takes it over, once `facts` open with
    /// that line's genesis: the move can no longer fail. The failed turn goes
    /// first, unless the user prompted since, and then what was submitted.
    pub(in super::super) fn finish_move(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        facts: &LineFacts,
        now: i64,
    ) -> Result<()> {
        let mut account = read(tree)?;
        let Some(moving) = account.moving.take().filter(|moving| moving.line == *line) else {
            return Ok(());
        };
        let genesis = SessionOperationId::new(line_create_id(
            &tree.tree_id,
            &moved_root(tree, account.moves),
        ))
        .and_then(|operation| AgentSessions::genesis_locator_for(&operation))
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))?;
        if !facts.records.first().is_some_and(|record| {
            matches!(record.header().change, FeedChange::Created { genesis: checkpoint, .. }
                if checkpoint == genesis.checkpoint_id())
        }) {
            return Ok(());
        }
        let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
        let from = root.account.clone();
        let source = root
            .line_id
            .clone()
            .ok_or_else(|| TreeStoreError::corrupt("a moving root has no line"))?;
        let session = rows::root_session_id(tx, tree)?;
        rows::post_notice(
            tx,
            &session,
            None,
            TranscriptRow::info(
                NoticeScope::Session,
                format!("moved from {from} to {}", moving.account),
            ),
        )?;
        rows::follow_line(tx, &session, genesis)?;
        tree.hosted_move_root(line.clone(), genesis, moving.account);
        self.retire(tx, &source, now)?;
        account.retired.push(source);
        // The wait was for the limit of the account the root left.
        self.end_wait(tx, &mut account)?;
        self.end_move(tx)?;
        write(tree, &account)?;
        if let Some(turn) = moving.turn
            && Self::first_prompt(tx, tree, &moving.waiting)?.is_none()
        {
            self.resubmit(tx, tree, &turn, now)?;
        }
        self.send_waiting(tx, tree, &moving.waiting, now)
    }

    /// Lets the root go on where it was, and says why. Nothing the user sent
    /// since is lost, and a continue at the reset still waits.
    pub(super) fn fail_move(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        reason: &str,
        now: i64,
    ) -> Result<()> {
        let mut account = read(tree)?;
        let Some(moving) = account.moving.take() else {
            return Ok(());
        };
        let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
        let from = root.account.clone();
        if let Some(line) = root.line_id.clone() {
            self.enqueue_control(
                tx,
                &line,
                &format!("release:{}", moving.line),
                Expectations::default(),
                &LineControl::Release {
                    move_no: account.moves,
                },
                now,
            )?;
        }
        if moving.reached {
            self.retire(tx, &moving.line, now)?;
            account.retired.push(moving.line);
        }
        self.end_move(tx)?;
        if let Some(wait) = account.wait.as_ref().filter(|wait| !wait.sent) {
            self.arm_wait(tx, wait)?;
        }
        write(tree, &account)?;
        Self::warn(
            tx,
            tree,
            format!(
                "the session was not moved to {} and stays on {from}: {reason}",
                moving.account
            ),
        )?;
        self.send_waiting(tx, tree, &moving.waiting, now)?;
        self.wake_root(tx, tree, now)
    }

    fn end_move(&self, tx: &D::Tx<'_>) -> Result<()> {
        self.object
            .bind(tx)?
            .cancel_timer(LocalTimerKind::LimitReset, MOVE)?;
        Ok(())
    }

    fn retire(&self, tx: &D::Tx<'_>, line: &NodeLineId, now: i64) -> Result<()> {
        self.enqueue_control(
            tx,
            line,
            &format!("retire:{line}"),
            Expectations::default(),
            &LineControl::Retire,
            now,
        )
    }

    /// Where the first prompt that is to run at once is in `waiting`.
    fn first_prompt(
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        waiting: &[String],
    ) -> Result<Option<usize>> {
        let session = rows::root_session_id(tx, tree)?;
        for (index, command) in waiting.iter().enumerate() {
            if rows::submission(tx, &session, command)?.is_some_and(|sent| starts_now(&sent)) {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    /// Sends the root's line what was submitted during the move. A line
    /// refuses a prompt while a turn runs, so the first prompt goes ahead of
    /// every follow-up and a later one queues behind it.
    fn send_waiting(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        waiting: &[String],
        now: i64,
    ) -> Result<()> {
        let first = Self::first_prompt(tx, tree, waiting)?.map(|index| &waiting[index]);
        let rest = waiting.iter().filter(|command| Some(*command) != first);
        for command in first.into_iter().chain(rest) {
            if tree.command(command).is_some_and(AgentCommand::unresolved) {
                let mut effect = rows::command_effect(tx, tree, command)?;
                if let Some(root) = effect.root.as_mut().filter(|_| Some(command) != first)
                    && root.kind == SubmissionKind::RootStart
                {
                    root.target_turn_id
                        .get_or_insert_with(|| "queue".to_owned());
                }
                rows::enqueue_effect(tx, &self.object, &effect, now)?;
            }
        }
        Ok(())
    }

    /// Whether `line` gave up on taking the root over, which ends the move,
    /// or is one the root already left.
    pub(in super::super) fn refuse_moved_line(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        reason: &str,
        now: i64,
    ) -> Result<bool> {
        let account = read(tree)?;
        if account
            .moving
            .as_ref()
            .is_some_and(|moving| moving.line == *line)
        {
            self.fail_move(tx, tree, reason, now)?;
            return Ok(true);
        }
        Ok(account.retired.contains(line))
    }

    /// Settles the receipt of a control a move sent. False for a control that
    /// is about the agent's own line.
    pub(in super::super) fn reconcile_move(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        control: &LineControl,
        receipt: &Receipt,
        now: i64,
    ) -> Result<bool> {
        let applied = |expected: &dyn Fn(&Value) -> bool| matches!(&receipt.settlement, Settlement::Applied(body) if expected(body));
        let account = read(tree)?;
        match control {
            LineControl::Hold { move_no } => {
                if account.moves == *move_no
                    && !applied(&|body| {
                        matches!(ControlReply::deserialize(body), Ok(ControlReply::Accepted))
                    })
                {
                    self.fail_move(tx, tree, "the session started other work first", now)?;
                }
            }
            LineControl::Release { .. } | LineControl::Adopt { .. } | LineControl::Retire => {}
            LineControl::Create { seed, .. }
                if account
                    .moving
                    .as_ref()
                    .is_some_and(|moving| moving.line == *line) =>
            {
                if !applied(&|body| {
                    CreatedLine::deserialize(body)
                        .is_ok_and(|created| created.line == *line && created.seed == *seed)
                }) {
                    self.fail_move(tx, tree, "the new account's line was refused", now)?;
                }
            }
            _ => return Ok(account.retired.contains(line)),
        }
        Ok(true)
    }
}
