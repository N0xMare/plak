use crate::orchestration::protocol::{MAX_MAILBOX_RECORDS, MAX_QUEUED_MAIL_BYTES};

use super::{
    AgentCommand, AgentCommandKind, MailDurableState, ProductAgentTree, TopologyError,
    TopologyErrorCode,
};

/// Generated ids are `m<positive decimal sequence>`. Compare length first so
/// reopen and wait rollback both restore `m9` before `m10`.
pub(super) fn mail_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

impl ProductAgentTree {
    pub(super) fn check_mailbox_budget(
        &self,
        recipient: &str,
        body_bytes: usize,
    ) -> Result<(), TopologyError> {
        if self.accepted_mail_ids(recipient).count() >= MAX_MAILBOX_RECORDS {
            return Err(TopologyError::new(
                TopologyErrorCode::MailboxFull,
                "recipient mailbox record budget is exhausted",
            ));
        }
        let queued_bytes: usize = self
            .messages
            .values()
            .filter(|mail| {
                mail.durable == MailDurableState::Accepted && mail.user_message().is_none()
            })
            .map(|mail| mail.body.len())
            .sum();
        if queued_bytes.saturating_add(body_bytes) > MAX_QUEUED_MAIL_BYTES {
            return Err(TopologyError::new(
                TopologyErrorCode::MailboxFull,
                "tree queued-mail byte budget is exhausted",
            ));
        }
        Ok(())
    }

    /// Mail reserved by an unresolved command still counts against capacity.
    /// The user's messages are not the inbox's: each has its own command.
    fn accepted_mail_ids(&self, recipient: &str) -> impl Iterator<Item = &String> {
        self.inbound
            .get(recipient)
            .into_iter()
            .flatten()
            .filter(|id| {
                self.mail(id).is_some_and(|mail| {
                    mail.durable == MailDurableState::Accepted && mail.user_message().is_none()
                })
            })
    }

    pub(crate) fn hosted_mail_ids(&self, node: &str) -> Vec<String> {
        self.accepted_mail_ids(node)
            .filter(|id| !self.mail_carried(id))
            .cloned()
            .collect()
    }

    /// The mail framed at the end of `command`'s text. A steer of the user's
    /// holds their words, not a frame.
    pub(crate) fn hosted_framed_mail<'a>(&self, command: &'a AgentCommand) -> &'a [String] {
        let mail = command.framed_mail();
        let first = mail.first().and_then(|id| self.mail(id));
        let words = command.kind == AgentCommandKind::Wake
            && first.is_some_and(|mail| mail.user_message().is_some());
        if words { &[] } else { mail }
    }

    /// Whether an unresolved command carries this mail.
    pub(super) fn mail_carried(&self, id: &str) -> bool {
        self.commands.values().any(|command| {
            command.unresolved() && command.message_ids.iter().any(|carried| carried == id)
        })
    }
}
