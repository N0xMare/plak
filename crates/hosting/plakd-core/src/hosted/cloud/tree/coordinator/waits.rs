use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::hosted::cloud::{LocalTimerKind, Timer};
use crate::hosted::sessions::digest_parts;
use crate::orchestration::protocol::{AttemptStatus, MessagePurpose, NodeStatus, WaitAgentRequest};
use crate::orchestration::tree::{MailRecord, OperationRecord, TopologyError};

use super::super::{TopologyCall, TopologyReply, WAIT_OUTPUT_BYTES, WaitResult, WaitRow};
use super::{
    Database, Expectations, LineControl, NodeLineId, ProductAgentTree, Result, TreeCoordinator,
    TreeStoreError, Value, encode, product,
};

pub(super) const WAIT: &str = "hosted_wait";

#[derive(Serialize, Deserialize)]
struct Wait {
    call: String,
    line: NodeLineId,
    #[serde(default)]
    attempt: Option<crate::orchestration::protocol::AttemptId>,
    targets: Vec<String>,
    deadline: i64,
    #[serde(default)]
    turn: Option<String>,
    #[serde(default)]
    consumed: Consumption,
}

#[derive(Default, Serialize, Deserialize)]
struct Consumption {
    mail: Vec<MailRecord>,
    witnesses: Vec<String>,
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    pub(super) fn wait_tool(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        call: &TopologyCall,
        request: &WaitAgentRequest,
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
            deadline: now.saturating_add(i64::try_from(timeout).unwrap_or(i64::MAX)),
            turn: tree.hosted_active_turn(caller).map(str::to_owned),
            consumed: Consumption::default(),
        };
        record.tool_name = WAIT.to_owned();
        let reply =
            if let Some((reply, consumed)) = wait_result(tree, caller, &wait.targets, false)? {
                wait.consumed = consumed;
                Some(encode(reply)?)
            } else {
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

    pub(super) fn finalize_waits(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        caller: &str,
        turn: &str,
        calls: Option<&[plakous::model::CallId]>,
        closed: bool,
    ) -> Result<()> {
        let records: Vec<_> = tree
            .operations()
            .values()
            .filter(|record| record.tool_name == WAIT && record.caller_agent_id == caller)
            .cloned()
            .collect();
        for mut record in records {
            let mut wait = read_wait(&record)?;
            if wait.turn.as_deref() != Some(turn)
                || calls
                    .is_some_and(|calls| !calls.iter().any(|call| call.to_string() == wait.call))
            {
                continue;
            }
            if closed && record.terminal_response.is_some() {
                let consumed = std::mem::take(&mut wait.consumed);
                if !consumed.mail.is_empty() || !consumed.witnesses.is_empty() {
                    record.canonical_request = encode(&wait)?.to_string();
                    tree.put_hosted_operation(record);
                }
            } else {
                for witness in wait.consumed.witnesses {
                    tree.remove_hosted_operation(&witness);
                }
                for mail in wait.consumed.mail {
                    tree.hosted_restore_wait_mail(mail);
                }
                self.retire_wait(tx, tree, &record.operation_id)?;
            }
        }
        Ok(())
    }
}

pub(super) fn prune_topology_receipts(tree: &mut ProductAgentTree, caller: &str) {
    // An obsolete caller cannot execute again even if it sends an old call
    // at a new sequence. Current attempts keep their replay identities.
    let stale: Vec<_> = tree
        .operations()
        .values()
        .filter(|record| {
            record.caller_agent_id != caller
                && matches!(record.tool_name.as_str(), WAIT | "hosted_topology")
                && record.terminal_response.is_some()
                && tree
                    .nodes()
                    .get(&record.caller_agent_id)
                    .is_none_or(|node| node.status == NodeStatus::Closed)
                && (record.tool_name != WAIT
                    || read_wait(record).is_ok_and(|wait| {
                        wait.consumed.mail.is_empty() && wait.consumed.witnesses.is_empty()
                    }))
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
    if !timed_out && delivered.is_empty() && result.mail.is_empty() {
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

fn delivery_key(caller: &str, attempt: &crate::orchestration::tree::AttemptRecord) -> String {
    let status = if attempt.status == AttemptStatus::Adopted {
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
