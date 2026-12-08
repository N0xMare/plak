//! Bounds for stored product transcript rows and the image chip they show.

use plakous_host_protocol::labelled_chip;
use plakous_host_protocol::views::presentation::row_bytes;
use plakous_host_protocol::views::transcript::TranscriptRow;

use super::MAX_THINKING_ACTIVITY_BYTES;

/// Text that replaces the dropped head of a single oversized row.
pub(crate) const TRANSCRIPT_TRUNCATION_MARKER: &str =
    "[older product transcript projection omitted]";

/// The transcript chip of one image, from canonical facts alone (history
/// keeps no file name): `[image: png 1280x720 412 KB]`.
pub(crate) fn image_chip(
    media_type: &str,
    byte_len: usize,
    dimensions: Option<(u32, u32)>,
) -> String {
    labelled_chip(
        media_type.strip_prefix("image/").unwrap_or(media_type),
        byte_len,
        dimensions,
        None,
    )
}

/// Every stored row is bounded here, live, projected and imported alike: a
/// tool or process row's subject (redacted, then 240 bytes on one line, the
/// same function the live path uses; a process row's command redacted with
/// the runtime's escapes undone), a tool row's detail (redacted, then
/// [`MAX_TOOL_ACTIVITY_DETAIL_BYTES`](super::MAX_TOOL_ACTIVITY_DETAIL_BYTES)),
/// a thinking row's text ([`MAX_THINKING_ACTIVITY_BYTES`]). A single row still
/// larger than the snapshot-row byte bound keeps the tail of its text behind
/// [`TRANSCRIPT_TRUNCATION_MARKER`]. Only text-bearing rows can grow that large.
///
/// A bounded row is a fixed point: a cut never leaves text a second redaction
/// would change.
pub(crate) fn bound_row(mut row: TranscriptRow) -> TranscriptRow {
    match &mut row {
        TranscriptRow::Tool(tool) => {
            tool.subject = tool
                .subject
                .take()
                .map(|value| super::live_tool_subject(&value));
            tool.detail = tool
                .detail
                .take()
                .map(|value| super::bound_tool_detail(&value));
        }
        // A process row names the runtime's displayed command, escaped:
        // redacted with the escapes undone, then bounded as a subject.
        TranscriptRow::Process(process) => {
            process.subject = process.subject.take().map(|value| {
                super::live_tool_subject(&crate::hosted::projection_text::redacted_job_command(
                    &value,
                ))
            });
        }
        TranscriptRow::Thinking(thinking) => {
            thinking.text = super::bound_activity(
                std::mem::take(&mut thinking.text),
                MAX_THINKING_ACTIVITY_BYTES,
            );
        }
        _ => {}
    }
    // Leave room for the keyed item envelope, not just the row itself.
    let limit = plakous_host_protocol::wire::MAX_SNAPSHOT_ROW_BYTES - 1024;
    let size = row_bytes(&row);
    if size <= limit {
        return row;
    }
    let text = match &mut row {
        TranscriptRow::User { text, .. }
        | TranscriptRow::Steer { text, .. }
        | TranscriptRow::Assistant { text } => text,
        TranscriptRow::Thinking(thinking) => &mut thinking.text,
        TranscriptRow::Notice(notice) => &mut notice.text,
        _ => return row,
    };
    let overhead = size.saturating_sub(text.chars().map(json_char_bytes).sum::<usize>());
    let payload = limit
        .saturating_sub(overhead)
        .saturating_sub(TRANSCRIPT_TRUNCATION_MARKER.len() + 2);
    let mut remaining = payload;
    let mut start = text.len();
    for (offset, ch) in text.char_indices().rev() {
        let Some(next) = remaining.checked_sub(json_char_bytes(ch)) else {
            break;
        };
        remaining = next;
        start = offset;
    }
    *text = format!("{TRANSCRIPT_TRUNCATION_MARKER}\n{}", &text[start..]);
    row
}

fn json_char_bytes(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        '\u{00}'..='\u{1f}' => 6,
        _ => ch.len_utf8(),
    }
}
