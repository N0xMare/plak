//! The user's messages to sub-agents, and the notice of each to the agent
//! that started it (spec 03 §15.1).

use super::{
    ControlReply, Database, ProductAgentTree, Result, TreeCoordinator, Value, encode, refusal,
    rows, topology_error, waits,
};
use crate::hosted::child_prompts::{PLAK_USER_MESSAGE_LEAD, cut_user_message, user_message_notice};
use crate::hosted::cloud::line::USER_MAIL;
use crate::hosted::projection_text::child_message_block;
use crate::hosted::sessions::projector::{ViewWrites, append_notice};
use crate::hosted::sessions::{NoticeScope, TranscriptRow};
use crate::orchestration::tree::AgentCommandKind;

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// Saves the user's message to `target`, the notice to the agent that
    /// started it and that agent's line about both. The delivery that called
    /// this then runs [`Self::deliver_user_mail`] in the same transaction.
    pub(super) fn message_node(
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        target: &str,
        words: &str,
        sent_at_ms: u64,
    ) -> Result<Value> {
        let quoted = cut_user_message(words);
        let notice = user_message_notice(target, &quoted);
        let saved = match tree.hosted_message_from_user(target, words, notice, sent_at_ms) {
            Ok(saved) => saved,
            Err(error) => return refusal(error.code, error.message),
        };
        let quoted = quoted.split_whitespace().collect::<Vec<_>>();
        let mut line = format!("message from the user to {target} · {}", quoted.join(" "));
        if !saved.told {
            line.push_str(" · this agent was not told: its inbox is full");
        }
        let row = TranscriptRow::info(NoticeScope::Tree, line);
        let Some(session) = Self::conversation(tx, tree, &saved.parent)? else {
            return encode(ControlReply::Accepted);
        };
        if saved.parent == tree.root_agent_id {
            rows::post_notice(tx, &session, None, row)?;
        } else if let Some(mut views) = rows::views(tx, &session)? {
            let mut writes = ViewWrites::new(views.cursor);
            append_notice(&mut views, row, &mut writes);
            let parent = tree.node(&saved.parent).map_err(topology_error)?;
            rows::save_views(tx, &session, parent, &writes, &views, true)?;
        }
        tree.hosted_transcript_changed();
        encode(ControlReply::Accepted)
    }

    /// Hands on unread mail from the user, in arrival order. It joins the
    /// turn its reader is working in; a finished sub-agent starts a new turn
    /// for a message. A notice starts none, and an agent parked in
    /// `wait_agents` reads it when that wait ends. The rest waits for the
    /// next change to the tree. One steer per message and turn: a turn that
    /// ended before taking it leaves it unread.
    pub(super) fn deliver_user_mail(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<()> {
        for (node, mail) in tree.hosted_unread_user_mail() {
            tree.hosted_prune_commands();
            if tree.hosted_command_capacity() || tree.teardown_since().is_some() {
                return Ok(());
            }
            let Some(turn) = tree.hosted_steerable_turn(&node).map(str::to_owned) else {
                if let Some((message, delivery)) =
                    tree.hosted_open_for_user(&node, &mail, now.max(0).unsigned_abs())
                {
                    self.deliver_mail(tx, tree, &message, delivery, now)?;
                }
                continue;
            };
            let waiting = waits::is_waiting(tree, &node)?;
            for mail in mail {
                let text = match mail.user_message() {
                    Some((_, words)) => {
                        format!("{}{words}", PLAK_USER_MESSAGE_LEAD)
                    }
                    None if waiting => continue,
                    None => child_message_block(&mail, true),
                };
                self.stage_child(
                    tx,
                    tree,
                    &node,
                    &format!("{USER_MAIL}{}:{turn}", mail.message_id),
                    AgentCommandKind::Wake,
                    &text,
                    vec![mail.message_id],
                    now,
                )?;
            }
        }
        Ok(())
    }
}
