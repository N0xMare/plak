//! The one canonical-history part reader for root projection and child views.

use plakous::agent::{ToolCallObservation, ToolCallerLineageView};
use plakous::model::{CallId, ReasoningVisibility};
use plakous::sessions::{SessionTranscriptItem, SessionTranscriptPart};

/// Borrowed, redacted canonical data; no presentation or runtime ownership.
pub(crate) enum TranscriptPart<'a> {
    Text(&'a str),
    Image(String),
    Reasoning {
        visibility: ReasoningVisibility,
        text: &'a str,
    },
    Call {
        call_id: String,
        canonical: &'a str,
        exposed: &'a str,
        observation: &'a ToolCallObservation,
        lineage: &'a ToolCallerLineageView,
    },
    Result {
        call_id: String,
        succeeded: bool,
        preview: &'a str,
    },
    Compaction,
}

pub(super) fn transcript_parts<'a>(
    item: &'a SessionTranscriptItem,
    owner: impl Fn(CallId) -> Option<CallId> + 'a,
) -> impl Iterator<Item = TranscriptPart<'a>> {
    item.parts()
        .iter()
        .filter_map(move |part| transcript_part(part, &owner))
}

fn transcript_part<'a>(
    part: &'a SessionTranscriptPart,
    owner: &impl Fn(CallId) -> Option<CallId>,
) -> Option<TranscriptPart<'a>> {
    let _ = owner;
    match part {
        SessionTranscriptPart::Text(text) => Some(TranscriptPart::Text(text)),
        SessionTranscriptPart::Reasoning { visibility, text } => Some(TranscriptPart::Reasoning {
            visibility: *visibility,
            text,
        }),
        SessionTranscriptPart::ToolCall {
            call_id,
            canonical_name,
            exposed_name,
            observation,
            lineage,
        } => Some(TranscriptPart::Call {
            call_id: call_id.to_string(),
            canonical: canonical_name.as_str(),
            exposed: exposed_name.as_str(),
            observation,
            lineage,
        }),
        SessionTranscriptPart::ToolResult {
            call_id,
            observation,
            ..
        } => Some(TranscriptPart::Result {
            call_id: call_id.to_string(),
            succeeded: observation.succeeded(),
            preview: observation.preview(),
        }),
        SessionTranscriptPart::Compaction => Some(TranscriptPart::Compaction),
        SessionTranscriptPart::Image {
            media_type,
            byte_len,
            dimensions,
        } => Some(TranscriptPart::Image(crate::hosted::sessions::image_chip(
            media_type,
            *byte_len,
            *dimensions,
        ))),
        _ => None,
    }
}
