use plakous::sessions::{SessionLocator, feed::FeedFact};

use crate::hosted::sessions::projector::{self, ProductIntents, ReadCache, SessionViews};
use crate::orchestration::tree::CommandFact;

use super::super::LineFacts;
use super::{
    BATCH_LIMIT, Database, NodeLineId, ProductAgentTree, ProductTransaction, Result,
    TreeCoordinator, TreeStoreError, Value, encode,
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
        let node = tree
            .hosted_line_node(line)
            .ok_or_else(|| TreeStoreError::not_in_custody("unbound line"))?;
        let head: SessionLocator = node
            .session_locator
            .as_ref()
            .ok_or_else(|| TreeStoreError::unavailable("line create receipt has not settled"))?
            .parse()
            .map_err(|_| TreeStoreError::corrupt("invalid line head"))?;
        let node = node.agent_id.clone();
        let id = self
            .conversation(tx, tree, &node)?
            .ok_or_else(|| TreeStoreError::corrupt("missing line conversation"))?;
        let product = ProductTransaction::new(tx, tree);
        let views = product.views(&id)?.unwrap_or_else(SessionViews::empty);
        let intents = if node == tree.root_agent_id {
            product.intents(&id)?
        } else {
            ProductIntents::default()
        };
        if facts.records.len() > BATCH_LIMIT || facts.reads.len() > BATCH_LIMIT * 16 {
            return Err(TreeStoreError::corrupt("line fact batch exceeds bound"));
        }
        let mut cursor = views.cursor;
        let start = facts
            .records
            .iter()
            .position(|record| record.header().seq > cursor)
            .unwrap_or(facts.records.len());
        let records = &facts.records[start..];
        for record in records {
            let header = record.header();
            if header.session_id != head.session_id()
                || header.branch_id != head.branch_id()
                || Some(header.seq) != cursor.checked_next()
            {
                return Err(TreeStoreError::unavailable(
                    "noncontiguous or foreign line feed",
                ));
            }
            cursor = header.seq;
        }
        if records.is_empty() {
            return encode(cursor);
        }
        let mut reads = ReadCache::default();
        for (request, answer) in &facts.reads {
            reads.insert(*request, answer.clone());
        }
        let projection = projector::project(views, &intents, records, &reads)
            .map_err(|error| TreeStoreError::unavailable(error.to_string()))?;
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
                    FeedFact::TurnTerminal {
                        command_id,
                        turn_id,
                        outcome,
                        usage,
                        ..
                    } => {
                        tree.hosted_terminal(
                            &node,
                            command_id.as_str(),
                            &turn_id.to_string(),
                            *outcome,
                            *usage,
                            header.committed_at_ms,
                        );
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
        tree.seed_feed_cursor(&head.session_id().to_string(), cursor.get());
        ProductTransaction::new(tx, tree).save_line_views(
            &id,
            &node,
            &projection.writes,
            &projection.views.state,
        )?;
        self.settle_waits(tx, tree, now)?;
        encode(cursor)
    }
}
