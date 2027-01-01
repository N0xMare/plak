use plakd_wire_types::views::transcript::{PROMPT_IN_DOUBT, PROMPT_NOT_ADMITTED, PROMPT_WITHDRAWN};
use plakous::sessions::SessionLocator;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::hosted::cloud::{LocalTimerKind, Timer};
use crate::hosted::sessions::projector::SubmissionKind;
use crate::hosted::sessions::projector::{RootInterrupt, RootInterruptCause, RootStopAnchor};
use crate::hosted::sessions::{NoticeScope, TranscriptRow, digest_parts};
use crate::orchestration::protocol::{
    AgentChangesAction, AttemptId, AttemptStatus, MessagePurpose, NodeStatus, StopMode,
};
use crate::orchestration::tree::hosted::{HostedDelivery, HostedRunners, starts_attempt_turn};
use crate::orchestration::tree::{MailRecord, OperationRecord, TopologyError};

use super::super::{
    ControlReply, CreatedLine, Submission, TopologyCall, TopologyReply, TopologyTool,
};
use super::genesis::seeded_root;
use super::waits::{ReceiptScope, TOPOLOGY, WAIT, prune_closed_receipts};
use super::{
    AgentCommand, AgentCommandKind, Database, Envelope, Expectations, LineControl, NodeLineId,
    ProductAgentTree, Receipt, Result, Settlement, TopologyErrorCode, TreeCoordinator,
    TreeStoreError, decode, encode, refusal, rows, topology_error,
};

pub(super) const MAX_TOPOLOGY_RECEIPTS: usize = 4096;

/// The id prefix of a root prompt's waiting notice; the command id follows.
/// The host before this one reads the ids that this one stores.
pub(super) const PROMPT_WAITING_NOTICE: &str = "prompt-waiting:";

/// The host's instruction when child results arrive at an idle root.
pub(super) const WAKE_PROMPT: &str = "Background processes finished or sub-agent results arrived while you were idle; continue the current task, or reply briefly if nothing remains.";

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Root Ctrl-C: cancels the root turn and interrupts every running
    /// descendant without closing any, as native `interrupt_root` did. The
    /// operator cause and the cascade notice land at the root's cursor.
    pub(super) fn interrupt_root(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        turn: String,
        operation: &str,
        now: i64,
    ) -> Result<Value> {
        let root = tree.node(&tree.root_agent_id).map_err(topology_error)?;
        if tree.hosted_active_turn(&root.agent_id) != Some(turn.as_str()) {
            return refusal(TopologyErrorCode::AttemptMismatch, "root turn changed");
        }
        let line = root
            .line_id
            .clone()
            .ok_or_else(|| TreeStoreError::corrupt("root line missing"))?;
        self.enqueue_control(
            tx,
            &line,
            &format!("root-interrupt:{operation}"),
            Expectations::default(),
            &LineControl::Interrupt { turn: turn.clone() },
            now,
        )?;
        let children = tree.hosted_running_children();
        self.apply_control_ids(
            tx,
            tree,
            &children,
            &format!("root-interrupt:{operation}"),
            false,
            now,
        )?;

        let id = rows::root_session_id(tx, tree)?;
        let anchor = RootStopAnchor::Turn { turn_id: turn };
        if !rows::intents(tx, &id)?
            .root_interrupts
            .iter()
            .any(|intent| intent.value.anchor == anchor)
        {
            rows::interrupt(
                tx,
                &id,
                &RootInterrupt {
                    anchor,
                    cause: RootInterruptCause::Operator,
                },
            )?;
            // Spec 03 §8: mail does not wake an interrupted root until the
            // next user prompt.
            rows::suppress_wakes(tx, &id)?;
        }
        if !children.is_empty() {
            let count = children.len();
            let (plural, them) = if count == 1 {
                ("", "it")
            } else {
                ("s", "them")
            };
            rows::post_notice(
                tx,
                &id,
                None,
                TranscriptRow::info(
                    NoticeScope::Tree,
                    format!(
                        "interrupting {count} running child agent{plural}; mail resumes {them} after release"
                    ),
                ),
            )?;
        }
        encode(ControlReply::Accepted)
    }

    /// Wakes an idle root for a child result or question, as native
    /// `wake_ids` chose them. One wake carries every unread message, and
    /// none is staged while any root command is unresolved, so a burst
    /// coalesces into the wake already on its way. A suppressed or paused
    /// root, or one that is not open, is left for the operator.
    pub(super) fn wake_root(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<()> {
        let root = tree.root_agent_id.clone();
        let node = tree.node(&root).map_err(topology_error)?;
        if super::account::moving(tree)?
            || node.session_locator.is_none()
            || matches!(
                node.status,
                NodeStatus::Closed | NodeStatus::RecoveryRequired
            )
            || tree.hosted_active_turn(&root).is_some()
            || tree
                .commands()
                .values()
                .any(|command| command.recipient == root && command.unresolved())
        {
            return Ok(());
        }
        let wake: Vec<String> = tree
            .hosted_mail_ids(&root)
            .into_iter()
            .filter(|id| {
                tree.mail(id).is_some_and(|mail| {
                    matches!(
                        mail.purpose,
                        MessagePurpose::Result | MessagePurpose::Question
                    )
                })
            })
            .collect();
        if wake.is_empty() {
            return Ok(());
        }

        let id = rows::root_session_id(tx, tree)?;
        let intents = rows::intents(tx, &id)?;
        if rows::views(tx, &id)?.is_some_and(|views| {
            views.wake_suppressed(&intents) || views.state.pause_cause(&intents).is_some()
        }) {
            return Ok(());
        }
        // A wake names its mail. One whose predecessor for the same mail was
        // fenced or rejected takes the next free name: an accepted wake
        // acknowledges its mail, so a repeat of the same mail never
        // duplicates one that ran.
        let parts: Vec<&str> = wake.iter().map(String::as_str).collect();
        let base = format!("host-wake:{}", digest_parts(&parts));
        let mut command_id = base.clone();
        let mut retry = 0_u32;
        while rows::submission(tx, &id, &command_id)?.is_some() {
            retry = retry.saturating_add(1);
            command_id = format!("{base}:{retry}");
        }
        let submission = Submission {
            command_id: command_id.clone(),
            kind: SubmissionKind::HostWake,
            queue_item_id: command_id,
            queue_item_revision: 1,
            target_turn_id: None,
            canonical_command: WAKE_PROMPT.to_owned(),
            submitted_at_ms: now.max(0).unsigned_abs(),
        };
        self.submit(tx, tree, &submission, now)?;
        Ok(())
    }

    pub(super) fn apply_control_ids(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        ids: &[String],
        operation: &str,
        close: bool,
        now: i64,
    ) -> Result<()> {
        for id in ids {
            let node = tree.node(id).map_err(topology_error)?.clone();
            if node.status == NodeStatus::Closed {
                continue;
            }
            tree.hosted_withdraw_starts(id);
            tree.hosted_hold_user_mail(id);
            self.object
                .bind(tx)
                .and_then(|protocol| protocol.cancel_timer(LocalTimerKind::ChildStart, id))?;
            if node.session_locator.is_none() {
                tree.hosted_control_settled(id, close, now.max(0).unsigned_abs());
                continue;
            }
            let control = if close {
                LineControl::Close
            } else if let Some(turn) = tree.attempt(id).and_then(|attempt| attempt.turn_id.clone())
            {
                LineControl::Interrupt { turn }
            } else {
                tree.hosted_control_settled(id, false, now.max(0).unsigned_abs());
                continue;
            };
            let line = node
                .line_id
                .as_ref()
                .ok_or_else(|| TreeStoreError::corrupt("missing target line"))?;
            // Its line may still serve an attempt before this one.
            let attempt = node.attempt_id.filter(|_| !tree.hosted_recovers(id));
            let expect = Expectations {
                attempt,
                ..Expectations::default()
            };
            self.enqueue_control(
                tx,
                line,
                &format!("control:{operation}:{id}"),
                expect,
                &control,
                now,
            )?;
            if close {
                tree.hosted_control_settled(id, true, now.max(0).unsigned_abs());
            }
        }
        Ok(())
    }

    /// Host stop-all: closes every non-root node that has not ended in
    /// postorder under root operator authority, including live descendants
    /// under already-finished intermediate children.
    pub(super) fn stop_all(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        caller: &str,
        operation: &str,
        now: i64,
    ) -> Result<Value> {
        if caller != tree.root_agent_id {
            return refusal(
                TopologyErrorCode::GrantDenied,
                "stop-all is a root host command",
            );
        }
        let mut ids: Vec<String> = tree
            .preorder_ids()
            .into_iter()
            .filter(|id| {
                if id == &tree.root_agent_id {
                    return false;
                }
                tree.node(id)
                    .map(|node| !node.status.is_finished() || node.active_turn)
                    .unwrap_or(false)
            })
            .collect();
        // Reverse preorder visits children before their parents (postorder).
        ids.reverse();
        self.apply_control_ids(tx, tree, &ids, operation, true, now)?;
        tree.hosted_stop_delegation();
        encode(ControlReply::Accepted)
    }

    pub(super) fn topology(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        call: &TopologyCall,
        now: i64,
    ) -> Result<Value> {
        if plakous::agent::CommandId::new(&call.call).is_err() {
            return refusal(
                TopologyErrorCode::SchemaMismatch,
                "invalid topology call id",
            );
        }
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
                || encode(TopologyReply::Pending),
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
        // A second submission reaches `hosted_submit_result`, which owns
        // the duplicate refusal.
        let submitting = matches!(call.tool, TopologyTool::SubmitResult(_));
        if matches!(
            caller.status,
            NodeStatus::Closed | NodeStatus::RecoveryRequired
        ) || tree.attempt(&caller.agent_id).is_some_and(|attempt| {
            attempt.status != AttemptStatus::Running
                && !(submitting && attempt.status == AttemptStatus::Submitted)
        }) {
            return refusal(
                TopologyErrorCode::RecipientAttemptTerminal,
                "caller cannot issue topology calls",
            );
        }
        let caller = caller.agent_id.clone();
        if tree
            .operations()
            .values()
            .filter(|record| {
                record.caller_agent_id == caller
                    && matches!(record.tool_name.as_str(), WAIT | TOPOLOGY)
            })
            .count()
            >= MAX_TOPOLOGY_RECEIPTS
        {
            return refusal(
                TopologyErrorCode::Capacity,
                "caller topology receipt capacity reached",
            );
        }
        let mut record = OperationRecord {
            operation_id: id,
            caller_agent_id: caller.clone(),
            tool_name: TOPOLOGY.to_owned(),
            canonical_request: encode(ReceiptScope {
                call: call.call.clone(),
                turn: tree.hosted_active_turn(&caller).map(str::to_owned),
            })?
            .to_string(),
            request_digest: digest,
            terminal_code: None,
            terminal_response: None,
            fold: None,
        };
        let reply = match self.run_tool(tx, tree, &caller, line, call, &mut record, now)? {
            Ok(Some(result)) => {
                let body = encode(TopologyReply::Completed { result })?;
                record.terminal_response = Some(body.to_string());
                body
            }
            Ok(None) => encode(TopologyReply::Pending)?,
            Err(error) => {
                record.terminal_code = Some(error.code);
                let body = refusal(error.code, error.message)?;
                record.terminal_response = Some(body.to_string());
                body
            }
        };
        tree.put_hosted_operation(record);
        if matches!(&call.tool, TopologyTool::StopAgent(request) if request.mode == StopMode::Close)
        {
            prune_closed_receipts(tree);
        }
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
        let session_runner = Self::runner_name(tx, tree)?;
        let paired = self.paired();
        let runners = HostedRunners {
            session: session_runner.as_deref(),
            paired: paired.as_ref(),
        };
        let changes = |tree: &mut ProductAgentTree,
                       target: &str,
                       action,
                       expected: Option<&str>|
         -> Result<_> {
            let Some(runner) = runners.session else {
                return Ok(Err(TopologyError::new(
                    TopologyErrorCode::MintUnavailable,
                    "this tree has no runner to run workspace effects on",
                )));
            };
            let stage = match action {
                AgentChangesAction::Adopt => {
                    tree.hosted_begin_adopt(caller, target, expected, runner)
                }
                AgentChangesAction::Discard => {
                    match tree.hosted_begin_discard(caller, target, runner) {
                        Ok((output, None)) => return Ok(Ok(Some(encode(output)?))),
                        Ok((_, Some(stage))) => Ok(stage),
                        Err(error) => Err(error),
                    }
                }
            };
            match stage {
                Ok(intent) => {
                    self.park_stage(tx, tree, line, call, record, intent, now)?;
                    Ok(Ok(None))
                }
                Err(error) => Ok(Err(error)),
            }
        };
        let result = match &call.tool {
            TopologyTool::SpawnAgent(request) => {
                let since = rows::prompt_since(tx, tree)?;
                match tree.hosted_spawn(caller, request, runners, since, now.max(0).unsigned_abs())
                {
                    Ok((output, fresh)) => {
                        if fresh && request.workspace.is_inherit() {
                            self.enqueue_create(tx, tree, &output.agent_id, now)?;
                        } else if fresh {
                            // A forked child's line is created once its copy is minted.
                            self.begin_mint(tx, tree, &output.agent_id, now)?;
                        }
                        Ok(Some(encode(output)?))
                    }
                    Err(error) => Err(error),
                }
            }
            TopologyTool::MessageAgent(request) => {
                // A delivery that stages a command needs room for it.
                tree.hosted_prune_commands();
                if tree.hosted_command_capacity() {
                    return Ok(Err(TopologyError::new(
                        TopologyErrorCode::Capacity,
                        "tree command capacity reached",
                    )));
                }
                // A re-task of a child in its own live fork parks on the
                // copy's refresh and is sent once it settles.
                let since = rows::prompt_since(tx, tree)?;
                let refresh = match &session_runner {
                    Some(runner) => tree.hosted_refresh_stage(caller, request, runner, since),
                    None => Ok(None),
                };
                match refresh {
                    Ok(Some(intent)) => {
                        self.park_stage(tx, tree, line, call, record, intent, now)?;
                        Ok(None)
                    }
                    Ok(None) => {
                        match tree.hosted_send(
                            caller,
                            request,
                            None,
                            since,
                            now.max(0).unsigned_abs(),
                        ) {
                            Ok((mail, delivery)) => {
                                self.deliver_mail(tx, tree, &mail, delivery, now)?;
                                Ok(Some(
                                    json!({"message_id": mail.message_id, "disposition": mail.disposition}),
                                ))
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                }
            }
            TopologyTool::ListAgents(request) => {
                super::navigator::list_agents(tree, caller, request, runners).map(Some)
            }
            TopologyTool::WaitAgents(request) => {
                self.wait_tool(tx, tree, line, call, request, record, now)?
            }
            TopologyTool::StopAgent(request) => {
                let close = request.mode == StopMode::Close;
                let ids = match tree.hosted_control_scope(caller, &request.agent_id, close) {
                    Ok(ids) => ids,
                    Err(error) => return Ok(Err(error)),
                };
                let discard = close && request.discard_workspace == Some(true);
                if discard && tree.own_copy(&request.agent_id).is_none() {
                    return Ok(Err(TopologyError::new(
                        TopologyErrorCode::WorkspaceNotOwned,
                        "agent does not own a forked workspace to discard",
                    )));
                }
                self.apply_control_ids(tx, tree, &ids, &record.operation_id, close, now)?;
                if !discard {
                    return Ok(Ok(Some(json!({"agent_ids": ids, "mode": request.mode}))));
                }
                match changes(tree, &request.agent_id, AgentChangesAction::Discard, None)? {
                    Err(error) if error.code == TopologyErrorCode::LiveWork => Ok(Some(json!({
                        "agent_ids": ids,
                        "mode": "close",
                        "discard": "pending_stop",
                        "note": "child stop was issued; call apply_agent_changes with action=discard once stopped",
                    }))),
                    other => other,
                }
            }
            TopologyTool::ApplyAgentChanges(request) => changes(
                tree,
                &request.agent_id,
                request.action,
                request.expected_target.as_deref(),
            )?,
            TopologyTool::SubmitResult(request) => match tree.hosted_submit_result(caller, request)
            {
                Ok(output) => Ok(Some(encode(output)?)),
                Err(error) => Err(error),
            },
        };
        Ok(result)
    }

    /// Stages what a child's delivery needs: a steer of its running turn,
    /// or its followup attempt's first Start, which carries the message.
    pub(super) fn deliver_mail(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        mail: &MailRecord,
        delivery: HostedDelivery,
        now: i64,
    ) -> Result<()> {
        let (command, kind, text, ids) = match delivery {
            HostedDelivery::Inbox => return Ok(()),
            HostedDelivery::Steer => (
                format!("mail:{}", mail.message_id),
                AgentCommandKind::Wake,
                crate::hosted::projection_text::child_message_block(mail, true),
                vec![mail.message_id.clone()],
            ),
            // The tree may lack records of the turn that needs recovery, and
            // the Start names the head it knows. The line sends them first.
            HostedDelivery::Followup if self.sends_recover && tree.hosted_recovers(&mail.to) => {
                let node = tree.node(&mail.to).map_err(topology_error)?;
                let (Some(line), Some(attempt)) = (&node.line_id, &node.attempt_id) else {
                    return Err(TreeStoreError::corrupt("followup line missing"));
                };
                let control = LineControl::Recover {
                    after: Self::projected(tx, tree, &mail.to)?,
                };
                let id = format!("recover:{attempt}");
                let expect = Expectations::default();
                return self.enqueue_control(tx, line, &id, expect, &control, now);
            }
            HostedDelivery::Followup => {
                return self.stage_followup(tx, tree, mail, None, now);
            }
        };
        self.stage_child(tx, tree, &mail.to, &command, kind, &text, ids, now)
    }

    /// Starts the attempt whose message waited until the child's `line`
    /// recovered, on top of the `attempt` it serves. A child that stopped again
    /// at a record it cannot get cannot run.
    pub(super) fn start_recovered(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        attempt: Option<&AttemptId>,
        receipt_id: &str,
        now: i64,
    ) -> Result<()> {
        if let Some(mail) = tree.hosted_held_followup(id).cloned() {
            return self.stage_followup(tx, tree, &mail, attempt, now);
        }
        let stopped = tree.node(id).map_err(topology_error)?.status == NodeStatus::RecoveryRequired;
        if stopped && tree.hosted_recovers(id) {
            let reason = Some("the records of its last turn are gone");
            self.refuse_creation(tx, tree, id, reason, receipt_id, now)?;
        }
        Ok(())
    }

    /// Stages the Start of a followup attempt, which carries `mail`, on top of
    /// the previous attempt or the one its line said that it `serves`.
    fn stage_followup(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        mail: &MailRecord,
        serves: Option<&AttemptId>,
        now: i64,
    ) -> Result<()> {
        let node = tree.node(&mail.to).map_err(topology_error)?;
        let attempt = tree
            .attempt(&mail.to)
            .ok_or_else(|| TreeStoreError::corrupt("followup attempt missing"))?;
        let from_user = mail.user_message().map(|(_, words)| words);
        let message = from_user.is_none().then_some(mail.body.as_str());
        let mut text = self.assignment(tx, tree, &mail.to, &node.prompt, message)?;
        if let Some(words) = from_user {
            text.push_str("\n\n");
            text.push_str(crate::hosted::child_prompts::PLAK_USER_MESSAGE_LEAD);
            text.push_str(words);
        }
        // A child reopened from recovery is told its last tool
        // call's outcome is unknown; nothing replays it.
        if tree.hosted_recovers(&mail.to) {
            text = format!(
                "{}\n\n{text}",
                crate::hosted::child_prompts::PLAK_CHILD_REOPENED_AFTER_RECOVERY_NOTE
            );
        }
        // What else the child has not read rides along.
        let (text, mut ids) = framed_mail(tree, &mail.to, &text, Some(&mail.message_id));
        ids.insert(0, mail.message_id.clone());
        let command = AgentCommand::intent(
            format!("followup:{}", attempt.attempt_id),
            &mail.to,
            Some(attempt.attempt_id.clone()),
            AgentCommandKind::Followup,
            &text,
            ids,
        );
        self.stage(tx, tree, command, serves, now)
    }

    /// Stages a schema-bound child's corrective round after a turn that
    /// ended without `submit_result`: the reminder, then the forcing nudge.
    /// The child's unread mail rides along.
    pub(super) fn stage_corrective(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        now: i64,
    ) -> Result<()> {
        let Some(attempt) = tree.attempt(id) else {
            return Ok(());
        };
        let round = attempt.submit_harness_nudge.rounds();
        let live = tree.hosted_live_descendants(id);
        let nudge = if live.is_empty() {
            crate::hosted::child_prompts::SubmitNudge::after(round)
                .render(&attempt.output_schema_json)
        } else {
            crate::hosted::child_prompts::PLAK_CHILD_LIVE_SUBAGENTS_NUDGE_TEMPLATE
                .replace("{agents}", &live.join(", "))
        };
        let command = format!("corrective:{}:{round}", attempt.attempt_id);
        let (text, mail) = framed_mail(tree, id, &nudge, None);
        tree.hosted_prune_commands();
        if tree.hosted_command_capacity() {
            tree.hosted_line_refused(id);
            return Ok(());
        }
        self.stage_child(
            tx,
            tree,
            id,
            &command,
            AgentCommandKind::Corrective,
            &text,
            mail,
            now,
        )
    }

    pub(super) fn stage_child(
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
        self.stage(tx, tree, command, None, now)
    }

    fn stage(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        command: AgentCommand,
        serves: Option<&AttemptId>,
        now: i64,
    ) -> Result<()> {
        if tree.command(&command.command_id).is_none() {
            let id = command.command_id.clone();
            tree.record_command(command).map_err(topology_error)?;
            let mut effect = rows::command_effect(tx, tree, &id)?;
            if serves.is_some() {
                effect.expected_attempt = serves.cloned();
            }
            rows::enqueue_effect(tx, &self.object, &effect, now)?;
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
        if matches!(
            control,
            LineControl::WaitResult { .. } | LineControl::WaitRefused { .. }
        ) {
            return Ok(());
        }
        let line = frame
            .stream
            .dst
            .strip_prefix("line:")
            .ok_or_else(|| TreeStoreError::corrupt("misrouted line control"))?;
        let line = NodeLineId::parse(line).map_err(TreeStoreError::corrupt)?;
        if self.reconcile_move(tx, tree, &line, &control, receipt, now)? {
            return Ok(());
        }
        let node = tree
            .hosted_line_node(&line)
            .ok_or_else(|| TreeStoreError::corrupt("unknown line control target"))?
            .clone();
        match control {
            LineControl::Create { line, seed, .. } => {
                if seed.is_some() && node.session_locator.is_some() {
                    // The seeded line may publish its installed genesis before
                    // the Tree processes the reservation receipt.
                    return Ok(());
                }
                let installed = match &receipt.settlement {
                    Settlement::Applied(body) => decode::<CreatedLine>(body).ok(),
                    _ => None,
                };
                let head = installed
                    .filter(|installed| installed.line == line && installed.seed == seed)
                    .and_then(|installed| installed.head.parse::<SessionLocator>().ok())
                    .filter(|head| head.branch_id().to_string() == line.as_str());
                let Some(head) = head else {
                    return self.refuse_creation(
                        tx,
                        tree,
                        &node.agent_id,
                        None,
                        &frame.msg_id,
                        now,
                    );
                };
                if seed.is_some() {
                    // W12 acknowledges the reservation before installing the
                    // seed. Only its committed genesis can admit root commands.
                    return Ok(());
                }
                tree.hosted_set_head(&node.agent_id, head);
                if node.agent_id == tree.root_agent_id {
                    self.publish_root_creation(tx, tree, head, now)?;
                } else if !matches!(
                    node.status,
                    NodeStatus::Closed | NodeStatus::RecoveryRequired | NodeStatus::Interrupted
                ) {
                    self.object.bind(tx).and_then(|protocol| {
                        protocol.set_timer(LocalTimerKind::ChildStart, &node.agent_id, now)
                    })?;
                } else if node.status == NodeStatus::Closed {
                    self.enqueue_control(
                        tx,
                        &line,
                        &format!("close-created:{line}"),
                        Expectations {
                            attempt: node.attempt_id,
                            ..Expectations::default()
                        },
                        &LineControl::Close,
                        now,
                    )?;
                }
            }
            LineControl::Interrupt { .. } | LineControl::Close => {
                if matches!(&receipt.settlement, Settlement::Applied(body) if matches!(ControlReply::deserialize(body), Ok(ControlReply::Accepted)))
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
            LineControl::Recover { .. } => {
                let taken = matches!(&receipt.settlement, Settlement::Applied(body)
                    if matches!(ControlReply::deserialize(body), Ok(ControlReply::Accepted)));
                if !taken && tree.hosted_held_followup(&node.agent_id).is_some() {
                    let id = &node.agent_id;
                    self.refuse_creation(tx, tree, id, None, &frame.msg_id, now)?;
                }
            }
            LineControl::WaitResult { .. }
            | LineControl::WaitRefused { .. }
            | LineControl::Hold { .. }
            | LineControl::Release { .. }
            | LineControl::Adopt { .. }
            | LineControl::Retire => {}
        }
        Ok(())
    }

    pub(super) fn refuse_seed(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        reason: &str,
        receipt_id: &str,
        now: i64,
    ) -> Result<Value> {
        if self.refuse_moved_line(tx, tree, line, reason, true, now)? {
            return encode(ControlReply::Accepted);
        }
        let Some(node) = tree.hosted_line_node(line) else {
            return refusal(TopologyErrorCode::GrantDenied, "unbound line");
        };
        if !seeded_root(tree, &node.agent_id)? || node.session_locator.is_some() {
            return refusal(
                TopologyErrorCode::OperationRecoveryRequired,
                "line has no pending seed",
            );
        }
        let id = node.agent_id.clone();
        self.refuse_creation(tx, tree, &id, Some(reason), receipt_id, now)?;
        encode(ControlReply::Accepted)
    }

    /// A line that gave up holds its node for recovery; root commands that
    /// cannot start are settled, the reason reaches the root's transcript
    /// and waits settle. When `reseed` is set on a root line, starts an
    /// in-place build-upgrade continuation onto a fresh seeded line instead
    /// of stopping the session.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal RPC handler forwarding typed TreeRequest::LineRefused fields"
    )]
    pub(super) fn refuse_line(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        reason: &str,
        reseed: bool,
        unrecoverable: bool,
        receipt_id: &str,
        now: i64,
    ) -> Result<Value> {
        if self.refuse_moved_line(tx, tree, line, reason, unrecoverable, now)? {
            return encode(ControlReply::Accepted);
        }
        let Some(node) = tree.hosted_line_node(line) else {
            return refusal(TopologyErrorCode::GrantDenied, "unbound line");
        };
        let id = node.agent_id.clone();
        if reseed && id == tree.root_agent_id {
            if self.start_upgrade_move(tx, tree, false, now)? {
                return Ok(json!({"kind": "reseeding"}));
            }
            // Release the source line's `HOLDING_UPGRADE` marker (for example
            // when an account move beat the reseed refusal) so it never stays
            // stranded and suppresses future `Recover` requests.
            self.enqueue_control(
                tx,
                line,
                &format!("release-reseed:{receipt_id}"),
                Expectations::default(),
                &LineControl::Release {
                    move_no: 0,
                    resume_adopted: false,
                    admit: None,
                },
                now,
            )?;
        }
        self.refuse_creation_with_remedy(
            tx,
            tree,
            &id,
            Some(reason),
            receipt_id,
            now,
            !unrecoverable,
        )?;
        encode(ControlReply::Accepted)
    }

    /// A root line's unstarted prompt waits on a transient failure: the
    /// root's transcript says in `row` why and that the line keeps retrying.
    /// The line sends this again when the reason changed; a child's waits
    /// silently.
    pub(super) fn line_deferred(
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        waiting: &NodeLineId,
        command: &str,
        row: TranscriptRow,
    ) -> Result<Value> {
        let Some(node) = Self::line_command_node(tree, line, waiting, command) else {
            return refusal(
                TopologyErrorCode::GrantDenied,
                "deferral names another line's command",
            );
        };
        let waiting = tree
            .command(command)
            .is_some_and(|known| known.unresolved() && known.turn_id.is_none());
        if node == tree.root_agent_id && waiting {
            let session = rows::root_session_id(tx, tree)?;
            let notice_id = format!("{PROMPT_WAITING_NOTICE}{command}");
            match rows::notices(tx, &session, &notice_id)?.first() {
                Some(held) if held.row == row => return encode(ControlReply::Accepted),
                Some(_) => {
                    rows::update_notice(tx, &session, &notice_id, &notice_id, |held| *held = row)?;
                }
                None => rows::post_notice(tx, &session, Some(notice_id), row)?,
            }
            tree.hosted_transcript_changed();
        }
        encode(ControlReply::Accepted)
    }

    /// Removes the root's waiting notices whose prompt no longer waits: its
    /// command is resolved, withdrawn or has a turn, or is named in
    /// `starting`, the commands the facts about to be projected accept or
    /// reject. Removing them before that projection keeps them out of the
    /// transcript bound, as a rebuild would. A withdrawn prompt's notice is
    /// replaced by one that says so.
    pub(super) fn clear_prompt_waiting(
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        starting: &[&str],
    ) -> Result<()> {
        let Ok(session) = rows::root_session_id(tx, tree) else {
            return Ok(());
        };
        let mut changed = false;
        for notice_id in rows::notice_ids(tx, &session, PROMPT_WAITING_NOTICE)? {
            let command = &notice_id[PROMPT_WAITING_NOTICE.len()..];
            let waiting = !starting.contains(&command)
                && tree
                    .command(command)
                    .is_some_and(|known| known.unresolved() && known.turn_id.is_none());
            if waiting {
                continue;
            }
            rows::remove_notice(tx, &session, &notice_id)?;
            changed = true;
            // The operator interrupted the prompt before it started.
            if tree.command(command).is_some_and(|known| known.withdrawn) {
                rows::refuse_messages(
                    tx,
                    &session,
                    &[command],
                    TranscriptRow::info(NoticeScope::Queue, PROMPT_WITHDRAWN),
                )?;
            }
        }
        if changed {
            tree.hosted_transcript_changed();
        }
        Ok(())
    }

    /// Tells the root's transcript that its line refused an operator's
    /// prompt, steer or follow-up, so the client that was told the prompt
    /// is accepted sees why it never ran. A host wake was no one's prompt.
    pub(super) fn refuse_root_command(
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        command: &str,
        root: &crate::hosted::product::RootCommandSubmission,
        outcome: ControlReply,
        receipt: &Receipt,
    ) -> Result<()> {
        let reason: &str = match (&receipt.settlement, outcome, root.kind) {
            (_, _, SubmissionKind::HostWake) => return Ok(()),
            (Settlement::Fenced, ..) => "the session moved on before it arrived",
            (_, ControlReply::OutcomeUnknown, _) => &format!("its {PROMPT_IN_DOUBT}"),
            (_, _, SubmissionKind::SendNowSteer) => "the turn it steers is no longer running",
            _ if root.target_turn_id.is_some() => "the session's queue is full",
            _ => "another turn is running or queued; send it as a follow-up",
        };
        rows::refuse_messages(
            tx,
            &root.session_id,
            &[command],
            TranscriptRow::warning(
                NoticeScope::Queue,
                format!("{PROMPT_NOT_ADMITTED}: {reason}"),
            ),
        )?;
        tree.hosted_transcript_changed();
        Ok(())
    }

    /// The node of `line` when it sent this message about its own command.
    pub(super) fn line_command_node(
        tree: &ProductAgentTree,
        line: &NodeLineId,
        named: &NodeLineId,
        command: &str,
    ) -> Option<String> {
        let node = tree.hosted_line_node(line)?;
        let owned = tree
            .command(command)
            .is_some_and(|known| known.recipient == node.agent_id);
        (line == named && owned).then(|| node.agent_id.clone())
    }

    pub(super) fn refuse_creation(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        reason: Option<&str>,
        receipt_id: &str,
        now: i64,
    ) -> Result<()> {
        self.refuse_creation_with_remedy(tx, tree, id, reason, receipt_id, now, true)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal RPC handler forwarding typed TreeRequest::LineRefused fields"
    )]
    pub(super) fn refuse_creation_with_remedy(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        reason: Option<&str>,
        receipt_id: &str,
        now: i64,
        recoverable: bool,
    ) -> Result<()> {
        // A child whose line never started a turn fails with the reason, and
        // its Result reaches its parent; one that ran holds for recovery.
        let unstarted = id != tree.root_agent_id
            && tree.node(id).is_ok_and(|node| {
                node.status == NodeStatus::Pending
                    && !node.active_turn
                    && tree
                        .attempt(id)
                        .is_some_and(|attempt| attempt.turn_id.is_none())
            });
        if unstarted {
            tree.fail_attempt(
                id,
                crate::orchestration::tree::AttemptFailure {
                    kind: "line_refused".to_owned(),
                    message: format!(
                        "the child's line could not start: {}",
                        reason.unwrap_or("its line was refused")
                    ),
                },
                now.max(0).unsigned_abs(),
            );
            self.settle_waits(tx, tree, now)?;
            return self.wake_root(tx, tree, now);
        }
        tree.hosted_line_refused(id);
        if id != tree.root_agent_id {
            tree.hosted_line_stopped(id, reason.unwrap_or("its line was refused"));
        }
        if id == tree.root_agent_id {
            let commands: Vec<_> = tree
                .commands()
                .values()
                .filter(|command| command.recipient == id && command.unresolved())
                .map(|command| command.command_id.clone())
                .collect();
            for command in &commands {
                rows::reject_unready_root(tx, &self.object, tree, command, receipt_id)?;
                tree.withdraw_command(command);
            }
            // No runtime turn ran, so no feed fact will carry the refusal:
            // the host writes it as the root's failed-turn row. Never attach
            // `RecoverSession` when retrying in place cannot succeed, and
            // clear any stale `RecoverSession` remedy from earlier notices.
            let session = rows::root_session_id(tx, tree)?;
            if !recoverable {
                rows::clear_recover_remedies(tx, &session)?;
            }
            if let Some(reason) = reason {
                let text = if commands.is_empty() {
                    format!("plakd: the session's line stopped: {reason}")
                } else {
                    format!("{PROMPT_NOT_ADMITTED}: {reason}")
                };
                let mut row = TranscriptRow::error(NoticeScope::Turn, text);
                if recoverable {
                    row = row.with_remedy(
                        plakd_wire_types::notice_remedy::NoticeRemedy::RecoverSession {},
                    );
                }
                rows::refuse_messages(tx, &session, &commands, row)?;
            }
        }
        self.settle_waits(tx, tree, now)
    }

    pub(super) fn publish_root_creation(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        head: SessionLocator,
        now: i64,
    ) -> Result<()> {
        let mut row = rows::root_session(tx, tree)?;
        row.locator = Some(head);
        rows::save_session(tx, tree, &row)?;
        for command in tree
            .commands()
            .values()
            .filter(|command| command.recipient == tree.root_agent_id && command.unresolved())
        {
            rows::enqueue_effect(
                tx,
                &self.object,
                &rows::command_effect(tx, tree, &command.command_id)?,
                now,
            )?;
        }
        Ok(())
    }

    pub(super) fn interrupt_withdrawn_start(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        id: &str,
        command_id: &str,
        turn: &str,
        now: i64,
    ) -> Result<()> {
        let node = tree.node(id).map_err(topology_error)?;
        if node.status == NodeStatus::Interrupted
            && tree
                .command(command_id)
                .is_some_and(|command| command.withdrawn && starts_attempt_turn(command.kind))
        {
            let line = node
                .line_id
                .as_ref()
                .ok_or_else(|| TreeStoreError::corrupt("missing interrupted line"))?;
            self.enqueue_control(
                tx,
                line,
                &format!("interrupt-withdrawn:{line}:{command_id}"),
                Expectations {
                    attempt: node.attempt_id.clone(),
                    ..Expectations::default()
                },
                &LineControl::Interrupt {
                    turn: turn.to_owned(),
                },
                now,
            )?;
        }
        Ok(())
    }

    /// A child's assignment Start: template, tier, the workspace it
    /// actually has, brief and how it returns its result, in the
    /// composition its line presents, plus a re-task's message.
    fn assignment(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        id: &str,
        prompt: &str,
        message: Option<&str>,
    ) -> Result<String> {
        use crate::hosted::child_prompts::{
            ChildAssignmentStart, ChildAssignmentStartKind, ChildWorkspace,
        };
        let node = tree.node(id).map_err(topology_error)?;
        let session_runner = Self::runner_name(tx, tree)?;
        let paired = self.paired();
        let runners = HostedRunners {
            session: session_runner.as_deref(),
            paired: paired.as_ref(),
        };
        let machine = tree
            .hosted_machine(id, runners)
            .filter(|machine| Some(*machine) != session_runner.as_deref());
        let path = node.path.to_string_lossy();
        let parent_path = node
            .parent_agent_id
            .as_deref()
            .and_then(|parent| tree.nodes().get(parent))
            .map(|parent| parent.path.clone());
        let workspace = if tree.own_copy(id).is_some() {
            ChildWorkspace::Fork(&path)
        } else if machine.is_some() || parent_path.as_ref() != Some(&node.path) {
            ChildWorkspace::Directory {
                machine,
                path: &path,
            }
        } else {
            ChildWorkspace::Shared(&path)
        };
        let composition = Self::child_composition(tx, tree, id)?;
        let schema = tree
            .attempt(id)
            .map(|attempt| attempt.output_schema_json.as_str())
            .filter(|schema| !schema.is_empty());
        Ok(ChildAssignmentStart {
            kind: ChildAssignmentStartKind::from_composition(
                crate::hosted::prompt_inputs::prompt_composition(composition),
            ),
            template: node.template.as_ref().map_or("", |name| name.as_str()),
            tier: crate::hosted::prompt_inputs::prompt_agent_tier(node.tier),
            description: &node.description,
            prompt,
            schema,
            workspace,
            message,
        }
        .render())
    }

    /// The composition a child's line presents: its card's choice when the
    /// card names one, otherwise what its line reported resolving
    /// `plakous-default` to. Before the line reports, as for a child's
    /// first Start, a `plakous-default` card resolves as another line on
    /// the same account and row that follows the catalog reported, which
    /// covers a Codex row whose mode only its live catalog holds; failing
    /// that, by the API row's tool mode, as a line on a route that reads no
    /// authenticated catalog resolves it.
    fn child_composition(
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        id: &str,
    ) -> Result<plakd_wire_types::CompositionSelection> {
        use plakd_wire_types::CompositionSelection;
        let node = tree.node(id).map_err(topology_error)?;
        let card = Self::card_composition(tree, id);
        if let Some(chosen) = card.filter(|chosen| *chosen != CompositionSelection::FollowCatalog) {
            return Ok(chosen);
        }
        if let Some(presented) = Self::presented(tx, tree, id)? {
            return Ok(presented);
        }
        if card != Some(CompositionSelection::FollowCatalog) {
            return Ok(CompositionSelection::Direct);
        }
        for (peer, row) in tree.nodes() {
            if peer == id || row.account != node.account || row.tuple_id != node.tuple_id {
                continue;
            }
            let follows = if *peer == tree.root_agent_id {
                rows::root_session(tx, tree)?.composition == CompositionSelection::FollowCatalog
            } else {
                Self::card_composition(tree, peer) == Some(CompositionSelection::FollowCatalog)
            };
            if follows && let Some(presented) = Self::presented(tx, tree, peer)? {
                return Ok(presented);
            }
        }
        let code_mode = node
            .account
            .parse::<crate::hosted::account::AccountRef>()
            .is_ok_and(|account| {
                crate::hosted::line_settings::api_row_mode(account.vertical(), &node.tuple_id)
                    == plakous::subscriptions::NativeToolMode::CodeModeOnly
            });
        Ok(if code_mode {
            CompositionSelection::CodeModeJs
        } else {
            CompositionSelection::Direct
        })
    }

    /// The composition `id`'s template card names, if any.
    fn card_composition(
        tree: &ProductAgentTree,
        id: &str,
    ) -> Option<plakd_wire_types::CompositionSelection> {
        let template = tree.nodes().get(id)?.template.as_ref()?;
        tree.epoch_of(id)
            .and_then(|epoch| epoch.binding(template))
            .and_then(|card| card.composition)
    }

    /// The composition `id`'s line reported presenting, once it has.
    fn presented(
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
        id: &str,
    ) -> Result<Option<plakd_wire_types::CompositionSelection>> {
        let Some(conversation) = Self::conversation(tx, tree, id)? else {
            return Ok(None);
        };
        Ok(rows::view_state(tx, &conversation)?
            .and_then(|(_, state)| state.effective_presentation)
            .and_then(|presentation| plakd_wire_types::CompositionSelection::parse(&presentation)))
    }

    pub(super) fn dispatch_child_start(
        &self,
        timer: &Timer,
        id: &str,
        now: i64,
    ) -> Result<Option<super::super::TreeDelivery>> {
        self.store.update_with(|tx, tree| {
            let protocol = self.object.bind(tx)?;
            if !protocol.take_timer(timer, now)? {
                return Ok(None);
            }
            let node = tree.node(id).map_err(topology_error)?;
            let Some(line) = node
                .line_id
                .clone()
                .filter(|_| node.status == NodeStatus::Pending && node.session_locator.is_some())
            else {
                return Ok(None);
            };
            let (prompt, mail) = framed_mail(tree, id, &node.prompt, None);
            // The child's first Start is its assignment: template, tier,
            // workspace, brief and how its result is returned.
            let prompt = if tree.attempt(id).is_some() {
                self.assignment(tx, tree, id, &prompt, None)?
            } else {
                prompt
            };
            tree.hosted_prune_commands();
            if tree.hosted_command_capacity() {
                tree.hosted_line_refused(id);
                self.settle_waits(tx, tree, now)?;
                return Ok(None);
            }
            let command = format!("start:{line}");
            self.stage_child(
                tx,
                tree,
                id,
                &command,
                AgentCommandKind::Start,
                &prompt,
                mail,
                now,
            )?;
            // Hand the Start to the very alarm that stages it. An earlier
            // interrupt cancels the timer; a later one may race the Line.
            let dst = super::line_object(&line);
            let ack = protocol.ack_watermark(&dst)?;
            Ok(protocol
                .pending(&dst, 1)?
                .into_iter()
                .next()
                .map(|envelope| super::super::TreeDelivery { envelope, ack }))
        })
    }

    pub(super) fn rebuild_child_start_timers(
        &self,
        tx: &D::Tx<'_>,
        tree: &ProductAgentTree,
    ) -> Result<()> {
        let protocol = self.object.bind(tx)?;
        for node in tree.nodes().values().filter(|node| {
            node.agent_id != tree.root_agent_id
                && node.status == NodeStatus::Pending
                && node.session_locator.is_some()
        }) {
            if let Some(line) = &node.line_id
                && tree.command(&format!("start:{line}")).is_none()
            {
                protocol.set_timer(LocalTimerKind::ChildStart, &node.agent_id, 0)?;
            }
        }
        Ok(())
    }
}

/// `prompt` and the unread mail of `node` that fits behind it, but not
/// `carried`, which the prompt holds already.
pub(super) fn framed_mail(
    tree: &ProductAgentTree,
    node: &str,
    prompt: &str,
    carried: Option<&str>,
) -> (String, Vec<String>) {
    let mut text = prompt.to_owned();
    let mut ids = Vec::new();
    for id in tree.hosted_mail_ids(node) {
        if carried == Some(id.as_str()) {
            continue;
        }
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
