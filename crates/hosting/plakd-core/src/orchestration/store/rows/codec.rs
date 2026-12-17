//! Each map has one column order for inserts, upserts, chunk slots and reads.

use std::collections::BTreeSet;

use super::{
    Fields, Row, Table, cells, integer, json, optional, optional_integer, variant, write_error,
};
use crate::hosted::cloud::sql::{
    Bind::{I64, Text},
    Sql, sql_i64,
};
use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::protocol::{AttemptId, CandidateId, TemplateName, TopologyGrant};
use crate::orchestration::store::conversations::{self, NodeHeadError};
use crate::orchestration::tree::{
    AgentCommand, AttemptFailure, AttemptRecord, BlockedReason, CandidateRecord, FoldAnchor,
    MailRecord, NodeLineId, NodePlacement, NodeRecord, NodeWorkspace, OperationRecord,
    RetiredChild, SubmitNudgeBudget, TreeStoreError, UsageRow, WorkspaceRecord,
};

// All maps start with tree_id and a second, row-specific key. Only the
// latter appears in the SELECT. INTEGERs cross the JS boundary as exact text.
macro_rules! columns {
    (@select $name:literal: int) => { sql_i64!($name) };
    (@select $name:literal) => { $name };
    (@error $default:expr, $detail:literal) => { $detail };
    (@error $default:expr) => { $default };
    ($table:literal, $noun:literal, $($detail:literal,)? |$row:ident, $key:ident|
        $id:literal $(: $kind:ident)? => $owner:expr,
        $($column:literal $(: $type:ident)? => $value:expr,)+
    ) => {
        const TABLE: Table = Table {
            name: $table,
            noun: $noun,
            columns: &["tree_id", $id, $($column),+],
            projection: concat!(columns!(@select $id $(: $kind)?),
                $(", ", columns!(@select $column $(: $type)?)),+),
            query_error: columns!(@error concat!("could not query ", $noun, "s") $(, $detail)?),
            row_error: columns!(@error concat!($noun, " row is invalid") $(, $detail)?),
        };

        fn write(&self, tx: &impl Sql, sql: &str, tree_id: &str, $key: &Self::Key, verb: &str)
            -> Result<usize, TreeStoreError>
        {
            let $row = self;
            let owner = $owner;
            cells::write(tx, $table, owner, 2, sql, &[Text(tree_id), owner, $($value),+])
                .map_err(|error| write_error(error, format!("could not {verb} {} row", $noun)))
        }
    };
}

// Exhaustive destructuring keeps new fields from silently missing the diff.
macro_rules! persisted_fields {
    (except $skip:ident; $($field:ident),+ $(,)?) => {
        fn same_row(&self, other: &Self) -> bool {
            let Self { $skip: _, $($field),+ } = self;
            $(*$field == other.$field)&&+
        }
    };
}

impl Row for NodeRecord {
    type Key = String;
    columns! {
        "agent_nodes", "agent node", |node, _key|
        "agent_id" => Text(&node.agent_id),
        "parent_agent_id" => optional(node.parent_agent_id.as_deref()),
        "depth": int => I64(node.depth.into()),
        "description" => Text(&node.description),
        "prompt" => Text(&node.prompt),
        "output_schema_json" => Text(&node.output_schema_json),
        "schema_digest" => Text(&node.schema_digest),
        "template" => optional(node.template.as_ref().map(TemplateName::as_str)),
        "tuple_id" => Text(&node.tuple_id),
        "account" => Text(&node.account),
        "effort" => optional(node.effort.as_deref()),
        "status" => Text(&variant(node.status)?),
        "workspace_id" => Text(&node.workspace_id),
        "tier" => Text(&variant(node.tier)?),
        "attempt_id" => optional(node.attempt_id.as_ref().map(AttemptId::as_str)),
        "path" => Text(&node.path.to_string_lossy()),
        "branch" => optional(node.branch.as_deref()),
        "active_turn": int => I64(node.active_turn.into()),
        "fold_order": int => optional_integer(node.fold_order)?,
        "epoch_no": int => integer(node.epoch_no)?,
        "runner_id" => optional(node.placement.runner_id.as_deref()),
        "workspace_root" => optional(node.placement.workspace.as_ref()
            .map(|workspace| workspace.root.to_string_lossy()).as_deref()),
        "workspace_cwd" => optional(node.placement.workspace.as_ref()
            .map(|workspace| workspace.cwd.to_string_lossy()).as_deref()),
        "parent_composition" => optional(node.parent_composition.map(variant).transpose()?.as_deref()),
    }

    fn write_head(&self, tx: &impl Sql, tree_id: &str) -> Result<(), NodeHeadError> {
        conversations::write_head(
            tx,
            tree_id,
            &self.agent_id,
            self.parent_agent_id.is_some(),
            self.session_locator.as_deref(),
            self.line_id.as_ref().map(NodeLineId::as_str),
        )
    }

    persisted_fields! {
        except abandoned_turn;
        agent_id, parent_agent_id, depth, description, prompt, output_schema_json, schema_digest,
        template, tuple_id, account, effort, status, workspace_id, tier, attempt_id, session_locator,
        path, branch, active_turn, fold_order, line_id, epoch_no, placement, parent_composition,
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let template = row
            .optional(7)?
            .as_deref()
            .map(TemplateName::parse)
            .transpose()
            .map_err(|_| row.invalid())?;
        let node = Self {
            // Abandonment describes a particular reopen, not the durable node.
            abandoned_turn: None,
            agent_id: row.text(0)?,
            parent_agent_id: row.optional(1)?,
            depth: row.number(2)?,
            description: row.text(3)?,
            prompt: row.text(4)?,
            output_schema_json: row.text(5)?,
            schema_digest: row.text(6)?,
            template,
            tuple_id: row.text(8)?,
            account: row.text(9)?,
            effort: row.optional(10)?,
            status: row.variant(11)?,
            workspace_id: row.text(12)?,
            tier: row.variant(13)?,
            attempt_id: row.optional(14)?.map(AttemptId::from_persisted),
            session_locator: row.optional(24)?,
            path: row.text(15)?.into(),
            branch: row.optional(16)?,
            active_turn: row.number::<i64>(17)? != 0,
            fold_order: row.optional_number(18)?,
            line_id: row
                .optional(25)?
                .as_deref()
                .map(NodeLineId::parse)
                .transpose()
                .map_err(|_| row.invalid())?,
            epoch_no: row.number(19)?,
            placement: NodePlacement {
                runner_id: row.optional(20)?,
                workspace: row.optional(21)?.zip(row.optional(22)?).map(|(root, cwd)| {
                    NodeWorkspace {
                        root: root.into(),
                        cwd: cwd.into(),
                    }
                }),
            },
            parent_composition: row.optional_variant(23)?,
        };
        Ok((node.agent_id.clone(), node))
    }
}

fn id_list(values: &[String]) -> Result<String, TreeStoreError> {
    json(&values, "agent grant id list is not serializable")
}

impl Row for TopologyGrant {
    type Key = String;
    columns! {
        "agent_grants", "agent grant", |grant, agent|
        "agent_id" => Text(agent),
        "may_spawn": int => I64(grant.may_spawn.into()),
        "may_adopt": int => I64(grant.may_adopt.into()),
        "max_depth": int => I64(grant.max_depth.into()),
        "max_nodes": int => I64(grant.max_nodes.into()),
        "max_children": int => I64(grant.max_children.into()),
        "visible_ids" => Text(&id_list(&grant.visible_ids)?),
        "message_peers" => Text(&id_list(&grant.message_peers)?),
        "managed_ids" => Text(&id_list(&grant.managed_ids)?),
        "interrupt_ids" => Text(&id_list(&grant.interrupt_ids)?),
        "close_ids" => Text(&id_list(&grant.close_ids)?),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let agent = row.text(0)?;
        let grant = Self {
            visible_ids: row.json(6)?,
            message_peers: row.json(7)?,
            managed_ids: row.json(8)?,
            interrupt_ids: row.json(9)?,
            close_ids: row.json(10)?,
            may_spawn: row.number::<i64>(1)? != 0,
            may_adopt: row.number::<i64>(2)? != 0,
            max_depth: row.number(3)?,
            max_nodes: row.number(4)?,
            max_children: row.number(5)?,
        };
        Ok((agent, grant))
    }
}

impl Row for AttemptRecord {
    type Key = AttemptId;
    columns! {
        "agent_attempts", "agent attempt", |attempt, _key|
        "attempt_id" => Text(attempt.attempt_id.as_str()),
        "agent_id" => Text(&attempt.agent_id),
        "status" => Text(&variant(attempt.status)?),
        // Retired submit token; the column stays for stored rows.
        "turn_token": int => I64(1),
        "turn_id" => optional(attempt.turn_id.as_deref()),
        "submit_harness_nudge": int => I64(attempt.submit_harness_nudge.rounds().into()),
        "candidate_id" => optional(attempt.candidate_id.as_ref().map(CandidateId::as_str)),
        "retry_of" => optional(attempt.retry_of.as_ref().map(AttemptId::as_str)),
        "request_key" => optional(attempt.request_key.as_deref()),
        "started_at": int => integer(attempt.started_at)?,
        "ended_at": int => optional_integer(attempt.ended_at)?,
        "blocked_kind" => optional(attempt.blocked.as_ref().map(|b| b.quota.as_str())),
        "blocked_account" => optional(attempt.blocked.as_ref().map(|b| b.account.as_str())),
        "blocked_resets_at": int => optional_integer(attempt.blocked.as_ref().and_then(|b| b.resets_at))?,
        "failure_kind" => optional(attempt.failure.as_ref().map(|f| f.kind.as_str())),
        "failure_message" => optional(attempt.failure.as_ref().map(|f| f.message.as_str())),
        "elapsed_ms": int => integer(attempt.usage.elapsed_ms)?,
        "turns": int => I64(attempt.usage.turns.into()),
        "tool_calls": int => I64(attempt.usage.tool_calls.into()),
        "input_tokens": int => integer(attempt.usage.input_tokens)?,
        "output_tokens": int => integer(attempt.usage.output_tokens)?,
        "spawn_identity" => optional(attempt.spawn_identity.as_ref()
            .map(|identity| json(identity, "spawn identity is not serializable")).transpose()?.as_deref()),
        "output_schema_json" => Text(&attempt.output_schema_json),
        "schema_digest" => Text(&attempt.schema_digest),
        "applied_terminal_read_seqs" => Text(&json(&attempt.applied_terminal_read_seqs,
            "applied terminal reads are not serializable")?),
    }

    persisted_fields! {
        except output_json;
        output_schema_json, schema_digest, attempt_id, agent_id, retry_of, request_key,
        spawn_identity, started_at, ended_at, blocked, failure, usage, status, turn_id,
        applied_terminal_read_seqs, submit_harness_nudge, candidate_id,
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(AttemptId, Self), TreeStoreError> {
        let blocked = match (row.optional(11)?, row.optional(12)?) {
            (Some(quota), Some(account)) => Some(BlockedReason {
                quota,
                account,
                resets_at: row.optional_number(13)?,
            }),
            _ => None,
        };
        let attempt = Self {
            output_schema_json: row.text(22)?,
            schema_digest: row.text(23)?,
            applied_terminal_read_seqs: row.json(24)?,
            attempt_id: AttemptId::from_persisted(row.text(0)?),
            agent_id: row.text(1)?,
            status: row.variant(2)?,
            turn_id: row.optional(4)?,
            output_json: None,
            submit_harness_nudge: SubmitNudgeBudget::spent(row.number(5)?)
                .ok_or_else(|| row.invalid())?,
            candidate_id: row.optional(6)?.map(CandidateId::from_persisted),
            retry_of: row.optional(7)?.map(AttemptId::from_persisted),
            request_key: row.optional(8)?,
            spawn_identity: row
                .optional(21)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| row.invalid())?,
            started_at: row.number(9)?,
            ended_at: row.optional_number(10)?,
            blocked,
            failure: row
                .optional(14)?
                .zip(row.optional(15)?)
                .map(|(kind, message)| AttemptFailure { kind, message }),
            usage: UsageRow {
                elapsed_ms: row.number(16)?,
                turns: row.number(17)?,
                tool_calls: row.number(18)?,
                input_tokens: row.number(19)?,
                output_tokens: row.number(20)?,
            },
        };
        Ok((attempt.attempt_id.clone(), attempt))
    }
}

impl Row for CandidateRecord {
    type Key = CandidateId;
    columns! {
        "agent_candidates", "agent candidate", |candidate, _key|
        "candidate_id" => Text(candidate.candidate_id.as_str()),
        "workspace_id" => Text(&candidate.workspace_id),
        "producing_agent_id" => Text(&candidate.producing_agent_id),
        "producing_attempt_id" => Text(candidate.producing_attempt_id.as_str()),
        "base_commit" => Text(&candidate.base_commit),
        "base_content" => Text(&candidate.base_content),
        "base_change_id" => optional(candidate.base_change_id.as_deref()),
        "commit_id" => Text(&candidate.commit),
        "content" => Text(&candidate.content),
        "change_id" => optional(candidate.change_id.as_deref()),
        "sealed_at": int => integer(candidate.sealed_at)?,
        "adopted_by" => optional(candidate.adopted_by.as_deref()),
        "adopted_evidence" => Text(&json(&candidate.adopted_evidence, "candidate evidence could not be encoded")?),
        "merged_at" => optional(candidate.merged_at.as_deref()),
        "target_before" => optional(candidate.target_before.as_deref()),
        "kind" => Text(&variant(candidate.kind)?),
        "source_candidate_id" => optional(candidate.source_candidate_id.as_ref().map(CandidateId::as_str)),
        "conflict_target" => optional(candidate.conflict_target.as_deref()),
        "conflict_paths" => Text(&json(&candidate.conflict_paths, "candidate conflicts could not be encoded")?),
        "resolves" => optional(candidate.resolves.as_ref().map(CandidateId::as_str)),
        "adopted_via" => optional(candidate.adopted_via.as_ref().map(CandidateId::as_str)),
        "reverted_at" => optional(candidate.reverted_at.as_deref()),
        "reverted_by" => optional(candidate.reverted_by.as_deref()),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(CandidateId, Self), TreeStoreError> {
        let candidate = Self {
            kind: row.variant(15)?,
            source_candidate_id: row.optional(16)?.map(CandidateId::from_persisted),
            conflict_target: row.optional(17)?,
            conflict_paths: row.json(18)?,
            resolves: row.optional(19)?.map(CandidateId::from_persisted),
            adopted_via: row.optional(20)?.map(CandidateId::from_persisted),
            reverted_at: row.optional(21)?,
            reverted_by: row.optional(22)?,
            candidate_id: CandidateId::from_persisted(row.text(0)?),
            workspace_id: row.text(1)?,
            producing_agent_id: row.text(2)?,
            producing_attempt_id: AttemptId::from_persisted(row.text(3)?),
            base_commit: row.text(4)?,
            base_content: row.text(5)?,
            base_change_id: row.optional(6)?,
            commit: row.text(7)?,
            content: row.text(8)?,
            change_id: row.optional(9)?,
            sealed_at: row.number(10)?,
            adopted_by: row.optional(11)?,
            merged_at: row.optional(13)?,
            target_before: row.optional(14)?,
            adopted_evidence: serde_json::from_str(&row.text(12)?).unwrap_or_default(),
        };
        Ok((candidate.candidate_id.clone(), candidate))
    }
}

impl Row for WorkspaceRecord {
    type Key = String;
    columns! {
        "agent_workspaces", "agent workspace", |workspace, _key|
        "workspace_id" => Text(&workspace.workspace_id),
        "owner_agent_id" => Text(&workspace.owner_agent_id),
        "path" => Text(&workspace.path.to_string_lossy()),
        "mode" => Text(&variant(workspace.mode)?),
        "status" => Text(&variant(workspace.status)?),
        "base_commit" => optional(workspace.base_commit.as_deref()),
        "base_content" => optional(workspace.base_content.as_deref()),
        "base_change_id" => optional(workspace.base_change_id.as_deref()),
        "generation": int => integer(workspace.generation)?,
        "adopter_agent_id" => optional(workspace.adopter_agent_id.as_deref()),
        "input_candidate_id" => optional(workspace.input_candidate_id.as_ref().map(CandidateId::as_str)),
        "resolves" => optional(workspace.resolves.as_ref().map(CandidateId::as_str)),
        "conflict_base" => optional(workspace.conflict_base.as_deref()),
        "conflict_target" => optional(workspace.conflict_target.as_deref()),
        "conflict_paths" => Text(&json(&workspace.conflict_paths, "workspace conflicts could not be encoded")?),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let workspace = Self {
            workspace_id: row.text(0)?,
            owner_agent_id: row.text(1)?,
            path: row.text(2)?.into(),
            mode: row.variant(3)?,
            status: row.variant(4)?,
            base_commit: row.optional(5)?,
            base_content: row.optional(6)?,
            base_change_id: row.optional(7)?,
            generation: row.number(8)?,
            adopter_agent_id: row.optional(9)?,
            input_candidate_id: row.optional(10)?.map(CandidateId::from_persisted),
            resolves: row.optional(11)?.map(CandidateId::from_persisted),
            conflict_base: row.optional(12)?,
            conflict_target: row.optional(13)?,
            conflict_paths: row.json(14)?,
        };
        Ok((workspace.workspace_id.clone(), workspace))
    }
}

impl Row for MailRecord {
    type Key = String;
    columns! {
        "agent_messages", "agent message", |mail, _key|
        "message_id" => Text(&mail.message_id),
        "from_agent" => Text(&mail.from),
        "to_agent" => Text(&mail.to),
        "body" => Text(&mail.body),
        "purpose" => Text(&variant(mail.purpose)?),
        "priority" => Text(&variant(mail.priority)?),
        "in_reply_to" => optional(mail.in_reply_to.as_deref()),
        "disposition" => Text(&variant(mail.disposition)?),
        "durable" => Text(&variant(mail.durable)?),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let mail = Self {
            message_id: row.text(0)?,
            from: row.text(1)?,
            to: row.text(2)?,
            body: row.text(3)?,
            purpose: row.variant(4)?,
            priority: row.variant(5)?,
            in_reply_to: row.optional(6)?,
            disposition: row.variant(7)?,
            durable: row.variant(8)?,
        };
        let sequence = mail
            .message_id
            .strip_prefix('m')
            .and_then(|s| s.parse::<u64>().ok());
        if !sequence.is_some_and(|n| n > 0 && mail.message_id == format!("m{n}")) {
            return Err(TreeStoreError::corrupt(
                "agent message sequence identity is invalid",
            ));
        }
        Ok((mail.message_id.clone(), mail))
    }
}

impl Row for OperationRecord {
    type Key = String;
    columns! {
        "agent_operations", "agent operation", |operation, _key|
        "operation_id" => Text(&operation.operation_id),
        "caller_agent_id" => Text(&operation.caller_agent_id),
        "tool_name" => Text(&operation.tool_name),
        "canonical_request" => Text(&operation.canonical_request),
        "request_digest" => Text(&operation.request_digest),
        "terminal_code" => optional(operation.terminal_code.map(variant).transpose()?.as_deref()),
        "terminal_response" => optional(operation.terminal_response.as_deref()),
        "fold_anchor": int => optional_integer(operation.fold.map(|fold| fold.seq))?,
        "fold_order": int => optional_integer(operation.fold.map(|fold| fold.order))?,
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let terminal_code = row.optional_variant(5)?;
        let operation = Self {
            operation_id: row.text(0)?,
            caller_agent_id: row.text(1)?,
            tool_name: row.text(2)?,
            canonical_request: row.text(3)?,
            request_digest: row.text(4)?,
            terminal_code,
            terminal_response: row.optional(6)?,
            fold: match (row.optional_number(7)?, row.optional_number(8)?) {
                (None, None) => None,
                (Some(seq), Some(order)) => Some(FoldAnchor { seq, order }),
                _ => return Err(row.invalid()),
            },
        };
        Ok((operation.operation_id.clone(), operation))
    }
}

impl Row for AgentCommand {
    type Key = String;
    columns! {
        "agent_commands", "agent command", |command, _key|
        "command_id" => Text(&command.command_id),
        "recipient_agent_id" => Text(&command.recipient),
        "attempt_id" => optional(command.attempt_id.as_ref().map(AttemptId::as_str)),
        "kind" => Text(&variant(command.kind)?),
        "canonical_text" => Text(&command.text),
        "message_ids" => Text(&id_list(&command.message_ids)?),
        "withdrawn": int => I64(command.withdrawn.into()),
        "fact" => optional(command.fact.map(variant).transpose()?.as_deref()),
        "turn_id" => optional(command.turn_id.as_deref()),
        "accepted_seq": int => optional_integer(command.accepted_seq)?,
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let fact = row.optional_variant(7)?;
        let command = Self {
            command_id: row.text(0)?,
            recipient: row.text(1)?,
            attempt_id: row.optional(2)?.map(AttemptId::from_persisted),
            kind: row.variant(3)?,
            text: row.text(4)?,
            withdrawn: row.number::<i64>(6)? == 1,
            fact,
            accepted_seq: row.optional_number(9)?,
            turn_id: row.optional(8)?,
            message_ids: serde_json::from_str(&row.text(5)?)
                .map_err(|_| TreeStoreError::unavailable("agent grant id list is invalid"))?,
        };
        Ok((command.command_id.clone(), command))
    }
}

impl Row for u64 {
    type Key = String;
    columns! {
        "agent_feed_cursors", "agent feed cursor", |seq, session|
        "runtime_session_id" => Text(session),
        "applied_seq": int => integer(*seq)?,
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        Ok((row.text(0)?, row.number(1)?))
    }
}

impl Row for OrchestrationSnapshot {
    type Key = u64;
    columns! {
        "agent_tree_epochs", "agent tree epoch", |snapshot, epoch|
        "epoch_no": int => integer(*epoch)?,
        "snapshot_json" => Text(&json(snapshot, "agent tree epoch snapshot is not serializable")?),
        "digest" => Text(&snapshot.digest),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(u64, Self), TreeStoreError> {
        let epoch = row.number(0)?;
        let body = row.text(1)?;
        let digest = row.text(2)?;
        let snapshot: Self = serde_json::from_str(&body)
            .map_err(|_| TreeStoreError::corrupt("agent tree epoch snapshot is invalid"))?;
        if snapshot.digest != digest {
            return Err(TreeStoreError::corrupt(
                "agent tree epoch digest does not match its snapshot",
            ));
        }
        Ok((epoch, snapshot))
    }
}

impl Row for BTreeSet<String> {
    type Key = String;
    columns! {
        "agent_tree_runner_ancestors", "agent tree runner ancestor", |commits, runner|
        "runner_id" => Text(runner),
        "commits" => Text(&json(commits, "runner ancestors are not serializable")?),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let runner = row.text(0)?;
        let commits = serde_json::from_str(&row.text(1)?).map_err(|_| {
            TreeStoreError::corrupt("agent tree runner ancestor commits are invalid")
        })?;
        Ok((runner, commits))
    }
}

impl Row for RetiredChild {
    type Key = String;
    columns! {
        "agent_retired_children", "agent retirement summary", "agent retirement summary is unreadable",
        |summary, agent|
        "agent_id" => Text(agent),
        "summary" => Text(&json(summary, "agent retirement summary is not serializable")?),
    }

    fn read(row: &Fields<'_, impl Sql>) -> Result<(String, Self), TreeStoreError> {
        let agent = row.text(0)?;
        let summary = serde_json::from_str(&row.text(1)?)
            .map_err(|_| TreeStoreError::corrupt("agent retirement summary is invalid"))?;
        Ok((agent, summary))
    }
}
