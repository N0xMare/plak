//! The account the root runs on, the usage limit that stopped its last turn,
//! the user's request to go on once that limit resets, and a move of the root
//! to another account (spec 02 §4.4.1).

use std::collections::BTreeMap;

use plakd_wire_types::AccountChoiceRefusal as Refusal;
use plakd_wire_types::v14::{RootAccountView, RootLimit};
use serde::de::DeserializeOwned;

use super::super::{RootAccountRefused, RootAccountRequest};
use super::{
    ControlReply, Database, Deserialize, LocalTimerKind, NodeLineId, ProductAgentTree, Result,
    Serialize, Submission, SubmissionKind, TopologyErrorCode, TreeCoordinator, TreeStoreError,
    Value, encode, refusal, rows, topology_error,
};
use crate::hosted::cloud::Timer;
use crate::hosted::cloud::home::wire::kind_of;
use crate::hosted::product::QueueStep;
use crate::hosted::sessions::projector::{LastRootTurn, MailCommand, SessionViewState};
use crate::hosted::sessions::{NoticeScope, TranscriptRow};
use crate::orchestration::tree::OperationRecord;

mod moving;
use moving::{MOVE, Moving};
pub(super) use moving::{keep_for_move, moving, retired_lines, upgrading};

/// The operation row that holds [`RootAccount`], and its timer's key.
const ROOT_ACCOUNT: &str = "hosted:root-account";
/// The operation row that holds [`Framed`]. An older build rewrites the rows
/// it knows without the fields it does not, so this one stands apart.
const FRAMED_MAIL: &str = "hosted:framed-mail";
/// The prefix of the command that resubmits a failed turn; the turn follows,
/// so one turn is resubmitted at most once, whoever asks for it.
const CONTINUE: &str = "continue:";
/// What a resubmission says when the failed turn had already done something:
/// its prompt and tool results are in the history the root reads.
const CONTINUE_TEXT: &str = "Continue the previous request from where it stopped. \
                             The tool results above are what actually ran.";

/// Under a limit from before its turn was stored, when a turn of the host may
/// have run since.
const UNKNOWN_TURN: &str = "the host does not know which request the limit stopped, so it sends \
                            none again; send it yourself if you still need it";

/// What the tree keeps about the root's account.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
struct RootAccount {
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

/// The user's last prompt that came with mail: its turn, and that mail as in
/// [`MailCommand::mail`]. The command that carried it may be pruned before the
/// prompt is sent again.
type Framed = Option<(String, Vec<Vec<String>>)>;

fn read(tree: &ProductAgentTree) -> Result<RootAccount> {
    stored(tree, ROOT_ACCOUNT)
}

fn write(tree: &mut ProductAgentTree, account: &RootAccount) -> Result<()> {
    store(tree, ROOT_ACCOUNT, "hosted_root_account", account)
}

fn stored<T: Default + DeserializeOwned>(tree: &ProductAgentTree, id: &str) -> Result<T> {
    tree.operations()
        .get(id)
        .map_or_else(
            || Ok(T::default()),
            |row| serde_json::from_str(&row.canonical_request),
        )
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

fn store(tree: &mut ProductAgentTree, id: &str, name: &str, value: &impl Serialize) -> Result<()> {
    tree.put_hosted_operation(OperationRecord {
        operation_id: id.to_owned(),
        caller_agent_id: tree.root_agent_id.clone(),
        tool_name: name.to_owned(),
        canonical_request: encode(value)?.to_string(),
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

/// The mail that the prompt `command` sends again came with, if it does.
pub(super) fn resent_mail(tree: &ProductAgentTree, command: &str) -> Result<Vec<Vec<String>>> {
    let Some(mut turn) = command.strip_prefix(CONTINUE) else {
        return Ok(Vec::new());
    };
    let framed: Framed = stored(tree, FRAMED_MAIL)?;
    let (kept, last) = framed.unwrap_or_default();
    if kept == turn {
        return Ok(last);
    }
    // A build that did not keep it may have run that turn, and those before
    // it. The command that opened a turn was accepted before its steers.
    let mut openers = BTreeMap::new();
    for command in tree.commands().values() {
        if command.recipient == tree.root_agent_id
            && let Some(turn) = command.turn_id.as_deref()
        {
            let opener = openers.entry(turn).or_insert(command);
            if command.accepted_seq < opener.accepted_seq {
                *opener = command;
            }
        }
    }
    let mut mail = Vec::new();
    while let Some(opener) = openers.remove(turn) {
        if !opener.framed_mail().is_empty() {
            mail.push(opener.framed_mail().to_vec());
        }
        let Some(before) = opener.command_id.strip_prefix(CONTINUE) else {
            break;
        };
        if kept == before {
            mail.extend(last);
            break;
        }
        turn = before;
    }
    Ok(mail)
}

/// Keeps the mail of the root's last prompt, which one of `commands` carried.
/// A turn of the host is never sent again and changes nothing.
pub(super) fn keep_framed_mail(
    tree: &mut ProductAgentTree,
    last: Option<&LastRootTurn>,
    commands: &[MailCommand],
) -> Result<()> {
    let Some(last) = last.filter(|last| last.prompt.is_some()) else {
        return Ok(());
    };
    let mut carried = commands.iter();
    let Some(sent) = carried.find(|sent| sent.command_id == last.command_id) else {
        return Ok(());
    };
    let framed: Framed = stored(tree, FRAMED_MAIL)?;
    // Once kept, the mail of the prompt before it is gone.
    if framed.is_none_or(|(turn, _)| turn != last.turn_id) {
        let framed: Framed = Some((last.turn_id.clone(), sent.mail.clone()));
        store(tree, FRAMED_MAIL, "hosted_framed_mail", &framed)?;
    }
    Ok(())
}

/// The limit the root is under, without the accounts the root could move to,
/// which the tree does not know. `None` also under a limit whose turn is
/// unknown: nothing can be sent again then.
fn limit(account: &RootAccount, state: &SessionViewState) -> Option<RootLimit> {
    let turn_id = state.limited_turn()?.to_owned();
    let (_, at) = state.directory_attention.as_ref()?.quota_at_ms?;
    let reset = account.reset.as_ref().filter(|(turn, _)| *turn == turn_id);
    Some(RootLimit {
        since: at / 1000,
        resets_at: reset.map(|(_, at)| *at),
        alternatives: Vec::new(),
        continue_at: account.wait.as_ref().map(|wait| wait.at),
        turn_id,
    })
}

/// Why a turn that is not the limited one is not sent again.
fn not_limited(state: &SessionViewState) -> Refusal {
    if state.is_limited() && state.limited_turn().is_none() {
        let reason = UNKNOWN_TURN.to_owned();
        return Refusal::Failed { reason };
    }
    Refusal::NoFailedTurn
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
        moving_to: account
            .moving
            .as_ref()
            .filter(|moving| moving.is_account_move())
            .map(|moving| moving.account.clone()),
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
        let state = Self::root_state(tx, tree)?;
        let limited = state.limited_turn().map_or(turn, str::to_owned);
        account.reset = Some((limited, resets_at));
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
        let state = Self::root_state(tx, tree)?;
        let limit = limit(&account, &state);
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
                    return refuse(not_limited(&state));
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
                    return refuse(not_limited(&state));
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
                return self.fail_move(tx, tree, "it did not finish in time", false, now);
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
        // Persist the cleared wait before `resubmit` so a build-upgrade move
        // started inside `submit` sees current account state and is never
        // overwritten by a stale local snapshot afterwards.
        write(tree, &account)?;
        if self.resubmit(tx, tree, &wait.turn, now)? {
            let mut account = read(tree)?;
            account.wait = Some(Wait {
                at: now.max(0).unsigned_abs() / 1000,
                sent: true,
                ..wait
            });
            write(tree, &account)?;
        }
        Ok(())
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
            if state.is_limited() {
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
