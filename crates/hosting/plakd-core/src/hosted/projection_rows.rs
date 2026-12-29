//! Emit wire rows in part order. Only adjacent text and image chips coalesce.

use super::projection_text::{mail_row, split_child_mail};
use super::sessions::projector::{ReadActor, ReadItem, ReadPart};
use super::sessions::{NoticeScope, ThinkingRow, TranscriptRow};
use crate::orchestration::tree::without_account_notice;

impl ReadItem {
    /// Calls use the projector's keyed rows rather than a new prose key. A
    /// plain prompt preserves its exact text without display separators.
    pub(crate) fn project<T>(
        &self,
        sink: &mut T,
        ordinal: u64,
        sent_at_ms: Option<u64>,
        capture_prompt: bool,
        mut emit: impl FnMut(&mut T, TranscriptRow),
        mut tool: impl FnMut(&mut T, &ReadPart),
    ) -> Option<String> {
        let mut text = String::new();
        let mut prompt = (capture_prompt
            && self.actor == ReadActor::User
            && !self.harness_authored
            && !self.parts.is_empty())
        .then(String::new);
        let mut calls = std::collections::BTreeMap::new();
        for (block, part) in self.parts.iter().enumerate() {
            if let (Some(prompt), ReadPart::Text(value)) = (&mut prompt, part) {
                prompt.push_str(value);
            } else {
                prompt = None;
            }
            if let ReadPart::Text(value) | ReadPart::Image(value) = part {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(value);
                continue;
            }
            self.prose(std::mem::take(&mut text), sent_at_ms, |row| emit(sink, row));
            match part {
                ReadPart::Reasoning(value) if !value.trim().is_empty() => {
                    let block = u32::try_from(block).unwrap_or(u32::MAX);
                    emit(
                        sink,
                        TranscriptRow::Thinking(ThinkingRow {
                            location_key: format!("{ordinal}:{block}"),
                            text: value.clone(),
                            elapsed_ms: None,
                        }),
                    );
                }
                ReadPart::Call { call_id, .. } => {
                    // A result before its block can only settle a pre-existing
                    // call. Confirm same-item ownership before creating the row.
                    if let Some(Some(result)) = calls.insert(call_id, None) {
                        tool(sink, result);
                    }
                    tool(sink, part);
                }
                // Only provider-hosted calls commit their result in the same item.
                ReadPart::Result { call_id, .. }
                    if calls.entry(call_id).or_insert(Some(part)).is_none() =>
                {
                    tool(sink, part);
                }
                _ => {}
            }
        }
        self.prose(text, sent_at_ms, |row| emit(sink, row));
        // The account notice belongs to the turn that carried it, not to a
        // prompt that is sent again.
        prompt.map(without_account_notice)
    }

    fn prose(&self, text: String, sent_at_ms: Option<u64>, mut emit: impl FnMut(TranscriptRow)) {
        if text.trim().is_empty() {
            return;
        }
        if let Some(mail) = mail_row(&text) {
            emit(TranscriptRow::info(NoticeScope::Tree, mail));
            return;
        }
        if self.harness_authored {
            return;
        }
        match self.actor {
            ReadActor::User => {
                // Neither child mail nor a host notice is the operator's words.
                let text = without_account_notice(text);
                let (text, loss) = match crate::orchestration::tree::split_loss_notice(&text) {
                    Some((before, loss)) => (before.to_owned(), Some(loss)),
                    None => (text, None),
                };
                let (own, mail) = split_child_mail(&text).unwrap_or_else(|| (text, Vec::new()));
                if !own.trim().is_empty() {
                    emit(TranscriptRow::User {
                        text: own,
                        sent_at_ms,
                    });
                }
                for line in mail.into_iter().flatten() {
                    emit(TranscriptRow::info(NoticeScope::Tree, line));
                }
                if let Some(loss) = loss {
                    emit(TranscriptRow::info(NoticeScope::Tree, loss.row()));
                }
            }
            ReadActor::Assistant => emit(TranscriptRow::assistant(text)),
            ReadActor::Other => {}
        }
    }
}
