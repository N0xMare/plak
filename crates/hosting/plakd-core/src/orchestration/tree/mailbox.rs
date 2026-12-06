use crate::orchestration::protocol::{MAX_MAILBOX_RECORDS, MAX_QUEUED_MAIL_BYTES};

use super::{
    MailDisposition, MailDurableState, MailRecord, MessagePurpose, ProductAgentTree, TopologyError,
    TopologyErrorCode,
};

impl ProductAgentTree {
    pub(super) fn check_mailbox_budget(
        &self,
        recipient: &str,
        body_bytes: usize,
    ) -> Result<(), TopologyError> {
        if self.inbound.get(recipient).is_some_and(|inbound| {
            inbound
                .iter()
                .filter(|id| {
                    self.messages
                        .get(*id)
                        .is_some_and(|mail| mail.durable == MailDurableState::Accepted)
                })
                .count()
                >= MAX_MAILBOX_RECORDS
        }) {
            return Err(TopologyError::new(
                TopologyErrorCode::MailboxFull,
                "recipient mailbox record budget is exhausted",
            ));
        }
        let queued_bytes: usize = self
            .messages
            .values()
            .filter(|mail| mail.durable == MailDurableState::Accepted)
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

    /// Unread host-authored results, in durable mailbox order. Reading does
    /// not consume them: only an admitted command or an explicit wait does.
    #[must_use]
    pub fn pending_result_mail(&self, recipient: &str) -> Vec<MailRecord> {
        self.inbound
            .get(recipient)
            .into_iter()
            .flatten()
            .filter_map(|id| self.messages.get(id))
            .filter(|mail| {
                mail.purpose == MessagePurpose::Result && mail.durable == MailDurableState::Accepted
            })
            .take(MAX_MAILBOX_RECORDS)
            .cloned()
            .collect()
    }

    /// Unread envelopes in mailbox order, for durable host delivery.
    pub fn pending_mail(&self, recipient: &str) -> Vec<MailRecord> {
        self.unread_mail(recipient).cloned().collect()
    }

    /// The envelopes [`Self::pending_mail`] returns, borrowed, for a reader
    /// that only counts them.
    pub fn unread_mail<'a>(&'a self, recipient: &str) -> impl Iterator<Item = &'a MailRecord> {
        self.inbound
            .get(recipient)
            .into_iter()
            .flatten()
            .filter_map(|id| self.messages.get(id))
            .filter(|mail| mail.durable == MailDurableState::Accepted)
            .take(MAX_MAILBOX_RECORDS)
    }

    /// Records how a message whose first delivery reached no turn was
    /// delivered again: as the admitted Start of the turn it began, or as a
    /// follow-up into a turn another command admitted (spec 03 sections 4.3
    /// and 9). The admitted delivery may already have acknowledged the mail,
    /// and pruned history keeps no record to rewrite.
    pub fn redeliver_mail(&mut self, message_id: &str, disposition: MailDisposition) {
        if let Some(mail) = self.messages.get_mut(message_id) {
            mail.disposition = disposition;
            self.bump();
        }
    }
}
