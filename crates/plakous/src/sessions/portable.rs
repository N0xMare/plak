//! A session's committed conversation, carried out of one durable session to
//! seed a new one.
//!
//! The carrier holds committed history, named JSON values and any settled
//! background-process notices awaiting delivery, but no live operation ledger,
//! live processes, context anchors or provider
//! continuation. Provider-opaque replay material (encrypted reasoning,
//! thinking signatures, opaque items, native compaction items) travels with it
//! but seeds the new session only when the seeding runtime binds the same
//! account and model the material was produced under; otherwise it is
//! stripped, as a target that could not have produced it would refuse it.

use std::time::Duration;

use plakous_model::{
    CanonicalHistory, CompactionBlock, ContentBlock, ConversationItem, HistorySegment,
    HistorySegmentKind, ModelId, OpaqueFallback, ReasoningBlock, ReasoningVisibility, TextBlock,
    Timestamp, ToolResultBlock, ToolResultPart, hex_lower,
};
use plakous_tools::JobStopReason;
use serde::{Deserialize, Serialize};

use super::{AgentSessionsError, AgentSessionsErrorKind, SessionRuntimeBinding};
use plakous_agent::internal::facade_support::agent_builder_target_authority;
use plakous_agent::internal::{
    JobRow, JobTerminal, JobTerminalStatus, SeededJobNotice, validate_seeded_job_notices,
};

/// Terminal outcome of a settled background process carried across history export.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortableJobOutcome {
    /// Natural process exit, with exit code when available.
    Exited {
        /// Exit status code, when the OS reported one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    /// Explicit stop or construction-bound runtime cap.
    Stopped {
        /// Attribution for the stop.
        by: JobStopReason,
    },
    /// Ownership was explicitly relinquished without proving exit.
    Released,
}

/// One settled background process whose completion notice has not yet been
/// committed into canonical history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableJobNotice {
    /// Process handle number (`p<N>`).
    pub number: u32,
    /// Bounded displayed command.
    pub command: String,
    /// UTC start time.
    pub started_at: Timestamp,
    /// Terminal outcome.
    pub outcome: PortableJobOutcome,
    /// Fixed elapsed runtime.
    pub elapsed: Duration,
    /// Bounded sanitized output tail (at most 4 KiB).
    pub tail: String,
}

impl PortableJobNotice {
    pub(super) fn from_row(row: &JobRow) -> Option<Self> {
        let terminal = row.terminal.as_ref()?;
        let outcome = match terminal.status {
            JobTerminalStatus::Exited => PortableJobOutcome::Exited {
                exit_code: terminal.exit_code,
            },
            JobTerminalStatus::Stopped => PortableJobOutcome::Stopped {
                by: terminal.stopper?,
            },
            JobTerminalStatus::Released => PortableJobOutcome::Released,
        };
        Some(Self {
            number: row.number,
            command: row.command.clone(),
            started_at: row.started_at,
            outcome,
            elapsed: terminal.elapsed,
            tail: terminal.tail.clone(),
        })
    }

    pub(super) fn to_seeded(&self) -> SeededJobNotice {
        let (status, exit_code, stopper) = match self.outcome {
            PortableJobOutcome::Exited { exit_code } => {
                (JobTerminalStatus::Exited, exit_code, None)
            }
            PortableJobOutcome::Stopped { by } => (JobTerminalStatus::Stopped, None, Some(by)),
            PortableJobOutcome::Released => (JobTerminalStatus::Released, None, None),
        };
        SeededJobNotice {
            number: self.number,
            command: self.command.clone(),
            started_at: self.started_at,
            terminal: JobTerminal {
                status,
                exit_code,
                stopper,
                elapsed: self.elapsed,
                tail: self.tail.clone(),
            },
        }
    }

    #[cfg(any(
        not(target_arch = "wasm32"),
        test,
        feature = "test-support",
        all(target_arch = "wasm32", feature = "sessions-wasm-sql")
    ))]
    fn encode_for_digest(&self, encoded: &mut Vec<u8>) -> Result<(), AgentSessionsError> {
        let push = |out: &mut Vec<u8>, bytes: &[u8]| -> Result<(), AgentSessionsError> {
            let length = u64::try_from(bytes.len()).map_err(|error| invalid_history(&error))?;
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(bytes);
            Ok(())
        };
        encoded.extend_from_slice(&self.number.to_be_bytes());
        push(encoded, self.command.as_bytes())?;
        encoded.extend_from_slice(&self.started_at.seconds().to_be_bytes());
        encoded.extend_from_slice(&self.started_at.nanoseconds().to_be_bytes());
        match self.outcome {
            PortableJobOutcome::Exited { exit_code: None } => encoded.push(0),
            PortableJobOutcome::Exited {
                exit_code: Some(code),
            } => {
                encoded.push(1);
                encoded.extend_from_slice(&code.to_be_bytes());
            }
            PortableJobOutcome::Stopped { by } => {
                let tag = match by {
                    JobStopReason::Model => 0,
                    JobStopReason::User => 1,
                    JobStopReason::SessionExit => 2,
                    JobStopReason::AttemptEnded => 3,
                    JobStopReason::HardCap => 4,
                };
                encoded.extend_from_slice(&[2, tag]);
            }
            PortableJobOutcome::Released => encoded.push(3),
        }
        encoded.extend_from_slice(&self.elapsed.as_secs().to_be_bytes());
        encoded.extend_from_slice(&self.elapsed.subsec_nanos().to_be_bytes());
        push(encoded, self.tail.as_bytes())
    }
}

/// The committed canonical conversation of one quiescent session head, plus
/// the account and model its provider replay material is bound to, its
/// committed session-owned named values, and any settled background-process
/// notices awaiting delivery.
#[derive(Clone, Debug, PartialEq)]
pub struct PortableSessionHistory {
    pub(super) named_state: plakous_agent::internal::NamedState,
    pub(super) job_notices: Vec<PortableJobNotice>,
    segments: Vec<HistorySegment>,
    replay_account: String,
    replay_model: ModelId,
    pub(super) validate_replay: bool,
}

impl PortableSessionHistory {
    /// The canonical commitment to a hosted seed: the exact source line and
    /// head, the replay account and model, every segment identity in order,
    /// each named value's canonical bytes, and any carried settled terminal
    /// job notices. It excludes the destination create operation. The source
    /// line exports it with the history; the owning tree records it, and the
    /// destination admits only a history whose commitment equals the recorded
    /// value.
    ///
    /// # Errors
    /// Returns invalid content if the commitment cannot be encoded.
    #[cfg(any(
        not(target_arch = "wasm32"),
        test,
        feature = "test-support",
        all(target_arch = "wasm32", feature = "sessions-wasm-sql")
    ))]
    #[doc(hidden)]
    pub fn line_seed_digest(
        &self,
        source_line: plakous_model::LineId,
        source: super::SessionLocator,
    ) -> Result<String, AgentSessionsError> {
        const DOMAIN: &[u8] = b"plakous-hosted-line-seed\0";
        const VERSION: u32 = 1;
        let segments: Vec<_> = self
            .segments
            .iter()
            .flat_map(|segment| *segment.identity().bytes())
            .collect();
        // Named state is already validated and holds canonical JSON bytes.
        let named = self.named_state.values();
        let line = source_line.to_string();
        let head = source.to_string();
        let mut encoded = DOMAIN.to_vec();
        encoded.extend_from_slice(&VERSION.to_be_bytes());
        for field in [
            line.as_bytes(),
            head.as_bytes(),
            self.replay_account.as_bytes(),
            self.replay_model.as_str().as_bytes(),
            segments.as_slice(),
        ]
        .into_iter()
        .chain(
            named
                .iter()
                .flat_map(|(key, value)| [key.as_bytes(), value.as_ref()]),
        ) {
            let length = u64::try_from(field.len()).map_err(|error| invalid_history(&error))?;
            encoded.extend_from_slice(&length.to_be_bytes());
            encoded.extend_from_slice(field);
        }
        if !self.job_notices.is_empty() {
            // `NamedState` keys are non-empty, so a zero-length field
            // unambiguously separates carried terminal job notices without
            // changing the commitment of histories that carry none.
            encoded.extend_from_slice(&0_u64.to_be_bytes());
            for notice in &self.job_notices {
                notice.encode_for_digest(&mut encoded)?;
            }
        }
        Ok(plakous_model::sha256_hex(&[&encoded]))
    }

    /// Reassembles a carried history.
    ///
    /// `replay_account` is the account reference the source runtime admitted
    /// (lowercase hex of its account binding) and `replay_model` the model it
    /// requested; both only decide whether replay material is kept.
    #[must_use]
    pub fn new(
        segments: Vec<HistorySegment>,
        replay_account: String,
        replay_model: ModelId,
    ) -> Self {
        Self {
            named_state: plakous_agent::internal::NamedState::default(),
            job_notices: Vec::new(),
            segments,
            replay_account,
            replay_model,
            validate_replay: false,
        }
    }

    /// Attaches session-owned named JSON values, validated before creation.
    ///
    /// # Errors
    /// Refuses invalid keys, non-interoperable values, or named-state quotas.
    pub fn with_named_state(
        mut self,
        values: std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<Self, AgentSessionsError> {
        self.named_state = plakous_agent::internal::NamedState::from_json_values(values)
            .map_err(|error| invalid_history(&error))?;
        Ok(self)
    }

    /// The session-owned named values as portable JSON, ordered by key.
    ///
    /// # Errors
    /// Returns invalid content if a retained canonical value cannot be decoded.
    pub fn named_state(
        &self,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, AgentSessionsError> {
        self.named_state
            .values()
            .iter()
            .map(|(key, bytes)| {
                serde_json::from_slice(bytes)
                    .map(|value| (key.clone(), value))
                    .map_err(|error| invalid_history(&error))
            })
            .collect()
    }

    /// Attaches settled background-process notices awaiting delivery,
    /// validated in ascending job-number order before creation.
    ///
    /// # Errors
    /// Refuses invalid numbers, out-of-order/duplicate numbers, invalid bounds,
    /// or more notices than a checkpoint ledger holds.
    pub fn with_job_notices(
        mut self,
        notices: Vec<PortableJobNotice>,
    ) -> Result<Self, AgentSessionsError> {
        let seeded: Vec<_> = notices.iter().map(PortableJobNotice::to_seeded).collect();
        validate_seeded_job_notices(&seeded).map_err(|error| invalid_history(&error))?;
        self.job_notices = notices;
        Ok(self)
    }

    /// Settled background-process notices awaiting delivery, ordered by job number.
    #[must_use]
    pub fn job_notices(&self) -> &[PortableJobNotice] {
        &self.job_notices
    }

    /// Removes all provider replay from an externally supplied document.
    /// The declared binding of a document is not authenticated authority.
    ///
    /// # Errors
    /// Returns invalid content when a portable fallback cannot be reconstructed.
    pub fn without_replay(mut self) -> Result<Self, AgentSessionsError> {
        self.segments = carried_segments_without_replay(&self.segments)?;
        self.replay_account.clear();
        Ok(self)
    }

    /// Checks retained replay with the destination's offline dialect decoder.
    /// A refusal creates with stripped history, reported by
    /// [`super::OpenedSession::replay_validation_error`]. Use only for a locally attested handoff.
    #[must_use]
    pub fn with_replay_validation(mut self) -> Self {
        self.validate_replay = true;
        self
    }

    /// The committed segments, oldest first.
    #[must_use]
    pub fn segments(&self) -> &[HistorySegment] {
        &self.segments
    }

    /// The source account reference replay material is bound to.
    #[must_use]
    pub fn replay_account(&self) -> &str {
        &self.replay_account
    }

    /// The source model replay material is bound to.
    #[must_use]
    pub const fn replay_model(&self) -> &ModelId {
        &self.replay_model
    }

    /// Whether seeding a session through `runtime` keeps the provider replay
    /// material: only when it binds the same account and the same model.
    #[must_use]
    pub fn retains_replay_for(&self, runtime: &SessionRuntimeBinding) -> bool {
        let (_, _, model, _, _, account) = agent_builder_target_authority(&runtime.builder);
        model == self.replay_model && hex_lower(account.bytes()) == self.replay_account
    }

    pub(super) fn into_canonical(
        self,
        retain_replay: bool,
    ) -> Result<CanonicalHistory, AgentSessionsError> {
        let segments = if retain_replay {
            self.segments
        } else {
            carried_segments_without_replay(&self.segments)?
        };
        CanonicalHistory::new(segments).map_err(|error| invalid_history(&error))
    }
}

fn invalid_history(error: &dyn std::fmt::Display) -> AgentSessionsError {
    AgentSessionsError::new(
        AgentSessionsErrorKind::InvalidInput,
        format!("carried session history is invalid: {error}"),
    )
}

/// Strips replay, then places a carried native compaction at position zero.
///
/// A native successor is `[retained prefix..., summary, current-round
/// tail...]`, and later rounds follow the tail. The summary stands in for
/// context before that prefix (the carried marker says earlier context could
/// not be carried; the prefix is the verbatim user, developer and system
/// messages). A semantic cut accepts a prior compaction only at position zero,
/// so the plain summary has to lead; the tail and later rounds keep their
/// order behind the prefix. Turn position is the sum of the compaction record
/// and the root turns still outside it, so the move keeps `(prompts, turns)`.
/// Same-binding carry keeps the native item and this order: Codex still
/// replays the summary after the retained prefix and before the tail.
fn carried_segments_without_replay(
    segments: &[HistorySegment],
) -> Result<Vec<HistorySegment>, AgentSessionsError> {
    let mut carried = Vec::with_capacity(segments.len());
    let mut native_summary = None;
    for segment in segments {
        let native = has_native_compaction(segment);
        let Some(stripped) = segment_without_replay(segment)? else {
            continue;
        };
        if native && stripped.kind() == HistorySegmentKind::Compaction && native_summary.is_none() {
            native_summary = Some(carried.len());
        }
        carried.push(stripped);
    }
    if let Some(index) = native_summary.filter(|index| *index > 0) {
        let summary = carried.remove(index);
        carried.insert(0, summary);
    }
    Ok(carried)
}

fn has_native_compaction(segment: &HistorySegment) -> bool {
    segment
        .items()
        .iter()
        .flat_map(ConversationItem::blocks)
        .any(|block| match block {
            ContentBlock::Compaction(compaction) => compaction.native_item().is_some(),
            _ => false,
        })
}

/// The segment with every replay envelope removed, or `None` when nothing
/// model-visible is left of it. A reasoning-replay group left with no
/// reasoning at all is ordinary conversation afterwards.
fn segment_without_replay(
    segment: &HistorySegment,
) -> Result<Option<HistorySegment>, AgentSessionsError> {
    let items = segment
        .items()
        .iter()
        .map(item_without_replay)
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>()?;
    if items.is_empty() {
        return Ok(None);
    }
    let reasoning_left = items
        .iter()
        .flat_map(ConversationItem::blocks)
        .any(|block| matches!(block, ContentBlock::Reasoning(_)));
    let kind = match segment.kind() {
        HistorySegmentKind::ReasoningReplay if !reasoning_left => HistorySegmentKind::Conversation,
        HistorySegmentKind::Compaction
            if !items
                .iter()
                .flat_map(ConversationItem::blocks)
                .any(|block| matches!(block, ContentBlock::Compaction(_))) =>
        {
            HistorySegmentKind::Conversation
        }
        kind => kind,
    };
    HistorySegment::new(kind, items)
        .map(Some)
        .map_err(|error| invalid_history(&error))
}

fn item_without_replay(
    item: &ConversationItem,
) -> Result<Option<ConversationItem>, AgentSessionsError> {
    let blocks = item
        .blocks()
        .iter()
        .map(block_without_replay)
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>()?;
    if blocks.is_empty() {
        return Ok(None);
    }
    // The subject is host-only, not replay material. Rebuilding the item must
    // keep it; provider projectors still read blocks only.
    ConversationItem::new(item.id(), item.actor(), blocks, item.provenance())
        .map(|built| built.with_presentation_subject(item.presentation_subject()))
        .map(Some)
        .map_err(|error| invalid_history(&error))
}

fn block_without_replay(block: &ContentBlock) -> Result<Option<ContentBlock>, AgentSessionsError> {
    let stripped = match block {
        ContentBlock::Reasoning(reasoning) if reasoning.replay().is_some() => {
            match reasoning.visibility() {
                ReasoningVisibility::OpaqueReplay => return Ok(None),
                visibility => {
                    ReasoningBlock::new(visibility, reasoning.text().map(str::to_owned), None)
                        .map(ContentBlock::Reasoning)
                }
            }
        }
        ContentBlock::ToolResult(result)
            if result
                .parts()
                .iter()
                .any(|part| matches!(part, ToolResultPart::Opaque(_))) =>
        {
            tool_result_without_replay(result)
        }
        ContentBlock::Opaque(opaque) => match opaque.fallback() {
            OpaqueFallback::SemanticSummary(summary) => {
                TextBlock::new(summary.clone(), None).map(ContentBlock::Text)
            }
            _ => return Ok(None),
        },
        // A plain compaction summary, not text: it keeps the turns the native
        // compaction recorded. `carried_segments_without_replay` then leads
        // with that segment so a later semantic cut can fold it.
        ContentBlock::Compaction(compaction) if compaction.native_item().is_some() => {
            CompactionBlock::new(
                "[earlier context was natively compacted and cannot be carried to this binding]",
            )
            .map(|carried| match compaction.summarized_turns() {
                Some(turns) => carried.with_summarized_turns(turns),
                None => carried,
            })
            .map(ContentBlock::Compaction)
        }
        block => return Ok(Some(block.clone())),
    };
    stripped.map(Some).map_err(|error| invalid_history(&error))
}

fn tool_result_without_replay(
    result: &ToolResultBlock,
) -> Result<ContentBlock, plakous_model::ContentError> {
    let mut parts = result
        .parts()
        .iter()
        .map(|part| match part {
            ToolResultPart::Opaque(opaque) => match opaque.fallback() {
                OpaqueFallback::SemanticSummary(summary) => TextBlock::new(summary.clone(), None)
                    .map(ToolResultPart::Text)
                    .map(Some),
                _ => Ok(None),
            },
            part => Ok(Some(part.clone())),
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>()?;
    // Keep the terminal result so the carried exchange remains complete.
    if parts.is_empty() {
        parts.push(ToolResultPart::Text(TextBlock::new(
            "[provider replay omitted at carry boundary]",
            None,
        )?));
    }
    ToolResultBlock::new(
        result.call_id(),
        result.owner().clone(),
        result.kind(),
        parts,
        result.correlation().clone(),
    )
    .map(ContentBlock::ToolResult)
}

#[cfg(test)]
mod tests;
