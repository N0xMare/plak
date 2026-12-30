//! Emit wire rows in part order. Only adjacent text and image chips coalesce.

use super::sessions::projector::{ReadActor, ReadItem, ReadPart};
use super::sessions::{NoticeScope, ThinkingRow, TranscriptRow};
use crate::orchestration::tree::without_account_notice;

impl ReadItem {
    /// Calls use the projector's keyed rows rather than a new prose key. A
    /// plain prompt preserves its exact text without display separators. `mail`
    /// is what the text of a command says before the mail it carries, and the
    /// rows of that mail, which follow the item.
    pub(crate) fn project<T>(
        &self,
        sink: &mut T,
        ordinal: u64,
        sent_at_ms: Option<u64>,
        capture_prompt: bool,
        mail: Option<(&str, Vec<String>)>,
        mut emit: impl FnMut(&mut T, TranscriptRow),
        mut tool: impl FnMut(&mut T, &ReadPart),
    ) -> Option<String> {
        let mut text = String::new();
        let (mut own, lines) = mail.map_or_default(|(own, lines)| (Some(own), lines));
        let mut prompt = (capture_prompt
            && self.actor == ReadActor::User
            && !self.harness_authored
            && !self.parts.is_empty())
        .then(String::new);
        let mut calls = std::collections::BTreeMap::new();
        for (block, part) in self.parts.iter().enumerate() {
            let value = match part {
                // The notice of a move ends the text it was sent with, ahead
                // of the images, and is no part of a prompt that is sent again.
                ReadPart::Text(value) if self.actor == ReadActor::User => {
                    Some(without_account_notice(value))
                }
                ReadPart::Text(value) | ReadPart::Image(value) => Some(value.as_str()),
                _ => None,
            };
            if let (Some(prompt), ReadPart::Text(_), Some(value)) = (&mut prompt, part, value) {
                prompt.push_str(value);
            } else {
                prompt = None;
            }
            if let Some(value) = value {
                let value = match part {
                    ReadPart::Text(_) => own.take().unwrap_or(value),
                    _ => value,
                };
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
        for line in lines {
            emit(sink, TranscriptRow::info(NoticeScope::Tree, line));
        }
        prompt
    }

    fn prose(&self, text: String, sent_at_ms: Option<u64>, mut emit: impl FnMut(TranscriptRow)) {
        if text.trim().is_empty() || self.harness_authored {
            return;
        }
        match self.actor {
            ReadActor::User => emit(TranscriptRow::User { text, sent_at_ms }),
            ReadActor::Assistant => emit(TranscriptRow::assistant(text)),
            ReadActor::Other => {}
        }
    }
}
