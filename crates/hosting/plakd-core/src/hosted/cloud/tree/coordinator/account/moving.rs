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

/// Why the root is moving to a successor line.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MoveKind {
    /// Operator moved the root to another account of its provider.
    #[default]
    Account,
    /// Host continued a quiescent root on a fresh compatible line after a
    /// build/tool/harness-plan update.
    BuildUpgrade,
}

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
    /// Whether this move is an operator account move or a build continuation.
    #[serde(default)]
    kind: MoveKind,
    /// Whether the source line handed over an active (non-held) turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    adopted_active: bool,
    /// First runnable (`held: false`) command handed over by the source line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adopted_admit: Option<String>,
    /// Whether the source line also handed over at least one paused
    /// (`held: true`) turn behind its drain pause.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    adopted_paused: bool,
}

impl Moving {
    pub(super) const fn is_account_move(&self) -> bool {
        matches!(self.kind, MoveKind::Account)
    }
}

/// What names the line of the root's `move_no`th move.
fn moved_root(tree: &ProductAgentTree, move_no: u64) -> String {
    format!("{}#{move_no}", tree.root_agent_id)
}

/// Whether the root is on its way to another line (account move or build
/// continuation).
pub(in super::super) fn moving(tree: &ProductAgentTree) -> Result<bool> {
    Ok(read(tree)?.moving.is_some())
}

/// Whether the root is in the middle of an in-place build-upgrade continuation.
pub(in super::super) fn upgrading(tree: &ProductAgentTree) -> Result<bool> {
    Ok(read(tree)?
        .moving
        .is_some_and(|moving| matches!(moving.kind, MoveKind::BuildUpgrade)))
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
            kind: MoveKind::Account,
            adopted_active: false,
            adopted_admit: None,
            adopted_paused: false,
        };
        self.enqueue_control(
            tx,
            &line,
            &format!("hold:{}", moving.line),
            Expectations::default(),
            &LineControl::Hold {
                move_no,
                allow_refused: false,
                discard_unstarted: false,
            },
            now,
        )?;
        self.arm_move(tx, &moving)?;
        account.moves = move_no;
        account.moving = Some(moving);
        write(tree, &account)?;
        encode(ControlReply::Accepted)
    }

    /// Starts an in-place build-upgrade continuation onto a fresh compatible
    /// root line seeded from the current quiescent head. Returns `false` if
    /// the root cannot be continued (closed, no committed head, active turn,
    /// or an account move is already in flight).
    pub(in super::super) fn start_upgrade_move(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        discard_unstarted: bool,
        now: i64,
    ) -> Result<bool> {
        let mut account = read(tree)?;
        if let Some(moving) = &account.moving {
            return Ok(matches!(moving.kind, MoveKind::BuildUpgrade));
        }
        let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
        if root.status == NodeStatus::Closed {
            return Ok(false);
        }
        let session = rows::root_session_id(tx, tree)?;
        let records = rows::view_state(tx, &session)?.map_or(0, |(cursor, _)| cursor.get());
        let Some(line) = root
            .line_id
            .clone()
            .filter(|_| root.session_locator.is_some() && records > 0)
        else {
            return Ok(false);
        };
        if tree.hosted_active_turn(&tree.root_agent_id).is_some() {
            return Ok(false);
        }
        let move_no = account.moves + 1;
        let moving = Moving {
            account: root.account.clone(),
            turn: None,
            line: line_for_node(&tree.tree_id, &moved_root(tree, move_no))
                .map_err(topology_error)?,
            reached: false,
            waiting: Vec::new(),
            until: now.saturating_add(MOVE_MS),
            kind: MoveKind::BuildUpgrade,
            adopted_active: false,
            adopted_admit: None,
            adopted_paused: false,
        };
        self.enqueue_control(
            tx,
            &line,
            &format!("hold:{}", moving.line),
            Expectations::default(),
            &LineControl::Hold {
                move_no,
                allow_refused: true,
                discard_unstarted,
            },
            now,
        )?;
        self.arm_move(tx, &moving)?;
        account.moves = move_no;
        account.moving = Some(moving);
        write(tree, &account)?;
        Ok(true)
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
            // Fail closed: only forward a non-instruction turn that the tree
            // still tracks as unresolved (not withdrawn, settled, pruned, or
            // durably rejected). Host wakes (`instruction: true`) and steers
            // are owned by the line.
            if let HeldInput::Turn {
                command,
                instruction: false,
                ..
            } = &input
                && (tree
                    .command(command)
                    .is_none_or(|known| known.withdrawn || known.fact.is_some())
                    || rows::prior_rejected(tx, tree, command)?)
            {
                return encode(ControlReply::Accepted);
            }
            let command = match &input {
                HeldInput::Turn {
                    command,
                    held: false,
                    ..
                } => {
                    moving.adopted_active = true;
                    if moving.adopted_admit.is_none() {
                        moving.adopted_admit = Some(command.clone());
                    }
                    command
                }
                HeldInput::Turn {
                    command,
                    held: true,
                    ..
                } => {
                    moving.adopted_paused = true;
                    command
                }
                HeldInput::Steer { command, .. } => command,
            };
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
        let (head, history_digest, pinned_composition, pinned_mcp) = match outcome {
            HoldOutcome::Held {
                head,
                history_digest,
                pinned_composition,
                pinned_mcp,
            } if root.session_locator.as_ref() == Some(&head) => {
                (head, history_digest, pinned_composition, pinned_mcp)
            }
            outcome => {
                let (reason, unrecoverable) = match outcome {
                    HoldOutcome::Refused {
                        reason,
                        unrecoverable,
                    } => (reason, unrecoverable),
                    HoldOutcome::Held { .. } => ("its history is not complete".to_owned(), false),
                };
                self.fail_move(tx, tree, &reason, unrecoverable, now)?;
                return encode(ControlReply::Accepted);
            }
        };
        let session = rows::root_session_id(tx, tree)?;
        let (notice, carry_comp, carry_mcp) = if moving.is_account_move() {
            (account_notice(&root.account, &moving.account), None, None)
        } else {
            (String::new(), pinned_composition, pinned_mcp)
        };
        let seed = HistorySeed {
            source_line: line.clone(),
            source_head: head,
            history_digest,
            moved: Some(MovedSession {
                feed_base: rows::view_state(tx, &session)?.map_or(0, |(cursor, _)| cursor.get()),
                notice,
            }),
        };
        let mut node = root;
        node.line_id = Some(moving.line.clone());
        node.account.clone_from(&moving.account);
        node.session_locator = None;
        if node.status == NodeStatus::RecoveryRequired {
            node.status = NodeStatus::Running;
        }
        let operation = line_create_id(&tree.tree_id, &moved_root(tree, move_no));
        self.create_line_with_pins(
            tx,
            tree,
            node,
            operation,
            Some(seed),
            carry_comp,
            carry_mcp,
            now,
        )?;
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
        let was_recovery = root.status == NodeStatus::RecoveryRequired;
        let source = root
            .line_id
            .clone()
            .ok_or_else(|| TreeStoreError::corrupt("a moving root has no line"))?;
        let session = rows::root_session_id(tx, tree)?;
        let notice = if moving.is_account_move() {
            format!("moved from {from} to {}", moving.account)
        } else {
            "plakd: continued session on updated build".to_owned()
        };
        if was_recovery {
            rows::clear_recover_remedies(tx, &session)?;
        }
        rows::post_notice(
            tx,
            &session,
            None,
            TranscriptRow::info(NoticeScope::Session, notice),
        )?;
        rows::follow_line(tx, &session, genesis, moving.is_account_move())?;
        tree.hosted_move_root(line.clone(), genesis, moving.account.clone());
        self.retire(tx, &source, now)?;
        account.retired.push(source);
        // The wait was for the limit of the account the root left; a same-
        // account build continuation keeps any pending unsent reset wait and
        // re-arms it in case its timer fired while the move was in flight.
        if moving.is_account_move() {
            self.end_wait(tx, &mut account)?;
        } else if let Some(wait) = account.wait.as_ref().filter(|wait| !wait.sent) {
            self.arm_wait(tx, wait)?;
        }
        self.end_move(tx)?;
        write(tree, &account)?;
        if was_recovery {
            self.settle_waits(tx, tree, now)?;
        }
        // Release adopted runnable turns on the successor line strictly AFTER
        // this transaction commits the root switch to its genesis, using the
        // existing `LineControl::Release` variant with additive fields so an
        // older line build ignores them cleanly without deserialization failure.
        if moving.adopted_active {
            let admit = moving
                .adopted_paused
                .then(|| moving.adopted_admit.clone())
                .flatten();
            self.enqueue_control(
                tx,
                line,
                &format!("resume-adopted:{line}"),
                Expectations::default(),
                &LineControl::Release {
                    move_no: account.moves,
                    resume_adopted: true,
                    admit,
                },
                now,
            )?;
        }
        if moving.is_account_move()
            && let Some(turn) = moving.turn
            && Self::first_prompt(tx, tree, &moving.waiting)?.is_none()
        {
            self.resubmit(tx, tree, &turn, now)?;
        }
        self.send_waiting(tx, tree, &moving.waiting, moving.adopted_active, now)
    }

    /// Ends a failed move. For an account move, lets the root go on where it
    /// was and says why. For a build-upgrade continuation, keeps the old line
    /// refused (never looping), settles unresolved commands and posts the
    /// failure without a dead-end `RecoverSession` remedy when `unrecoverable`.
    pub(super) fn fail_move(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        reason: &str,
        unrecoverable: bool,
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
                    resume_adopted: false,
                    admit: None,
                },
                now,
            )?;
        }
        if moving.reached {
            self.retire(tx, &moving.line, now)?;
            account.retired.push(moving.line.clone());
        }
        self.end_move(tx)?;
        if let Some(wait) = account.wait.as_ref().filter(|wait| !wait.sent) {
            self.arm_wait(tx, wait)?;
        }
        write(tree, &account)?;
        if !moving.is_account_move() {
            let root_id = tree.root_agent_id.clone();
            return self.refuse_creation_with_remedy(
                tx,
                tree,
                &root_id,
                Some(reason),
                &format!("upgrade-failed:{}", moving.line),
                now,
                !unrecoverable,
            );
        }
        Self::warn(
            tx,
            tree,
            format!(
                "the session was not moved to {} and stays on {from}: {reason}",
                moving.account
            ),
        )?;
        self.send_waiting(tx, tree, &moving.waiting, false, now)?;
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
        adopted_active: bool,
        now: i64,
    ) -> Result<()> {
        let first = (!adopted_active)
            .then(|| Self::first_prompt(tx, tree, waiting))
            .transpose()?
            .flatten()
            .map(|index| &waiting[index]);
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
        unrecoverable: bool,
        now: i64,
    ) -> Result<bool> {
        let account = read(tree)?;
        if account
            .moving
            .as_ref()
            .is_some_and(|moving| moving.line == *line)
        {
            self.fail_move(tx, tree, reason, unrecoverable, now)?;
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
            LineControl::Hold { move_no, .. } => {
                if account.moves == *move_no
                    && !applied(&|body| {
                        matches!(ControlReply::deserialize(body), Ok(ControlReply::Accepted))
                    })
                {
                    let is_account = account.moving.as_ref().is_some_and(Moving::is_account_move);
                    let reason = if is_account {
                        "the session started other work first"
                    } else {
                        "the session could not pause for build continuation"
                    };
                    // A rejected `Hold` may come from an older line build that
                    // does not understand `allow_refused` during a rolling
                    // deploy; only an explicit `unrecoverable: true` refusal
                    // suppresses `RecoverSession`.
                    self.fail_move(tx, tree, reason, false, now)?;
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
                    let reason = if account.moving.as_ref().is_some_and(Moving::is_account_move) {
                        "the new account's line was refused"
                    } else {
                        "the replacement line could not be created"
                    };
                    self.fail_move(tx, tree, reason, false, now)?;
                }
            }
            _ => return Ok(account.retired.contains(line)),
        }
        Ok(true)
    }
}
