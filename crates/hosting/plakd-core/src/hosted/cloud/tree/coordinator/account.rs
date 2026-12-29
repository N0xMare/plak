//! The account the root runs on, the usage limit that stopped its last turn,
//! the user's request to go on once that limit resets, and a move of the root
//! to another account (spec 02 §4.4.1).

use plakd_wire_types::AccountChoiceRefusal as Refusal;
use plakd_wire_types::v14::{RootAccountView, RootLimit};
use plakous::model::ModelErrorKind;
use plakous::sessions::feed::{FeedFact, FeedRecord, FeedTurnOutcome};

use super::super::{RootAccountRefused, RootAccountRequest};
use super::{
    ControlReply, Database, Deserialize, LocalTimerKind, NodeLineId, ProductAgentTree, Result,
    Serialize, Submission, SubmissionKind, TopologyErrorCode, TreeCoordinator, TreeStoreError,
    Value, encode, refusal, rows, topology_error,
};
use crate::hosted::cloud::Timer;
use crate::hosted::cloud::home::wire::kind_of;
use crate::hosted::product::QueueStep;
use crate::hosted::sessions::projector::{LastRootOutcome, SessionViewState};
use crate::hosted::sessions::{NoticeScope, TranscriptRow};
use crate::orchestration::tree::OperationRecord;

mod moving;
use moving::{MOVE, Moving};
pub(super) use moving::{keep_for_move, moving, retired_lines};

/// The operation row that holds [`RootAccount`], and its timer's key.
const ROOT_ACCOUNT: &str = "hosted:root-account";
/// The prefix of the command that resubmits a failed turn; the turn follows,
/// so one turn is resubmitted at most once, whoever asks for it.
const CONTINUE: &str = "continue:";
/// What a resubmission says when the failed turn had already done something:
/// its prompt and tool results are in the history the root reads.
const CONTINUE_TEXT: &str = "Continue the previous request from where it stopped. \
                             The tool results above are what actually ran.";

/// What the tree keeps about the root's account.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
struct RootAccount {
    /// The root turn that met the limit, and when, in Unix milliseconds. It
    /// holds while the session's view dates its limit from that time.
    limited: Option<(String, u64)>,
    /// The turn whose limit named its reset, and the newest such Unix second.
    reset: Option<(String, u64)>,
    /// The resubmission the user asked for.
    wait: Option<Wait>,
    /// Moves started so far; each names a line of its own.
    moves: u64,
    /// The move under way.
    moving: Option<Moving>,
    /// Lines the root ran on before a move, or that a failed move started.
    /// They stay closed until the session is deleted.
    retired: Vec<NodeLineId>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Wait {
    /// The failed turn it resubmits.
    turn: String,
    /// The Unix second it is due.
    at: u64,
    /// The resubmission is staged; the root has not started it yet.
    sent: bool,
}

fn read(tree: &ProductAgentTree) -> Result<RootAccount> {
    tree.operations()
        .get(ROOT_ACCOUNT)
        .map_or_else(
            || Ok(RootAccount::default()),
            |row| serde_json::from_str(&row.canonical_request),
        )
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

fn write(tree: &mut ProductAgentTree, account: &RootAccount) -> Result<()> {
    tree.put_hosted_operation(OperationRecord {
        operation_id: ROOT_ACCOUNT.to_owned(),
        caller_agent_id: tree.root_agent_id.clone(),
        tool_name: "hosted_root_account".to_owned(),
        canonical_request: encode(account)?.to_string(),
        request_digest: String::new(),
        fold: None,
        terminal_code: None,
        terminal_response: None,
    });
    Ok(())
}

fn refuse(reason: Refusal) -> Result<Value> {
    encode(RootAccountRefused {
        account_refused: reason,
    })
}

fn continue_command(turn: &str) -> String {
    format!("{CONTINUE}{turn}")
}

/// The turn that met the limit the root is under, and when, in Unix
/// milliseconds. A turn the host starts later does not replace it: only an
/// answer, a prompt or a move ends the limit.
fn limited_turn(account: &RootAccount, state: &SessionViewState) -> Option<(String, u64)> {
    let (_, at) = state.directory_attention.as_ref()?.quota_at_ms?;
    let kept = account.limited.clone().filter(|(_, since)| *since == at);
    // A limit from before the tree kept its turn.
    let last = || {
        let last = state.last_root_turn.as_ref()?;
        (last.outcome == Some(LastRootOutcome::Failed)).then(|| (last.turn_id.clone(), at))
    };
    kept.or_else(last)
}

/// The limit the root is under, without the accounts the root could move to,
/// which the tree does not know.
fn limit(account: &RootAccount, state: &SessionViewState) -> Option<RootLimit> {
    let (turn_id, at) = limited_turn(account, state)?;
    let reset = account.reset.as_ref().filter(|(turn, _)| *turn == turn_id);
    Some(RootLimit {
        since: at / 1000,
        resets_at: reset.map(|(_, at)| *at),
        alternatives: Vec::new(),
        continue_at: account.wait.as_ref().map(|wait| wait.at),
        turn_id,
    })
}

/// Keeps which of the root's turns in `records` met the limit that `state`,
/// the view after them, dates.
pub(super) fn keep_limited_turn(
    tree: &mut ProductAgentTree,
    state: &SessionViewState,
    records: &[FeedRecord],
) -> Result<()> {
    let limit = state.directory_attention.as_ref();
    let Some((_, at)) = limit.and_then(|times| times.quota_at_ms) else {
        return Ok(());
    };
    let mut account = read(tree)?;
    if account
        .limited
        .as_ref()
        .is_some_and(|(_, since)| *since == at)
    {
        return Ok(());
    }
    let mut facts = records
        .iter()
        .filter(|record| record.header().committed_at_ms == at)
        .flat_map(FeedRecord::facts);
    let turn = facts.find_map(|fact| match fact {
        FeedFact::TurnTerminal {
            turn_id,
            outcome:
                FeedTurnOutcome::Failed {
                    model_kind: Some(ModelErrorKind::QuotaExceeded),
                    ..
                },
            ..
        } => Some(turn_id.to_string()),
        _ => None,
    });
    if let Some(turn) = turn {
        account.limited = Some((turn, at));
        write(tree, &account)?;
    }
    Ok(())
}

/// When the tree resubmits the root's failed turn, while the user waits.
pub(super) fn continue_at(tree: &ProductAgentTree) -> Result<Option<u64>> {
    Ok(read(tree)?.wait.map(|wait| wait.at))
}

/// The root's account as a client is shown it.
pub(super) fn view(
    tree: &ProductAgentTree,
    state: &SessionViewState,
) -> Result<Option<RootAccountView>> {
    let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
    let account = read(tree)?;
    Ok(kind_of(&root.account).map(|kind| RootAccountView {
        kind,
        account: root.account.clone(),
        moving_to: account.moving.as_ref().map(|moving| moving.account.clone()),
        limit: limit(&account, state),
    }))
}

/// Whether `submission` is a prompt that is to run at once, not a follow-up.
fn starts_now(submission: &Submission) -> bool {
    submission.kind == SubmissionKind::RootStart && submission.target_turn_id.is_none()
}

/// How a root submission treats the line's paused queue: the resubmission of
/// a failed turn resumes it, and a follow-up sent while the root waits for
/// that joins it.
pub(super) fn queue_step(
    tree: &ProductAgentTree,
    submission: &Submission,
) -> Result<Option<QueueStep>> {
    if submission.command_id.starts_with(CONTINUE) {
        return Ok(Some(QueueStep::Resume));
    }
    let waits = submission.kind == SubmissionKind::RootStart
        && submission.target_turn_id.is_some()
        && read(tree)?.wait.is_some_and(|wait| !wait.sent);
    Ok(waits.then_some(QueueStep::Hold))
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    fn root_state(tx: &D::Tx<'_>, tree: &ProductAgentTree) -> Result<SessionViewState> {
        let id = rows::root_session_id(tx, tree)?;
        Ok(rows::view_state(tx, &id)?.map_or_else(SessionViewState::default, |(_, state)| state))
    }

    /// Keeps when the limit that failed root turn `turn` resets. A turn the
    /// host started while the user waits can meet a later limit: the wait
    /// then ends when that one does.
    pub(super) fn limit_reset(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        turn: String,
        resets_at: u64,
    ) -> Result<Value> {
        if tree
            .hosted_line_node(line)
            .is_none_or(|node| node.agent_id != tree.root_agent_id)
        {
            return refusal(
                TopologyErrorCode::GrantDenied,
                "only the root's line names its account's limit",
            );
        }
        let mut account = read(tree)?;
        if let Some(wait) = account
            .wait
            .as_mut()
            .filter(|wait| !wait.sent && wait.turn != turn)
        {
            wait.at = resets_at;
            self.arm_wait(tx, wait)?;
        }
        // Another turn of the host's that met the limit says when the limit
        // of the stopped turn resets. The message can precede the turn's end.
        let limited = limited_turn(&account, &Self::root_state(tx, tree)?);
        account.reset = Some((limited.map_or(turn, |(limited, _)| limited), resets_at));
        write(tree, &account)?;
        encode(ControlReply::Accepted)
    }

    pub(super) fn root_account(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        request: RootAccountRequest,
        now: i64,
    ) -> Result<Value> {
        let mut account = read(tree)?;
        let limit = limit(&account, &Self::root_state(tx, tree)?);
        let limited = |turn: &String| limit.as_ref().is_some_and(|limit| limit.turn_id == *turn);
        match request {
            RootAccountRequest::Move { from, to, turn } => {
                let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
                if from != root.account {
                    return refuse(Refusal::Failed {
                        reason: format!("the session runs on {} now", root.account),
                    });
                }
                return self.start_move(tx, tree, account, to, turn, now);
            }
            RootAccountRequest::ContinueAtReset { turn } => {
                if account.moving.is_some()
                    || tree.hosted_active_turn(&tree.root_agent_id).is_some()
                {
                    return refuse(Refusal::RootBusy);
                }
                let Some(limit) = limit.filter(|limit| limit.turn_id == turn) else {
                    return refuse(Refusal::NoFailedTurn);
                };
                if account.wait.is_some() || tree.command(&continue_command(&turn)).is_some() {
                    return refuse(Refusal::AlreadyContinued);
                }
                let Some(at) = limit.resets_at else {
                    return refuse(Refusal::NoResetTime);
                };
                let wait = Wait {
                    turn,
                    at,
                    sent: false,
                };
                self.arm_wait(tx, &wait)?;
                account.wait = Some(wait);
            }
            RootAccountRequest::CancelContinue { turn } => {
                if account.wait.as_ref().is_some_and(|wait| wait.sent) {
                    return refuse(Refusal::AlreadyContinued);
                }
                let moved = account.moving.as_mut().and_then(|moving| {
                    moving
                        .turn
                        .take_if(|held| turn.as_ref().is_none_or(|turn| turn == held))
                });
                // With nothing to withdraw it is withdrawn already, or was
                // never asked for.
                if moved.is_none() && !turn.as_ref().is_none_or(limited) {
                    return refuse(Refusal::NoFailedTurn);
                }
                self.end_wait(tx, &mut account)?;
            }
        }
        write(tree, &account)?;
        encode(ControlReply::Accepted)
    }

    /// A new prompt the user sent instead of waiting ends the wait.
    pub(super) fn prompted(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        submission: &Submission,
    ) -> Result<()> {
        if !starts_now(submission) || submission.command_id.starts_with(CONTINUE) {
            return Ok(());
        }
        let mut account = read(tree)?;
        if account.wait.as_ref().is_some_and(|wait| !wait.sent) {
            self.end_wait(tx, &mut account)?;
            write(tree, &account)?;
        }
        Ok(())
    }

    fn arm_wait(&self, tx: &D::Tx<'_>, wait: &Wait) -> Result<()> {
        let due = i64::try_from(wait.at)
            .ok()
            .and_then(|at| at.checked_mul(1000))
            .unwrap_or(i64::MAX);
        self.object
            .bind(tx)?
            .set_timer(LocalTimerKind::LimitReset, ROOT_ACCOUNT, due)?;
        Ok(())
    }

    fn end_wait(&self, tx: &D::Tx<'_>, account: &mut RootAccount) -> Result<()> {
        account.wait = None;
        self.object
            .bind(tx)?
            .cancel_timer(LocalTimerKind::LimitReset, ROOT_ACCOUNT)?;
        Ok(())
    }

    /// Timers do not outlive an activation of the tree; the wait does.
    pub(super) fn rebuild_account_timers(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
    ) -> Result<()> {
        let account = read(tree)?;
        if let Some(moving) = &account.moving {
            self.arm_move(tx, moving)?;
        }
        match account.wait.filter(|wait| !wait.sent) {
            Some(wait) => self.arm_wait(tx, &wait),
            None => Ok(()),
        }
    }

    pub(super) fn account_timer(&self, timer: &Timer, key: &str, now: i64) -> Result<()> {
        self.store.update_with(|tx, tree| {
            if !self.object.bind(tx)?.take_timer(timer, now)? {
                return Ok(());
            }
            if key == MOVE {
                return self.fail_move(tx, tree, "it did not finish in time", now);
            }
            self.continue_root(tx, tree, now)
        })
    }

    /// Resubmits the failed turn the user waits for. The root may have run
    /// turns of the host since; then its last turn's prompt is not the
    /// user's, and the history says what is left to do.
    fn continue_root(&self, tx: &D::Tx<'_>, tree: &mut ProductAgentTree, now: i64) -> Result<()> {
        let mut account = read(tree)?;
        // A move decides first where the root goes on.
        let Some(wait) = account
            .wait
            .clone()
            .filter(|wait| !wait.sent && account.moving.is_none())
        else {
            return Ok(());
        };
        self.end_wait(tx, &mut account)?;
        if self.resubmit(tx, tree, &wait.turn, now)? {
            account.wait = Some(Wait {
                at: now.max(0).unsigned_abs() / 1000,
                sent: true,
                ..wait
            });
        }
        write(tree, &account)
    }

    /// Submits the failed root turn `turn` once more, on the line the root
    /// runs on now. False, with a warning in the transcript, when the session
    /// refused it.
    fn resubmit(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        turn: &str,
        now: i64,
    ) -> Result<bool> {
        let text = Self::root_state(tx, tree)?
            .last_root_turn
            .filter(|last| last.turn_id == turn && !last.committed_after_prompt)
            .and_then(|last| last.prompt)
            .unwrap_or_else(|| CONTINUE_TEXT.to_owned());
        let command = continue_command(turn);
        let reply = self.submit(
            tx,
            tree,
            &Submission {
                command_id: command.clone(),
                kind: SubmissionKind::RootStart,
                queue_item_id: command.clone(),
                queue_item_revision: 1,
                target_turn_id: None,
                canonical_command: text,
                submitted_at_ms: now.max(0).unsigned_abs(),
            },
            now,
        )?;
        if reply.as_str() == Some(&command) {
            return Ok(true);
        }
        let reason = reply["message"]
            .as_str()
            .unwrap_or("the session refused it");
        Self::warn(
            tx,
            tree,
            format!("the stopped request was not continued: {reason}"),
        )?;
        Ok(false)
    }

    fn warn(tx: &D::Tx<'_>, tree: &ProductAgentTree, text: String) -> Result<()> {
        let id = rows::root_session_id(tx, tree)?;
        let row = TranscriptRow::warning(NoticeScope::Session, text);
        rows::post_notice(tx, &id, None, row)
    }

    /// Ends the wait once the resubmission started or was refused, or the
    /// root ran again without it. A turn the host started that got an answer
    /// shows the account works again, so the resubmission is due now.
    pub(super) fn settle_root_account(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<()> {
        let mut account = read(tree)?;
        let Some(wait) = account.wait.as_ref().filter(|_| account.moving.is_none()) else {
            return Ok(());
        };
        if wait.sent {
            let waiting = tree
                .command(&continue_command(&wait.turn))
                .is_some_and(|command| command.unresolved() && command.turn_id.is_none());
            if waiting {
                return Ok(());
            }
        } else {
            let state = Self::root_state(tx, tree)?;
            if state
                .directory_attention
                .is_some_and(|times| times.quota_at_ms.is_some())
            {
                return Ok(());
            }
            let id = rows::root_session_id(tx, tree)?;
            if let Some(last) = &state.last_root_turn
                && rows::submission(tx, &id, &last.command_id)?
                    .is_none_or(|submission| submission.kind == SubmissionKind::HostWake)
            {
                return self.continue_root(tx, tree, now);
            }
        }
        self.end_wait(tx, &mut account)?;
        write(tree, &account)
    }
}
