use plakous::sessions::SessionLocator;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hosted::cloud::{LocalTimerKind, Timer};
use crate::hosted::sessions::digest_parts;
use crate::orchestration::protocol::NodeStatus;
use crate::orchestration::tree::{MailDurableState, OperationRecord, TopologyError};

use super::super::{CreatedLine, TopologyCall, TopologyTool};
use super::{
    AgentCommand, AgentCommandKind, Database, Envelope, Expectations, LineControl, NodeLineId,
    ProductAgentTree, ProductTransaction, Receipt, Result, Settlement, TopologyErrorCode,
    TreeCoordinator, TreeStoreError, decode, encode, product, refusal, topology_error,
};

const WAIT: &str = "hosted_wait";

#[derive(Serialize, Deserialize)]
struct Wait {
    call: String,
    line: NodeLineId,
    targets: Vec<String>,
    deadline: i64,
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    pub(super) fn topology(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        call: &TopologyCall,
        now: i64,
    ) -> Result<Value> {
        plakous::agent::CommandId::new(&call.call)
            .map_err(|_| TreeStoreError::corrupt("invalid topology call id"))?;
        let attempt = call
            .attempt
            .as_ref()
            .map_or_else(String::new, ToString::to_string);
        let id = format!(
            "topology:{}",
            digest_parts(&[line.as_str(), &call.call, &attempt])
        );
        let request = encode(&call.tool)?.to_string();
        let digest = digest_parts(&[&request]);
        if let Some(prior) = tree.operations().get(&id) {
            if prior.request_digest != digest {
                return refusal(
                    TopologyErrorCode::OperationRecoveryRequired,
                    "topology call identity changed".to_owned(),
                );
            }
            return prior.terminal_response.as_deref().map_or_else(
                || Ok(json!({"kind": "pending"})),
                |body| {
                    serde_json::from_str(body)
                        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
                },
            );
        }
        let Some(caller) = tree
            .hosted_line_node(line)
            .filter(|node| node.attempt_id == call.attempt)
        else {
            return refusal(
                TopologyErrorCode::AttemptMismatch,
                "topology caller line or attempt moved".to_owned(),
            );
        };
        let caller = caller.agent_id.clone();
        let mut record = OperationRecord {
            operation_id: id,
            caller_agent_id: caller.clone(),
            tool_name: "hosted_topology".to_owned(),
            canonical_request: "null".to_owned(),
            request_digest: digest,
            terminal_code: None,
            terminal_response: None,
            fold: None,
        };
        let reply = match self.run_tool(tx, tree, &caller, line, call, &mut record, now)? {
            Ok(Some(body)) => {
                record.terminal_response = Some(body.to_string());
                body
            }
            Ok(None) => json!({"kind": "pending"}),
            Err(error) => {
                record.terminal_code = Some(error.code);
                let body = refusal(error.code, error.message)?;
                record.terminal_response = Some(body.to_string());
                body
            }
        };
        tree.put_hosted_operation(record);
        self.settle_waits(tx, tree, now)?;
        Ok(reply)
    }

    fn run_tool(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        caller: &str,
        line: &NodeLineId,
        call: &TopologyCall,
        record: &mut OperationRecord,
        now: i64,
    ) -> Result<std::result::Result<Option<Value>, TopologyError>> {
        let result = match &call.tool {
            TopologyTool::SpawnAgent(request) => match tree.hosted_spawn(caller, request, now.max(0).unsigned_abs()) {
                Ok((output, fresh)) => {
                    if fresh {
                        self.enqueue_create(tx, tree, &output.agent_id, now)?;
                    }
                    encode(output).map(Some).map(Ok)?
                }
                Err(error) => Err(error),
            },
            TopologyTool::SendAgentMessage(request) => match tree.hosted_send(caller, request) {
                Ok(mail) => {
                    self.stage_idle_mail(tx, tree, &mail.to, now)?;
                    Ok(Some(json!({"message_id": mail.message_id, "disposition": mail.disposition})))
                }
                Err(error) => Err(error),
            },
            TopologyTool::ListAgents => tree.grant(caller).map(|grant| {
                Some(json!({"agents": tree.preorder_ids().into_iter()
                    .filter(|id| grant.visible_ids.contains(id))
                    .filter_map(|id| tree.nodes().get(&id))
                    .map(|node| json!({"agent_id": node.agent_id, "status": node.status, "attempt_id": node.attempt_id}))
                    .collect::<Vec<_>>() }))
            }),
            TopologyTool::WaitAgent(request) => match tree.hosted_wait_scope(caller, request) {
                Ok((targets, timeout)) => {
                    if let Some(reply) = wait_result(tree, caller, &targets, false) {
                        Ok(Some(reply))
                    } else {
                        let wait = Wait { call: call.call.clone(), line: line.clone(), targets, deadline: now.saturating_add(i64::try_from(timeout).unwrap_or(i64::MAX)) };
                        record.tool_name = WAIT.to_owned();
                        record.canonical_request = encode(&wait)?.to_string();
                        self.object.bind(tx).and_then(|protocol| protocol.set_timer(LocalTimerKind::WaitAgent, &record.operation_id, wait.deadline))
                            .map_err(product::protocol_error)?;
                        Ok(None)
                    }
                }
                Err(error) => Err(error),
            },
            TopologyTool::InterruptAgent(request) | TopologyTool::CloseAgent(request) => {
                let close = matches!(call.tool, TopologyTool::CloseAgent(_));
                match tree.hosted_control_scope(caller, request, close) {
                    Ok(ids) => {
                        for id in &ids {
                            let node = tree.node(id).map_err(topology_error)?;
                            if node.status == NodeStatus::Closed { continue; }
                            let ctl = if close {
                                LineControl::Close
                            } else if let Some(turn) = tree.attempt(id).and_then(|attempt| attempt.turn_id.clone()) {
                                LineControl::Interrupt { turn }
                            } else {
                                tree.hosted_control_settled(id, false, now.max(0).unsigned_abs());
                                continue;
                            };
                            let line = node.line_id.as_ref().ok_or_else(|| TreeStoreError::corrupt("missing target line"))?;
                            let expect = Expectations { line_head: node.session_locator.clone(), attempt: node.attempt_id.clone(), ..Expectations::default() };
                            self.enqueue_control(tx, line, &format!("control:{}:{id}", record.operation_id), expect, &ctl, now)?;
                            if close {
                                tree.hosted_control_settled(id, true, now.max(0).unsigned_abs());
                            }
                        }
                        Ok(Some(json!({"agent_ids": ids})))
                    }
                    Err(error) => Err(error),
                }
            }
            TopologyTool::SubmitResult(request) => match tree.hosted_submit_result(caller, request) {
                Ok(output) => Ok(Some(encode(output)?)),
                Err(error) => Err(error),
            },
            TopologyTool::AdoptCandidate(_) | TopologyTool::DiscardWorkspace(_) => Err(TopologyError::new(
                TopologyErrorCode::MintUnavailable, "hosted runner workspace effects are unavailable",
            )),
        };
        Ok(result)
    }

    pub(super) fn stage_idle_mail(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        now: i64,
    ) -> Result<()> {
        let node = tree.node(id).map_err(topology_error)?;
        if id == tree.root_agent_id
            || node.active_turn
            || node.session_locator.is_none()
            || node.status.settles_a_wait()
            || tree
                .commands()
                .values()
                .any(|command| command.recipient == id && command.unresolved())
        {
            return Ok(());
        }
        let (text, ids) = framed_mail(tree, id, "");
        if let Some(first) = ids.first() {
            self.stage_child(
                tx,
                tree,
                id,
                &format!("mail:{first}"),
                AgentCommandKind::MailStart,
                &text,
                ids,
                now,
            )?;
        }
        Ok(())
    }

    fn stage_child(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        command: &str,
        kind: AgentCommandKind,
        text: &str,
        mail: Vec<String>,
        now: i64,
    ) -> Result<()> {
        let node = tree.node(id).map_err(topology_error)?;
        let command = AgentCommand::intent(command, id, node.attempt_id.clone(), kind, text, mail);
        if tree.command(&command.command_id).is_none() {
            let id = command.command_id.clone();
            tree.record_command(command).map_err(topology_error)?;
            let product = ProductTransaction::new(tx, tree);
            product.enqueue_effect(&self.object, &product.command_effect(&id, None)?, now)?;
        }
        Ok(())
    }

    pub(super) fn reconcile_control(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        frame: &Envelope,
        receipt: &Receipt,
        now: i64,
    ) -> Result<()> {
        let control: LineControl = decode(&frame.body)?;
        if matches!(control, LineControl::WaitResult { .. }) {
            return Ok(());
        }
        let line = frame
            .stream
            .dst
            .strip_prefix("line:")
            .ok_or_else(|| TreeStoreError::corrupt("misrouted line control"))?;
        let line = NodeLineId::parse(line).map_err(TreeStoreError::corrupt)?;
        let node = tree
            .hosted_line_node(&line)
            .ok_or_else(|| TreeStoreError::corrupt("unknown line control target"))?
            .clone();
        tree.put_hosted_operation(OperationRecord {
            operation_id: format!("receipt:{}", frame.msg_id),
            caller_agent_id: node.agent_id.clone(),
            tool_name: "hosted_line_control".to_owned(),
            canonical_request: "null".to_owned(),
            request_digest: digest_parts(&[&frame.body.to_string()]),
            terminal_response: Some(encode(&receipt.settlement)?.to_string()),
            terminal_code: None,
            fold: None,
        });
        match control {
            LineControl::Create { line, seed, .. } => {
                let installed = match &receipt.settlement {
                    Settlement::Applied(body) => decode::<CreatedLine>(body).ok(),
                    _ => None,
                };
                let head = installed
                    .filter(|installed| installed.line == line && installed.seed == seed)
                    .and_then(|installed| installed.head.parse::<SessionLocator>().ok())
                    .filter(|head| head.branch_id().to_string() == line.as_str());
                let Some(head) = head else {
                    tree.hosted_line_refused(&node.agent_id);
                    return self.settle_waits(tx, tree, now);
                };
                tree.hosted_set_head(&node.agent_id, head);
                if node.agent_id == tree.root_agent_id {
                    let product = ProductTransaction::new(tx, tree);
                    let id = product.root_session_id()?;
                    let mut row = product
                        .session(&id)?
                        .ok_or_else(|| TreeStoreError::corrupt("root session missing"))?;
                    row.locator = Some(head);
                    product.save_session(&row)?;
                    for command in tree.commands().values().filter(|command| {
                        command.recipient == node.agent_id && command.unresolved()
                    }) {
                        product.enqueue_effect(
                            &self.object,
                            &product.command_effect(&command.command_id, Some(&id))?,
                            now,
                        )?;
                    }
                } else if !matches!(
                    node.status,
                    NodeStatus::Closed | NodeStatus::RecoveryRequired
                ) {
                    let (prompt, mail) = framed_mail(tree, &node.agent_id, &node.prompt);
                    self.stage_child(
                        tx,
                        tree,
                        &node.agent_id,
                        &format!("start:{line}"),
                        AgentCommandKind::Start,
                        &prompt,
                        mail,
                        now,
                    )?;
                }
            }
            LineControl::Interrupt { .. } | LineControl::Close => {
                if matches!(&receipt.settlement, Settlement::Applied(body) if *body == json!("accepted"))
                    && node.attempt_id == frame.expect.attempt
                {
                    tree.hosted_control_settled(
                        &node.agent_id,
                        matches!(control, LineControl::Close),
                        now.max(0).unsigned_abs(),
                    );
                } else if matches!(control, LineControl::Close)
                    && node.attempt_id == frame.expect.attempt
                {
                    tree.hosted_line_refused(&node.agent_id);
                }
                self.settle_waits(tx, tree, now)?;
            }
            LineControl::WaitResult { .. } => {}
        }
        Ok(())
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
        let wait = read_wait(&record)?;
        if let Some(result) = wait_result(
            tree,
            &record.caller_agent_id,
            &wait.targets,
            wait.deadline <= now,
        ) {
            record.terminal_response = Some(result.to_string());
            self.enqueue_control(
                tx,
                &wait.line,
                &format!("wait:{}", record.operation_id),
                Expectations::default(),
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
}

fn pending_waits(tree: &ProductAgentTree) -> impl Iterator<Item = &OperationRecord> {
    tree.operations()
        .values()
        .filter(|record| record.tool_name == WAIT && record.terminal_response.is_none())
}

fn framed_mail(tree: &ProductAgentTree, node: &str, prompt: &str) -> (String, Vec<String>) {
    let mut text = prompt.to_owned();
    let mut ids = Vec::new();
    for id in tree.hosted_mail_ids(node) {
        if let Some(mail) = tree.mail(&id) {
            let block = crate::hosted::projection_text::child_message_block(mail, ids.is_empty());
            if text.len().saturating_add(block.len()) > crate::hosted::sessions::MAX_PROMPT_BYTES {
                break;
            }
            text.push_str(&block);
            ids.push(id);
        }
    }
    (text, ids)
}

fn read_wait(record: &OperationRecord) -> Result<Wait> {
    serde_json::from_str(&record.canonical_request)
        .map_err(|error| TreeStoreError::corrupt(error.to_string()))
}

fn wait_result(
    tree: &ProductAgentTree,
    caller: &str,
    ids: &[String],
    timed_out: bool,
) -> Option<Value> {
    let mail: Vec<_> = tree
        .messages()
        .values()
        .filter(|mail| mail.to == caller && mail.durable == MailDurableState::Accepted)
        .collect();
    let agents: Vec<_> = ids.iter().filter_map(|id| tree.nodes().get(id))
        .filter(|node| node.status.settles_a_wait()).map(|node| json!({
            "agent_id": node.agent_id, "status": node.status, "attempt": tree.attempt(&node.agent_id),
        })).collect();
    (timed_out || !agents.is_empty() || !mail.is_empty() || ids.is_empty())
        .then(|| json!({"agents": agents, "mail": mail, "timed_out": timed_out}))
}
