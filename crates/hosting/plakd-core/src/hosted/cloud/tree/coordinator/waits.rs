use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::hosted::cloud::{LocalTimerKind, Timer};
use crate::hosted::sessions::digest_parts;
use crate::orchestration::protocol::{
    AttemptStatus, MessagePriority, MessagePurpose, NodeStatus, WaitAgentsRequest,
};
use crate::orchestration::tree::{MailRecord, OperationRecord, TopologyError};

use super::super::{TopologyCall, TopologyReply, WAIT_OUTPUT_BYTES, WaitResult, WaitRow};
use super::{
    Database, Expectations, LineControl, NodeLineId, ProductAgentTree, Result, TopologyErrorCode,
    TreeCoordinator, TreeStoreError, Value, encode, product,
};
use crate::hosted::cloud::line::topology::call_identity;

pub(super) const WAIT: &str = "hosted_wait";
pub(super) const TOPOLOGY: &str = "hosted_topology";

/// What a cell's parked `wait_agents` answers when the turn that sent it
/// ended.
const WAIT_TURN_ENDED: &str = "the turn that sent this wait_agents ended, so the wait was \
    abandoned; the agents' results reach you as messages, and wait_agents can be called again";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct ReceiptScope {
    pub(super) call: String,
    pub(super) turn: Option<String>,
}

pub(super) enum ReceiptEnd<'a> {
    /// A turn's committed tool results, which the Line named by
    /// `call_identity` when it sent their topology calls.
    History {
        turn: &'a plakous::model::TurnId,
        calls: &'a [plakous::model::CallId],
    },
    Terminal {
        turn: &'a str,
        closed: bool,
        recovering: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct Wait {
    call: String,
    line: NodeLineId,
    #[serde(default)]
    attempt: Option<crate::orchestration::protocol::AttemptId>,
    targets: Vec<String>,
    #[serde(default)]
    named: bool,
    deadline: i64,
    #[serde(default)]
    turn: Option<String>,
    #[serde(default)]
    consumed: Consumption,
    /// Sent by a Code Mode cell: a committed tool result never names it,
    /// and the Line reports when the cell stored its answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    nested: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Consumption {
    mail: Vec<MailRecord>,
    witnesses: Vec<String>,
}

impl Consumption {
    fn is_empty(&self) -> bool {
        self.mail.is_empty() && self.witnesses.is_empty()
    }
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    pub(super) fn wait_tool(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        call: &TopologyCall,
        request: &WaitAgentsRequest,
        record: &mut OperationRecord,
        now: i64,
    ) -> Result<std::result::Result<Option<Value>, TopologyError>> {
        let caller = record.caller_agent_id.as_str();
        let (targets, timeout) = match tree.hosted_wait_scope(caller, request) {
            Ok(scope) => scope,
            Err(error) => return Ok(Err(error)),
        };
        let mut wait = Wait {
            call: call.call.clone(),
            line: line.clone(),
            attempt: call.attempt.clone(),
            targets,
            named: request.agent_ids.is_some(),
            deadline: now.saturating_add(i64::try_from(timeout).unwrap_or(i64::MAX)),
            turn: tree.hosted_active_turn(caller).map(str::to_owned),
            consumed: Consumption::default(),
            nested: call.nested,
        };
        let reply = if let Some((reply, consumed)) =
            wait_result(tree, caller, &wait.targets, wait.named, false)?
        {
            wait.consumed = consumed;
            Some(encode(reply)?)
        } else {
            if !wait.named
                && wait.targets.iter().all(|id| {
                    tree.nodes()
                        .get(id)
                        .is_none_or(|node| node.status.settles_a_wait())
                })
            {
                return Ok(Err(TopologyError::new(
                    TopologyErrorCode::NoPendingChildren,
                    "no pending children or unread mail",
                )));
            }
            self.object
                .bind(tx)
                .and_then(|protocol| {
                    protocol.set_timer(
                        LocalTimerKind::WaitAgent,
                        &record.operation_id,
                        wait.deadline,
                    )
                })
                .map_err(product::protocol_error)?;
            None
        };
        record.tool_name = WAIT.to_owned();
        record.canonical_request = encode(&wait)?.to_string();
        Ok(Ok(reply))
    }

    pub(super) fn rebuild_wait_timers(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
    ) -> Result<()> {
        let protocol = self.object.bind(tx).map_err(product::protocol_error)?;
        for record in pending_waits(tree) {
            protocol
                .set_timer(
                    LocalTimerKind::WaitAgent,
                    &record.operation_id,
                    read_wait(record)?.deadline,
                )
                .map_err(product::protocol_error)?;
        }
        Ok(())
    }

    pub(super) fn settle_waits(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<()> {
        // A child that ended in its own copy goes `sealing` first, so no
        // wait settles on it before its candidate is recorded.
        self.settle_vcs(tx, tree, now)?;
        let records: Vec<_> = pending_waits(tree).cloned().collect();
        for record in records {
            self.settle_wait(tx, tree, record, now)?;
        }
        Ok(())
    }

    pub(super) fn expire_wait(&self, timer: &Timer, key: &str, now: i64) -> Result<()> {
        self.store.update_with(|tx, tree| {
            let protocol = self.object.bind(tx).map_err(product::protocol_error)?;
            if protocol
                .take_timer(timer, now)
                .map_err(product::protocol_error)?
                && let Some(record) = tree.operations().get(key).cloned()
                && record.tool_name == WAIT
                && record.terminal_response.is_none()
            {
                self.settle_wait(tx, tree, record, now)?;
            }
            Ok(())
        })
    }

    fn settle_wait(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        mut record: OperationRecord,
        now: i64,
    ) -> Result<()> {
        let mut wait = read_wait(&record)?;
        if tree
            .nodes()
            .get(&record.caller_agent_id)
            .is_none_or(|node| {
                matches!(
                    node.status,
                    NodeStatus::Closed | NodeStatus::RecoveryRequired
                ) || node.attempt_id != wait.attempt
            })
        {
            return self.retire_wait(tx, tree, &record.operation_id);
        }
        if wait
            .turn
            .as_deref()
            .is_some_and(|turn| tree.hosted_active_turn(&record.caller_agent_id) != Some(turn))
        {
            return self.retire_wait(tx, tree, &record.operation_id);
        }
        if let Some((result, consumed)) = wait_result(
            tree,
            &record.caller_agent_id,
            &wait.targets,
            wait.named,
            wait.deadline <= now,
        )? {
            wait.consumed = consumed;
            record.canonical_request = encode(&wait)?.to_string();
            record.terminal_response = Some(
                encode(TopologyReply::Completed {
                    result: encode(&result)?,
                })?
                .to_string(),
            );
            self.enqueue_control(
                tx,
                &wait.line,
                &format!("wait:{}", record.operation_id),
                Expectations {
                    attempt: wait.attempt,
                    ..Expectations::default()
                },
                &LineControl::WaitResult {
                    call: wait.call,
                    result,
                },
                now,
            )?;
            self.object
                .bind(tx)
                .and_then(|protocol| {
                    protocol.cancel_timer(LocalTimerKind::WaitAgent, &record.operation_id)
                })
                .map_err(product::protocol_error)?;
            tree.put_hosted_operation(record);
        }
        Ok(())
    }

    fn retire_wait(&self, tx: &D::Tx<'_>, tree: &mut ProductAgentTree, id: &str) -> Result<()> {
        self.object
            .bind(tx)
            .and_then(|protocol| protocol.cancel_timer(LocalTimerKind::WaitAgent, id))
            .map_err(product::protocol_error)?;
        tree.remove_hosted_operation(id);
        Ok(())
    }

    /// Retires the receipts of `caller`'s topology calls whose answers a
    /// Code Mode cell stored, the nested equivalent of a committed tool
    /// result: a wait's consumed mail stays consumed.
    pub(super) fn retire_cell_answers(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        caller: &str,
        calls: &[String],
    ) -> Result<()> {
        let mut taken = Vec::new();
        for record in tree.operations().values().filter(|record| {
            matches!(record.tool_name.as_str(), WAIT | TOPOLOGY) && record.caller_agent_id == caller
        }) {
            let scope = serde_json::from_str::<Option<ReceiptScope>>(&record.canonical_request)
                .map_err(|error| TreeStoreError::corrupt(error.to_string()))?
                .unwrap_or_default();
            if calls.contains(&scope.call) {
                taken.push((record.operation_id.clone(), record.tool_name == WAIT));
            }
        }
        for (id, wait) in taken {
            if wait {
                self.retire_wait(tx, tree, &id)?;
            } else {
                tree.remove_hosted_operation(&id);
            }
        }
        Ok(())
    }

    pub(super) fn finalize_topology_receipts(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        caller: &str,
        end: ReceiptEnd<'_>,
        now: i64,
    ) -> Result<()> {
        let records: Vec<_> = tree
            .operations()
            .values()
            .filter(|record| {
                matches!(record.tool_name.as_str(), WAIT | TOPOLOGY)
                    && record.caller_agent_id == caller
            })
            .map(|record| record.operation_id.clone())
            .collect();
        for id in records {
            let Some(record) = tree.operations().get(&id) else {
                continue;
            };
            // Old, unscoped receipts also expire on the caller's next terminal.
            let scope = serde_json::from_str::<Option<ReceiptScope>>(&record.canonical_request)
                .map_err(|error| TreeStoreError::corrupt(error.to_string()))?
                .unwrap_or_default();
            let matches = match &end {
                ReceiptEnd::History { turn, calls } => {
                    let turn = turn.to_string();
                    calls
                        .iter()
                        .any(|call| call_identity(&turn, &call.to_string()) == scope.call)
                }
                ReceiptEnd::Terminal { turn, .. } => {
                    scope.turn.as_deref().is_none_or(|bound| bound == *turn)
                }
            };
            if !matches {
                continue;
            }
            if record.tool_name != WAIT {
                tree.remove_hosted_operation(&id);
                continue;
            }
            let pending = record.terminal_response.is_none();
            let wait = read_wait(record)?;
            if matches!(
                end,
                ReceiptEnd::Terminal {
                    recovering: true,
                    ..
                }
            ) && !wait.consumed.is_empty()
            {
                continue;
            }
            if wait.nested && pending {
                // The cell outlives the turn that sent its wait; answer its
                // call so its `await` ends. The watched children's results
                // reach the idle root as messages.
                self.enqueue_control(
                    tx,
                    &wait.line,
                    &format!("wait-refused:{id}"),
                    Expectations {
                        attempt: wait.attempt.clone(),
                        ..Expectations::default()
                    },
                    &LineControl::WaitRefused {
                        call: wait.call.clone(),
                        code: TopologyErrorCode::WaitCallerSettled,
                        message: WAIT_TURN_ENDED.to_owned(),
                    },
                    now,
                )?;
            }
            if matches!(end, ReceiptEnd::Terminal { closed: false, .. }) {
                for witness in wait.consumed.witnesses {
                    tree.remove_hosted_operation(&witness);
                }
                for mail in wait.consumed.mail {
                    tree.hosted_restore_wait_mail(mail);
                }
            }
            self.retire_wait(tx, tree, &id)?;
        }
        Ok(())
    }
}

pub(super) fn prune_closed_receipts(tree: &mut ProductAgentTree) {
    // An obsolete caller cannot execute again even if it sends an old call
    // at a new sequence. Current attempts keep their replay identities.
    let stale: Vec<_> = tree
        .operations()
        .values()
        .filter(|record| {
            matches!(record.tool_name.as_str(), WAIT | TOPOLOGY)
                && record.terminal_response.is_some()
                && tree
                    .nodes()
                    .get(&record.caller_agent_id)
                    .is_none_or(|node| node.status == NodeStatus::Closed)
                && (record.tool_name != WAIT
                    || read_wait(record).is_ok_and(|wait| wait.consumed.is_empty()))
        })
        .map(|record| record.operation_id.clone())
        .collect();
    for id in stale {
        tree.remove_hosted_operation(&id);
    }
}

fn pending_waits(tree: &ProductAgentTree) -> impl Iterator<Item = &OperationRecord> {
    tree.operations()
        .values()
        .filter(|record| record.tool_name == WAIT && record.terminal_response.is_none())
}

fn read_wait(record: &OperationRecord) -> Result<Wait> {
    serde_json::from_str(&record.canonical_request)
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

fn wait_result(
    tree: &mut ProductAgentTree,
    caller: &str,
    ids: &[String],
    named: bool,
    timed_out: bool,
) -> Result<Option<(WaitResult, Consumption)>> {
    let mut result = WaitResult {
        timed_out,
        ..WaitResult::default()
    };
    result.agents = ids
        .iter()
        .filter_map(|id| tree.nodes().get(id))
        .map(|node| WaitRow {
            agent_id: node.agent_id.clone(),
            status: node.status,
            attempt: None,
        })
        .collect();
    let mail_ids = tree.hosted_mail_ids(caller);
    // As native `poll_wait`: only a question, a reply or urgent mail wakes
    // a wait early; deferred chatter rides along with whatever does.
    let mail_wakes = mail_ids.iter().any(|id| {
        tree.mail(id).is_some_and(|mail| {
            matches!(
                mail.purpose,
                MessagePurpose::Question | MessagePurpose::Reply
            ) || mail.priority == MessagePriority::Urgent
        })
    });
    // A named wait on an all-delivered set rereads it at once; any unread
    // mail rides along, ahead of the rereads in the budget.
    let reread = named
        && !ids.is_empty()
        && result.agents.iter().all(|row| {
            row.status.settles_a_wait()
                && tree.attempt(&row.agent_id).is_some_and(|attempt| {
                    tree.operations()
                        .contains_key(&delivery_key(caller, attempt))
                })
        });
    if reread && mail_ids.is_empty() {
        reread_outputs(tree, &mut result)?;
        return Ok(Some((result, Consumption::default())));
    }
    // Deferred mail that is all a bare wait has pending returns at once.
    let mail_only = !named
        && !mail_ids.is_empty()
        && ids.iter().all(|id| {
            tree.nodes()
                .get(id)
                .is_none_or(|node| node.status.settles_a_wait())
        });
    let result_mail: BTreeMap<_, _> = mail_ids
        .iter()
        .filter_map(|id| {
            let mail = tree.mail(id)?;
            Some((result_identity(mail)?, mail))
        })
        .collect();
    let mut delivered = Vec::new();
    let mut paired = BTreeSet::new();
    for index in 0..result.agents.len() {
        let row = &result.agents[index];
        let Some(attempt) = tree
            .attempt(&row.agent_id)
            .filter(|_| row.status.settles_a_wait())
        else {
            continue;
        };
        let witness = delivery_key(caller, attempt);
        if tree.operations().contains_key(&witness) {
            continue;
        }
        let identity = (row.agent_id.clone(), attempt.attempt_id.to_string());
        let pair = result_mail.get(&identity);
        if let Some(mail) = pair {
            let mut mail = (*mail).clone();
            paired.insert(mail.message_id.clone());
            mail.body.clear();
            result.mail.push(mail);
        }
        result.agents[index].attempt = Some(attempt.clone());
        if !delivered.is_empty() && !wait_fits(&result)? {
            result.agents[index].attempt = None;
            result.omitted_outputs += 1;
            if pair.is_some() {
                result.mail.pop();
                result.omitted_mail += 1;
            }
        } else {
            delivered.push(witness);
        }
    }
    let mut mail_full = false;
    for id in mail_ids {
        if paired.contains(&id) {
            continue;
        }
        let Some(mail) = tree.mail(&id) else { continue };
        result.mail.push(mail.clone());
        if mail_full || ((!delivered.is_empty() || result.mail.len() > 1) && !wait_fits(&result)?) {
            result.mail.pop();
            result.omitted_mail += 1;
            mail_full = true;
        } else if let Some((sender, attempt)) = result_identity(mail)
            && let Some(attempt) = tree
                .attempt(&sender)
                .filter(|row| row.attempt_id.as_str() == attempt)
            && tree
                .nodes()
                .get(&sender)
                .is_some_and(|node| node.status.settles_a_wait())
        {
            let witness = delivery_key(caller, attempt);
            if !tree.operations().contains_key(&witness) && !delivered.contains(&witness) {
                delivered.push(witness);
            }
        }
    }
    result.mail.sort_unstable_by(|a, b| {
        a.message_id
            .len()
            .cmp(&b.message_id.len())
            .then_with(|| a.message_id.cmp(&b.message_id))
    });
    if reread {
        reread_outputs(tree, &mut result)?;
    }
    if !timed_out && delivered.is_empty() && !mail_wakes && !reread && !mail_only {
        return Ok(None);
    }
    let mut consumed = Consumption::default();
    for mail in &result.mail {
        consumed.mail.extend(tree.mail(&mail.message_id).cloned());
        tree.hosted_ack_wait_mail(&mail.message_id);
    }
    for witness in delivered {
        consumed.witnesses.push(witness.clone());
        tree.put_hosted_operation(OperationRecord {
            operation_id: witness,
            caller_agent_id: caller.to_owned(),
            tool_name: "hosted_wait_delivery".to_owned(),
            canonical_request: "null".to_owned(),
            request_digest: String::new(),
            terminal_code: None,
            terminal_response: Some("null".to_owned()),
            fold: None,
        });
    }
    Ok(Some((result, consumed)))
}

/// Fills each row's already-delivered output, in order, while the result
/// fits; the first item of the result is whole even over the budget.
fn reread_outputs(tree: &ProductAgentTree, result: &mut WaitResult) -> Result<()> {
    for index in 0..result.agents.len() {
        result.agents[index].attempt = tree.attempt(&result.agents[index].agent_id).cloned();
        if (index > 0 || !result.mail.is_empty()) && !wait_fits(result)? {
            result.agents[index].attempt = None;
            result.omitted_outputs += 1;
        }
    }
    Ok(())
}

fn delivery_key(caller: &str, attempt: &crate::orchestration::tree::AttemptRecord) -> String {
    let status = if matches!(
        attempt.status,
        AttemptStatus::Submitted | AttemptStatus::Adopted
    ) {
        AttemptStatus::Completed
    } else {
        attempt.status
    };
    format!(
        "wait-delivered:{}",
        digest_parts(&[caller, attempt.attempt_id.as_str(), status.as_str()])
    )
}

fn result_identity(mail: &MailRecord) -> Option<(String, String)> {
    if mail.purpose != MessagePurpose::Result {
        return None;
    }
    let body: Value = serde_json::from_str(&mail.body).ok()?;
    Some((mail.from.clone(), body["attempt_id"].as_str()?.to_owned()))
}

fn wait_fits(result: &WaitResult) -> Result<bool> {
    serde_json::to_vec(result)
        .map(|bytes| bytes.len() <= WAIT_OUTPUT_BYTES)
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
}
