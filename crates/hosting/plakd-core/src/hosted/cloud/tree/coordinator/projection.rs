use plakous::sessions::{
    AgentSessions, SessionLocator, SessionOperationId,
    feed::{FeedChange, FeedFact, FeedRecord, FeedTurnOutcome},
};

use crate::hosted::sessions::projector::{self, ProductIntents, ReadCache, SessionViews};
use crate::orchestration::tree::CommandFact;
use crate::orchestration::tree::hosted::line_create_id;

use super::super::{
    LineFacts, MAX_LINE_FACT_ANSWERS, MAX_LINE_FACT_NESTED, MAX_LINE_FACT_READS,
    MAX_LINE_FACT_RECORDS,
};
use super::genesis::seeded_root;
use super::waits::ReceiptEnd;
use super::{
    Database, NodeLineId, ProductAgentTree, ProductTransaction, Result, TopologyErrorCode,
    TreeCoordinator, TreeStoreError, Value, encode, refusal,
};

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
        let product = ProductTransaction::new(tx, tree);
        let views = product.views(&id)?.unwrap_or_else(SessionViews::empty);
        let intents = if node == tree.root_agent_id {
            product.intents(&id)?
        } else {
            ProductIntents::default()
        };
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
            let before = views.state.clone();
            let touched = projector::apply_nested(
                &mut views,
                &intents,
                &facts.nested_calls,
                facts.presentation.as_deref(),
                false,
            );
            if !touched.is_empty() || views.state != before {
                ProductTransaction::new(tx, tree).save_line_nested(
                    &id,
                    &node,
                    &nested_writes(&views, &touched),
                    &views.state,
                )?;
                tree.hosted_transcript_changed();
            }
            return encode(cursor);
        }
        let mut nudges = Vec::new();
        let mut reads = ReadCache::default();
        for (request, answer) in &facts.reads {
            reads.insert(*request, answer.clone());
        }
        let mut projection = match projector::project(views, &intents, records, &reads) {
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
        let touched = projector::apply_nested(
            &mut projection.views,
            &intents,
            &facts.nested_calls,
            facts.presentation.as_deref(),
            terminal,
        );
        if !touched.is_empty() {
            tree.hosted_transcript_changed();
        }
        for (key, existed) in &touched {
            projection
                .writes
                .upserts
                .retain(|(upsert, _)| upsert != key);
            projection.writes.deletes.retain(|delete| delete != key);
            match projection.views.rows.get(key) {
                Some(row) => projection.writes.upserts.push((*key, row.clone())),
                None if *existed => projection.writes.deletes.push(*key),
                None => {}
            }
        }
        for record in records {
            let header = record.header();
            for fact in record.facts() {
                match fact {
                    FeedFact::CommandAccepted {
                        command_id,
                        turn_id,
                        ..
                    } => {
                        tree.hosted_command_fact(
                            &node,
                            command_id.as_str(),
                            CommandFact::Accepted,
                            turn_id.map(|turn| turn.to_string()),
                            header.seq.get(),
                        );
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
                    FeedFact::TurnTerminal {
                        command_id,
                        turn_id,
                        outcome,
                        usage,
                        closed_exchange,
                        ..
                    } => {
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
        tree.seed_feed_cursor(&head.session_id().to_string(), cursor.get());
        // Staged once the batch moved the node's head, which the corrective
        // round's effect expects.
        for node in nudges {
            self.stage_corrective(tx, tree, &node, now)?;
        }
        ProductTransaction::new(tx, tree).save_line_views(
            &id,
            &node,
            &projection.writes,
            &projection.views.state,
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

/// The writes of rows the line's cells changed outside any record.
fn nested_writes(
    views: &SessionViews,
    touched: &std::collections::BTreeMap<projector::RowKey, bool>,
) -> projector::ViewWrites {
    projector::ViewWrites {
        expected_cursor: views.cursor,
        cursor: views.cursor,
        upserts: touched
            .keys()
            .filter_map(|key| views.rows.get(key).map(|row| (*key, row.clone())))
            .collect(),
        deletes: touched
            .iter()
            .filter_map(|(key, existed)| {
                (*existed && !views.rows.contains_key(key)).then_some(*key)
            })
            .collect(),
        calls: Vec::new(),
        open_turns: Vec::new(),
        processes: Vec::new(),
        successors: Vec::new(),
    }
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
