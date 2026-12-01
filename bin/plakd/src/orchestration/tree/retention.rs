//! Retirement preserves sealed work independently of its conversation.

use std::time::Duration;

use super::{
    BTreeMap, CandidateId, CommandFact, Deserialize, MailDurableState, MessagePurpose, NodeStatus,
    OperationRecord, ProductAgentTree, Serialize, TopologyError, TopologyErrorCode, WorkspaceMode,
    WorkspaceStatus, canonical_json, digest_text,
};

const KIND: &str = "child_retirement";
const WATERMARK: &str = "plak:child_collection_watermark";
const PIN_CLEANUP: &str = "candidate_unpin";
const RESCUE_PIN: &str = "rescue_pin";
pub(super) const CARRIER_TERMINAL: &str = "retirement_carrier_terminal";
const ABORTED: &str = "child_retirement_aborted";

/// A shipper's attestation of a remotely verified child trace archive.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildArchiveReceipt {
    /// The shipper's opaque archive identifier, used as the receipt id.
    pub id: String,
    /// Lowercase hex SHA-256 of the verified archive artifact.
    pub sha256: String,
}

impl ChildArchiveReceipt {
    /// Whether both fields satisfy the bounded local receipt encoding.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 512
            && !self.id.chars().any(char::is_control)
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }
}

/// A bounded local record of a retired child, not an execution target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetiredChild {
    /// The parent that received or disposed of the result.
    pub parent: String,
    /// Depth for the presentation-only tree row.
    pub depth: u8,
    /// Last attempt; earlier attempts cannot be reopened.
    pub attempt: super::AttemptId,
    /// The final attempt status, before folding the node to Closed.
    pub status: super::AttemptStatus,
    /// Unix milliseconds of attempt settlement.
    pub ended_at: u64,
    /// Stable message identity and digest, if result mail was published.
    pub mail: Option<(String, String)>,
    /// Allocator floor, even when the removed mail was the last in the tree.
    pub(super) next_message_sequence: u64,
    /// Original result digest and byte count.
    pub result: Option<(String, usize)>,
    /// The exact submitted result, bounded by the submit-result contract.
    pub output: Option<String>,
    /// Short display label for the retired child.
    pub description: String,
    /// Receipt consumed to authorize retirement, if required at preparation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ChildArchiveReceipt>,
}

pub(crate) struct PinCleanup {
    pub(crate) operation_id: String,
    pub(crate) candidates: Vec<CandidateId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RetirementTicket {
    pub(crate) agent_id: String,
    pub(crate) locator: Option<String>,
    collected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) receipt_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior_status: Option<NodeStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue: Option<RetirementIssue>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RetirementIssue {
    Held,
    MovedOrPinned,
    StoreUnavailable,
}

impl RetirementIssue {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::MovedOrPinned => "moved_or_pinned",
            Self::StoreUnavailable => "store_unavailable",
        }
    }
}

pub(crate) struct ApprovedHead {
    pub(crate) attempt: super::AttemptId,
    pub(crate) locator: String,
    pub(crate) revision: u64,
    pub(crate) archive: Option<ChildArchiveReceipt>,
}

pub(crate) type ApprovedHeads = BTreeMap<String, ApprovedHead>;

pub(crate) const MAX_RETIREMENT_BATCH: usize = 8;
const MAX_RETIREMENT_SUMMARIES: usize = 16;

mod carriers;
pub(crate) use carriers::HistoricalCarrierBatch;

struct RetirementSource<'a> {
    parent: &'a str,
    depth: u8,
    attempt: &'a super::AttemptRecord,
    mail: &'a super::MailRecord,
}

fn short_text(value: &str, max: usize) -> String {
    value[..value.floor_char_boundary(max.min(value.len()))].to_owned()
}

#[derive(Default, Serialize, Deserialize)]
struct CollectionWatermark {
    child: u32,
    spent_attempts: usize,
}

impl ProductAgentTree {
    /// Records ownership before a failed-turn rescue snapshot is published.
    ///
    /// # Errors
    /// Refuses an unknown owner or a conflicting rescue identity.
    pub fn record_rescue_pin(
        &mut self,
        agent: &str,
        pin: CandidateId,
    ) -> Result<(), TopologyError> {
        self.node(agent)?;
        let id = format!("plak:rescue:{pin}");
        let canonical = canonical_json(&vec![pin])?;
        if let Some(prior) = self.operations.get(&id) {
            if prior.tool_name == RESCUE_PIN
                && prior.caller_agent_id == agent
                && prior.canonical_request == canonical
            {
                return Ok(());
            }
            return Err(TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "rescue snapshot ownership conflicts; refs retained",
            ));
        }
        self.operations.insert(
            id.clone(),
            OperationRecord {
                operation_id: id,
                caller_agent_id: agent.to_owned(),
                tool_name: RESCUE_PIN.to_owned(),
                request_digest: digest_text(&canonical),
                canonical_request: canonical,
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
        self.bump();
        Ok(())
    }

    fn rescue_pins(&self, agent: &str) -> Result<Vec<CandidateId>, TopologyError> {
        let mut pins = Vec::new();
        for operation in self
            .operations
            .values()
            .filter(|op| op.tool_name == RESCUE_PIN && op.caller_agent_id == agent)
        {
            pins.extend(
                serde_json::from_str::<Vec<CandidateId>>(&operation.canonical_request).map_err(
                    |_| {
                        TopologyError::new(
                            TopologyErrorCode::OperationRecoveryRequired,
                            "rescue snapshot ownership is invalid; refs retained",
                        )
                    },
                )?,
            );
        }
        Ok(pins)
    }

    fn queue_pin_cleanup(&mut self, candidates: Vec<CandidateId>) -> Result<(), TopologyError> {
        if candidates.is_empty() {
            return Ok(());
        }
        let canonical = canonical_json(&candidates)?;
        let digest = digest_text(&canonical);
        let id = format!("plak:unpin:{digest}");
        self.operations.insert(
            id.clone(),
            OperationRecord {
                operation_id: id,
                caller_agent_id: self.root_agent_id.clone(),
                tool_name: PIN_CLEANUP.to_owned(),
                request_digest: digest,
                canonical_request: canonical,
                terminal_code: None,
                terminal_response: None,
                fold: None,
            },
        );
        Ok(())
    }

    pub(crate) fn pending_pin_cleanup(&self) -> Result<Vec<PinCleanup>, TopologyError> {
        self.operations
            .values()
            .filter(|op| op.tool_name == PIN_CLEANUP)
            .map(|op| {
                let candidates = serde_json::from_str(&op.canonical_request).map_err(|_| {
                    TopologyError::new(
                        TopologyErrorCode::OperationRecoveryRequired,
                        "candidate cleanup intent is invalid; refs retained",
                    )
                })?;
                Ok(PinCleanup {
                    operation_id: op.operation_id.clone(),
                    candidates,
                })
            })
            .collect()
    }

    pub(crate) fn acknowledge_pin_cleanup(
        &mut self,
        ticket: &PinCleanup,
    ) -> Result<(), TopologyError> {
        let Some(op) = self.operations.get(&ticket.operation_id) else {
            return Ok(());
        };
        if op.tool_name != PIN_CLEANUP
            || op.canonical_request != canonical_json(&ticket.candidates)?
        {
            return Err(TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "candidate cleanup ownership changed; refs retained",
            ));
        }
        self.operations.remove(&ticket.operation_id);
        self.bump();
        Ok(())
    }

    fn retirement_id(agent: &str) -> String {
        format!("plak:{KIND}:{agent}")
    }

    fn retention_ticket(&self, agent: &str) -> Option<RetirementTicket> {
        let op = self.operations.get(&Self::retirement_id(agent))?;
        serde_json::from_str(&op.canonical_request).ok()
    }

    pub(super) fn retirement_fault(&self, agent: &str) -> Option<String> {
        let ticket = self.retention_ticket(agent)?;
        (!ticket.collected).then(|| match ticket.issue {
            Some(issue) => format!("child retirement pending: {}", issue.label()),
            None => "child retirement pending".to_owned(),
        })
    }

    pub(crate) fn defer_child_retirement(
        &mut self,
        agent: &str,
        issue: RetirementIssue,
    ) -> Result<(), TopologyError> {
        if let Some(mut ticket) = self.retention_ticket(agent)
            && !ticket.collected
            && ticket.issue != Some(issue)
        {
            ticket.issue = Some(issue);
            self.write_retention(Self::retirement_id(agent), agent.to_owned(), &ticket)?;
        }
        Ok(())
    }

    /// Exact runtime address of a pending intent that can restore its original node status.
    #[must_use]
    pub fn child_retirement_abort_locator(&self, agent: &str) -> Option<String> {
        let ticket = self.retention_ticket(agent)?;
        (!ticket.collected && ticket.prior_status.is_some())
            .then_some(ticket.locator)
            .flatten()
    }

    /// Restores the original node status after an exclusive operator has proved
    /// the pending intent's runtime was neither archived nor deleted.
    ///
    /// # Errors
    /// Refuses a missing, completed or different intent.
    pub fn abort_child_retirement(
        &mut self,
        agent: &str,
        locator: &str,
    ) -> Result<(), TopologyError> {
        let stale = || {
            TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "no matching abortable child retirement",
            )
        };
        let status = self
            .retention_ticket(agent)
            .filter(|ticket| !ticket.collected && ticket.locator.as_deref() == Some(locator))
            .and_then(|ticket| ticket.prior_status)
            .ok_or_else(stale)?;
        let node = self.nodes.get_mut(agent).ok_or_else(stale)?;
        let attempt = node.attempt_id.clone().ok_or_else(stale)?;
        node.status = status;
        self.operations.remove(&Self::retirement_id(agent));
        let marker = format!("plak:{ABORTED}:{agent}");
        self.operations.insert(
            marker.clone(),
            OperationRecord {
                operation_id: marker,
                caller_agent_id: agent.to_owned(),
                tool_name: ABORTED.to_owned(),
                request_digest: digest_text(attempt.as_str()),
                canonical_request: attempt.to_string(),
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
        self.retired_children.remove(agent);
        self.bump();
        Ok(())
    }

    fn carrier_terminal_key(command: &str) -> String {
        format!("plak:{CARRIER_TERMINAL}:{command}")
    }

    pub(in crate::orchestration::tree) fn record_retirement_carrier_terminal(
        &mut self,
        agent: &str,
        command: &str,
        turn: &str,
    ) {
        let Some(row) = self.commands.get(command) else {
            return;
        };
        if row.recipient != agent
            || row.fact != Some(CommandFact::Accepted)
            || row.turn_id.as_deref() != Some(turn)
            || !row.message_ids.iter().any(|id| {
                self.messages
                    .get(id)
                    .is_some_and(|mail| mail.purpose == MessagePurpose::Result)
            })
        {
            return;
        }
        self.record_carrier_terminal(agent, command, turn);
    }

    fn record_carrier_terminal(&mut self, agent: &str, command: &str, turn: &str) {
        let key = Self::carrier_terminal_key(command);
        if self
            .operations
            .get(&key)
            .is_some_and(|row| row.canonical_request == turn)
        {
            return;
        }
        self.operations.insert(
            key.clone(),
            OperationRecord {
                operation_id: key,
                caller_agent_id: agent.to_owned(),
                tool_name: CARRIER_TERMINAL.to_owned(),
                request_digest: digest_text(turn),
                canonical_request: turn.to_owned(),
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
        self.bump();
    }

    pub(in crate::orchestration::tree) fn retirement_carrier_unsettled(
        &self,
        parent: &str,
        mail: &str,
    ) -> bool {
        self.commands.values().any(|row| {
            row.recipient == parent
                && row.fact == Some(CommandFact::Accepted)
                && row.message_ids.iter().any(|id| id == mail)
                && !self.carrier_has_terminal(row)
        })
    }

    fn carrier_has_terminal(&self, row: &super::AgentCommand) -> bool {
        self.operations
            .get(&Self::carrier_terminal_key(&row.command_id))
            .is_some_and(|fact| {
                fact.caller_agent_id == row.recipient
                    && row.turn_id.as_deref().unwrap_or_default() == fact.canonical_request
            })
    }

    pub(super) fn conversation_retired(&self, agent: &str) -> bool {
        self.operations.contains_key(&Self::retirement_id(agent))
    }

    /// A collected child has no conversation to reopen or carry.
    #[must_use]
    pub fn conversation_collected(&self, agent: &str) -> bool {
        self.operations
            .get(&Self::retirement_id(agent))
            .and_then(|operation| {
                serde_json::from_str::<RetirementTicket>(&operation.canonical_request).ok()
            })
            .is_some_and(|ticket| ticket.collected)
    }

    pub(super) fn collected_child_floor(&self) -> u32 {
        self.operations
            .get(WATERMARK)
            .and_then(|op| serde_json::from_str::<CollectionWatermark>(&op.canonical_request).ok())
            .map_or(0, |watermark| watermark.child)
    }

    pub(super) fn collected_attempts_spent(&self) -> usize {
        self.operations
            .get(WATERMARK)
            .and_then(|op| serde_json::from_str::<CollectionWatermark>(&op.canonical_request).ok())
            .map_or(0, |watermark| watermark.spent_attempts)
    }

    fn write_retention<T: Serialize>(
        &mut self,
        id: String,
        agent: String,
        value: &T,
    ) -> Result<(), TopologyError> {
        let canonical = canonical_json(value)?;
        self.operations.insert(
            id.clone(),
            OperationRecord {
                operation_id: id,
                caller_agent_id: agent,
                tool_name: KIND.to_owned(),
                request_digest: digest_text(&canonical),
                canonical_request: canonical,
                fold: None,
                terminal_code: None,
                terminal_response: Some("owned lifecycle intent".to_owned()),
            },
        );
        self.bump();
        Ok(())
    }

    fn retention_ready(&self, agent: &str) -> bool {
        let Some(node) = self.nodes.get(agent) else {
            return false;
        };
        if self.refresh_pending(&node.workspace_id)
            || node.parent_agent_id.is_none()
            || node.active_turn
            || self.has_turn_owner(agent)
            || self.has_turn_waiter(agent)
            || self.seal_pending(agent)
            || self.start_reservations.contains_key(agent)
            || self.rehydration_awaits_followup(&node.workspace_id)
            || self
                .parked_waits
                .values()
                .any(|targets| targets.iter().any(|id| id == agent))
            || self.nodes.values().any(|child| {
                child.parent_agent_id.as_deref() == Some(agent)
                    && !self.conversation_collected(&child.agent_id)
            })
            || self.pending_mail(agent).iter().any(|mail| {
                !matches!(
                    mail.durable,
                    MailDurableState::Acknowledged | MailDurableState::Terminal
                )
            })
            || self
                .commands
                .values()
                .any(|cmd| cmd.recipient == agent && !cmd.withdrawn && cmd.fact.is_none())
            || self
                .current_attempt(agent)
                .map_or(!self.conversation_retired(agent), |attempt| {
                    !attempt.status.is_stopped()
                        || attempt.ended_at.is_none()
                        || attempt.has_unresolved_session_failure()
                })
        {
            return false;
        }
        if !self.dormant(node) && node.status != NodeStatus::Closed {
            return false;
        }
        self.workspaces
            .get(&node.workspace_id)
            .is_some_and(|workspace| {
                workspace.mode == WorkspaceMode::Inherit
                    || self.reclaimed(&node.workspace_id)
                    || matches!(
                        workspace.status,
                        WorkspaceStatus::Discarded | WorkspaceStatus::CleanRemoved
                    ) && !self.reclamation_pending(&node.workspace_id)
            })
    }

    #[cfg(test)]
    pub(crate) fn prepare_child_retention(
        &mut self,
        now: u64,
    ) -> Result<Vec<RetirementTicket>, TopologyError> {
        self.prepare_child_retention_guarded(now, None, None, |_| {})
    }

    pub(in crate::orchestration::tree) fn retirement_summary(
        &self,
        agent: &str,
    ) -> Option<RetiredChild> {
        let RetirementSource {
            parent,
            depth,
            attempt,
            mail,
        } = self.retirement_source(agent)?;
        if self.retirement_carrier_unsettled(parent, &mail.message_id) {
            return None;
        }
        let output = attempt.output_json.as_ref();
        Some(RetiredChild {
            parent: parent.to_owned(),
            depth,
            attempt: attempt.attempt_id.clone(),
            status: attempt.status,
            ended_at: attempt.ended_at?,
            mail: Some((mail.message_id.clone(), digest_text(&mail.body))),
            next_message_sequence: self.next_message_sequence,
            result: output.map(|text| (digest_text(text), text.len())),
            output: output.cloned(),
            description: short_text(&self.nodes.get(agent)?.description, 256),
            archive: None,
        })
    }

    fn retirement_source(&self, agent: &str) -> Option<RetirementSource<'_>> {
        let node = self.nodes.get(agent)?;
        let parent = node.parent_agent_id.as_ref()?;
        let attempt = self.current_attempt(agent)?;
        if self
            .operations
            .get(&format!("plak:{ABORTED}:{agent}"))
            .is_some_and(|row| row.canonical_request == attempt.attempt_id.as_str())
        {
            return None;
        }
        let receiver = self.nodes.get(parent)?;
        // An admitted command can return its mail at terminal publication,
        // and an uncommitted wait can roll back its acknowledgement on reopen.
        if self.placement_held(agent)
            || !self.placement_ready(agent)
            || self.is_parked(agent)
            || self
                .nodes
                .values()
                .any(|child| child.parent_agent_id.as_deref() == Some(agent))
            || self.recovery_owed(agent)
            || self
                .pending_transient_resume(agent)
                .map_or(true, |pending| pending.is_some())
            || self.terminal_recovery_refusal(agent).is_some()
            || receiver.active_turn
            || self.recovery_owed(parent)
            || self.has_turn_owner(parent) && receiver.parent_agent_id.is_some()
            || !self.retained_wait_receipts(parent).is_empty()
        {
            return None;
        }
        let mut current = None;
        for mail in self
            .messages
            .values()
            .filter(|mail| mail.from == agent && mail.purpose == MessagePurpose::Result)
        {
            if mail.to != *parent
                || !matches!(
                    mail.durable,
                    MailDurableState::Acknowledged | MailDurableState::Terminal
                )
            {
                return None;
            }
            let body: serde_json::Value = serde_json::from_str(&mail.body).ok()?;
            if body["attempt_id"].as_str() == Some(attempt.attempt_id.as_str()) {
                current = Some(mail);
            }
        }
        // Absence is not proof of disposition. A closed in-flight attempt
        // which never published results and has no witness is left alone.
        if attempt.ended_at.is_none()
            || attempt.output_json.as_ref().is_some_and(|text| {
                text.len() > crate::orchestration::protocol::MAX_OUTPUT_JSON_BYTES
            })
        {
            return None;
        }
        Some(RetirementSource {
            parent,
            depth: node.depth,
            attempt,
            mail: current?,
        })
    }

    fn due_children(&self, now: u64, max_age: Option<Duration>) -> Vec<String> {
        let mut eligible: Vec<_> = self
            .nodes
            .values()
            .filter(|node| {
                !self.conversation_retired(&node.agent_id) && self.retention_ready(&node.agent_id)
            })
            .filter_map(|node| Some((self.current_attempt(&node.agent_id)?.ended_at?, node)))
            .collect();
        eligible.sort_by(|(left, a), (right, b)| (left, &a.agent_id).cmp(&(right, &b.agent_id)));
        let policy = self.current_epoch();
        let max_age = max_age
            .unwrap_or_else(|| Duration::from_hours(u64::from(policy.child_retention_days) * 24));
        let excess = eligible
            .len()
            .saturating_sub(usize::from(policy.child_retention_count));
        eligible
            .into_iter()
            .enumerate()
            .filter(|(index, (ended, node))| {
                *index < excess
                    || node.status == NodeStatus::Closed
                    || Duration::from_millis(now.saturating_sub(*ended)) >= max_age
            })
            .map(|(_, (_, node))| node.agent_id.clone())
            .collect()
    }

    pub(crate) fn child_retirement_heads(
        &self,
        now: u64,
        max_age: Option<Duration>,
        occupied: &super::BTreeSet<String>,
    ) -> Vec<(String, super::AttemptId, String)> {
        self.due_children(now, max_age)
            .into_iter()
            .filter(|agent| {
                !occupied.contains(agent)
                    && self.retirement_source(agent).is_some_and(|source| {
                        !self.retirement_carrier_unsettled(source.parent, &source.mail.message_id)
                    })
            })
            .filter_map(|agent| {
                let node = &self.nodes[&agent];
                Some((
                    agent,
                    node.attempt_id.clone()?,
                    node.session_locator.clone()?,
                ))
            })
            .collect()
    }

    /// Calls `before_change` once, before the first mutation. A read-only
    /// retention check needs no rollback copy of the live tree.
    pub(crate) fn prepare_child_retention_guarded(
        &mut self,
        now: u64,
        max_age: Option<Duration>,
        approved: Option<&ApprovedHeads>,
        before_change: impl FnOnce(&Self),
    ) -> Result<Vec<RetirementTicket>, TopologyError> {
        let mut before_change = Some(before_change);
        let mut tickets = self.outstanding_child_retirement(&mut before_change)?;
        for agent in self.due_children(now, max_age) {
            let node = &self.nodes[&agent];
            let (session_revision, summary) = match approved {
                None => (None, None),
                Some(approved) => {
                    let Some(head) = approved.get(&agent) else {
                        continue;
                    };
                    if Some(&head.locator) != node.session_locator.as_ref()
                        || Some(&head.attempt) != node.attempt_id.as_ref()
                    {
                        continue;
                    }
                    let Some(mut summary) = self.retirement_summary(&agent) else {
                        continue;
                    };
                    summary.archive.clone_from(&head.archive);
                    (Some(head.revision), Some(summary))
                }
            };
            let ticket = RetirementTicket {
                agent_id: agent.clone(),
                locator: node.session_locator.clone(),
                collected: false,
                session_revision,
                receipt_required: summary
                    .as_ref()
                    .is_some_and(|summary| summary.archive.is_some()),
                prior_status: summary.as_ref().map(|_| node.status),
                issue: None,
            };
            if let Some(snapshot) = before_change.take() {
                snapshot(self);
            }
            if summary.is_some() && !self.make_retirement_summary_room() {
                continue;
            }
            self.write_retention(Self::retirement_id(&agent), agent.clone(), &ticket)?;
            if let Some(summary) = summary {
                self.retired_children.insert(agent.clone(), summary);
            }
            self.nodes
                .get_mut(&agent)
                .ok_or_else(|| {
                    TopologyError::new(TopologyErrorCode::GrantDenied, "agent id is unknown")
                })?
                .status = NodeStatus::Closed;
            tickets.push(ticket);
        }
        Ok(tickets)
    }

    fn outstanding_child_retirement(
        &mut self,
        before_change: &mut Option<impl FnOnce(&Self)>,
    ) -> Result<Vec<RetirementTicket>, TopologyError> {
        let tickets: Vec<_> = self
            .operations
            .values()
            .filter(|op| op.tool_name == KIND && op.operation_id != WATERMARK)
            .map(|op| {
                serde_json::from_str::<RetirementTicket>(&op.canonical_request).map_err(|_| {
                    TopologyError::new(
                        TopologyErrorCode::OperationRecoveryRequired,
                        "child retirement evidence is invalid; sessions and work retained",
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        let mut pending = Vec::new();
        for mut ticket in tickets {
            if ticket.collected {
                let protected = self.candidates.values().any(|candidate| {
                    candidate.producing_agent_id == ticket.agent_id
                        && (self.conflict_input_retained(candidate)
                            || (candidate.adopted_by.is_none()
                                && candidate.adopted_via.is_none()
                                && candidate.content != candidate.base_content
                                && !self.input_was_relinquished(candidate)))
                });
                if protected
                    || self
                        .nodes
                        .values()
                        .any(|node| node.parent_agent_id.as_deref() == Some(&ticket.agent_id))
                {
                    continue;
                }
                ticket.collected = false;
                if let Some(snapshot) = before_change.take() {
                    snapshot(self);
                }
                self.write_retention(
                    Self::retirement_id(&ticket.agent_id),
                    ticket.agent_id.clone(),
                    &ticket,
                )?;
            }
            if self.retention_ready(&ticket.agent_id) {
                pending.push(ticket);
            }
        }
        Ok(pending)
    }

    fn make_retirement_summary_room(&mut self) -> bool {
        if self.retired_children.len() < MAX_RETIREMENT_SUMMARIES {
            return true;
        }
        let oldest = self
            .retired_children
            .iter()
            .filter(|(id, _)| {
                self.retention_ticket(id)
                    .is_none_or(|ticket| ticket.collected)
            })
            .min_by_key(|(_, row)| (row.next_message_sequence, row.ended_at))
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.retired_children.remove(&id);
            true
        } else {
            false
        }
    }

    pub(crate) fn finish_child_retention(
        &mut self,
        ticket: &RetirementTicket,
    ) -> Result<(), TopologyError> {
        let id = Self::retirement_id(&ticket.agent_id);
        let Some(op) = self.operations.get(&id) else {
            return Ok(());
        };
        if op.canonical_request != canonical_json(ticket)?
            || !self.retention_ready(&ticket.agent_id)
        {
            return Err(TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "child retirement ownership changed; records and refs retained",
            ));
        }
        let node = self.nodes[&ticket.agent_id].clone();
        let retained: Vec<_> = self
            .candidates
            .values()
            .filter(|candidate| {
                candidate.producing_agent_id == ticket.agent_id
                    && (self.conflict_input_retained(candidate)
                        || (candidate.adopted_by.is_none()
                            && candidate.adopted_via.is_none()
                            && candidate.content != candidate.base_content
                            && !self.input_was_relinquished(candidate)))
            })
            .map(|candidate| candidate.candidate_id.clone())
            .collect();
        let spent = self
            .attempts
            .values()
            .filter(|attempt| {
                attempt.agent_id == ticket.agent_id
                    && attempt
                        .failure
                        .as_ref()
                        .is_none_or(|failure| failure.kind != super::TURN_ABANDONED)
            })
            .count();
        let watermark = CollectionWatermark {
            child: self
                .nodes
                .keys()
                .filter_map(|id| id.strip_prefix('c')?.parse::<u32>().ok())
                .max()
                .unwrap_or(0)
                .max(self.collected_child_floor()),
            spent_attempts: self.collected_attempts_spent().saturating_add(spent),
        };
        self.write_retention(WATERMARK.to_owned(), self.root_agent_id.clone(), &watermark)?;
        let attempts: std::collections::BTreeSet<_> = self
            .attempts
            .values()
            .filter(|attempt| attempt.agent_id == ticket.agent_id)
            .map(|attempt| attempt.attempt_id.clone())
            .collect();
        self.compaction_views
            .retain(|attempt, _| !attempts.contains(attempt));
        self.attempts
            .retain(|_, attempt| attempt.agent_id != ticket.agent_id);
        self.commands
            .retain(|_, command| command.recipient != ticket.agent_id);
        let rescue_pins = self.rescue_pins(&ticket.agent_id)?;
        self.operations.retain(|key, operation| {
            key == WATERMARK
                || key == &id
                || operation.tool_name == "workspace_reclamation"
                || operation.caller_agent_id != ticket.agent_id
        });
        let mut collected: Vec<_> = self
            .candidates
            .values()
            .filter(|candidate| {
                candidate.producing_agent_id == ticket.agent_id
                    && !retained.contains(&candidate.candidate_id)
            })
            .map(|candidate| candidate.candidate_id.clone())
            .collect();
        collected.extend(rescue_pins);
        // Publish cleanup ownership in the same save that removes records.
        // VCS failures cannot turn collection into a lost unpin obligation.
        self.queue_pin_cleanup(collected)?;
        self.candidates.retain(|candidate, row| {
            row.producing_agent_id != ticket.agent_id || retained.contains(candidate)
        });
        self.messages
            .retain(|_, mail| mail.to != ticket.agent_id && mail.from != ticket.agent_id);
        let messages = &self.messages;
        self.inbound.retain(|recipient, ids| {
            ids.retain(|id| messages.contains_key(id));
            recipient != &ticket.agent_id && !ids.is_empty()
        });
        self.delivered
            .retain(|(caller, child), _| caller != &ticket.agent_id && child != &ticket.agent_id);
        self.grants.remove(&ticket.agent_id);
        for grant in self.grants.values_mut() {
            if retained.is_empty() {
                grant.visible_ids.retain(|id| id != &ticket.agent_id);
                grant.managed_ids.retain(|id| id != &ticket.agent_id);
                grant.message_peers.retain(|id| id != &ticket.agent_id);
            }
        }
        if let Some(locator) = ticket
            .locator
            .as_deref()
            .and_then(|raw| raw.parse::<plakous::sessions::SessionLocator>().ok())
        {
            let session = locator.session_id().to_string();
            self.feed_cursors.remove(&session);
            self.compaction_cursors.remove(&session);
        }
        if retained.is_empty()
            && !self
                .nodes
                .values()
                .any(|child| child.parent_agent_id.as_deref() == Some(&ticket.agent_id))
        {
            self.nodes.remove(&ticket.agent_id);
            self.operations.remove(&id);
            if !self
                .nodes
                .values()
                .any(|other| other.workspace_id == node.workspace_id)
            {
                self.workspaces.remove(&node.workspace_id);
                self.operations
                    .remove(&format!("plak:workspace_reclamation:{}", node.workspace_id));
                self.live_generations.remove(&node.workspace_id);
            }
        } else {
            let row = self.nodes.get_mut(&ticket.agent_id).ok_or_else(|| {
                TopologyError::new(TopologyErrorCode::GrantDenied, "agent id is unknown")
            })?;
            row.description = "conversation retired; sealed candidates retained".to_owned();
            row.prompt.clear();
            row.output_schema_json.clear();
            row.schema_digest.clear();
            row.tuple_id.clear();
            row.account.clear();
            row.effort = None;
            row.template = None;
            row.attempt_id = None;
            row.session_locator = None;
            row.fold_order = None;
            row.abandoned_turn = None;
            let mut completed = ticket.clone();
            completed.collected = true;
            completed.locator = None;
            completed.session_revision = None;
            self.write_retention(id, ticket.agent_id.clone(), &completed)?;
        }
        self.bump();
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
