//! Deterministic checkpoint and commit identities.

use crate::{AgentError, AgentErrorKind, CheckpointId};
use plakous_model::{
    ContentBlock, ConversationItem, Digest, DigestDomain, HistorySegmentKind, RunId,
};
pub(in crate::runtime) fn history_segment_kind(items: &[ConversationItem]) -> HistorySegmentKind {
    let mut reasoning_replay = false;
    let mut compaction = false;
    for block in items.iter().flat_map(ConversationItem::blocks) {
        match block {
            ContentBlock::ToolCall(_) | ContentBlock::ToolResult(_) => {
                return HistorySegmentKind::ToolExchange;
            }
            ContentBlock::Reasoning(_) | ContentBlock::Opaque(_) => reasoning_replay = true,
            ContentBlock::Compaction(_) => compaction = true,
            _ => {}
        }
    }
    if compaction {
        HistorySegmentKind::Compaction
    } else if reasoning_replay {
        HistorySegmentKind::ReasoningReplay
    } else {
        HistorySegmentKind::Conversation
    }
}

pub(in crate::runtime) fn deterministic_checkpoint_id(
    run_id: RunId,
    sequence: u64,
) -> Result<CheckpointId, AgentError> {
    let digest = Digest::sha256(
        DigestDomain::ProviderOperation,
        3,
        &[
            b"plakous-agent/in-memory-checkpoint-id",
            run_id.as_uuid().as_bytes(),
            &sequence.to_be_bytes(),
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "in-memory checkpoint identity could not be derived",
        )
    })?;
    let bytes = crate::derived_id::bytes(digest);
    CheckpointId::try_from(uuid::Uuid::from_bytes(bytes))
        .map_err(|error| AgentError::from_identity(&error))
}
