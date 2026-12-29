//! Messages the user writes to a sub-agent, and the notice of each to the
//! agent that started it (spec 03 §15.1). Both are mail from [`USER`], an id
//! no node has: a notice names the message it is about in `in_reply_to`, and
//! a message answers nothing.

use std::collections::BTreeMap;

use super::hosted::HostedDelivery;
use super::mailbox::mail_order;
use super::{
    AgentCommandKind, AttemptStatus, CommandFact, MailDisposition, MailDurableState, MailRecord,
    MessagePriority, MessagePurpose, NodeStatus, ProductAgentTree, TopologyError,
    TopologyErrorCode as Code,
};
use crate::orchestration::protocol::{MAX_MAILBOX_RECORDS, MAX_QUEUED_MAIL_BYTES};

/// The sender of mail the user wrote.
const USER: &str = "user";

/// What a saved message told the agent that started its recipient.
pub(crate) struct UserMessageSaved {
    /// That agent.
    pub(crate) parent: String,
    /// Whether its inbox had room for the notice.
    pub(crate) told: bool,
}

impl MailRecord {
    /// The send time and words of a message the user wrote. Its body is the
    /// time in Unix milliseconds, a line break and the words.
    pub(crate) fn user_message(&self) -> Option<(u64, &str)> {
        if self.from != USER || self.in_reply_to.is_some() {
            return None;
        }
        let (sent_at_ms, words) = self.body.split_once('\n')?;
        Some((sent_at_ms.parse().ok()?, words))
    }

    /// Whether this tells an agent what the user wrote to its sub-agent.
    pub(crate) fn is_user_notice(&self) -> bool {
        self.from == USER && self.in_reply_to.is_some()
    }
}

impl ProductAgentTree {
    /// Saves the user's message to sub-agent `target` and `notice` of it for
    /// the agent that started it. The recipient's inbox bounds other
    /// agents' mail, not the user's, whose own unread messages have the same
    /// bounds; a parent without room for the notice is not told.
    ///
    /// # Errors
    ///
    /// Refuses an agent that is closed, closing or can never run again, a
    /// deleted session's, and one with no room for another unread message.
    pub(crate) fn hosted_message_from_user(
        &mut self,
        target: &str,
        words: &str,
        notice: String,
        sent_at_ms: u64,
    ) -> Result<UserMessageSaved, TopologyError> {
        let node = self.node(target)?;
        let parent = node.parent_agent_id.clone().ok_or_else(|| {
            TopologyError::new(Code::GrantDenied, "the root takes prompts, not mail")
        })?;
        // One closed mid-turn stays interrupted until that turn ends.
        let closing = self
            .attempt(target)
            .is_some_and(|attempt| attempt.status == AttemptStatus::Closed);
        if node.status == NodeStatus::Closed || closing || self.teardown_since().is_some() {
            return Err(TopologyError::new(
                Code::RecipientClosed,
                "recipient cannot receive mail",
            ));
        }
        if self.hosted_idle(target)
            && let Err(error) = self.admit_hosted_followup(node, false)
            && error.code != Code::FollowupNotIdle
        {
            return Err(error);
        }
        let unread = |mail: &&MailRecord| {
            mail.durable == MailDurableState::Accepted && mail.user_message().is_some()
        };
        let queued: usize = self
            .messages
            .values()
            .filter(unread)
            .map(|mail| mail.body.len())
            .sum();
        if self
            .messages
            .values()
            .filter(unread)
            .filter(|mail| mail.to == target)
            .count()
            >= MAX_MAILBOX_RECORDS
            || queued.saturating_add(words.len()) > MAX_QUEUED_MAIL_BYTES
        {
            return Err(TopologyError::new(
                Code::MailboxFull,
                "too many of your messages are still unread",
            ));
        }
        // The send time tells one message's row from another's.
        let last = self
            .inbound
            .get(target)
            .into_iter()
            .flatten()
            .rev()
            .find_map(|id| Some(self.mail(id)?.user_message()?.0));
        let sent_at_ms = last.map_or(sent_at_ms, |last| sent_at_ms.max(last.saturating_add(1)));
        let message_id = self.hosted_message_id()?;
        let mail = |message_id, to, body, priority, in_reply_to| MailRecord {
            message_id,
            from: USER.to_owned(),
            to,
            body,
            purpose: MessagePurpose::Coordinate,
            priority,
            in_reply_to,
            disposition: MailDisposition::Queued,
            durable: MailDurableState::Accepted,
        };
        // Urgent while it may start an attempt: see `hosted_open_for_user`.
        self.insert_hosted_mail(mail(
            message_id.clone(),
            target.to_owned(),
            format!("{sent_at_ms}\n{words}"),
            MessagePriority::Urgent,
            None,
        ));
        let told = self.check_mailbox_budget(&parent, notice.len()).is_ok();
        if told {
            let notice_id = self.hosted_message_id()?;
            self.insert_hosted_mail(mail(
                notice_id,
                parent.clone(),
                notice,
                MessagePriority::Deferred,
                Some(message_id),
            ));
        }
        Ok(UserMessageSaved { parent, told })
    }

    /// The unread mail from the user that no command is carrying, by
    /// recipient, in arrival order.
    pub(crate) fn hosted_unread_user_mail(&self) -> BTreeMap<String, Vec<MailRecord>> {
        let mut unread = BTreeMap::new();
        for (node, ids) in &self.inbound {
            let mail: Vec<_> = ids
                .iter()
                .filter_map(|id| self.mail(id))
                .filter(|mail| {
                    mail.from == USER
                        && mail.durable == MailDurableState::Accepted
                        && !self.mail_carried(&mail.message_id)
                })
                .cloned()
                .collect();
            if !mail.is_empty() {
                unread.insert(node.clone(), mail);
            }
        }
        unread
    }

    /// The turn of `node` that mail from the user can join: one still
    /// working on its attempt, not stopped, submitted or recovering.
    pub(crate) fn hosted_steerable_turn(&self, node: &str) -> Option<&str> {
        let working = self.nodes.get(node)?.status == NodeStatus::Running
            && self
                .attempt(node)
                .is_none_or(|attempt| attempt.status == AttemptStatus::Running);
        self.hosted_active_turn(node).filter(|_| working)
    }

    /// Opens the next attempt of finished sub-agent `node` for its unread
    /// messages `mail`, if one of them is urgent, and names the one its Start
    /// carries: the oldest. That one starts no other attempt. When an earlier
    /// Start already carried it in vain, neither does the urgent one, so a
    /// Start that keeps failing is not repeated without a new message.
    pub(crate) fn hosted_open_for_user(
        &mut self,
        node: &str,
        mail: &[MailRecord],
        now: u64,
    ) -> Option<(MailRecord, HostedDelivery)> {
        let mut messages = mail.iter().filter(|mail| mail.user_message().is_some());
        let oldest = messages.clone().next()?.message_id.clone();
        let starter = messages
            .find(|mail| mail.priority == MessagePriority::Urgent)?
            .message_id
            .clone();
        if !self.hosted_idle(node)
            || self
                .admit_hosted_followup(self.nodes.get(node)?, false)
                .is_err()
        {
            return None;
        }
        self.open_hosted_followup(node, now);
        let carried = self.messages.get_mut(&oldest)?;
        let again = carried.disposition == MailDisposition::Started;
        carried.disposition = MailDisposition::Started;
        carried.priority = MessagePriority::Deferred;
        let carried = carried.clone();
        if again {
            self.messages.get_mut(&starter)?.priority = MessagePriority::Deferred;
        }
        Some((carried, HostedDelivery::Followup))
    }

    /// Whoever stops `node` stops the messages it has not read by then from
    /// starting it again; they reach it once something else does.
    pub(crate) fn hosted_hold_user_mail(&mut self, node: &str) {
        let mut held = false;
        for mail in self.messages.values_mut().filter(|mail| {
            mail.to == node
                && mail.durable != MailDurableState::Delivered
                && mail.priority == MessagePriority::Urgent
                && mail.user_message().is_some()
        }) {
            mail.priority = MessagePriority::Deferred;
            held = true;
        }
        if held {
            self.bump();
        }
    }

    /// Records that a steer of exactly `text` entered `node`'s history: the
    /// mail from the user it carried was read. Two alike were read in order.
    pub(crate) fn hosted_steer_applied(&mut self, node: &str, text: &str) {
        let carried = self
            .commands
            .values()
            .filter(|command| {
                command.recipient == node
                    && command.kind == AgentCommandKind::Wake
                    && command.fact == Some(CommandFact::Accepted)
                    && command.text == text
            })
            .flat_map(|command| &command.message_ids)
            .filter(|id| {
                self.mail(id).is_some_and(|mail| {
                    mail.from == USER && mail.durable != MailDurableState::Delivered
                })
            })
            .min_by(|a, b| mail_order(a, b))
            .cloned();
        if let Some(mail) = carried.and_then(|id| self.messages.get_mut(&id)) {
            mail.durable = MailDurableState::Delivered;
            self.bump();
        }
    }

    /// `node`'s `turn` ended with accepted steers it never applied: the mail
    /// from the user among them is unread again.
    pub(crate) fn hosted_return_unapplied(&mut self, node: &str, turn: &str) {
        for command in self.commands.values_mut().filter(|command| {
            command.recipient == node
                && command.kind == AgentCommandKind::Wake
                && command.turn_id.as_deref() == Some(turn)
                && command.fact == Some(CommandFact::Accepted)
        }) {
            for id in &command.message_ids {
                if let Some(mail) = self.messages.get_mut(id)
                    && mail.from == USER
                    && mail.durable == MailDurableState::Acknowledged
                {
                    mail.durable = MailDurableState::Accepted;
                    command.fact = Some(CommandFact::Returned);
                }
            }
        }
        self.bump();
    }

    /// The user's messages that `node`'s commands carry, one to a command: the
    /// command's text, when the message was sent and its words.
    pub(crate) fn hosted_user_messages<'a>(
        &'a self,
        node: &'a str,
    ) -> impl Iterator<Item = (&'a str, u64, &'a str)> {
        self.commands
            .values()
            .filter(move |command| command.recipient == node)
            .filter_map(|command| {
                let (sent_at_ms, words) =
                    self.mail(command.message_ids.first()?)?.user_message()?;
                Some((command.text.as_str(), sent_at_ms, words))
            })
    }
}
