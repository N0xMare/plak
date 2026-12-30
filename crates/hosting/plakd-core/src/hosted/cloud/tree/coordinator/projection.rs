use plakous::model::{HistorySegmentKind, TurnOrigin};
use plakous::sessions::{
    AgentSessions, SessionLocator, SessionOperationId,
    feed::{FeedChange, FeedCommandKind, FeedFact, FeedRecord, FeedTurnOutcome},
};

use crate::hosted::sessions::projector::{
    self, MailCommand, ProductIntents, ReadItem, ReadValue, SessionViews, SubmissionKind,
    UserMessage, ViewWrites,
};
use crate::orchestration::protocol::NodeStatus;
use crate::orchestration::tree::hosted::line_create_id;
use crate::orchestration::tree::{AgentCommand, AgentCommandKind, CommandFact};

use super::super::{
    FactsGap, LineFacts, MAX_LINE_FACT_ANSWERS, MAX_LINE_FACT_NESTED, MAX_LINE_FACT_READS,
    MAX_LINE_FACT_RECORDS,
};
use super::genesis::seeded_root;
use super::waits::ReceiptEnd;
use super::{
    Database, NodeLineId, ProductAgentTree, Result, TopologyErrorCode, TreeCoordinator,
    TreeStoreError, Value, account, encode, refusal, rows,
};

/// `node`'s commands that carry mail, as long as their turn may still take the
/// text: until a fact names them, and while their turn is open.
fn mail_commands(tree: &ProductAgentTree, node: &str, views: &SessionViews) -> Vec<MailCommand> {
    let commands = || {
        let commands = tree.commands().values();
        commands.filter(|command| command.recipient == node)
    };
    let open = |turn: &str| views.state.open_turns.contains_key(turn);
    commands()
        .filter(|command| command.fact.is_none() || command.turn_id.as_deref().is_some_and(open))
        .filter_map(|command| {
            let mut mail = Vec::new();
            let mut next = Some(command);
            while let Some(command) = next {
                let framed = tree.hosted_framed_mail(command);
                if !framed.is_empty() {
                    mail.push(framed.to_vec());
                }
                // A prompt sent again holds the frame of the first one. The
                // command that opened a turn was accepted before its steers.
                next = account::continued_turn(&command.command_id).and_then(|turn| {
                    commands()
                        .filter(|command| command.turn_id.as_deref() == Some(turn))
                        .min_by_key(|command| command.accepted_seq)
                });
            }
            (!mail.is_empty()).then(|| MailCommand {
                command_id: command.command_id.clone(),
                text: command.text.clone(),
                mail,
            })
        })
        .collect()
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    pub(super) fn project(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        facts: &LineFacts,
        now: i64,
    ) -> Result<Value> {
        let Some(node) = tree.hosted_line_node(line) else {
            return refusal(TopologyErrorCode::GrantDenied, "unbound line");
        };
        let installing_seed = node.session_locator.is_none();
        let head: SessionLocator = if let Some(head) = &node.session_locator {
            head.parse()
                .map_err(|_| TreeStoreError::corrupt("invalid line head"))?
        } else {
            if node.status.settles_a_wait() || !seeded_root(tree, &node.agent_id)? {
                return refusal(
                    TopologyErrorCode::OperationRecoveryRequired,
                    "line has no admitted genesis",
                );
            }
            let operation = SessionOperationId::new(line_create_id(&tree.tree_id, &node.agent_id))
                .map_err(|error| TreeStoreError::corrupt(error.to_string()))?;
            let genesis = AgentSessions::genesis_locator_for(&operation)
                .map_err(|error| TreeStoreError::corrupt(error.to_string()))?;
            if !matches!(facts.records.first().map(|record| record.header().change),
                Some(FeedChange::Created { genesis: checkpoint, .. }) if checkpoint == genesis.checkpoint_id())
            {
                return refusal(
                    TopologyErrorCode::OperationRecoveryRequired,
                    "seeded line must publish its genesis first",
                );
            }
            genesis
        };
        let node = node.agent_id.clone();
        let id = Self::conversation(tx, tree, &node)?
            .ok_or_else(|| TreeStoreError::corrupt("missing line conversation"))?;

        let views = rows::views(tx, &id)?.unwrap_or_else(SessionViews::empty);
        let mut intents = if node == tree.root_agent_id {
            rows::intents(tx, &id)?
        } else {
            ProductIntents {
                user_messages: tree
                    .hosted_user_messages(&node)
                    .map(|(command, sent_at_ms, words)| UserMessage {
                        command: command.to_owned(),
                        words: words.to_owned(),
                        sent_at_ms,
                    })
                    .collect(),
                ..ProductIntents::default()
            }
        };
        intents.mail = mail_commands(tree, &node, &views);
        if facts.records.len() > MAX_LINE_FACT_RECORDS
            || facts.reads.len() > MAX_LINE_FACT_READS
            || facts.cell_answers.len() > MAX_LINE_FACT_ANSWERS
            || facts.nested_calls.len() > MAX_LINE_FACT_NESTED
        {
            return fact_fault(
                tree,
                &node,
                TopologyErrorCode::BoundExceeded,
                "line fact batch exceeds bound",
            );
        }
        let mut cursor = views.cursor;
        let start = facts
            .records
            .iter()
            .position(|record| record.header().seq > cursor)
            .unwrap_or(facts.records.len());
        let records = &facts.records[start..];
        for header in facts.records.iter().map(FeedRecord::header) {
            if header.session_id != head.session_id() || header.branch_id != head.branch_id() {
                return fact_fault(
                    tree,
                    &node,
                    TopologyErrorCode::OperationRecoveryRequired,
                    "foreign line feed",
                );
            }
        }
        // An earlier page was refused, which stopped the node. It runs again,
        // so the line sends what is missing. A stopped node asks for nothing:
        // the page it refused would only be refused again.
        if facts.resends
            && records
                .first()
                .is_some_and(|record| Some(record.header().seq) != cursor.checked_next())
            && !matches!(
                tree.node(&node).map_err(super::topology_error)?.status,
                NodeStatus::Closed | NodeStatus::RecoveryRequired
            )
        {
            self.retire_cell_answers(tx, tree, &node, &facts.cell_answers)?;
            return encode(FactsGap {
                resend_after: cursor.get(),
            });
        }
        for record in records {
            let header = record.header();
            if Some(header.seq) != cursor.checked_next() {
                return fact_fault(
                    tree,
                    &node,
                    TopologyErrorCode::OperationRecoveryRequired,
                    "noncontiguous line feed",
                );
            }
            cursor = header.seq;
        }
        // Answers the line's cells stored before these records committed,
        // so ahead of the terminal of the turn that drove them.
        self.retire_cell_answers(tx, tree, &node, &facts.cell_answers)?;
        if records.is_empty() {
            let mut views = views;
            let mut writes = ViewWrites::new(cursor);
            let presentation_changed = facts.presentation.is_some()
                && facts.presentation != views.state.effective_presentation;
            if projector::apply_nested(
                &mut views,
                &intents,
                &facts.nested_calls,
                facts.presentation.as_deref(),
                false,
                &mut writes,
            ) || presentation_changed
            {
                rows::save_views(
                    tx,
                    &id,
                    tree.node(&node).map_err(super::topology_error)?,
                    &writes,
                    &views,
                    true,
                )?;
                tree.hosted_transcript_changed();
            }
            return encode(cursor);
        }
        let mut nudges = Vec::new();
        let mut projection = match projector::project(views, &intents, records, &facts.reads) {
            Ok(projection) => projection,
            Err(error) => {
                return fact_fault(
                    tree,
                    &node,
                    TopologyErrorCode::OperationRecoveryRequired,
                    error.to_string(),
                );
            }
        };
        // The steps follow the page's records; a root turn's terminal ends
        // every nested call its cells left running.
        let terminal = records.iter().any(|record| {
            record
                .facts()
                .iter()
                .any(|fact| matches!(fact, FeedFact::TurnTerminal { .. }))
        });
        if terminal && facts.timing.is_some() {
            projection.views.state.last_turn.clone_from(&facts.timing);
        }
        if projector::apply_nested(
            &mut projection.views,
            &intents,
            &facts.nested_calls,
            facts.presentation.as_deref(),
            terminal,
            &mut projection.writes,
        ) {
            tree.hosted_transcript_changed();
        }
        for record in records {
            let header = record.header();
            for fact in record.facts() {
                match fact {
                    FeedFact::CommandAccepted {
                        command_id,
                        turn_id,
                        kind,
                        ..
                    } => {
                        // A local job watch starts its instruction without a
                        // Tree outbox effect. Bind its accepted turn exactly
                        // like a staged wake, including terminal matching.
                        if matches!(
                            kind,
                            FeedCommandKind::Root {
                                origin: TurnOrigin::HostWake
                            }
                        ) && command_id.as_str().starts_with("jobs:")
                            && turn_id.is_some()
                            && tree.command(command_id.as_str()).is_none()
                        {
                            let attempt = tree
                                .node(&node)
                                .map_err(super::topology_error)?
                                .attempt_id
                                .clone();
                            tree.record_command(AgentCommand::intent(
                                command_id.as_str(),
                                &node,
                                attempt,
                                AgentCommandKind::Wake,
                                crate::hosted::cloud::line::jobs::WAKE_PROMPT,
                                Vec::new(),
                            ))
                            .map_err(super::topology_error)?;
                        }
                        tree.hosted_command_fact(
                            &node,
                            command_id.as_str(),
                            CommandFact::Accepted,
                            turn_id.map(|turn| turn.to_string()),
                            header.seq.get(),
                        );
                        if node == tree.root_agent_id
                            && rows::submission(tx, &id, command_id.as_str())?.is_some_and(
                                |submission| submission.kind != SubmissionKind::HostWake,
                            )
                        {
                            tree.hosted_restore_delegation();
                        }
                        if let Some(turn) = turn_id {
                            self.interrupt_withdrawn_start(
                                tx,
                                tree,
                                &node,
                                command_id.as_str(),
                                &turn.to_string(),
                                now,
                            )?;
                        }
                    }
                    FeedFact::CommandRejected { command_id, .. } => {
                        tree.hosted_command_fact(
                            &node,
                            command_id.as_str(),
                            CommandFact::Rejected,
                            None,
                            header.seq.get(),
                        );
                    }
                    FeedFact::HistoryAppended {
                        turn_id: Some(turn),
                        tool_results,
                        ..
                    } if !tool_results.is_empty() => {
                        self.finalize_topology_receipts(
                            tx,
                            tree,
                            &node,
                            ReceiptEnd::History {
                                turn,
                                calls: tool_results,
                            },
                            now,
                        )?;
                    }
                    // The steers this turn's model reads from here on.
                    FeedFact::HistoryAppended {
                        segment: HistorySegmentKind::Steering,
                        ..
                    } => {
                        let planned = projector::plan_reads(record);
                        for text in facts
                            .reads
                            .iter()
                            .filter(|(request, _)| planned.contains(request))
                            .filter_map(|(_, value)| match value {
                                ReadValue::Items(Some(items)) => Some(items),
                                _ => None,
                            })
                            .flatten()
                            .filter_map(ReadItem::user_text)
                        {
                            tree.hosted_steer_applied(&node, text);
                        }
                    }
                    FeedFact::TurnTerminal {
                        command_id,
                        turn_id,
                        outcome,
                        usage,
                        closed_exchange,
                        steering_settled_unapplied,
                    } => {
                        if *steering_settled_unapplied {
                            tree.hosted_return_unapplied(&node, &turn_id.to_string());
                        }
                        if matches!(
                            outcome,
                            FeedTurnOutcome::Failed {
                                context: Some(context),
                                ..
                            } if context.withheld
                        ) {
                            tree.hosted_return_withheld(command_id.as_str());
                        }
                        self.finalize_topology_receipts(
                            tx,
                            tree,
                            &node,
                            ReceiptEnd::Terminal {
                                turn: &turn_id.to_string(),
                                closed: *closed_exchange,
                                recovering: matches!(outcome, FeedTurnOutcome::RecoveryRequired),
                            },
                            now,
                        )?;
                        let started = tree
                            .command(command_id.as_str())
                            .and_then(|command| command.accepted_seq);
                        let final_text =
                            final_assistant_text(&projection.views.rows, started, header.seq.get());
                        if tree.hosted_terminal(
                            &node,
                            command_id.as_str(),
                            &turn_id.to_string(),
                            *outcome,
                            *usage,
                            final_text,
                            header.committed_at_ms,
                        ) {
                            nudges.push(node.clone());
                        }
                        // A child that settled with work still running
                        // below it closes that work rather than leave it
                        // orphaned.
                        if tree.hosted_settled_child(&node) {
                            let below = tree.hosted_unfinished_descendants(&node);
                            self.apply_control_ids(
                                tx,
                                tree,
                                &below,
                                &format!("settled:{}", command_id.as_str()),
                                true,
                                now,
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(checkpoint) = projector::record_checkpoint(record) {
                tree.hosted_set_head(
                    &node,
                    SessionLocator::new(header.session_id, header.branch_id, checkpoint),
                );
            }
        }
        let turn = |fact: &FeedFact| {
            matches!(
                fact,
                FeedFact::TurnTerminal { .. }
                    | FeedFact::CommandAccepted {
                        turn_id: Some(_),
                        kind: FeedCommandKind::Root { .. },
                        ..
                    }
            )
        };
        // The last turn boundary, by the line's own clock: a page delivered
        // late still says when its turns ran.
        if let Some(record) = records
            .iter()
            .rfind(|record| record.facts().iter().any(turn))
        {
            rows::active_at(tx, tree, record.header().committed_at_ms)?;
        }
        for abandoned in &projection.abandonments {
            self.finalize_topology_receipts(
                tx,
                tree,
                &node,
                ReceiptEnd::Terminal {
                    turn: &abandoned.turn_id.to_string(),
                    closed: false,
                    recovering: false,
                },
                now,
            )?;
        }
        // The cursor's move raises the tree's revision, without which Home
        // keeps the row it has, even when these facts change nothing else.
        tree.seed_feed_cursor(&head.session_id().to_string(), cursor.get());
        // Staged once the batch moved the node's head, which the corrective
        // round's effect expects.
        for node in nudges {
            self.stage_corrective(tx, tree, &node, now)?;
        }
        rows::save_views(
            tx,
            &id,
            tree.node(&node).map_err(super::topology_error)?,
            &projection.writes,
            &projection.views,
            false,
        )?;
        if installing_seed {
            self.publish_root_creation(tx, tree, head, now)?;
        }
        self.settle_waits(tx, tree, now)?;
        tree.hosted_prune_commands();
        encode(cursor)
    }
}

/// The last assistant text a turn published: inspect only the terminal
/// `Assistant` row at the end of the turn so an empty final message cannot
/// silently fall back to earlier mid-turn prose.
fn final_assistant_text(
    rows: &std::collections::BTreeMap<
        plakd_wire_types::views::transcript::RowKey,
        crate::hosted::sessions::TranscriptRow,
    >,
    started: Option<u64>,
    terminal: u64,
) -> Option<&str> {
    let started = started?;
    rows.iter()
        .rev()
        .filter(|(key, _)| key.anchor >= started && key.anchor <= terminal)
        .find_map(|(_, row)| match row {
            crate::hosted::sessions::TranscriptRow::Assistant { text } => {
                let trimmed = text.trim();
                Some((!trimmed.is_empty()).then_some(text.as_str()))
            }
            _ => None,
        })
        .flatten()
}

fn fact_fault(
    tree: &mut ProductAgentTree,
    node: &str,
    code: TopologyErrorCode,
    message: impl Into<String>,
) -> Result<Value> {
    tree.hosted_line_refused(node);
    refusal(code, message)
}
