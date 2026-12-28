//! The text of rows the host cut to fit a page.

use std::collections::BTreeMap;

use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};

use super::Row;

/// How far reading a cut row in full has come.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ReadState {
    #[default]
    Unread,
    Reading,
    Failed {
        reason: String,
    },
}

/// A stored row whose page carries only the start of its body.
#[derive(Debug)]
pub(super) struct Body {
    /// The row with the longest text known to be its body.
    pub(super) row: TranscriptRow,
    /// The bytes of that text that the page carries.
    cut: usize,
    /// The bytes missing after that text.
    pub(super) missing: u64,
    pub(super) read: ReadState,
}

impl Body {
    /// A row whose page carries all but `omitted` bytes of its body.
    fn new(row: &TranscriptRow, omitted: u64) -> Self {
        let mut row = row.clone();
        Self {
            cut: body_mut(&mut row).map_or(0, |body| body.len()),
            row,
            missing: omitted,
            read: ReadState::Unread,
        }
    }

    /// Shows `text` when it can be the same body: it starts with what the page
    /// carries and is no longer than the whole. Never takes text back.
    fn fill(&mut self, text: String) {
        let Some(shown) = body_mut(&mut self.row) else {
            return;
        };
        let full = shown.len() as u64 + self.missing;
        let len = text.len() as u64;
        if text.len() >= shown.len() && len <= full && text.starts_with(&shown[..self.cut]) {
            *shown = text;
            self.missing = full - len;
        }
    }
}

/// The cut rows of one transcript.
#[derive(Debug, Default)]
pub(super) struct Bodies(BTreeMap<RowKey, Body>);

impl Bodies {
    pub(super) fn get(&self, key: RowKey) -> Option<&Body> {
        self.0.get(&key)
    }

    /// Starts a read of the row, unless it is whole or one runs.
    pub(super) fn ask(&mut self, key: RowKey) -> bool {
        let body = self.0.get_mut(&key).filter(|body| body.missing > 0);
        body.is_some_and(|body| {
            std::mem::replace(&mut body.read, ReadState::Reading) != ReadState::Reading
        })
    }

    /// Ends a read; answers whether one ran.
    pub(super) fn answer(&mut self, key: RowKey, text: Result<String, String>) -> bool {
        let body = self.0.get_mut(&key);
        let Some(body) = body.filter(|body| body.read == ReadState::Reading) else {
            return false;
        };
        body.read = match text {
            Ok(text) => {
                body.fill(text);
                ReadState::Unread
            }
            Err(reason) => ReadState::Failed { reason },
        };
        true
    }

    /// Takes every row the view holds, in order, and the text that streamed
    /// for the one just stored.
    pub(super) fn update(&mut self, rows: &[Row<'_>], mut streamed: Option<(RowKey, String)>) {
        let mut old = std::mem::take(&mut self.0);
        for row in rows {
            let Some(omitted) = row.truncated.filter(|omitted| *omitted > 0) else {
                continue;
            };
            let held = old.remove(&row.key);
            let body = match held {
                Some(held) if !row.changed => held,
                held => {
                    let mut body = Body::new(row.row, omitted);
                    if let Some(mut held) = held {
                        body.read = held.read;
                        body.fill(body_mut(&mut held.row).map_or_default(std::mem::take));
                    }
                    if let Some((_, text)) = streamed.take_if(|(key, _)| *key == row.key) {
                        body.fill(text);
                    }
                    body
                }
            };
            self.0.insert(row.key, body);
        }
    }
}

/// The part of a row the host cuts.
pub(super) fn body_mut(row: &mut TranscriptRow) -> Option<&mut String> {
    match row {
        TranscriptRow::User { text, .. }
        | TranscriptRow::Steer { text, .. }
        | TranscriptRow::Assistant { text } => Some(text),
        TranscriptRow::Thinking(thinking) => Some(&mut thinking.text),
        TranscriptRow::Notice(notice) => Some(&mut notice.text),
        TranscriptRow::Tool(tool) => tool.detail.as_mut(),
        TranscriptRow::Process(process) => process.subject.as_mut(),
        TranscriptRow::Retry(retry) => Some(&mut retry.cause),
        TranscriptRow::Milestone(milestone) => milestone.text.as_mut(),
        _ => None,
    }
}
