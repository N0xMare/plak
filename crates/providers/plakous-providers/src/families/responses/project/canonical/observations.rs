//! Sparse provider coordinates map directly to contiguous model locations.

use super::{
    BTreeMap, BlockStart, BlockStarted, ContentBlock, ModelEvent, ObservationItemKind,
    ReasoningBlock, ReasoningVisibility, ResponsesCanonicalObservationProjector,
    ResponsesCanonicalProjectError, ToolCallBlock, ToolCallState, ToolExecutionOwner, Value,
};
use ResponsesCanonicalProjectError::{InvalidTerminal, ResourceLimit};
use plakous_model::{
    BlockCompleted, EntryId, OutputLocation, ReasoningDelta, TextDelta, ToolInputDelta,
};

type Result<T> = std::result::Result<T, ResponsesCanonicalProjectError>;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum BlockKey {
    Part(u32),
    ReasoningContent(u32),
}

pub(super) struct ObservedItem {
    pub index: u32,
    pub entry_id: EntryId,
    pub provider_id: Option<String>,
    pub remote_call_id: Option<String>,
    pub kind: ObservationItemKind,
    pub blocks: BTreeMap<BlockKey, Block>,
    pub done: bool,
}

pub(super) struct Block {
    pub location: OutputLocation,
    pub kind: BlockKind,
    pub text: String,
    pub complete: bool,
}

pub(super) enum BlockKind {
    Text,
    Refusal,
    Reasoning(ReasoningVisibility),
    Tool(Box<BlockStart>),
    Complete,
}

pub(super) enum Delta {
    Text,
    Reasoning(ReasoningVisibility),
    Function,
    Custom,
}

impl Block {
    fn complete(&mut self, emit: bool, output: &mut Vec<ModelEvent>) {
        if !self.complete && emit {
            output.push(ModelEvent::BlockCompleted(BlockCompleted::new(
                self.location,
            )));
        }
        self.complete = true;
    }
}

impl ResponsesCanonicalObservationProjector {
    pub(super) fn reserve_bytes(&mut self, bytes: usize) -> Result<()> {
        self.replace_bytes(0, bytes)
    }

    fn replace_bytes(&mut self, previous: usize, next: usize) -> Result<()> {
        self.accumulated_bytes = self
            .accumulated_bytes
            .checked_sub(previous)
            .and_then(|size| size.checked_add(next))
            .filter(|size| *size <= self.data.limits.max_accumulated_bytes)
            .ok_or(ResourceLimit("projected bytes"))?;
        Ok(())
    }

    pub(super) fn item(&self, index: u32) -> Result<&ObservedItem> {
        self.items
            .get(&index)
            .ok_or(InvalidTerminal("unknown output item"))
    }

    pub(super) fn block(&mut self, index: u32, key: BlockKey) -> Result<&mut Block> {
        self.items
            .get_mut(&index)
            .and_then(|item| item.blocks.get_mut(&key))
            .ok_or(InvalidTerminal("unknown output block"))
    }

    pub(super) fn insert_block(
        &mut self,
        index: u32,
        key: BlockKey,
        kind: BlockKind,
    ) -> Result<OutputLocation> {
        if self.blocks_seen >= self.data.limits.max_blocks {
            return Err(ResourceLimit("canonical output blocks"));
        }
        let item = self
            .items
            .get_mut(&index)
            .ok_or(InvalidTerminal("unknown output item"))?;
        let block =
            u32::try_from(item.blocks.len()).map_err(|_| ResourceLimit("canonical block index"))?;
        let location = OutputLocation::new(item.index, block);
        let std::collections::btree_map::Entry::Vacant(slot) = item.blocks.entry(key) else {
            return Err(InvalidTerminal("output block added twice"));
        };
        slot.insert(Block {
            location,
            complete: matches!(kind, BlockKind::Complete),
            kind,
            text: String::new(),
        });
        self.blocks_seen += 1;
        Ok(location)
    }

    pub(super) fn start_block(
        &mut self,
        index: u32,
        key: BlockKey,
        start: BlockStart,
        emit: bool,
        output: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let kind = match &start {
            BlockStart::Text { .. } => BlockKind::Text,
            BlockStart::Refusal => BlockKind::Refusal,
            BlockStart::Reasoning { visibility, .. } => BlockKind::Reasoning(*visibility),
            BlockStart::ToolCall { .. } => BlockKind::Tool(Box::new(start.clone())),
            BlockStart::Complete(_) => BlockKind::Complete,
            _ => return Err(InvalidTerminal("unsupported observation block")),
        };
        let location = self.insert_block(index, key, kind)?;
        if emit {
            output.push(ModelEvent::BlockStarted(BlockStarted::new(
                self.item(index)?.entry_id,
                location,
                start,
            )));
        }
        Ok(())
    }

    pub(super) fn append(
        &mut self,
        index: u32,
        key: BlockKey,
        kind: Delta,
        delta: &str,
        output: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        if let Delta::Reasoning(visibility) = kind
            && !self.item(index)?.blocks.contains_key(&key)
        {
            self.start_block(
                index,
                key,
                BlockStart::Reasoning {
                    visibility,
                    replay: None,
                },
                true,
                output,
            )?;
        }
        self.reserve_bytes(delta.len())?;
        let block = self.block(index, key)?;
        if block.complete {
            return Err(InvalidTerminal("delta after block completion"));
        }
        let at = block.location;
        let bytes = delta.as_bytes();
        match (kind, &block.kind) {
            (Delta::Text, BlockKind::Text | BlockKind::Refusal) => {
                output.push(ModelEvent::TextDelta(TextDelta::new(at, bytes)));
            }
            (Delta::Reasoning(expected), BlockKind::Reasoning(actual)) if expected == *actual => {
                output.push(ModelEvent::ReasoningDelta(ReasoningDelta::new(at, bytes)));
            }
            (Delta::Function, BlockKind::Tool(_)) => {
                output.push(ModelEvent::ToolInputDelta(ToolInputDelta::new(at, bytes)));
            }
            (Delta::Custom, BlockKind::Tool(_)) => {}
            _ => return Err(InvalidTerminal("delta targeted the wrong block")),
        }
        block.text.push_str(delta);
        Ok(())
    }

    pub(super) fn finish_text(
        &mut self,
        index: u32,
        part: u32,
        text: bool,
        expected: &str,
        output: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let block = self.block(index, BlockKey::Part(part))?;
        if !matches!(
            (text, &block.kind),
            (true, BlockKind::Text) | (false, BlockKind::Refusal)
        ) || block.text != expected
        {
            return Err(InvalidTerminal(
                "message completion differs from delivered deltas",
            ));
        }
        block.complete(true, output);
        Ok(())
    }

    pub(super) fn finish_reasoning(
        &mut self,
        index: u32,
        key: BlockKey,
        visibility: ReasoningVisibility,
        text: &str,
        output: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        if !self.item(index)?.blocks.contains_key(&key) {
            self.reserve_bytes(text.len())?;
            let block = ReasoningBlock::new(visibility, Some(text.to_owned()), None)?;
            self.start_block(
                index,
                key,
                BlockStart::Complete(ContentBlock::Reasoning(block)),
                true,
                output,
            )?;
            let stored = self.block(index, key)?;
            stored.kind = BlockKind::Reasoning(visibility);
            stored.text.push_str(text);
            stored.complete = true;
            return Ok(());
        }
        let block = self.block(index, key)?;
        let matches_kind = matches!(block.kind, BlockKind::Reasoning(v) if v == visibility);
        if !matches_kind || block.text != text {
            return Err(InvalidTerminal(
                "complete reasoning summary disagrees with deltas",
            ));
        }
        block.complete(true, output);
        Ok(())
    }

    pub(super) fn finish_arguments(
        &mut self,
        index: u32,
        args: &str,
        emit: bool,
        output: &mut Vec<ModelEvent>,
    ) -> Result<()> {
        let seed = if emit && args.is_empty() { "{}" } else { args };
        let block = self.block(index, BlockKey::Part(0))?;
        if !matches!(block.kind, BlockKind::Tool(_)) {
            return Err(InvalidTerminal("tool done targeted a non-tool block"));
        }
        let previous = block.text.len();
        // Keep equivalent streamed JSON verbatim. Only seed absent deltas on the wire.
        if block.text != seed
            && !matches!((serde_json::from_str::<Value>(&block.text), serde_json::from_str::<Value>(seed)), (Ok(a), Ok(b)) if a == b)
        {
            if block.complete {
                return Err(InvalidTerminal("tool done changed after completion"));
            }
            self.replace_bytes(previous, seed.len())?;
            let block = self.block(index, BlockKey::Part(0))?;
            seed.clone_into(&mut block.text);
            if previous == 0 && emit {
                output.push(ModelEvent::ToolInputDelta(ToolInputDelta::new(
                    block.location,
                    seed.as_bytes(),
                )));
            }
        }
        self.block(index, BlockKey::Part(0))?.complete(emit, output);
        Ok(())
    }

    pub(super) fn finish_custom(&mut self, index: u32, output: &mut Vec<ModelEvent>) -> Result<()> {
        let entry = self.item(index)?.entry_id;
        let block = self.block(index, BlockKey::Part(0))?;
        let BlockKind::Tool(start) = &block.kind else {
            return Err(InvalidTerminal("missing custom tool"));
        };
        let BlockStart::ToolCall {
            call_id,
            tool,
            owner,
            correlation,
            ..
        } = start.as_ref()
        else {
            return Err(InvalidTerminal("missing tool identity"));
        };
        let state = if matches!(owner, ToolExecutionOwner::ProviderHosted { .. }) {
            ToolCallState::Pending
        } else {
            ToolCallState::Requested
        };
        let call = ToolCallBlock::new(
            *call_id,
            tool.clone(),
            owner.clone(),
            state,
            correlation.clone(),
            block.text.clone(),
        )?;
        output.push(ModelEvent::BlockStarted(BlockStarted::new(
            entry,
            block.location,
            BlockStart::Complete(ContentBlock::ToolCall(call)),
        )));
        Ok(())
    }
}
