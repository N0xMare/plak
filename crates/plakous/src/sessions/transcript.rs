//! Committed canonical history items as typed presentation parts, for a host
//! that shows one session's transcript.

use super::{CallId, ToolName, fmt};
use plakous_agent::internal::RuntimeOperationLedger;
use plakous_agent::internal::facade_support::{
    history_composition_calls, history_composition_child_owners, history_nested_tools,
    history_tool_call_observation, history_tool_result_observation,
};
use plakous_agent::{ToolCallObservation, ToolCallerLineageView, ToolResultObservation};
use plakous_model::{
    Actor, ContentBlock, ConversationItem, Provenance, ReasoningVisibility, ToolCallerLineage,
};
use std::collections::{HashMap, HashSet};

const MAX_COMPOSITION_RECORDS: usize = 2048;
type CompositionChildOwners = HashMap<(CallId, u64), CallId>;

/// One committed conversation item as presentation parts.
#[derive(Clone, Eq, PartialEq)]
pub struct SessionTranscriptItem {
    position: u64,
    part_offset: u32,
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

    /// Returns the first presentation-part ordinal of this fragment. Synthetic
    /// effect-backed fragments share their owning canonical item's position
    /// and have disjoint, increasing part ranges reserved from durable child
    /// bindings, including children omitted by the read's decode budget.
    #[must_use]
    pub const fn part_offset(&self) -> u32 {
        self.part_offset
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
            .field("part_offset", &self.part_offset)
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

fn project_item(
    item: &ConversationItem,
    child_owners: &CompositionChildOwners,
    position: u64,
) -> SessionTranscriptItem {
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
                lineage: history_lineage(
                    call.call_id(),
                    call.correlation().caller_lineage(),
                    child_owners,
                ),
            }),
            ContentBlock::ToolResult(result) => Some(SessionTranscriptPart::ToolResult {
                call_id: result.call_id(),
                observation: history_tool_result_observation(result, item.presentation_subject()),
                lineage: history_lineage(
                    result.call_id(),
                    result.correlation().caller_lineage(),
                    child_owners,
                ),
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
        part_offset: 0,
        actor: item.actor(),
        provenance: item.provenance(),
        parts,
    }
}

fn history_lineage(
    call_id: CallId,
    lineage: &ToolCallerLineage,
    child_owners: &CompositionChildOwners,
) -> ToolCallerLineageView {
    let owner = match lineage {
        ToolCallerLineage::LocalProgrammatic {
            evaluation_operation_id,
            child_call_id,
            ..
        } if *child_call_id == call_id => child_owners
            .get(&(call_id, *evaluation_operation_id))
            .copied(),
        _ => None,
    };
    ToolCallerLineageView::from_lineage(lineage, owner)
}

fn inject_nested_items(
    items: Vec<SessionTranscriptItem>,
    ledger: &RuntimeOperationLedger,
) -> Vec<SessionTranscriptItem> {
    inject_nested_with_budget(items, ledger, 8 * 1_048_576)
}

fn nested_slots(ledger: &RuntimeOperationLedger) -> HashMap<CallId, Vec<(u32, CallId)>> {
    let mut slots: HashMap<CallId, Vec<(u32, CallId)>> = HashMap::new();
    for (call, _, owner, sequence) in
        history_composition_child_owners(ledger, MAX_COMPOSITION_RECORDS)
    {
        slots.entry(owner).or_default().push((sequence, call));
    }
    for calls in slots.values_mut() {
        calls.sort_unstable();
        calls.dedup();
    }
    slots
}

fn inject_nested_with_budget(
    items: Vec<SessionTranscriptItem>,
    ledger: &RuntimeOperationLedger,
    decode_bytes: usize,
) -> Vec<SessionTranscriptItem> {
    let slots = nested_slots(ledger);
    let mut present: HashSet<_> = items
        .iter()
        .flat_map(|item| &item.parts)
        .filter_map(|part| match part {
            SessionTranscriptPart::ToolCall { call_id, .. }
            | SessionTranscriptPart::ToolResult { call_id, .. } => Some(*call_id),
            _ => None,
        })
        .collect();
    let owners: HashSet<_> = items
        .iter()
        .flat_map(|item| &item.parts)
        .filter_map(|part| {
            let SessionTranscriptPart::ToolCall { call_id, .. } = part else {
                return None;
            };
            Some(*call_id)
        })
        .collect();
    let mut nested: HashMap<_, Vec<_>> = HashMap::new();
    for call in history_nested_tools(ledger, &owners, MAX_COMPOSITION_RECORDS, decode_bytes) {
        if present.insert(call.call_id) {
            nested.entry(call.owner).or_default().push(call);
        }
    }
    let mut expanded = Vec::new();
    for item in items {
        let position = item.position;
        let mut parts = Vec::new();
        let mut offset = 0_u32;
        for part in item.parts {
            let reservation = if let SessionTranscriptPart::ToolCall { call_id, .. } = &part {
                slots.get(call_id).map(|slots| (*call_id, slots))
            } else {
                None
            };
            parts.push(part);
            if let Some((owner, slots)) = reservation {
                let next = offset
                    .saturating_add(u32::try_from(parts.len()).unwrap_or(u32::MAX))
                    .saturating_add(1);
                expanded.push(SessionTranscriptItem {
                    position,
                    part_offset: offset,
                    actor: item.actor,
                    provenance: item.provenance,
                    parts: std::mem::take(&mut parts),
                });
                for call in nested.remove(&owner).unwrap_or_default() {
                    let rank = slots
                        .binary_search(&(call.sequence, call.call_id))
                        .unwrap_or(slots.len());
                    expanded.push(SessionTranscriptItem {
                        position,
                        part_offset: next.saturating_add(
                            u32::try_from(rank).unwrap_or(u32::MAX).saturating_mul(3),
                        ),
                        actor: Actor::Tool,
                        provenance: Provenance::ToolExecution,
                        parts: vec![
                            SessionTranscriptPart::ToolCall {
                                call_id: call.call_id,
                                canonical_name: call.canonical_name,
                                exposed_name: call.exposed_name,
                                observation: call.call,
                                lineage: call.lineage.clone(),
                            },
                            SessionTranscriptPart::ToolResult {
                                call_id: call.call_id,
                                observation: call.result,
                                lineage: call.lineage,
                            },
                        ],
                    });
                }
                // Reserve slots for every proven child binding, not only
                // effects that survived this read's window-wide byte budget.
                offset = next.saturating_add(
                    u32::try_from(slots.len())
                        .unwrap_or(u32::MAX)
                        .saturating_mul(3),
                );
            }
        }
        if !parts.is_empty() {
            expanded.push(SessionTranscriptItem {
                position,
                part_offset: offset,
                actor: item.actor,
                provenance: item.provenance,
                parts,
            });
        }
    }
    expanded
}

fn composition_child_owners(ledger: &RuntimeOperationLedger) -> CompositionChildOwners {
    history_composition_child_owners(ledger, MAX_COMPOSITION_RECORDS)
        .into_iter()
        .map(|(child, evaluation, owner, _)| ((child, evaluation), owner))
        .collect()
}

/// Rewrites the lineage of every Code Cell marker or continuation in `items`
/// and returns the composition bindings it applied.
fn mark_composition(
    items: &mut [SessionTranscriptItem],
    ledger: &RuntimeOperationLedger,
) -> HashMap<CallId, CallId> {
    // The ledger scan is bounded independently of the history window; nested
    // ownership uses indexed lookups even if its evaluation is older than it.
    let mut bindings: HashMap<_, _> = history_composition_calls(ledger, MAX_COMPOSITION_RECORDS)
        .into_iter()
        .collect();
    let mut cells = HashMap::new();
    for part in items.iter().flat_map(|item| &item.parts) {
        if let SessionTranscriptPart::ToolCall { lineage, .. }
        | SessionTranscriptPart::ToolResult { lineage, .. } = part
            && let (Some(owner), Some(cell)) = (lineage.parent_call_id(), lineage.cell_id())
        {
            cells.insert(owner, cell.to_owned());
            bindings.entry(owner).or_insert(owner);
        }
    }
    for part in items.iter_mut().flat_map(|item| &mut item.parts) {
        if let SessionTranscriptPart::ToolCall {
            call_id, lineage, ..
        }
        | SessionTranscriptPart::ToolResult {
            call_id, lineage, ..
        } = part
            && let Some(owner) = bindings.get(call_id)
        {
            *lineage = ToolCallerLineageView::local_composition_marker(
                cells.get(owner).map(String::as_str),
            );
        }
    }
    bindings
}

/// Projects exactly `items` as presentation parts, with their nested Code
/// Cell items and composition markers.
pub(super) fn project_items(
    items: &[ConversationItem],
    ledger: &RuntimeOperationLedger,
    first_ordinal: u64,
) -> Vec<SessionTranscriptItem> {
    let child_owners = composition_child_owners(ledger);
    let projected = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            project_item(
                item,
                &child_owners,
                first_ordinal.saturating_add(index as u64),
            )
        })
        .collect();
    let mut projected = inject_nested_items(projected, ledger);
    mark_composition(&mut projected, ledger);
    projected
}

#[cfg(test)]
mod tests;
