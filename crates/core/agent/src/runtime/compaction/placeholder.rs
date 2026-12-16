//! Offline replacement of tool-result bodies with placeholders.
//!
//! Two passes use it. [`PlaceholderPass::Observation`] is Stage 1 of every
//! automatic compaction: at the trigger, before any paid rung, it masks cold
//! tool outputs across the whole history and stops there when that lands
//! occupancy at or below [`OBSERVATION_MASK_TARGET_PERCENT`] of the trigger.
//! It fires only at that batched boundary, never per tool call, so the prompt
//! cache prefix breaks at most once per compaction. [`PlaceholderPass::Rescue`]
//! is the last rung below the provider-native facet and the semantic fold: the
//! single-turn shape where the latest user intent and its whole causal tail are
//! the entire session.
//!
//! The transformation is deterministic and offline: no model call, no paid
//! dispatch. Oldest completed tool results lose their bodies first; each
//! call-and-result group stays whole and paired, and only the result body is
//! replaced by a bounded placeholder naming the tool, the arguments, the call
//! id, the original size in bytes and how to read the original back. A
//! placeholder-only pass never changes user intent, assistant text or committed
//! compaction outputs. Native reasoning invalidated by the rewritten prefix is
//! omitted, never flattened into text.
//! An explicitly authorized portable pass also records replay loss with a
//! steering note and the full source range. The history's sole compaction
//! segment records the pass, rather than leaving a silent deletion.

use crate::runtime::compaction::record::compaction_uuid;
use crate::runtime::driver::turn_position::summarized_turns;
use crate::{AgentError, AgentErrorKind, SessionWorkflowId};
use plakous_model::{
    Actor, CallId, CanonicalHistory, CompactionBlock, ContentBlock, ConversationItem, EntryId,
    HistorySegment, HistorySegmentKind, PLACEHOLDER_NOTICE_LINE, Provenance, SemanticCompactionCut,
    SummarizedTurns, TextBlock, ToolCallBlock, ToolCallState, ToolExecutionOwner, ToolName,
    ToolResultBlock, ToolResultKind, ToolResultPart,
};
use plakous_tools::{EDIT_CAPABILITY_NAME, READ_CAPABILITY_NAME, WRITE_CAPABILITY_NAME};
use std::collections::BTreeMap;
use std::fmt::Write as _;

pub(in crate::runtime) use plakous_model::REPLACED_TOOL_RESULT_MARKER;

/// Stage 1's floor for results other than superseded reads.
pub(in crate::runtime) const OBSERVATION_MASK_MIN_BYTES: u64 = 1024;

/// Stage 1 keeps this many newest tool results whole, whatever their size:
/// the model's immediate working set.
pub(in crate::runtime) const OBSERVATION_HOT_TAIL_RESULTS: usize = 10;

/// Stage 1 masks oldest first until occupancy is at or below this percent of
/// the compaction trigger; a pass that cannot get there escalates to Stage 2.
/// The headroom it leaves is what keeps the next pass a batch away.
pub(in crate::runtime) const OBSERVATION_MASK_TARGET_PERCENT: u64 = 75;

/// Which placeholder pass built a successor. Each selects its results
/// differently, and a receipt replays the one that matches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum PlaceholderPass {
    /// Stage 1: cold observations anywhere in history, oldest first.
    Observation,
    /// Replay only: earlier receipts skipped every result below the size floor.
    SizeOnlyObservation,
    /// The last rung: the current turn's consumed results, with a harness note.
    Rescue,
}

impl PlaceholderPass {
    /// This pass's candidates, oldest first.
    pub(in crate::runtime) fn candidates(
        self,
        history: &CanonicalHistory,
    ) -> Vec<PlaceholderCandidate> {
        match self {
            Self::Observation => collect_observation_candidates(history),
            Self::SizeOnlyObservation => {
                collect_from(history, 0, current_round_batch(history), self)
            }
            Self::Rescue => collect_placeholder_candidates(history),
        }
    }

    /// The successor replacing this pass's first `count` candidates.
    pub(in crate::runtime) fn successor(
        self,
        history: &CanonicalHistory,
        candidates: &[PlaceholderCandidate],
        count: usize,
        workflow_id: SessionWorkflowId,
    ) -> Result<PlaceholderSuccessor, AgentError> {
        pass_successor(history, candidates, count, workflow_id, self)
    }

    pub(in crate::runtime) fn project(
        self,
        source: &CanonicalHistory,
        input: &CanonicalHistory,
        candidates: &[PlaceholderCandidate],
        count: usize,
        workflow_id: SessionWorkflowId,
    ) -> Result<PlaceholderSuccessor, AgentError> {
        if count == 0 {
            replay_omission_successor(source, input, workflow_id)
        } else if input.identity() != source.identity() {
            portable_placeholder_successor(source, input, candidates, count, workflow_id)
        } else {
            self.successor(input, candidates, count, workflow_id)
        }
    }
}

/// The occupancy Stage 1 must reach for `trigger`.
pub(in crate::runtime) const fn observation_mask_target(trigger: u64) -> u64 {
    trigger / 100 * OBSERVATION_MASK_TARGET_PERCENT
        + trigger % 100 * OBSERVATION_MASK_TARGET_PERCENT / 100
}

/// One completed tool result whose body may be replaced, in history order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::runtime) struct PlaceholderCandidate {
    segment_index: usize,
    item_index: usize,
    block_index: usize,
    call_id: CallId,
    tool: Option<ToolName>,
    /// The call's arguments exactly as the model sent them, bounded.
    ///
    /// A placeholder naming only the tool is not enough to act on: after
    /// twenty reads, `read_file` identifies nothing. The model needs the
    /// arguments it wrote — the path, the offset, the limit, the command — to
    /// know which result went and to reissue the same call.
    arguments: Option<String>,
    bytes: u64,
    /// Whether Stage 1 selected it, which picks the placeholder wording.
    observation: bool,
}

impl PlaceholderCandidate {
    /// Returns the segment position of the group this candidate belongs to.
    pub(in crate::runtime) const fn segment_index(&self) -> usize {
        self.segment_index
    }
}

/// The exact successor of one placeholders pass, with its selection evidence.
pub(in crate::runtime) struct PlaceholderSuccessor {
    pub(in crate::runtime) history: CanonicalHistory,
    pub(in crate::runtime) notice: HistorySegment,
    pub(in crate::runtime) selected_start: u32,
    pub(in crate::runtime) selected_end: u32,
    pub(in crate::runtime) replaced_results: u32,
    pub(in crate::runtime) replaced_bytes: u64,
}

fn tool_result_part_bytes(part: &ToolResultPart) -> u64 {
    match part {
        ToolResultPart::Text(text) => u64::try_from(text.text().len()).unwrap_or(u64::MAX),
        other => serde_json::to_vec(other)
            .map_or(0, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
    }
}

fn tool_result_bytes(result: &ToolResultBlock) -> u64 {
    result
        .parts()
        .iter()
        .map(tool_result_part_bytes)
        .fold(0, u64::saturating_add)
}

fn already_replaced(result: &ToolResultBlock) -> bool {
    matches!(
        result.parts(),
        [ToolResultPart::Text(text)] if text.text().starts_with(REPLACED_TOOL_RESULT_MARKER)
    )
}

pub(super) fn latest_intent(history: &CanonicalHistory) -> Option<usize> {
    history
        .segments()
        .iter()
        .enumerate()
        .filter_map(|(i, segment)| super::continuation::is_user_intent(segment).then_some(i))
        .last()
}

/// The newest complete tool exchange while no model round has answered it:
/// the batch the model just received.
///
/// Its results are what the current round asked for, so they are exactly the
/// ones the model is about to use. Replacing them guarantees the loss the rung
/// exists to avoid, and the admission path already clips an overflowing batch
/// before the fence ever runs. Once a later model round has answered it (the
/// turn's final reply, seen at the idle fence) the batch is consumed like any
/// older one, and it is the only body that idle fence can replace.
pub(super) fn current_round_batch(history: &CanonicalHistory) -> Option<usize> {
    let mut newest = None;
    for (index, segment) in history.segments().iter().enumerate() {
        if segment.kind() == HistorySegmentKind::ToolExchange {
            newest = Some(index);
        }
        if matches!(
            segment.kind(),
            HistorySegmentKind::Conversation | HistorySegmentKind::ReasoningReplay
        ) && segment
            .items()
            .iter()
            .any(|item| item.actor() == Actor::Assistant)
        {
            newest = None;
        }
    }
    newest
}

/// Collects replaceable tool-result bodies of the current turn, oldest first.
///
/// Results already replaced are skipped so repeated passes make progress, and
/// compaction segments are never entered.
pub(in crate::runtime) fn collect_placeholder_candidates(
    history: &CanonicalHistory,
) -> Vec<PlaceholderCandidate> {
    collect_from(
        history,
        latest_intent(history).unwrap_or(0),
        current_round_batch(history),
        PlaceholderPass::Rescue,
    )
}

/// Only cold text that shrinks when replaced. The warm tail can supersede
/// older reads without becoming eligible itself.
pub(in crate::runtime) fn collect_observation_candidates(
    history: &CanonicalHistory,
) -> Vec<PlaceholderCandidate> {
    collect_from(
        history,
        0,
        current_round_batch(history),
        PlaceholderPass::Observation,
    )
}

/// Scan backwards. Keep maximal pages per exact path, never a union of
/// partially overlapping reads. A successful mutation covers every page.
fn superseded_read<'a>(
    later: &mut BTreeMap<&'a str, BTreeMap<u64, u64>>,
    call: &'a ToolCallBlock,
    result: &ToolResultBlock,
) -> bool {
    if result.kind() != ToolResultKind::Success
        || call.state() != ToolCallState::Completed
        || call.owner() != &ToolExecutionOwner::Local
    {
        return false;
    }
    let Some(args) = call.arguments() else {
        return false;
    };
    let Some(path) = args
        .get("path")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    match call.canonical_name().as_str() {
        EDIT_CAPABILITY_NAME | WRITE_CAPABILITY_NAME => {
            later.insert(path, BTreeMap::from([(1, u64::MAX)]));
            return false;
        }
        READ_CAPABILITY_NAME => {}
        _ => return false,
    }
    let line = |key: &str, default| match args.get(key) {
        Some(value) => value.as_u64().filter(|n| *n > 0),
        None => Some(default),
    };
    let (Some(start), Some(limit)) = (line("offset", 1), line("limit", 2000)) else {
        return false;
    };
    let Some(mut end) = start.checked_add(limit.min(2000) - 1) else {
        return false;
    };
    // The file pack and observation budget can cut a page before its line
    // limit. Recognize both V2's trailing continuation line and V1's JSON
    // WorkspaceFileReadResult payload.
    if let [ToolResultPart::Text(text)] = result.parts() {
        let raw = text.text();
        if let Some(note) = raw.lines().next_back()
            && let Some(note) = note.strip_suffix(" to continue.]")
        {
            if note.starts_with("[Use offset=") {
                return false;
            }
            if let Some((range, next)) = note
                .strip_prefix("[Showing lines ")
                .and_then(|s| s.split_once(". Use offset="))
                && let Ok(next) = next.parse::<u64>()
                && next > start
                && range == format!("{start}-{}", next - 1)
            {
                end = end.min(next - 1);
            }
        } else if raw.starts_with('{')
            && let Ok(serde_json::Value::Object(obj)) =
                serde_json::from_str::<serde_json::Value>(raw)
            && let Some(lines) = obj.get("lines").and_then(serde_json::Value::as_u64)
            && let Some(eof) = obj.get("eof").and_then(serde_json::Value::as_bool)
        {
            if obj.get("offset").and_then(serde_json::Value::as_u64) != Some(start) {
                return false;
            }
            if !eof {
                if lines == 0 {
                    return false;
                }
                end = end.min(start.saturating_add(lines - 1));
            }
        }
    }
    let pages = later.entry(path).or_default();
    if pages
        .range(..=start)
        .next_back()
        .is_some_and(|(_, last)| *last >= end)
    {
        return true;
    }
    // Endpoints increase with starts, so one predecessor suffices above.
    while let Some((&first, &last)) = pages.range(start..).next() {
        if last > end {
            break;
        }
        pages.remove(&first);
    }
    pages.insert(start, end);
    false
}

/// Summary-only elision uses the sealed selection, not the current-turn
/// placeholder rung. The newest batch is already retained by the planner;
/// neither the prior summary nor a copied latest intent is selected here.
pub(super) fn collect_compaction_reduction_candidates(
    cut: &SemanticCompactionCut,
) -> Vec<PlaceholderCandidate> {
    let history = cut.summary_input().history();
    let selected: std::collections::BTreeSet<_> = cut
        .selected_segments()
        .iter()
        .map(|segment| segment.identity().identity_bytes())
        .collect();
    collect_from(history, 0, None, PlaceholderPass::Rescue)
        .into_iter()
        .filter(|candidate| {
            history
                .segments()
                .get(candidate.segment_index)
                .is_some_and(|segment| selected.contains(&segment.identity().identity_bytes()))
        })
        .collect()
}

fn collect_from(
    history: &CanonicalHistory,
    start: usize,
    spare: Option<usize>,
    pass: PlaceholderPass,
) -> Vec<PlaceholderCandidate> {
    let calls: BTreeMap<_, _> = history
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some((call.call_id(), call)),
            _ => None,
        })
        .collect();
    let observation = pass != PlaceholderPass::Rescue;
    let mut later = BTreeMap::new();
    let mut seen = 0;
    let mut candidates = Vec::new();
    let segments = history
        .segments()
        .iter()
        .enumerate()
        .skip(start)
        .collect::<Vec<_>>();
    for (segment_index, segment) in segments.into_iter().rev() {
        if segment.kind() == HistorySegmentKind::Compaction {
            continue;
        }
        for (item_index, item) in segment.items().iter().enumerate().rev() {
            for (block_index, block) in item.blocks().iter().enumerate().rev() {
                let ContentBlock::ToolResult(result) = block else {
                    continue;
                };
                seen += 1;
                if already_replaced(result)
                    || (observation
                        && !result
                            .parts()
                            .iter()
                            .all(|part| matches!(part, ToolResultPart::Text(_))))
                {
                    continue;
                }
                let call = calls.get(&result.call_id()).copied();
                let superseded = pass == PlaceholderPass::Observation
                    && call.is_some_and(|call| superseded_read(&mut later, call, result));
                if spare == Some(segment_index)
                    || (observation && seen <= OBSERVATION_HOT_TAIL_RESULTS)
                {
                    continue;
                }
                let bytes = tool_result_bytes(result);
                if observation && !superseded && bytes < OBSERVATION_MASK_MIN_BYTES {
                    continue;
                }
                let candidate = PlaceholderCandidate {
                    segment_index,
                    item_index,
                    block_index,
                    call_id: result.call_id(),
                    tool: call.map(|call| call.exposed_name().clone()),
                    arguments: call.map(|call| bounded_arguments(call.raw_arguments())),
                    bytes,
                    observation,
                };
                if !observation
                    || u64::try_from(placeholder_body(&candidate).len())
                        .is_ok_and(|size| size < bytes)
                {
                    candidates.push(candidate);
                }
            }
        }
    }
    candidates.reverse();
    candidates
}

/// The most argument text a placeholder will carry.
///
/// Long enough for a path plus an offset and a limit, or a shell command;
/// short enough that replacing a body never costs more than it saves.
const MAX_REPLACED_ARGUMENT_BYTES: usize = 512;

pub(super) fn bounded_arguments(arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.len() <= MAX_REPLACED_ARGUMENT_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_REPLACED_ARGUMENT_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

/// The bounded placeholder that replaces one tool-result body.
///
/// This is the only thing the model will see where the content used to be, so
/// it says, in the model's own vocabulary, exactly which call it stands for and
/// what to do about it. Live growth runs are why: a model
/// whose reads had been replaced wrote one invented line count for every file
/// rather than re-reading, and another spent 267 tool calls thrashing without
/// ever producing its answer. Naming the tool and the arguments as the model
/// sent them turns "something is missing" into "re-issue this exact call".
///
/// It must also be unmistakable as a placeholder. An empty or terse body reads
/// as a tool that returned nothing, which is a fact about the workspace; this
/// reads as a fact about the conversation.
///
/// Stage 1 adds where a host may keep the original: by call id, through
/// session history tools, which only some agents have. The rescue and summary
/// reduction wording is unchanged, so their receipts replay exactly.
fn placeholder_body(candidate: &PlaceholderCandidate) -> String {
    let (call_id, bytes) = (candidate.call_id, candidate.bytes);
    if candidate.observation && bytes < OBSERVATION_MASK_MIN_BYTES {
        // The paired call still carries the path and exact arguments.
        return format!(
            "{REPLACED_TOOL_RESULT_MARKER}\nSuperseded read. Recover by call_id: {call_id}"
        );
    }
    let tool = candidate.tool.as_ref().map_or("unknown", ToolName::as_str);
    let arguments = candidate
        .arguments
        .as_deref()
        .filter(|arguments| !arguments.is_empty())
        .unwrap_or("{}");
    if candidate.observation {
        return format!(
            "{REPLACED_TOOL_RESULT_MARKER}\n\
             This is not the tool's output. It was removed to fit the context window.\n\
             tool: {tool}\n\
             arguments: {arguments}\n\
             call_id: {call_id}\n\
             removed_bytes: {bytes}\n\
             Inspect the original by call_id if session history tools are available, or call \
             {tool} again with the same arguments. Do not guess what it said."
        );
    }
    format!(
        "{REPLACED_TOOL_RESULT_MARKER}\n\
         This is not the tool's output. The output of this call was removed from the \
         conversation to fit the context window; it is no longer available to you here.\n\
         tool: {tool}\n\
         arguments: {arguments}\n\
         call_id: {call_id}\n\
         removed_bytes: {bytes}\n\
         If you still need this content, call {tool} again with the same arguments. Do not \
         guess or reconstruct what it said."
    )
}

fn invalid(message: &'static str) -> AgentError {
    AgentError::new(AgentErrorKind::Internal, message)
}

/// Rewrites one tool result in place, keeping its call pairing intact.
fn replace_result_body(
    item: &ConversationItem,
    candidate: &PlaceholderCandidate,
) -> Result<ConversationItem, AgentError> {
    let mut blocks = item.blocks().to_vec();
    let block = blocks
        .get_mut(candidate.block_index)
        .ok_or_else(|| invalid("tool-result placeholders lost its exact block position"))?;
    let ContentBlock::ToolResult(result) = block else {
        return Err(invalid(
            "tool-result placeholders addressed a non-result block",
        ));
    };
    let replacement = ToolResultBlock::new(
        result.call_id(),
        result.owner().clone(),
        result.kind(),
        vec![ToolResultPart::Text(
            TextBlock::new(placeholder_body(candidate), None)
                .map_err(|_| invalid("replaced tool-result placeholder is invalid"))?,
        )],
        result.correlation().clone(),
    )
    .map_err(|_| invalid("replaced tool result is invalid"))?;
    *block = ContentBlock::ToolResult(replacement);
    let subject = item.presentation_subject().map(str::to_owned);
    ConversationItem::new(item.id(), item.actor(), blocks, item.provenance())
        .map(|built| built.with_presentation_subject(subject.as_deref()))
        .map_err(|_| invalid("replaced tool-result item is invalid"))
}

/// Body rewrite only: no steering, notice, or canonical publication. Positions
/// remain stable so source-derived candidates can be applied incrementally.
pub(super) fn replace_compaction_results(
    history: &CanonicalHistory,
    selected: &[PlaceholderCandidate],
) -> Result<CanonicalHistory, AgentError> {
    let segments = rewrite_results(history, selected)?;
    CanonicalHistory::new(segments).map_err(|_| invalid("summary reduction history is invalid"))
}

fn rewrite_results(
    history: &CanonicalHistory,
    selected: &[PlaceholderCandidate],
) -> Result<Vec<HistorySegment>, AgentError> {
    rewrite_items(
        history,
        selected,
        |c| (c.segment_index, c.item_index),
        replace_result_body,
    )
}

/// Selections use source coordinates. Rebuild each touched segment just once,
/// before removing old notes or inserting a new notice shifts any position.
pub(super) fn rewrite_items<T>(
    source: &CanonicalHistory,
    selected: &[T],
    position: impl Fn(&T) -> (usize, usize),
    rewrite: impl Fn(&ConversationItem, &T) -> Result<ConversationItem, AgentError>,
) -> Result<Vec<HistorySegment>, AgentError> {
    let mut segments = source.segments().to_vec();
    for group in selected.chunk_by(|a, b| position(a).0 == position(b).0) {
        let segment = segments
            .get_mut(position(&group[0]).0)
            .ok_or_else(|| invalid("rewrite segment missing"))?;
        let mut items = segment.items().to_vec();
        for selection in group {
            let item = items
                .get_mut(position(selection).1)
                .ok_or_else(|| invalid("rewrite item missing"))?;
            *item = rewrite(item, selection)?;
        }
        *segment = HistorySegment::new(segment.kind(), items)
            .map_err(|_| invalid("invalid rewritten segment"))?;
    }
    Ok(segments)
}

/// The canonical summary text after this pass, given the prior summary.
///
/// Keeps the prior summary verbatim and appends the constant notice once.
fn merged_notice_text(previous: Option<(&str, bool)>) -> String {
    let line = PLACEHOLDER_NOTICE_LINE;
    let Some((previous, standalone)) = previous else {
        return line.to_owned();
    };
    if standalone {
        line.to_owned()
    } else if previous.lines().next_back() == Some(line) {
        previous.to_owned()
    } else {
        format!("{previous}\n{line}")
    }
}

/// The single canonical compaction segment this pass publishes.
///
/// The planner admits exactly one compaction segment in a canonical history
/// (`HistoryPlanningError::NoncanonicalCompaction`), and a semantic cut refuses
/// a retained tail that holds one. A placeholder pass therefore never adds a segment
/// beside an existing summary: it merges into it, or creates the only one.
pub(super) fn placeholders_notice_segment(
    workflow_id: SessionWorkflowId,
    previous: Option<(&str, bool)>,
    turns: Option<SummarizedTurns>,
) -> Result<HistorySegment, AgentError> {
    let entry_id = EntryId::try_from(compaction_uuid(workflow_id, b"placeholders-notice-entry")?)
        .map_err(|error| AgentError::from_identity(&error))?;
    let mut notice = CompactionBlock::new(merged_notice_text(previous))
        .map_err(|_| invalid("placeholders notice is invalid"))?;
    if let Some(turns) = turns {
        notice = notice.with_summarized_turns(turns);
    }
    let item = ConversationItem::new(
        entry_id,
        Actor::Assistant,
        vec![ContentBlock::Compaction(notice)],
        if previous.is_none_or(|(_, standalone)| standalone) {
            Provenance::Instruction
        } else {
            Provenance::ModelOutput
        },
    )
    .map_err(|_| invalid("placeholders notice item is invalid"))?;
    HistorySegment::new(HistorySegmentKind::Compaction, vec![item])
        .map_err(|_| invalid("placeholders notice segment is invalid"))
}

/// The position and text of the one compaction segment a history already has.
///
/// Refuses a summary carrying provider-native replay material. Merging builds
/// a fresh [`CompactionBlock`], which has no `native_item`, so merging into a
/// native compaction item would silently drop ciphertext the family contract
/// requires to be replayed byte-exactly — and prepending a second segment
/// instead would make the history unplannable. Failing closed is the only
/// correct answer. The rescue rung never meets one, since a route with the
/// native facet takes the facet branch first; Stage 1 does, and then publishes
/// nothing and leaves the paid rungs to run.
fn existing_compaction_summary(
    history: &CanonicalHistory,
) -> Result<Option<(&str, bool)>, AgentError> {
    let mut found = None;
    for (position, segment) in history.segments().iter().enumerate() {
        if segment.kind() != HistorySegmentKind::Compaction {
            continue;
        }
        if found.is_some() {
            return Err(invalid(
                "tool-result placeholders found more than one compaction segment",
            ));
        }
        let mut text = "";
        for block in segment.items().iter().flat_map(ConversationItem::blocks) {
            if let ContentBlock::Compaction(compaction) = block {
                if compaction.native_item().is_some() {
                    return Err(invalid(
                        "tool-result placeholders cannot merge into a native compaction item",
                    ));
                }
                text = compaction.summary();
            }
        }
        found = Some((
            text,
            plakous_model::is_placeholder_notice_segment(segment, position),
        ));
    }
    Ok(found)
}

/// Opens the harness note a placeholder pass leaves for the next model round.
pub(in crate::runtime) const PLACEHOLDER_HARNESS_NOTE_MARKER: &str =
    "[plak: oldest tool results replaced this round]";

/// True when this segment is a previous pass's harness note.
pub(super) fn is_placeholder_harness_note(segment: &HistorySegment) -> bool {
    segment.kind() == HistorySegmentKind::Steering
        && segment
            .items()
            .iter()
            .all(|item| item.provenance() == Provenance::Instruction)
        && segment
            .items()
            .iter()
            .flat_map(ConversationItem::blocks)
            .any(|block| match block {
                ContentBlock::Text(text) => {
                    text.text().starts_with(PLACEHOLDER_HARNESS_NOTE_MARKER)
                        || text
                            .text()
                            .starts_with(super::residency::rewrite::NOTE_MARKER)
                }
                _ => false,
            })
}

/// The steering note the model reads in the round after a placeholder pass.
///
/// It is a steering segment, not user intent: the history planner's
/// `is_semantic_user_intent` ignores steering, so the note does not move the
/// turn boundary, does not become the protected latest intent and does not
/// make the current turn's own work eligible for the fold. It is still an
/// ordinary user-role message on every protocol, which `Actor::Harness` and
/// `Actor::Developer` are not — the Messages protocol refuses both in history.
///
/// It exists because a placeholder alone is passive. The live growth runs
/// showed models continuing past replaced reads and answering from memory; a
/// note at the tail, where the model is actually working, tells it what just
/// happened and asks it to write down what it still needs before it loses more.
fn placeholders_harness_note_segment(
    workflow_id: SessionWorkflowId,
    selected: &[PlaceholderCandidate],
) -> Result<HistorySegment, AgentError> {
    let entry_id = EntryId::try_from(compaction_uuid(workflow_id, b"placeholders-harness-note")?)
        .map_err(|error| AgentError::from_identity(&error))?;
    let mut text = format!(
        "{PLACEHOLDER_HARNESS_NOTE_MARKER}\nThe conversation exceeded this model's context \
         window, so the output of {} earlier tool call(s) was removed. Their results are \
         gone; a placeholder marks each one. Removed this round:",
        selected.len(),
    );
    for candidate in selected {
        let tool = candidate
            .tool
            .as_ref()
            .map_or("unknown", |name| name.as_str());
        let arguments = candidate
            .arguments
            .as_deref()
            .filter(|arguments| !arguments.is_empty())
            .unwrap_or("{}");
        let _ = write!(text, "\n  - {tool} {arguments}");
    }
    text.push_str(
        "\nBefore continuing, write down in your own words the facts you still need from \
         those results, so they survive the next removal. Anything you cannot state now, \
         re-read by calling the same tool with the same arguments. Do not guess at removed \
         content.",
    );
    harness_note_segment(entry_id, text)
}

pub(crate) fn harness_note_segment(
    entry_id: EntryId,
    text: String,
) -> Result<HistorySegment, AgentError> {
    let item = ConversationItem::new(
        entry_id,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new(text, None).map_err(
            |_| invalid("placeholders harness note is invalid"),
        )?)],
        // Instruction, not `UserInput`: the operator did not type this. A
        // steering segment must carry `Actor::User` to lower as a user-role
        // message on every protocol, and `Actor::Harness` is refused in
        // history by Messages, so provenance is the only field left that can
        // tell a harness note from something the operator wrote. Surfaces
        // label it from that.
        Provenance::Instruction,
    )
    .map_err(|_| invalid("placeholders harness note item is invalid"))?;
    HistorySegment::new(HistorySegmentKind::Steering, vec![item])
        .map_err(|_| invalid("placeholders harness note segment is invalid"))
}

/// Builds the successor for replacing the first `count` candidate bodies.
///
/// The successor keeps every source segment in order and rewrites only the
/// selected tool-result bodies. The placeholder pass is recorded in the history's sole
/// compaction segment: merged in place into the existing summary when the source has
/// one, and otherwise inserted immediately after the first replaced segment so
/// earlier prompt prefix cache and native reasoning survive untouched. A second
/// compaction segment would make the whole history unplannable, so the rung
/// would work exactly once.
pub(in crate::runtime) fn placeholder_successor(
    history: &CanonicalHistory,
    candidates: &[PlaceholderCandidate],
    count: usize,
    workflow_id: SessionWorkflowId,
) -> Result<PlaceholderSuccessor, AgentError> {
    pass_successor(
        history,
        candidates,
        count,
        workflow_id,
        PlaceholderPass::Rescue,
    )
}

/// [`placeholder_successor`] for either pass. Only the rescue pass leaves a
/// harness note: Stage 1 masks cold results at a scheduled boundary, and each
/// placeholder already says how to read its original back.
fn pass_successor(
    history: &CanonicalHistory,
    candidates: &[PlaceholderCandidate],
    count: usize,
    workflow_id: SessionWorkflowId,
    pass: PlaceholderPass,
) -> Result<PlaceholderSuccessor, AgentError> {
    let selected = candidates
        .get(..count)
        .ok_or_else(|| invalid("tool-result placeholders selected more results than exist"))?;
    let Some((first, _)) = selected.split_first() else {
        return Err(invalid(
            "tool-result placeholders require at least one result",
        ));
    };
    let segments = rewrite_results(history, selected)?;
    let notice = placeholders_notice_segment(
        workflow_id,
        existing_compaction_summary(history)?,
        summarized_turns(history, segments.iter()),
    )?;
    let note = (pass == PlaceholderPass::Rescue)
        .then(|| placeholders_harness_note_segment(workflow_id, selected))
        .transpose()?;
    let start = first.segment_index();
    let end = selected[count - 1].segment_index() + 1;
    Ok(PlaceholderSuccessor {
        history: finish_rewrite(history, segments, Some(start), &notice, note)?,
        notice,
        selected_start: u32::try_from(start)
            .map_err(|_| invalid("placeholders selection start is out of range"))?,
        selected_end: u32::try_from(end)
            .map_err(|_| invalid("placeholders selection end is out of range"))?,
        replaced_results: u32::try_from(count)
            .map_err(|_| invalid("placeholders count is out of range"))?,
        replaced_bytes: selected
            .iter()
            .fold(0_u64, |total, c| total.saturating_add(c.bytes)),
    })
}

/// The sole notice replaces an existing summary or follows the earliest
/// change, preserving the untouched prefix. Only this pass's note survives.
pub(super) fn finish_rewrite(
    source: &CanonicalHistory,
    mut segments: Vec<HistorySegment>,
    first: Option<usize>,
    notice: &HistorySegment,
    note: Option<HistorySegment>,
) -> Result<CanonicalHistory, AgentError> {
    if let Some(slot) = segments
        .iter_mut()
        .find(|s| s.kind() == HistorySegmentKind::Compaction)
    {
        *slot = notice.clone();
    } else {
        segments.insert(first.map_or(segments.len(), |i| i + 1), notice.clone());
    }
    segments.retain(|s| !is_placeholder_harness_note(s));
    segments.extend(note);
    CanonicalHistory::new(segments)
        .and_then(|h| h.without_invalidated_reasoning(source))
        .map_err(|_| invalid("invalid rewritten history"))
}

pub(in crate::runtime) fn replay_omission_successor(
    source: &CanonicalHistory,
    history: &CanonicalHistory,
    workflow_id: SessionWorkflowId,
) -> Result<PlaceholderSuccessor, AgentError> {
    if source.identity() == history.identity() {
        return Err(invalid(
            "replay omission requires a distinct portable history",
        ));
    }
    let mut segments = history.segments().to_vec();
    let existing = segments
        .iter()
        .position(|segment| segment.kind() == HistorySegmentKind::Compaction);
    // An existing native compaction item remains byte-exact. The steering note
    // and offline provenance describe this pass without altering its ciphertext.
    let notice = if let Some(index) = existing {
        segments[index].clone()
    } else {
        let entry = EntryId::try_from(compaction_uuid(workflow_id, b"replay-omission-notice")?)
            .map_err(|error| AgentError::from_identity(&error))?;
        let mut block = CompactionBlock::new(
            "Earlier unbound opaque replay and reasoning were omitted to fit the context window. Portable tool calls and results are retained.",
        ).map_err(|_| invalid("replay omission notice is invalid"))?;
        if let Some(turns) = summarized_turns(history, segments.iter()) {
            block = block.with_summarized_turns(turns);
        }
        let item = ConversationItem::new(
            entry,
            Actor::Assistant,
            vec![ContentBlock::Compaction(block)],
            Provenance::ModelOutput,
        )
        .map_err(|_| invalid("replay omission item is invalid"))?;
        let notice = HistorySegment::new(HistorySegmentKind::Compaction, vec![item])
            .map_err(|_| invalid("replay omission segment is invalid"))?;
        segments.insert(0, notice.clone());
        notice
    };
    segments.push(replay_omission_note_segment(workflow_id, false)?);
    Ok(PlaceholderSuccessor {
        history: CanonicalHistory::new(segments)
            .map_err(|_| invalid("replay omission successor is invalid"))?,
        notice,
        selected_start: 0,
        selected_end: u32::try_from(source.segments().len())
            .map_err(|_| invalid("replay omission range is invalid"))?,
        replaced_results: 0,
        replaced_bytes: 0,
    })
}

/// A portable pass records the whole source range, including replay removed
/// outside the selected result bodies. The same successor is measured and published.
pub(in crate::runtime) fn portable_placeholder_successor(
    source: &CanonicalHistory,
    history: &CanonicalHistory,
    candidates: &[PlaceholderCandidate],
    count: usize,
    workflow_id: SessionWorkflowId,
) -> Result<PlaceholderSuccessor, AgentError> {
    if source.identity() == history.identity() {
        return Err(invalid(
            "portable placeholders require a distinct portable history",
        ));
    }
    let mut successor = placeholder_successor(history, candidates, count, workflow_id)?;
    let mut segments = successor.history.segments().to_vec();
    segments.push(replay_omission_note_segment(workflow_id, true)?);
    successor.history = CanonicalHistory::new(segments)
        .map_err(|_| invalid("portable placeholders successor is invalid"))?;
    successor.selected_start = 0;
    successor.selected_end = u32::try_from(source.segments().len())
        .map_err(|_| invalid("portable placeholders source range is invalid"))?;
    Ok(successor)
}

fn replay_omission_note_segment(
    workflow_id: SessionWorkflowId,
    replaced_results: bool,
) -> Result<HistorySegment, AgentError> {
    let entry = EntryId::try_from(compaction_uuid(workflow_id, b"replay-omission-steering")?)
        .map_err(|error| AgentError::from_identity(&error))?;
    let retained = if replaced_results {
        "Portable tool calls and unreplaced results remain available."
    } else {
        "Every portable tool call and result remains available."
    };
    let item = ConversationItem::new(entry, Actor::User,
        vec![ContentBlock::Text(TextBlock::new(
            format!("[plak: earlier reasoning dropped to fit]\nEarlier unbound opaque replay and reasoning were dropped to fit the context window. {retained} Continue from those observations; do not guess at omitted reasoning."), None,
        ).map_err(|_| invalid("replay omission steering text is invalid"))?)], Provenance::Instruction)
        .map_err(|_| invalid("replay omission steering item is invalid"))?;
    HistorySegment::new(HistorySegmentKind::Steering, vec![item])
        .map_err(|_| invalid("replay omission steering segment is invalid"))
}
