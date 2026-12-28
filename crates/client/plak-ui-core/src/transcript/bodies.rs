//! The text of rows the host cut to fit a page.

use std::collections::BTreeMap;

use plak_client::view::Row;
use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};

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
    /// The length of the whole body.
    full: u64,
    /// The row with more of its body than the page carries, where known.
    longer: Option<TranscriptRow>,
    pub(super) read: ReadState,
}

impl Body {
    /// Shows `text` when it can be the body of `page`: it starts with what the
    /// page carries and is no longer than the whole. Never takes text back.
    fn fill(&mut self, page: &TranscriptRow, text: String) {
        let start = body(page);
        let shown = self.longer.as_ref().map_or(start, body);
        if text.len() > shown.len() && text.len() as u64 <= self.full && text.starts_with(start) {
            let mut longer = page.clone();
            if let Some(body) = body_mut(&mut longer) {
                *body = text;
            }
            self.longer = Some(longer);
        }
    }

    /// What to draw for `page`, and the bytes missing at its end.
    pub(super) fn show<'a>(&'a self, page: &'a TranscriptRow) -> (&'a TranscriptRow, u64) {
        let row = self.longer.as_ref().unwrap_or(page);
        (row, self.full.saturating_sub(body(row).len() as u64))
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
        let cut = |body: &&mut Body| (body.longer.as_ref()).is_none_or(|row| body.show(row).1 > 0);
        self.0.get_mut(&key).filter(cut).is_some_and(|body| {
            std::mem::replace(&mut body.read, ReadState::Reading) != ReadState::Reading
        })
    }

    /// Ends a read of `page`; answers whether one ran.
    pub(super) fn answer(
        &mut self,
        key: RowKey,
        page: &TranscriptRow,
        row: Result<TranscriptRow, String>,
    ) -> bool {
        let body = self.0.get_mut(&key);
        let Some(body) = body.filter(|body| body.read == ReadState::Reading) else {
            return false;
        };
        body.read = match row {
            Ok(mut row) => {
                body.fill(page, body_mut(&mut row).map_or_default(std::mem::take));
                ReadState::Unread
            }
            Err(reason) => ReadState::Failed { reason },
        };
        true
    }

    /// Takes every row the view holds, in order, and the text that streamed
    /// for the one just stored.
    pub(super) fn update(
        &mut self,
        rows: &[&Row],
        changed: impl Fn(RowKey) -> bool,
        mut streamed: Option<(RowKey, String)>,
    ) {
        let mut old = std::mem::take(&mut self.0);
        for row in rows {
            // The host does not read a row that is still being written.
            let omitted = row.truncated.filter(|omitted| *omitted > 0);
            let Some(omitted) = omitted.filter(|_| !row.live()) else {
                continue;
            };
            let held = old.remove(&row.key);
            let body = match held {
                Some(held) if !changed(row.key) => held,
                held => {
                    let mut new = Body {
                        full: body(&row.row).len() as u64 + omitted,
                        longer: None,
                        read: ReadState::Unread,
                    };
                    if let Some(held) = held {
                        new.read = held.read;
                        if let Some(text) = held
                            .longer
                            .and_then(|mut row| body_mut(&mut row).map(std::mem::take))
                        {
                            new.fill(&row.row, text);
                        }
                    }
                    if let Some((_, text)) = streamed.take_if(|(key, _)| *key == row.key) {
                        new.fill(&row.row, text);
                    }
                    new
                }
            };
            self.0.insert(row.key, body);
        }
    }
}

/// The part of a row the host cuts.
fn body(row: &TranscriptRow) -> &str {
    let body = match row {
        TranscriptRow::Tool(tool) => tool.detail.as_deref(),
        TranscriptRow::Process(process) => process.subject.as_deref(),
        TranscriptRow::Retry(retry) => Some(retry.cause.as_str()),
        TranscriptRow::Milestone(milestone) => milestone.text.as_deref(),
        row => row.text(),
    };
    body.unwrap_or_default()
}

/// [`body`], to replace it.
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
