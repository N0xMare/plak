//! Committed canonical history items as typed presentation parts, for a host
//! that shows one session's transcript.

use super::{CallId, ToolName, fmt};
use plakous_agent::internal::facade_support::{
    history_tool_call_observation, history_tool_result_observation,
};
use plakous_agent::{ToolCallObservation, ToolCallerLineageView, ToolResultObservation};
use plakous_model::{Actor, ContentBlock, ConversationItem, Provenance, ReasoningVisibility};

/// One committed conversation item as presentation parts.
#[derive(Clone, Eq, PartialEq)]
pub struct SessionTranscriptItem {
    position: u64,
    actor: Actor,
    provenance: Provenance,
    parts: Vec<SessionTranscriptPart>,
}

impl SessionTranscriptItem {
    /// Returns the item's zero-based position in the canonical history read,
    /// not its index in this bounded tail. Reopening or sliding the tail over
    /// unchanged history preserves this position; a history rewrite may rekey it.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }

    /// Returns the responsible actor.
    #[must_use]
    pub const fn actor(&self) -> Actor {
        self.actor
    }

    /// True when the harness authored this item rather than the operator.
    #[must_use]
    pub const fn is_harness_authored(&self) -> bool {
        matches!(self.actor, Actor::User) && matches!(self.provenance, Provenance::Instruction)
    }

    /// Returns the item's parts in canonical block order.
    #[must_use]
    pub fn parts(&self) -> &[SessionTranscriptPart] {
        &self.parts
    }
}

impl fmt::Debug for SessionTranscriptItem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionTranscriptItem")
            .field("position", &self.position)
            .field("actor", &self.actor)
            .field("provenance", &self.provenance)
            .field("parts", &self.parts)
            .finish()
    }
}

/// One presentation part of a committed item. Inline images become
/// [`SessionTranscriptPart::Image`] metadata; referenced images, documents,
/// audio, citation and opaque blocks have no part.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum SessionTranscriptPart {
    /// Text or refusal text.
    Text(String),
    /// Reasoning that carries display text, with the visibility its block
    /// declared; the reader decides whether that visibility is shown.
    Reasoning {
        /// Declared visibility of the block.
        visibility: ReasoningVisibility,
        /// The block's display text.
        text: String,
    },
    /// A tool call and the observation its live start event carried.
    ToolCall {
        /// Canonical call id.
        call_id: CallId,
        /// Canonical executable name; classification follows it.
        canonical_name: ToolName,
        /// Exact name the model called; the call is labelled by it.
        exposed_name: ToolName,
        /// Bounded, redacted subject and argument preview.
        observation: ToolCallObservation,
        /// Redaction-safe caller class and cell identity from canonical history.
        lineage: ToolCallerLineageView,
    },
    /// A tool result and the observation its live completion event carried.
    ToolResult {
        /// The call this result answers.
        call_id: CallId,
        /// Success, the bounded redacted result preview, and an await
        /// receipt's subject when the result is one.
        observation: ToolResultObservation,
        /// Redaction-safe caller class and cell identity from canonical history.
        lineage: ToolCallerLineageView,
    },
    /// A committed compaction marker.
    Compaction,
    /// An inline image a user message carried: its media type, raw size and,
    /// when its header states them, its dimensions. The bytes stay in history.
    Image {
        /// Declared media type, such as `image/png`.
        media_type: String,
        /// Raw encoded size in bytes.
        byte_len: usize,
        /// Width and height in pixels from the image header.
        dimensions: Option<(u32, u32)>,
    },
}

impl fmt::Debug for SessionTranscriptPart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(_) => formatter.write_str("Text(<redacted>)"),
            Self::Reasoning { visibility, .. } => formatter
                .debug_struct("Reasoning")
                .field("visibility", visibility)
                .finish_non_exhaustive(),
            Self::ToolCall {
                call_id,
                canonical_name,
                exposed_name,
                ..
            } => formatter
                .debug_struct("ToolCall")
                .field("call_id", call_id)
                .field("canonical_name", canonical_name)
                .field("exposed_name", exposed_name)
                .finish_non_exhaustive(),
            Self::ToolResult { call_id, .. } => formatter
                .debug_struct("ToolResult")
                .field("call_id", call_id)
                .finish_non_exhaustive(),
            Self::Compaction => formatter.write_str("Compaction"),
            Self::Image {
                media_type,
                byte_len,
                dimensions,
            } => formatter
                .debug_struct("Image")
                .field("media_type", media_type)
                .field("byte_len", byte_len)
                .field("dimensions", dimensions)
                .finish(),
        }
    }
}

fn project_item(item: &ConversationItem, position: u64) -> SessionTranscriptItem {
    let parts = item
        .blocks()
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(block) => Some(SessionTranscriptPart::Text(block.text().to_owned())),
            ContentBlock::Refusal(block) => {
                Some(SessionTranscriptPart::Text(block.text().to_owned()))
            }
            ContentBlock::Reasoning(block) => {
                block.text().map(|text| SessionTranscriptPart::Reasoning {
                    visibility: block.visibility(),
                    text: text.to_owned(),
                })
            }
            ContentBlock::ToolCall(call) => Some(SessionTranscriptPart::ToolCall {
                call_id: call.call_id(),
                canonical_name: call.canonical_name().clone(),
                exposed_name: call.exposed_name().clone(),
                observation: history_tool_call_observation(call),
                lineage: ToolCallerLineageView::from_lineage(call.correlation().caller_lineage()),
            }),
            ContentBlock::ToolResult(result) => Some(SessionTranscriptPart::ToolResult {
                call_id: result.call_id(),
                observation: history_tool_result_observation(result, item.presentation_subject()),
                lineage: ToolCallerLineageView::from_lineage(result.correlation().caller_lineage()),
            }),
            ContentBlock::Compaction(_) => Some(SessionTranscriptPart::Compaction),
            ContentBlock::Image(image) => {
                image
                    .source()
                    .as_bytes()
                    .map(|bytes| SessionTranscriptPart::Image {
                        media_type: image.media_type().to_owned(),
                        byte_len: bytes.len(),
                        dimensions: plakous_tools::sniff_image(bytes)
                            .ok()
                            .and_then(|header| header.dimensions()),
                    })
            }
            _ => None,
        })
        .collect();
    SessionTranscriptItem {
        position,
        actor: item.actor(),
        provenance: item.provenance(),
        parts,
    }
}

/// Projects exactly `items` as the transcript projects them.
pub(super) fn project_items(
    items: &[ConversationItem],
    first_ordinal: u64,
) -> Vec<SessionTranscriptItem> {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| project_item(item, first_ordinal.saturating_add(index as u64)))
        .collect()
}

#[cfg(test)]
mod tests;
