//! Hosted tree row transitions. A Tree reset does not replace its Line owners.

use super::commands::MAX_TREE_COMMANDS;
use plakous::sessions::SessionLocator;
use plakous::sessions::feed::FeedTurnOutcome;

use crate::orchestration::protocol::{
    MAX_TREE_DEPTH, MessageAgentRequest, SubmitResultRequest, WaitAgentsRequest,
};

use super::{
    AttemptId, AttemptRecord, AttemptStatus, BTreeSet, BlockedReason, CommandFact, MailDisposition,
    MailDurableState, MailRecord, MessagePriority, MessagePurpose, NodeLineId, NodePlacement,
    NodeRecord, NodeStatus, NodeWorkspace, OperationRecord, OrchestrationSnapshot,
    ProductAgentTree, SpawnAgentOutput, SpawnAgentRequest, SpawnIdentity, SubmitResultOutput,
    TopologyError, TopologyErrorCode as Code, TopologyGrant, TreeAdmissionState, WorkspaceMode,
    WorkspaceReceipt, WorkspaceStatus, admit_output_schema, validate_output_json,
};

type Result<T> = std::result::Result<T, TopologyError>;

/// A freeform child's final `text` as its result: the JSON string of its
/// longest prefix whose encoding, escapes and quotes included, fits
/// `MAX_OUTPUT_JSON_BYTES`. An escape takes up to six bytes per byte.
fn freeform_output(text: &str) -> String {
    let budget = crate::orchestration::protocol::MAX_OUTPUT_JSON_BYTES - 2;
    let mut used = 0;
    let mut end = text.len();
    for (at, ch) in text.char_indices() {
        let escaped = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if used + escaped > budget {
            end = at;
            break;
        }
        used += escaped;
    }
    serde_json::Value::String(text[..end].to_owned()).to_string()
}

/// The runners a hosted tree names: the session's runner by name, and the
/// paired runners by name with each one's stable runner id. `paired` is
/// `None` until the host has read the pairings, which pairs nothing.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HostedRunners<'a> {
    pub(crate) session: Option<&'a str>,
    pub(crate) paired: Option<&'a std::collections::BTreeMap<String, String>>,
}

impl<'a> HostedRunners<'a> {
    /// The session's runner name, while Home's pairing still maps it to the
    /// session's stable runner id `own`: a name re-paired to another
    /// machine names none.
    fn session_on(self, own: Option<&str>) -> Option<&'a str> {
        let session = self.session?;
        (self.paired?.get(session).map(String::as_str) == Some(own?)).then_some(session)
    }

    /// The paired runner name of stable runner id `runner_id`.
    fn name_of(self, runner_id: &str) -> Option<&'a str> {
        self.paired?
            .iter()
            .find(|(_, id)| id.as_str() == runner_id)
            .map(|(name, _)| name.as_str())
    }
}

/// What an admitted hosted send asks its coordinator to stage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostedDelivery {
    /// The mail waits for the recipient's next command or wait.
    Inbox,
    /// Urgent mail steers the recipient child's running turn.
    Steer,
    /// A followup opened the child's next attempt; its Start carries the mail.
    Followup,
}

impl ProductAgentTree {
    pub(crate) fn reopen_coordinator(&mut self) {
        if matches!(
            self.state,
            TreeAdmissionState::Interrupted | TreeAdmissionState::RestoredPaused
        ) {
            self.state = TreeAdmissionState::Live;
            self.bump();
        }
    }

    /// Stop-all stops delegation for the root's current turn: spawns, sends
    /// and waits refuse `grant_denied` until the next user prompt.
    pub(crate) fn hosted_stop_delegation(&mut self) {
        if matches!(
            self.state,
            TreeAdmissionState::Live
                | TreeAdmissionState::Interrupted
                | TreeAdmissionState::RestoredPaused
        ) {
            self.state = TreeAdmissionState::TreeTerminal;
            self.bump();
        }
    }

    /// An accepted user prompt restores delegation once no descendant is
    /// pending or running; a recovery hold does not keep it stopped.
    pub(crate) fn hosted_restore_delegation(&mut self) {
        if self.state == TreeAdmissionState::TreeTerminal
            && self.nodes.values().all(|node| {
                node.agent_id == self.root_agent_id
                    || (!node.active_turn && node.status.settles_a_wait())
            })
        {
            self.state = TreeAdmissionState::Live;
            self.bump();
        }
    }

    pub(crate) fn install_hosted_genesis(
        &mut self,
        epoch: OrchestrationSnapshot,
        line: NodeLineId,
        generation: u64,
    ) -> Result<()> {
        let root = self
            .nodes
            .get_mut(&self.root_agent_id)
            .ok_or_else(|| TopologyError::new(Code::OperationRecoveryRequired, "missing root"))?;
        root.line_id = Some(line);
        root.account.clone_from(&epoch.root_account);
        root.effort.clone_from(&epoch.root_effort);
        self.clamp_root_ceilings(&epoch);
        self.snapshot = epoch;
        self.host_generation = generation;
        Ok(())
    }

    pub(crate) fn put_hosted_operation(&mut self, record: OperationRecord) {
        self.operations.insert(record.operation_id.clone(), record);
        self.bump();
    }

    pub(crate) fn remove_hosted_operation(&mut self, id: &str) {
        if self.operations.remove(id).is_some() {
            self.bump();
        }
    }

    pub(crate) fn hosted_active_turn(&self, id: &str) -> Option<&str> {
        let node = self.nodes.get(id).filter(|node| node.active_turn)?;
        if node.attempt_id.is_some() {
            return self.attempt(id)?.turn_id.as_deref();
        }
        self.commands
            .values()
            .filter(|command| command.recipient == id && command.turn_id.is_some())
            .max_by_key(|command| command.accepted_seq)?
            .turn_id
            .as_deref()
    }

    pub(crate) fn hosted_line_node(&self, line: &NodeLineId) -> Option<&NodeRecord> {
        self.nodes
            .values()
            .find(|node| node.line_id.as_ref() == Some(line))
    }

    /// The stable runner id the session's runner, and so the root, runs on.
    fn hosted_session_runner_id(&self) -> Option<&str> {
        self.nodes
            .get(&self.root_agent_id)?
            .placement
            .runner_id
            .as_deref()
    }

    /// Resolves `id`'s runner name for `LineControl::Create`, failing closed
    /// when a remote node's stable runner id is no longer paired with Home.
    pub(crate) fn hosted_resolved_machine<'a>(
        &'a self,
        id: &str,
        runners: HostedRunners<'a>,
    ) -> Result<Option<&'a str>> {
        let own = self
            .nodes
            .get(id)
            .and_then(|node| node.placement.runner_id.as_deref());
        let Some(own) = own else {
            return Ok(None);
        };
        if Some(own) == self.hosted_session_runner_id() {
            return runners.session_on(Some(own)).map(Some).ok_or_else(|| {
                TopologyError::new(
                    Code::RunnerNotConfigured,
                    format!("the session's runner is no longer paired with machine {own}"),
                )
            });
        }
        runners.name_of(own).map(Some).ok_or_else(|| {
            TopologyError::new(
                Code::RunnerNotConfigured,
                format!("runner {own} is not paired with this home"),
            )
        })
    }

    /// The paired runner name `id` runs on. Every placement records a
    /// stable runner id: the session's runner's is named `runners.session`
    /// while Home still pairs that name with it, another runner's by its
    /// pairing, or by the id itself once it is no longer paired.
    pub(crate) fn hosted_machine<'a>(
        &'a self,
        id: &str,
        runners: HostedRunners<'a>,
    ) -> Option<&'a str> {
        let own = self.nodes.get(id)?.placement.runner_id.as_deref();
        if own.is_some()
            && own == self.hosted_session_runner_id()
            && let Some(session) = runners.session_on(own)
        {
            return Some(session);
        }
        own.map(|own| runners.name_of(own).unwrap_or(own))
    }

    /// The stable runner ids of the runners other than the session's that
    /// host a node not yet closed.
    pub(crate) fn hosted_remote_runner_ids(&self) -> BTreeSet<&str> {
        let session = self.hosted_session_runner_id();
        self.nodes
            .values()
            .filter(|node| node.status != NodeStatus::Closed)
            .filter_map(|node| node.placement.runner_id.as_deref())
            .filter(|runner| Some(*runner) != session)
            .collect()
    }

    /// The stable runner ids of the runners an agent's turn or the session's
    /// clone runs on now.
    pub(crate) fn hosted_working_runner_ids(&self) -> BTreeSet<&str> {
        let turns = self.nodes.values().filter(|node| node.active_turn);
        turns
            .filter_map(|node| node.placement.runner_id.as_deref())
            .chain(self.hosted_session_runner_id().filter(|_| self.cloning()))
            .collect()
    }

    /// The lines that no turn runs on and that have a command which has not
    /// started one, as while it waits for a sign-in, each with its account.
    pub(crate) fn hosted_unstarted_lines(&self) -> impl Iterator<Item = (&NodeLineId, &str)> {
        let commands = self.commands.values();
        let waiting: BTreeSet<&str> = commands
            .filter(|command| command.unresolved() && command.turn_id.is_none())
            .map(|command| command.recipient.as_str())
            .collect();
        let nodes = self.nodes.values();
        nodes
            .filter(move |node| !node.active_turn && waiting.contains(node.agent_id.as_str()))
            .filter_map(|node| Some((node.line_id.as_ref()?, node.account.as_str())))
    }

    /// A new child and a re-task both take one live slot and one attempt.
    /// The attempt bound counts attempts opened since `prompt_since`, when
    /// the root's current user prompt was submitted.
    fn attempt_budget_full(&self, caller: &str, grant: &TopologyGrant, prompt_since: u64) -> bool {
        let live = self
            .nodes
            .values()
            .filter(|node| !node.status.settles_a_wait());
        live.clone().count() >= usize::from(grant.max_nodes)
            || live
                .filter(|node| node.parent_agent_id.as_deref() == Some(caller))
                .count()
                >= usize::from(grant.max_children)
            || self
                .attempts
                .values()
                .filter(|attempt| attempt.started_at >= prompt_since)
                .count()
                >= usize::from(self.current_epoch().max_attempts)
    }

    pub(crate) fn hosted_spawn(
        &mut self,
        caller: &str,
        request: &SpawnAgentRequest,
        runners: HostedRunners<'_>,
        prompt_since: u64,
        now: u64,
    ) -> Result<(SpawnAgentOutput, bool)> {
        request
            .validate()
            .map_err(|code| TopologyError::new(code, "invalid spawn arguments"))?;
        for text in [&request.description, &request.prompt] {
            self.bound_text(text)?;
        }
        // Omitted, the child settles on its final assistant text: the empty
        // schema is what every later step reads as freeform.
        let (schema, schema_digest) = match &request.output_schema {
            Some(raw) => {
                self.bound_text(raw)?;
                admit_output_schema(raw)?
            }
            None => (String::new(), String::new()),
        };
        let identity = request
            .request_key
            .as_ref()
            .map(|_| SpawnIdentity::admitted(caller, request, schema_digest.clone()));
        let parent = self.node(caller)?;
        if let Some(key) = &request.request_key
            && let Some(prior) = self.attempts.values().find(|attempt| {
                attempt.request_key.as_ref() == Some(key)
                    && self
                        .nodes
                        .get(&attempt.agent_id)
                        .is_some_and(|node| node.parent_agent_id.as_deref() == Some(caller))
            })
        {
            if prior.spawn_identity != identity {
                return Err(TopologyError::new(
                    Code::OperationRecoveryRequired,
                    "spawn request key changed",
                ));
            }
            return Ok((
                spawn_output(
                    self.node(&prior.agent_id)?,
                    prior.attempt_id.clone(),
                    request.workspace,
                ),
                false,
            ));
        }
        self.require_live()?;
        if self.hosted_command_capacity() {
            return Err(TopologyError::new(
                Code::Capacity,
                "tree command capacity reached",
            ));
        }
        let grant = self.grant(caller)?;
        if !grant.may_spawn || parent.depth >= grant.max_depth.min(MAX_TREE_DEPTH) {
            return Err(TopologyError::new(
                Code::GrantDenied,
                "caller cannot spawn at this depth",
            ));
        }
        if self.attempt_budget_full(caller, grant, prompt_since) {
            return Err(TopologyError::new(
                Code::SpawnBudget,
                "tree or caller spawn budget exhausted",
            ));
        }
        let (epoch_no, epoch) = self.spawn_epoch(caller)?;
        let card = epoch.binding(&request.template).ok_or_else(|| {
            TopologyError::new(
                Code::TemplateUnknown,
                "template is not in the caller's epoch",
            )
        })?;
        if !epoch.menu_contains(
            parent.template.as_ref().map(super::TemplateName::as_str),
            &request.template,
        ) {
            return Err(TopologyError::new(
                Code::TemplateNotSpawnable,
                "template is not on the caller's menu",
            ));
        }
        let tier = request
            .tier
            .unwrap_or(card.max_tier)
            .clipped_to(card.max_tier);
        // A template's native mint effect, or a runner the card pins, would
        // need a copy carried between runners, which a hosted tree cannot run.
        if card.runner.is_some() || card.requires_native_mint {
            return Err(TopologyError::new(
                Code::MintUnavailable,
                "hosted spawns run on the caller's runner or a named machine",
            ));
        }
        let placement = self.spawn_placement(parent, request, runners)?;
        if !request.workspace.is_inherit() && parent.placement.runner_id.is_none() {
            return Err(TopologyError::new(
                Code::MintUnavailable,
                "the caller has no runner to fork a workspace on",
            ));
        }
        let agent_id = (1..=u32::MAX)
            .map(|n| format!("c{n}"))
            .find(|id| !self.nodes.contains_key(id) && !self.retired_children.contains_key(id))
            .ok_or_else(|| TopologyError::new(Code::Capacity, "node ids exhausted"))?;
        let line = line_for_node(&self.tree_id, &agent_id)?;
        let mut node = NodeRecord {
            agent_id: agent_id.clone(),
            parent_agent_id: Some(caller.to_owned()),
            depth: parent.depth.saturating_add(1),
            description: request.description.clone(),
            prompt: request.prompt.clone(),
            output_schema_json: schema,
            schema_digest,
            template: Some(request.template.clone()),
            tuple_id: card.tuple_id.clone(),
            account: self.spawn_account(&card.account),
            effort: card.effort.clone(),
            status: NodeStatus::Pending,
            workspace_id: parent.workspace_id.clone(),
            tier,
            attempt_id: None,
            session_locator: None,
            path: placement
                .workspace
                .as_ref()
                .map_or_else(|| parent.path.clone(), |workspace| workspace.cwd.clone()),
            branch: parent.branch.clone(),
            active_turn: false,
            line_id: Some(line),
            epoch_no,
            placement,
            parent_composition: None,
            abandoned_turn: None,
            fold_order: Some(0),
        };
        let mut child_grant = TopologyGrant {
            visible_ids: vec![caller.to_owned(), agent_id.clone()],
            max_depth: grant.max_depth,
            max_nodes: grant.max_nodes,
            max_children: grant.max_children,
            ..TopologyGrant::default()
        };
        let mut parent_grant = grant.clone();
        TopologyGrant::apply_spawn(&mut parent_grant, &mut child_grant, caller, &agent_id);
        child_grant.may_spawn = epoch
            .spawnable_template_names(Some(request.template.as_str()))
            .next()
            .is_some()
            && node.depth < grant.max_depth;
        child_grant.may_adopt = card.may_adopt && child_grant.may_spawn;
        let mut attempt = AttemptRecord::open(&mut node, 1, now);
        attempt.request_key.clone_from(&request.request_key);
        attempt.spawn_identity = identity;
        let output = spawn_output(&node, attempt.attempt_id.clone(), request.workspace);
        self.attempts.insert(attempt.attempt_id.clone(), attempt);
        self.nodes.insert(agent_id.clone(), node);
        self.grants.insert(caller.to_owned(), parent_grant);
        self.grants.insert(agent_id, child_grant);
        self.bump();
        Ok((output, true))
    }

    /// Where a spawned child runs. Omitted or naming the caller's runner,
    /// it inherits the caller's placement, at `workspace_path` when one is
    /// given. Another paired runner needs `workspace_path`, which the child
    /// works in directly: there is no copy carried between runners to fork.
    /// The placement records that runner's stable id, never its name.
    fn spawn_placement(
        &self,
        parent: &NodeRecord,
        request: &SpawnAgentRequest,
        runners: HostedRunners<'_>,
    ) -> Result<NodePlacement> {
        let path = request
            .workspace_path
            .as_deref()
            .map(std::path::PathBuf::from);
        let own = self.hosted_machine(&parent.agent_id, runners);
        let machine = request
            .named_machine()
            .filter(|machine| Some(*machine) != own);
        let runner_id = match machine {
            Some(machine) if Some(machine) == runners.session => {
                self.hosted_session_runner_id().map(str::to_owned)
            }
            Some(machine) => Some(
                runners
                    .paired
                    .and_then(|paired| paired.get(machine))
                    .cloned()
                    .ok_or_else(|| {
                        TopologyError::new(
                            Code::RunnerNotConfigured,
                            format!("machine={machine} is not a paired runner"),
                        )
                    })?,
            ),
            None => None,
        };
        // Copies are minted on the session's runner only.
        let off_session = own != runners.session;
        if (machine.is_some() || path.is_some() || off_session) && !request.workspace.is_inherit() {
            return Err(TopologyError::new(
                Code::CrossRunnerCopyUnavailable,
                "workspace=fork forks the caller's checkout; a child on another machine or \
                 path works in workspace_path directly",
            ));
        }
        let Some(machine) = machine else {
            if off_session
                && parent
                    .placement
                    .runner_id
                    .as_deref()
                    .and_then(|id| runners.name_of(id))
                    .is_none()
            {
                return Err(TopologyError::new(
                    Code::RunnerNotConfigured,
                    "the parent's runner is not paired with this home",
                ));
            }
            let mut placement = parent.placement.clone();
            if let Some(path) = path {
                placement.workspace = Some(NodeWorkspace {
                    root: path.clone(),
                    cwd: path,
                });
            }
            return Ok(placement);
        };
        let Some(path) = path else {
            return Err(TopologyError::new(
                Code::RunnerMismatch,
                format!("machine={machine} is not your runner; name workspace_path on it"),
            ));
        };
        Ok(NodePlacement {
            runner_id,
            workspace: Some(NodeWorkspace {
                root: path.clone(),
                cwd: path,
            }),
        })
    }

    pub(crate) fn hosted_set_head(&mut self, node: &str, head: SessionLocator) {
        if let Some(row) = self.nodes.get_mut(node) {
            let head = head.to_string();
            if row.session_locator.as_ref() != Some(&head) {
                row.session_locator = Some(head);
                self.bump();
            }
        }
    }

    /// Puts the root on `line`, which runs it on `account` from `head` on.
    pub(crate) fn hosted_move_root(
        &mut self,
        line: NodeLineId,
        head: SessionLocator,
        account: String,
    ) {
        if let Some(root) = self.nodes.get_mut(&self.root_agent_id) {
            root.line_id = Some(line);
            root.session_locator = Some(head.to_string());
            root.account = account;
            if root.status == NodeStatus::RecoveryRequired {
                root.status = NodeStatus::Running;
            }
            self.bump();
        }
    }

    /// The account a child of `card` runs on: the root's own for a card of
    /// its provider, whichever account the root moved to since genesis.
    fn spawn_account(&self, card: &str) -> String {
        let vertical = |account: &str| {
            account
                .parse::<plakd_accounts::AccountRef>()
                .ok()
                .map(|account| account.vertical())
        };
        self.nodes
            .get(&self.root_agent_id)
            .map(|root| root.account.as_str())
            .filter(|root| vertical(root).is_some() && vertical(root) == vertical(card))
            .unwrap_or(card)
            .to_owned()
    }

    /// Invalidate attachments when notices or Code Mode cells change outside a record.
    pub(crate) fn hosted_transcript_changed(&mut self) {
        self.bump();
    }

    /// A refused root line the operator reopened can take commands again.
    /// Returns whether the root was held for recovery.
    pub(crate) fn hosted_line_recovered(&mut self, node: &str) -> bool {
        if node != self.root_agent_id {
            return false;
        }
        let Some(row) = self
            .nodes
            .get_mut(node)
            .filter(|row| row.status == NodeStatus::RecoveryRequired)
        else {
            return false;
        };
        row.status = if row.session_locator.is_some() {
            NodeStatus::Running
        } else {
            NodeStatus::Pending
        };
        if let Some(attempt) = row
            .attempt_id
            .as_ref()
            .and_then(|id| self.attempts.get_mut(id))
            .filter(|attempt| attempt.status == AttemptStatus::RecoveryRequired)
        {
            attempt.status = AttemptStatus::Running;
        }
        self.bump();
        true
    }

    /// A root interrupt cascades to every running descendant.
    pub(crate) fn hosted_running_children(&self) -> Vec<String> {
        self.preorder_ids()
            .into_iter()
            .filter(|id| {
                *id != self.root_agent_id
                    && self
                        .nodes
                        .get(id)
                        .is_some_and(|node| node.status == NodeStatus::Running)
            })
            .collect()
    }

    pub(crate) fn hosted_line_refused(&mut self, node: &str) {
        if let Some(row) = self.nodes.get_mut(node)
            && !matches!(
                row.status,
                NodeStatus::Closed | NodeStatus::RecoveryRequired
            )
        {
            row.status = NodeStatus::RecoveryRequired;
            // A refused line ends no turn of its own: nothing runs now.
            row.active_turn = false;
            if let Some(attempt) = row
                .attempt_id
                .as_ref()
                .and_then(|id| self.attempts.get_mut(id))
            {
                attempt.status = AttemptStatus::RecoveryRequired;
            }
            self.bump();
        }
    }

    /// Records why a child's line stopped on its attempt. A child line never
    /// recovers, so the parent is told it cannot be reopened.
    pub(crate) fn hosted_line_stopped(&mut self, node: &str, reason: &str) {
        if let Some(attempt) = self
            .nodes
            .get(node)
            .filter(|row| row.status == NodeStatus::RecoveryRequired)
            .and_then(|row| row.attempt_id.as_ref())
            .and_then(|id| self.attempts.get_mut(id))
            .filter(|attempt| attempt.failure.is_none())
        {
            attempt.failure = Some(super::AttemptFailure {
                kind: "line_refused".to_owned(),
                message: format!(
                    "the child's line stopped and cannot run again: {reason}; close it or spawn a new agent"
                ),
            });
            self.bump();
        }
    }

    /// Withdraws a node's commands that would start a turn of its attempt:
    /// its Start, a corrective round or a followup's Start.
    pub(crate) fn hosted_withdraw_starts(&mut self, node: &str) {
        self.withdraw_commands(node, starts_attempt_turn);
    }

    pub(crate) fn hosted_command_capacity(&self) -> bool {
        self.commands.len() >= MAX_TREE_COMMANDS
    }

    pub(crate) fn hosted_prune_commands(&mut self) {
        // The product journal keeps root identities; a started child cannot
        // restage its first Start. Keep commands for active turns and all
        // unresolved or ambiguously withdrawn effects.
        let excess = self
            .commands
            .len()
            .saturating_sub(MAX_TREE_COMMANDS * 3 / 4);
        let settled: Vec<_> = self
            .commands
            .values()
            .filter(|command| {
                (command.fact.is_some()
                    || (command.recipient == self.root_agent_id && command.withdrawn))
                    && self.nodes.get(&command.recipient).is_none_or(|node| {
                        !(node.active_turn
                            || node.status == NodeStatus::Pending
                                && command.kind == super::AgentCommandKind::Start)
                    })
            })
            .take(excess)
            .map(|command| command.command_id.clone())
            .collect();
        if !settled.is_empty() {
            for id in settled {
                self.commands.remove(&id);
            }
            self.bump();
        }
    }

    pub(crate) fn hosted_ack_wait_mail(&mut self, id: &str) {
        let Some(mail) = self.messages.get_mut(id) else {
            return;
        };
        mail.durable = MailDurableState::Acknowledged;
        if let Some(ids) = self.inbound.get_mut(&mail.to) {
            let mut read = 0;
            for id in ids.iter().rev() {
                if self
                    .messages
                    .get(id)
                    .is_some_and(|mail| mail.durable == MailDurableState::Acknowledged)
                {
                    read += 1;
                    if read > 64 {
                        self.messages.remove(id);
                    }
                }
            }
            ids.retain(|id| self.messages.contains_key(id));
        }
        self.bump();
    }

    pub(crate) fn hosted_restore_wait_mail(&mut self, mail: MailRecord) {
        let ids = self.inbound.entry(mail.to.clone()).or_default();
        if !ids.contains(&mail.message_id) {
            ids.push(mail.message_id.clone());
            ids.sort_unstable_by(|a, b| super::mailbox::mail_order(a, b));
        }
        self.messages.insert(mail.message_id.clone(), mail);
        self.bump();
    }

    /// Admits one message, choosing its delivery: a parent's message steers
    /// its running child and re-tasks its idle finished child on a new
    /// attempt; anything else waits in the recipient's inbox for its next
    /// command or wait. A re-task's refresh report rides its Start as
    /// `start_line`.
    pub(crate) fn hosted_send(
        &mut self,
        caller: &str,
        request: &MessageAgentRequest,
        start_line: Option<&str>,
        prompt_since: u64,
        now: u64,
    ) -> Result<(MailRecord, HostedDelivery)> {
        let body = match start_line {
            Some(line) => format!("{}\n\n{line}", request.message),
            None => request.message.clone(),
        };
        let delivery = self.hosted_admit_send(caller, request, body.len(), prompt_since)?;
        let message_id = self.hosted_message_id()?;
        let purpose = request.purpose.unwrap_or(MessagePurpose::Coordinate);
        let (purpose, priority, disposition) = match delivery {
            HostedDelivery::Inbox => (purpose, MessagePriority::Deferred, MailDisposition::Queued),
            HostedDelivery::Steer => (purpose, MessagePriority::Urgent, MailDisposition::Steered),
            HostedDelivery::Followup => {
                self.open_hosted_followup(&request.agent_id, now);
                (
                    MessagePurpose::Followup,
                    MessagePriority::Deferred,
                    MailDisposition::Started,
                )
            }
        };
        let mail = MailRecord {
            message_id,
            from: caller.to_owned(),
            to: request.agent_id.clone(),
            body,
            purpose,
            priority,
            in_reply_to: request.in_reply_to.clone(),
            disposition,
            durable: MailDurableState::Accepted,
        };
        self.insert_hosted_mail(mail.clone());
        Ok((mail, delivery))
    }

    /// Whether `caller`'s message to `target` re-tasks it: the target is
    /// the caller's child, idle, with a finished attempt or one that needs
    /// recovery, which reopens on the same conversation.
    pub(super) fn hosted_retasks(&self, caller: &str, target: &str) -> bool {
        let Some(node) = self.nodes.get(target) else {
            return false;
        };
        node.parent_agent_id.as_deref() == Some(caller) && self.hosted_idle(target)
    }

    /// Whether `target`'s attempt ended or needs recovery and no turn runs.
    pub(super) fn hosted_idle(&self, target: &str) -> bool {
        self.hosted_active_turn(target).is_none()
            && self.nodes.get(target).is_some_and(|node| {
                matches!(
                    node.status,
                    NodeStatus::Completed
                        | NodeStatus::Failed
                        | NodeStatus::Interrupted
                        | NodeStatus::RecoveryRequired
                )
            })
    }

    /// Every refusal of [`Self::hosted_send`] for a body of `body_bytes`,
    /// changing nothing.
    pub(super) fn hosted_admit_send(
        &self,
        caller: &str,
        request: &MessageAgentRequest,
        body_bytes: usize,
        prompt_since: u64,
    ) -> Result<HostedDelivery> {
        self.require_live()?;
        request
            .validate(caller)
            .map_err(|code| TopologyError::new(code, "invalid message arguments"))?;
        let grant = self.grant(caller)?;
        if !grant.message_peers.contains(&request.agent_id) {
            return Err(TopologyError::new(
                Code::GrantDenied,
                "recipient is not a message peer",
            ));
        }
        let target = self.node(&request.agent_id)?;
        let delivery = if self.hosted_retasks(caller, &target.agent_id) {
            let budget_full = self.attempt_budget_full(caller, grant, prompt_since);
            self.admit_hosted_followup(target, budget_full)?;
            HostedDelivery::Followup
        } else {
            if target.status == NodeStatus::Closed {
                return Err(TopologyError::new(
                    Code::RecipientClosed,
                    "recipient cannot receive mail",
                ));
            }
            if target.status == NodeStatus::RecoveryRequired {
                return Err(TopologyError::new(
                    Code::RecipientRecoveryRequired,
                    "recipient needs recovery",
                ));
            }
            if self
                .attempt(&request.agent_id)
                .is_some_and(|attempt| attempt.status.is_stopped())
            {
                return Err(TopologyError::new(
                    Code::RecipientAttemptTerminal,
                    "recipient attempt settled",
                ));
            }
            if target.agent_id != self.root_agent_id
                && target.status == NodeStatus::Running
                && target.parent_agent_id.as_deref() == Some(caller)
                && self.hosted_active_turn(&target.agent_id).is_some()
            {
                HostedDelivery::Steer
            } else {
                HostedDelivery::Inbox
            }
        };
        if let Some(id) = &request.in_reply_to
            && !self
                .messages
                .get(id)
                .is_some_and(|mail| mail.from == request.agent_id && mail.to == caller)
        {
            return Err(TopologyError::new(
                Code::ReplyInvalid,
                "reply must reverse the referenced direction",
            ));
        }
        self.check_mailbox_budget(&request.agent_id, body_bytes)?;
        Ok(delivery)
    }

    /// Whether idle `target` can open its next attempt. The user's messages
    /// have no attempt budget.
    pub(super) fn admit_hosted_followup(
        &self,
        target: &NodeRecord,
        budget_full: bool,
    ) -> Result<()> {
        // A child whose line stopped cannot run again.
        if (target.session_locator.is_some() || target.status == NodeStatus::RecoveryRequired)
            && let Some(reason) = self.hosted_line_fault(&target.agent_id)
        {
            return Err(TopologyError::new(Code::RecipientRecoveryRequired, reason));
        }
        if target.session_locator.is_none() {
            return Err(TopologyError::new(
                Code::FollowupClosed,
                "this agent never produced a session and cannot be re-tasked; spawn a new agent",
            ));
        }
        // Withdrawal cannot recall a Start already on its way to the Line.
        // Keep its attempt current until the Line rejects it or binds a turn.
        let unstarted = self.commands.values().any(|command| {
            command.recipient == target.agent_id
                && (command.unresolved()
                    || (command.attempt_id == target.attempt_id
                        && starts_attempt_turn(command.kind)
                        && command.fact.is_none()))
        });
        if unstarted
            || (target.status == NodeStatus::Interrupted
                && self
                    .attempt(&target.agent_id)
                    .is_some_and(|attempt| attempt.turn_id.is_some()))
        {
            return Err(TopologyError::new(
                Code::FollowupNotIdle,
                "recipient is not an idle finished child; message it again once it is \
                 running or has finished",
            ));
        }
        if budget_full {
            return Err(TopologyError::new(
                Code::SpawnBudget,
                "followup would exceed the tree's node, child or attempt budget",
            ));
        }
        // A child running in a minted copy (its own fork or an inherited
        // ancestor's fork) requires that copy to still be intact and idle.
        if let Some(row) = self.workspaces.get(&target.workspace_id)
            && row.mode == WorkspaceMode::Fork
        {
            if !matches!(
                row.status,
                WorkspaceStatus::Active | WorkspaceStatus::Adopted
            ) {
                return Err(TopologyError::new(
                    Code::FollowupWorkspaceGone,
                    "the child's copy was reclaimed or discarded; spawn a new agent",
                ));
            }
            if self.workspace_reclaim_recovery_required(&row.workspace_id) {
                return Err(TopologyError::new(
                    Code::FollowupWorkspaceGone,
                    "the child's copy failed reclamation and requires recovery; discard it or spawn a new agent",
                ));
            }
            if self.workspace_stage_open(&row.workspace_id) {
                return Err(TopologyError::new(
                    Code::FollowupNotIdle,
                    "the child's copy has a workspace effect in flight; retry once it settles",
                ));
            }
        }
        Ok(())
    }

    /// Why the line of child `node` stopped for good, if it did.
    pub(crate) fn hosted_line_fault(&self, node: &str) -> Option<&str> {
        let failure = self.attempt(node)?.failure.as_ref()?;
        (failure.kind == "line_refused").then_some(failure.message.as_str())
    }

    /// Whether no turn of `node` ran yet since one that needs recovery, whose
    /// end its line and this tree may not agree on.
    pub(crate) fn hosted_recovers(&self, node: &str) -> bool {
        let mut attempt = self.attempt(node);
        while let Some(unstarted) = attempt.filter(|attempt| attempt.usage.turns == 0) {
            let prior = unstarted.retry_of.as_ref();
            attempt = prior.and_then(|id| self.attempts.get(id));
            if attempt.is_some_and(|prior| prior.status == AttemptStatus::RecoveryRequired) {
                return true;
            }
        }
        false
    }

    /// The message that starts the attempt of `node`, held until its line
    /// recovered.
    pub(crate) fn hosted_held_followup(&self, node: &str) -> Option<&MailRecord> {
        let row = self.nodes.get(node)?;
        let sent = self.commands.values().any(|command| {
            command.kind == super::AgentCommandKind::Followup
                && command.recipient == node
                && command.attempt_id == row.attempt_id
        });
        if sent || row.status != NodeStatus::Pending || !self.hosted_recovers(node) {
            return None;
        }
        let mail = self.inbound.get(node)?.iter().rev();
        mail.filter_map(|id| self.mail(id)).find(|mail| {
            mail.disposition == MailDisposition::Started
                && mail.durable == MailDurableState::Accepted
        })
    }

    /// Opens the next attempt on an idle finished child, under its result
    /// schema. The previous attempt keeps its output and usage.
    pub(super) fn open_hosted_followup(&mut self, id: &str, now: u64) {
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        let seq = self
            .attempts
            .values()
            .filter(|attempt| attempt.agent_id == id)
            .count()
            .saturating_add(1);
        let attempt = AttemptRecord::open(node, u32::try_from(seq).unwrap_or(u32::MAX), now);
        self.attempts.insert(attempt.attempt_id.clone(), attempt);
        self.forget_conflict(&Self::copy_workspace_id(id));
        self.bump();
    }

    pub(super) fn hosted_message_id(&mut self) -> Result<String> {
        let sequence = self.next_message_sequence;
        self.next_message_sequence = sequence
            .checked_add(1)
            .ok_or_else(|| TopologyError::new(Code::Capacity, "mail ids exhausted"))?;
        Ok(format!("m{sequence}"))
    }

    pub(super) fn insert_hosted_mail(&mut self, mail: MailRecord) {
        self.inbound
            .entry(mail.to.clone())
            .or_default()
            .push(mail.message_id.clone());
        self.messages.insert(mail.message_id.clone(), mail);
        self.bump();
    }

    pub(crate) fn hosted_wait_scope(
        &self,
        caller: &str,
        request: &WaitAgentsRequest,
    ) -> Result<(Vec<String>, u64)> {
        self.require_live()?;
        let timeout = request
            .validate()
            .map_err(|code| TopologyError::new(code, "invalid wait arguments"))?;
        let managed = &self.grant(caller)?.managed_ids;
        let ids = request.agent_ids.clone().unwrap_or_else(|| managed.clone());
        if !ids.iter().all(|id| managed.contains(id)) {
            return Err(TopologyError::new(
                Code::GrantDenied,
                "wait target is not managed by caller",
            ));
        }
        Ok((ids, timeout))
    }

    pub(crate) fn hosted_control_scope(
        &self,
        caller: &str,
        target: &str,
        close: bool,
    ) -> Result<Vec<String>> {
        let grant = self.grant(caller)?;
        let allowed = if close {
            &grant.close_ids
        } else {
            &grant.interrupt_ids
        };
        if !allowed
            .iter()
            .chain(&grant.managed_ids)
            .any(|id| id == target)
        {
            return Err(TopologyError::new(
                Code::GrantDenied,
                "target is not managed by caller",
            ));
        }
        self.node(target)?;
        if !close {
            return Ok(vec![target.to_owned()]);
        }
        let mut ids = self.subtree_ids(target);
        ids.reverse();
        Ok(ids)
    }

    pub(crate) fn hosted_control_settled(&mut self, id: &str, close: bool, now: u64) {
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        // A `sealing` node's turn already ended: an interrupt leaves its seal
        // to record the result and tell its parent.
        if node.status == NodeStatus::Closed
            || (!close && (node.status.settles_a_wait() || node.status == NodeStatus::Sealing))
        {
            return;
        }
        node.status = if close && !node.active_turn {
            NodeStatus::Closed
        } else {
            NodeStatus::Interrupted
        };
        if let Some(attempt) = node
            .attempt_id
            .as_ref()
            .and_then(|id| self.attempts.get_mut(id))
        {
            if close {
                attempt.status = AttemptStatus::Closed;
                attempt.ended_at.get_or_insert(now);
            } else if !node.active_turn {
                attempt.status = AttemptStatus::Cancelled;
                attempt.ended_at.get_or_insert(now);
            }
        }
        self.bump();
    }

    /// Stores a schema-bound child's result on its running attempt. The
    /// submission binds to the caller's bound turn; there is no token.
    pub(crate) fn hosted_submit_result(
        &mut self,
        id: &str,
        request: &SubmitResultRequest,
    ) -> Result<SubmitResultOutput> {
        request
            .validate(id == self.root_agent_id)
            .map_err(|code| TopologyError::new(code, "invalid result submission"))?;
        let attempt_id = self.node(id)?.attempt_id.clone().ok_or_else(|| {
            TopologyError::new(Code::GrantDenied, "root cannot submit a child result")
        })?;
        let attempt = self.attempts.get_mut(&attempt_id).ok_or_else(|| {
            TopologyError::new(Code::OperationRecoveryRequired, "attempt is missing")
        })?;
        if attempt.output_schema_json.is_empty() {
            return Err(TopologyError::new(
                Code::GrantDenied,
                "this assignment has no output schema; your final message is the result",
            ));
        }
        if attempt.status == AttemptStatus::Submitted && attempt.turn_id.is_some() {
            return Err(TopologyError::new(
                Code::SubmitDuplicateConflict,
                "this attempt already submitted its result; end the turn",
            ));
        }
        if attempt.status != AttemptStatus::Running || attempt.turn_id.is_none() {
            return Err(TopologyError::new(
                Code::AttemptMismatch,
                "no running turn of this attempt is bound",
            ));
        }
        let output = request.output_json();
        validate_output_json(&attempt.output_schema_json, &output)?;
        attempt.output_json = Some(output.clone());
        attempt.status = AttemptStatus::Submitted;
        self.record_submitted(id, &attempt_id, &output);
        Ok(SubmitResultOutput {
            agent_id: id.to_owned(),
            attempt: AttemptStatus::Submitted,
            candidate: None,
        })
    }

    /// A refused start leaves no other command to run this attempt. Late
    /// refusals for a replaced attempt must not strand its successor.
    pub(crate) fn hosted_stranded(&self, command: &super::AgentCommand) -> bool {
        self.nodes.get(&command.recipient).is_some_and(|node| {
            starts_attempt_turn(command.kind)
                && node.attempt_id == command.attempt_id
                && !node.status.settles_a_wait()
                && (command.kind != super::AgentCommandKind::Start
                    || node.status == NodeStatus::Pending)
        })
    }

    /// Its line refused command `id` and will never run it.
    pub(crate) fn hosted_command_refused(&mut self, id: &str) {
        if let Some(command) = self.commands.get(id) {
            let node = command.recipient.clone();
            self.hosted_command_fact(&node, id, CommandFact::Rejected, None, 0);
        }
    }

    pub(crate) fn hosted_command_fact(
        &mut self,
        node: &str,
        id: &str,
        fact: CommandFact,
        turn: Option<String>,
        seq: u64,
    ) {
        let Some(command) = self
            .commands
            .get_mut(id)
            .filter(|command| command.recipient == node && command.fact.is_none())
        else {
            return;
        };
        command.fact = Some(fact);
        if fact == CommandFact::Rejected {
            if self
                .command(id)
                .is_some_and(|command| self.hosted_stranded(command))
            {
                self.hosted_line_refused(node);
            }
            self.bump();
            return;
        }
        if fact == CommandFact::Accepted {
            command.turn_id.clone_from(&turn);
            command.accepted_seq = Some(seq);
            for id in &command.message_ids {
                if let Some(mail) = self.messages.get_mut(id)
                    && mail.durable == MailDurableState::Accepted
                {
                    mail.durable = MailDurableState::Acknowledged;
                }
            }
            if let Some(node) = self.nodes.get_mut(node)
                && let Some(turn) = turn
                && node.attempt_id == command.attempt_id
            {
                node.active_turn = true;
                if node.status == NodeStatus::Pending
                    || (node.agent_id == self.root_agent_id
                        && node.status == NodeStatus::Interrupted)
                {
                    node.status = NodeStatus::Running;
                }
                if let Some(attempt) = node
                    .attempt_id
                    .as_ref()
                    .and_then(|id| self.attempts.get_mut(id))
                    && attempt.turn_id.is_none()
                {
                    attempt.turn_id = Some(turn);
                    attempt.usage.turns = attempt.usage.turns.saturating_add(1);
                }
            }
        }
        self.bump();
    }

    /// A turn that withheld its accepted command's prompt before dispatch
    /// never showed the model the mail it carried: the command is
    /// `Returned` and its batch goes back to unread.
    pub(crate) fn hosted_return_withheld(&mut self, id: &str) {
        let Some(command) = self
            .commands
            .get_mut(id)
            .filter(|command| command.fact == Some(CommandFact::Accepted))
        else {
            return;
        };
        command.fact = Some(CommandFact::Returned);
        for id in &command.message_ids {
            if let Some(mail) = self.messages.get_mut(id)
                && mail.durable == MailDurableState::Acknowledged
            {
                mail.durable = MailDurableState::Accepted;
            }
        }
        self.bump();
    }

    /// Settles one turn's terminal. A freeform child's completed turn
    /// settles its attempt on `final_text`, the turn's last assistant text.
    /// Returns true when a schema-bound child ended without `submit_result`,
    /// or a child ended while its own subagents still work, and has a
    /// corrective round left of its native 1+1 submit-harness
    /// budget, within its template's `max_turns`: the coordinator then
    /// stages it.
    pub(crate) fn hosted_terminal(
        &mut self,
        node: &str,
        id: &str,
        turn: &str,
        outcome: FeedTurnOutcome,
        usage: plakous::agent::TurnUsage,
        final_text: Option<&str>,
        now: u64,
    ) -> bool {
        if self.hosted_active_turn(node) != Some(turn) {
            return false;
        }
        let Some(command) = self
            .commands
            .get(id)
            .filter(|c| c.recipient == node && c.turn_id.as_deref() == Some(turn))
        else {
            return false;
        };
        // The turn just ended counted when its command was accepted.
        let turns_spent = self.attempt_turns_spent(node);
        let live_below = !self.hosted_live_descendants(node).is_empty();
        let Some(row) = self
            .nodes
            .get_mut(node)
            .filter(|row| row.attempt_id == command.attempt_id && row.active_turn)
        else {
            return false;
        };
        let mut nudge = false;
        let mut settled_text = None;
        if let Some(attempt) = row
            .attempt_id
            .as_ref()
            .and_then(|id| self.attempts.get_mut(id))
        {
            if attempt.turn_id.as_deref() != Some(turn) {
                return false;
            }
            attempt.turn_id = None;
            // A watch armed before an upgrade may still wake a finished
            // child. Retire that turn without settling the attempt again.
            if command.kind == super::AgentCommandKind::Wake && attempt.ended_at.is_some() {
                row.active_turn = false;
                self.bump();
                return false;
            }
            attempt.usage.tool_calls = attempt
                .usage
                .tool_calls
                .saturating_add(u32::try_from(usage.local_tool_attempts()).unwrap_or(u32::MAX));
            attempt.usage.input_tokens = attempt
                .usage
                .input_tokens
                .saturating_add(usage.model().input_tokens());
            attempt.usage.output_tokens = attempt
                .usage
                .output_tokens
                .saturating_add(usage.model().output_tokens());
            attempt.usage.elapsed_ms = attempt
                .usage
                .elapsed_ms
                .max(now.saturating_sub(attempt.started_at));
            let next_nudge = attempt.submit_harness_nudge.next();
            let freeform = attempt.output_schema_json.is_empty();
            let completed = matches!(outcome, FeedTurnOutcome::Completed { .. });
            if row.status == NodeStatus::RecoveryRequired {
                attempt.status = AttemptStatus::RecoveryRequired;
            } else if let Some(next) = next_nudge.filter(|_| {
                completed
                    && live_below
                    && row.status == NodeStatus::Running
                    && attempt.status == AttemptStatus::Running
                    && !turns_spent
            }) {
                // The child ended its turn while its own subagents still
                // work: it is asked to wait for or stop them before it
                // settles, from the same corrective budget.
                attempt.submit_harness_nudge = next;
                nudge = true;
            } else if freeform
                && completed
                && row.status == NodeStatus::Running
                && attempt.status == AttemptStatus::Running
                && let Some(trimmed) = final_text.map(str::trim).filter(|text| !text.is_empty())
            {
                // A freeform child's non-empty final assistant text is its
                // result; an empty or whitespace-only turn falls through to
                // `CompletedWithoutSubmission` instead of succeeding empty.
                let output = freeform_output(trimmed);
                attempt.output_json = Some(output.clone());
                settled_text = Some((attempt.attempt_id.clone(), output));
                (row.status, attempt.status) = (NodeStatus::Completed, AttemptStatus::Completed);
            } else if let Some(next) = next_nudge.filter(|_| {
                completed
                    && !freeform
                    && row.status == NodeStatus::Running
                    && attempt.status == AttemptStatus::Running
                    && !turns_spent
            }) {
                // The child ended its turn without `submit_result`: it is
                // asked again, and once more, before it settles as
                // `completed_without_submission`.
                attempt.submit_harness_nudge = next;
                nudge = true;
            } else if attempt.status == AttemptStatus::Closed {
                row.status = NodeStatus::Closed;
            } else {
                (row.status, attempt.status) = match outcome {
                    FeedTurnOutcome::Cancelled { .. } => {
                        (NodeStatus::Interrupted, AttemptStatus::Cancelled)
                    }
                    FeedTurnOutcome::RecoveryRequired => (
                        NodeStatus::RecoveryRequired,
                        AttemptStatus::RecoveryRequired,
                    ),
                    FeedTurnOutcome::Completed { .. }
                        if attempt.status == AttemptStatus::Submitted =>
                    {
                        (NodeStatus::Completed, AttemptStatus::Completed)
                    }
                    // The template's `max_turns` is spent on this attempt:
                    // it ends blocked with whatever partial output it has
                    // rather than being handed another round.
                    FeedTurnOutcome::Completed { .. } if turns_spent => {
                        attempt.blocked = Some(BlockedReason {
                            quota: "max_turns".to_owned(),
                            account: row.account.clone(),
                            resets_at: None,
                        });
                        (NodeStatus::Failed, AttemptStatus::Blocked)
                    }
                    FeedTurnOutcome::Completed { .. } => (
                        NodeStatus::Failed,
                        AttemptStatus::CompletedWithoutSubmission,
                    ),
                    // A provider quota refusal blocks the attempt on its
                    // account; any other failure says why it failed.
                    FeedTurnOutcome::Failed {
                        model_kind: Some(plakous::model::ModelErrorKind::QuotaExceeded),
                        ..
                    } => {
                        attempt.blocked = Some(BlockedReason {
                            quota: "quota_exceeded".to_owned(),
                            account: row.account.clone(),
                            resets_at: None,
                        });
                        (NodeStatus::Failed, AttemptStatus::Blocked)
                    }
                    FeedTurnOutcome::Failed {
                        kind, model_kind, ..
                    } => {
                        attempt
                            .failure
                            .get_or_insert_with(|| turn_failure(kind, model_kind));
                        (NodeStatus::Failed, AttemptStatus::Failed)
                    }
                    _ => (NodeStatus::Failed, AttemptStatus::Failed),
                };
            }
            if !nudge {
                attempt.ended_at.get_or_insert(now);
            }
        }
        row.active_turn = false;
        let push = matches!(row.status, NodeStatus::Completed | NodeStatus::Failed);
        // Urgent mail its turn never took goes back to the child's inbox.
        self.withdraw_commands(node, |kind| kind == super::AgentCommandKind::Wake);
        if let Some((attempt, output)) = settled_text {
            self.record_submitted(node, &attempt, &output);
        }
        self.bump();
        // A child that ended in its own copy reports once the copy is sealed.
        if push && !self.seal_needed(node) {
            self.push_hosted_result(node);
        }
        nudge
    }

    /// Whether `node` is a child whose attempt just settled finished or
    /// failed.
    pub(crate) fn hosted_settled_child(&self, node: &str) -> bool {
        self.nodes.get(node).is_some_and(|row| {
            row.parent_agent_id.is_some()
                && !row.active_turn
                && matches!(row.status, NodeStatus::Completed | NodeStatus::Failed)
        })
    }

    /// The nodes below `node` that have not finished, children before
    /// their parents.
    pub(crate) fn hosted_unfinished_descendants(&self, node: &str) -> Vec<String> {
        let mut ids = self.subtree_ids(node);
        ids.retain(|id| {
            id != node
                && self
                    .nodes
                    .get(id)
                    .is_some_and(|row| !row.status.is_finished() || row.active_turn)
        });
        ids.reverse();
        ids
    }

    /// How many subagents are pending, running or sealing.
    pub(crate) fn hosted_working_children(&self) -> usize {
        self.nodes
            .values()
            .filter(|node| {
                node.parent_agent_id.is_some()
                    && matches!(
                        node.status,
                        NodeStatus::Pending | NodeStatus::Running | NodeStatus::Sealing
                    )
            })
            .count()
    }

    /// The nodes below `node` still pending or running. A sealing child
    /// already ended its turn.
    pub(crate) fn hosted_live_descendants(&self, node: &str) -> Vec<String> {
        let mut ids = self.hosted_unfinished_descendants(node);
        ids.retain(|id| {
            self.nodes.get(id).is_some_and(|row| {
                row.active_turn || matches!(row.status, NodeStatus::Pending | NodeStatus::Running)
            })
        });
        ids
    }

    pub(crate) fn push_hosted_result(&mut self, node: &str) {
        let Some(parent) = self
            .nodes
            .get(node)
            .and_then(|node| node.parent_agent_id.clone())
        else {
            return;
        };
        let Some(attempt) = self.attempt(node) else {
            return;
        };
        // A freeform result is stored as a JSON string; preview its text.
        let output = attempt.output_json.as_deref().map(|json| {
            match serde_json::from_str::<serde_json::Value>(json) {
                Ok(serde_json::Value::String(text)) => text,
                _ => json.to_owned(),
            }
        });
        let output = output
            .as_deref()
            .and_then(|output| output.lines().find(|line| !line.trim().is_empty()));
        let mut body = serde_json::json!({
            "purpose": "result", "from": node, "attempt_id": attempt.attempt_id, "status": attempt.status,
            "output": output.map(|line| super::bounded_text(line, 256)),
        });
        if let Some(candidate) = &attempt.candidate_id {
            body["candidate"] = serde_json::json!(candidate);
        }
        if let Some(failure) = &attempt.failure {
            body["failure"] = serde_json::json!(failure.kind);
            body["reason"] = serde_json::json!(failure.message);
        }
        if let Some(blocked) = &attempt.blocked {
            body["blocked"] = serde_json::json!(blocked);
        }
        let body = body.to_string();
        if self.check_mailbox_budget(&parent, body.len()).is_ok()
            && let Ok(message_id) = self.hosted_message_id()
        {
            self.insert_hosted_mail(MailRecord {
                message_id,
                from: node.to_owned(),
                to: parent,
                body,
                purpose: MessagePurpose::Result,
                priority: MessagePriority::Deferred,
                in_reply_to: None,
                disposition: MailDisposition::Queued,
                durable: MailDurableState::Accepted,
            });
            return;
        }
        // The parent still reads the outcome from its wait and list_agents.
        let attempt = self
            .nodes
            .get(node)
            .and_then(|row| row.attempt_id.as_ref())
            .and_then(|id| self.attempts.get_mut(id));
        if let Some(attempt) = attempt
            && attempt.failure.is_none()
        {
            attempt.failure = Some(super::AttemptFailure {
                kind: "result_undelivered".to_owned(),
                message: format!("the result was not delivered: {parent}'s mailbox is full"),
            });
            self.bump();
        }
    }
}

pub(crate) fn line_create_id(tree: &str, node: &str) -> String {
    let hash = plakous::model::sha256_hex(&[
        &(tree.len() as u64).to_be_bytes(),
        tree.as_bytes(),
        &(node.len() as u64).to_be_bytes(),
        node.as_bytes(),
    ]);
    format!("plak:hosted-create:{hash}")
}

pub(crate) fn line_for_node(tree: &str, node: &str) -> Result<NodeLineId> {
    use plakous::sessions::{AgentSessions, SessionOperationId};
    let locator = SessionOperationId::new(line_create_id(tree, node))
        .and_then(|operation| AgentSessions::genesis_locator_for(&operation))
        .map_err(|error| TopologyError::new(Code::OperationRecoveryRequired, error.to_string()))?;
    NodeLineId::parse(&locator.branch_id().to_string())
        .map_err(|error| TopologyError::new(Code::OperationRecoveryRequired, error))
}

/// Whether a command starts a turn of its recipient's current attempt.
pub(crate) const fn starts_attempt_turn(kind: super::AgentCommandKind) -> bool {
    matches!(
        kind,
        super::AgentCommandKind::Start
            | super::AgentCommandKind::Corrective
            | super::AgentCommandKind::Followup
    )
}

/// The spawn receipt. A forked child keeps its parent's workspace until
/// its own copy is minted; the receipt names the copy it runs in.
fn spawn_output(
    node: &NodeRecord,
    attempt_id: AttemptId,
    workspace: crate::orchestration::protocol::SpawnWorkspace,
) -> SpawnAgentOutput {
    let (id, mode) = if workspace.is_inherit() {
        (node.workspace_id.clone(), WorkspaceMode::Inherit)
    } else {
        (
            ProductAgentTree::copy_workspace_id(&node.agent_id),
            WorkspaceMode::Fork,
        )
    };
    SpawnAgentOutput {
        agent_id: node.agent_id.clone(),
        attempt_id,
        status: NodeStatus::Pending,
        tier: node.tier,
        workspace: WorkspaceReceipt {
            id,
            mode,
            base: None,
        },
    }
}

/// A failed turn's class, as a stable label and a sentence its parent can
/// act on. The child already retried inside the turn; nothing reruns it.
fn turn_failure(
    kind: plakous::agent::AgentErrorKind,
    model: Option<plakous::model::ModelErrorKind>,
) -> super::AttemptFailure {
    use plakous::agent::AgentErrorKind as Agent;
    use plakous::model::ModelErrorKind as Model;
    let (kind, message) = match model {
        Some(Model::Unavailable) => (
            "overloaded",
            "the provider was overloaded or unavailable after the child's retries; re-task it later or spawn on another model",
        ),
        Some(Model::RateLimited) => (
            "rate_limited",
            "the provider rate-limited the child after its retries; re-task it later",
        ),
        Some(Model::Transport | Model::Timeout) => (
            "provider_unreachable",
            "the provider could not be reached after the child's retries; re-task it later",
        ),
        Some(Model::ContextLimit) => (
            "context_limit",
            "the child's conversation exceeded its model's context limit; spawn a new agent with a narrower task",
        ),
        Some(Model::Authentication | Model::ReauthenticationRequired | Model::Authorization) => (
            "provider_auth",
            "the provider refused the child's account; it cannot continue until the operator fixes the account",
        ),
        Some(Model::Policy) => (
            "provider_policy",
            "the provider refused the child's request under its usage policy; change the task before re-tasking it",
        ),
        Some(Model::OutputLimit) => (
            "output_limit",
            "the child's answer exceeded its model's output limit; re-task it asking for a shorter answer",
        ),
        Some(_) => (
            "model_error",
            "the child's model call failed; re-task it to try again",
        ),
        None if kind == Agent::RoundLimit => (
            "round_limit",
            "the child used its turn's tool-round limit; re-task it to continue",
        ),
        None => (
            "turn_failed",
            "the child's turn failed in the host; re-task it to try again",
        ),
    };
    super::AttemptFailure {
        kind: kind.to_owned(),
        message: message.to_owned(),
    }
}
