//! Feed-derived views (spec 02 §2.6): rebuildable from empty, written only by
//! the projector.

use std::collections::BTreeMap;

use plakous::sessions::feed::{FeedLocator, FeedSeq};
use serde::{Deserialize, Serialize};

use super::intents::{HostPauseCause, ProductIntents};
use crate::hosted::sessions::TranscriptRow;

pub use plakd_wire_types::views::transcript::{Lane, RowKey};

/// Delivery done-ness of one submission, by its command id.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Delivery {
    /// `CommandAccepted`: the item was consumed.
    Accepted,
    /// Retention consumed the intent; no acceptance fact or row is derived.
    Consumed,
    /// `CommandRejected` with its typed kind.
    Rejected {
        /// The recorded refusal kind.
        error: String,
    },
}

/// A workflow's completion, by its request's operation id (a turn's own fold
/// by its derived identity).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCompletion {
    /// The record that admitted it, when retained.
    pub admitted_at: Option<u64>,
    /// How it settled, once settled.
    pub settled: Option<WorkflowSettlement>,
}

/// The settled outcome class of a workflow.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowSettlement {
    /// Retention consumed the request, without a withdrawal or notice.
    Consumed,
    /// A compaction published its successor.
    Compacted {
        /// Measured input tokens before.
        tokens_before: u64,
        /// Measured input tokens after.
        tokens_after: u64,
    },
    /// Nothing could be compacted.
    NoEligibleRange,
    /// A live failure.
    Failed,
    /// A closure commit settled it.
    Abandoned,
    /// A fork or rebind published its target.
    Published {
        /// The target.
        target: FeedLocator,
    },
}

/// Why the queue is paused, from facts.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PauseCause {
    /// A root turn ended on context capacity.
    ContextCapacity {
        /// The turn.
        turn_id: String,
    },
    /// A root turn ended recovery-required.
    RecoveryRequired {
        /// The turn.
        turn_id: String,
    },
    /// A command was refused session-wide.
    SessionRefusal {
        /// The refused command.
        command_id: String,
        /// The recorded refusal kind.
        error: String,
    },
    /// A scheduled or capacity-recovery compaction did not compact.
    CompactionNotApplied {
        /// The request's operation id.
        operation_id: String,
    },
    /// A cause the host wrote as an intent.
    Host(HostPauseCause),
}

/// A view value with the anchor that set it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Anchored<T> {
    /// The record sequence that set it.
    pub anchor: u64,
    /// The value.
    pub value: T,
}

/// The session counters, monotonic over applied records.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Counters {
    /// Root `CommandAccepted`.
    pub root_turns: u64,
    /// Distinct call ids of effects and committed tool results.
    pub tool_calls: u64,
    /// `WorkflowSettled { Compacted }`.
    pub compactions: u64,
}

/// The newest root turn on the followed lineage: what a continue on another
/// account reads (spec 02 §4.4.1). A successor's views inherit it with the
/// rest of its source's state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LastRootTurn {
    /// The root turn.
    pub turn_id: String,
    /// The root command that admitted it.
    pub command_id: String,
    /// How it ended; `None` while it is open.
    pub outcome: Option<LastRootOutcome>,
    /// The exact text of its prompt segment, when that segment was operator
    /// text alone (a host wake or an image has none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// History was committed after its prompt segment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub committed_after_prompt: bool,
    /// Its first history segment, the prompt's place, was applied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_seen: bool,
}

/// How the newest root turn ended.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LastRootOutcome {
    /// It completed.
    Completed,
    /// It failed.
    Failed,
    /// It was cancelled or abandoned.
    Cancelled,
    /// It requires recovery.
    RecoveryRequired,
}

/// A root turn the projector has seen admitted and not yet terminal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTurn {
    /// The root command id that admitted it.
    pub command_id: String,
    /// Whether the host woke it.
    pub host_wake: bool,
    /// The record that committed the current model round's provider
    /// decision, until the round's response is appended: the round's prose
    /// is keyed there, ahead of its tool rows, as it streamed live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_anchor: Option<u64>,
    /// An operator cancel naming the turn was accepted: its `Cancelled`
    /// terminal is the operator's interrupt, whatever closure settled the
    /// work it left in flight.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_requested: bool,
}

/// The bookkeeping of one tool row, by call id.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CallView {
    /// The key of the row, fixed by the record that created it.
    pub key: RowKey,
    /// The owning turn.
    pub turn_id: Option<String>,
    /// Whether it counts in [`Counters::tool_calls`] already.
    pub counted: bool,
    /// Whether an operation backs it (a provider-hosted or rejected call has
    /// none).
    pub operated: bool,
    /// Whether it reached a terminal state.
    pub settled: bool,
}

/// One process session the projector follows.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessTrack {
    /// When it crossed its dispatch fence.
    pub dispatched_at_ms: Option<u64>,
    /// Whether its terminal row was derived.
    pub reported: bool,
}

/// One branch the session follows, from the record sequence that published
/// it. A successor follows its source's branch below the `Branched` record.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LineageStep {
    /// The branch.
    pub branch_id: plakous::model::BranchId,
    /// The `Branched` record that published it; 0 for the session's own
    /// first branch.
    pub from_seq: u64,
}

/// Every non-row view of one product session. The skipped bookkeeping maps
/// are stored in keyed tables and hydrated separately from this JSON state.
#[allow(
    clippy::struct_excessive_bools,
    reason = "feed projection retains independent durable and derived flags rather than one exclusive state"
)]
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionViewState {
    /// The runtime session whose feed the cursor reads.
    pub runtime_session_id: Option<plakous::model::SessionId>,
    /// The branches this session follows, oldest first. Empty until the
    /// session's `Created` record is applied.
    pub lineage: Vec<LineageStep>,
    /// The checkpoint of the newest applied record on the session's branch.
    pub head: Option<FeedLocator>,
    /// The head carries unresolved work.
    pub head_working: bool,
    /// The newest applied record released the branch's lease.
    pub released: bool,
    /// The session was archived.
    pub archived: bool,
    /// Delivery done-ness by command id.
    pub deliveries: BTreeMap<String, Delivery>,
    /// The immutable creation fact, retained for successor intent joins.
    pub created_operation_id: Option<String>,
    /// Workflow completion by operation id.
    pub workflows: BTreeMap<String, WorkflowCompletion>,
    /// The newest fact-derived pause transition; `None` inside means a
    /// user prompt resumed the queue.
    pub pause: Option<Anchored<Option<PauseCause>>>,
    /// Optional directory timestamps; old view images have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_attention: Option<Box<DirectoryAttention>>,
    /// The newest fact-derived child-wake transition: `true` suppresses.
    pub wake: Option<Anchored<bool>>,
    /// The counters.
    pub counters: Counters,
    /// The newest root turn on the followed lineage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_root_turn: Option<LastRootTurn>,
    /// The latest root abandonment already derived, even if its row was trimmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_projected_abandonment: Option<plakous::model::TurnId>,
    /// Admitted root turns without a terminal.
    #[serde(skip)]
    pub open_turns: BTreeMap<String, OpenTurn>,
    /// Tool row bookkeeping by call id.
    #[serde(skip)]
    pub calls: BTreeMap<String, CallView>,
    /// Compaction rows by derived workflow identity.
    pub compactions: BTreeMap<String, RowKey>,
    /// Process sessions by operation id.
    #[serde(skip)]
    pub processes: BTreeMap<u64, ProcessTrack>,
    /// Rows were dropped by the transcript bound or a behind-retention
    /// rebuild.
    pub truncated: bool,
    /// Encoded bytes of the projector's rows, for the transcript bound.
    pub row_bytes: u64,
    /// Set by a behind-retention rebuild: the cursor proves nothing below
    /// this sequence.
    pub retained_from: Option<u64>,
    /// Immutable semantic state covers the imported native cut through this sequence.
    /// Its empty native window is not evidence that still-owed intents were pruned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imported_through: Option<u64>,
    /// A behind-retention history seed already contains prose through this
    /// feed sequence. Retained facts still derive usage, calls and counters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_through: Option<u64>,
    /// Moves each time the line's Code Mode cells change the rows outside a
    /// record, so a reader that compares the cursor sees the change.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub nested_revision: u64,
    /// The composition the line presents, as it reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_presentation: Option<String>,
    /// What the terminals of this session's own turns reported.
    #[serde(default, skip_serializing_if = "SessionUsage::is_empty")]
    pub usage: SessionUsage,
    /// When each phase of this session's last finished turn happened, as
    /// its line reported it: read here, written by the next build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<serde_json::Value>,
}

/// Recorded model usage of one session's own turns, summed from the usage
/// each turn's terminal reported. Presentation only, never admission or
/// billing authority; a rebuild behind retention counts the retained window.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionUsage {
    /// Turns whose terminal was applied.
    pub turns: u64,
    /// Model operations those turns observed.
    pub model_calls: u64,
    /// Provider-reported input tokens.
    pub input_tokens: u64,
    /// Provider-reported cached input tokens.
    pub cached_input_tokens: u64,
    /// Provider-reported output tokens.
    pub output_tokens: u64,
    /// Provider-reported reasoning tokens.
    pub reasoning_tokens: u64,
    /// Provider-reported cache-write tokens.
    pub cache_write_tokens: u64,
    /// Reported cost in micro-USD, summed over `costed_turns`; `None` until
    /// a turn reported one, never zero for an unknown cost.
    pub cost_micros: Option<u64>,
    /// Turns that reported a cost.
    pub costed_turns: u64,
}

impl SessionUsage {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Adds one turn terminal's usage.
    pub(super) fn record(&mut self, usage: &plakous::agent::TurnUsage) {
        let model = usage.model();
        self.turns = self.turns.saturating_add(1);
        self.model_calls = self.model_calls.saturating_add(usage.model_operations());
        self.input_tokens = self.input_tokens.saturating_add(model.input_tokens());
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(model.cached_input_tokens());
        self.output_tokens = self.output_tokens.saturating_add(model.output_tokens());
        self.reasoning_tokens = self
            .reasoning_tokens
            .saturating_add(model.reasoning_tokens());
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(model.cache_write_tokens());
        if let Some(cost) = model.cost_micros() {
            self.cost_micros = Some(self.cost_micros.unwrap_or(0).saturating_add(cost));
            self.costed_turns = self.costed_turns.saturating_add(1);
        }
    }
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde requires a borrowed predicate"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Durable observations used by the host directory, not pause authority.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryAttention {
    /// Host commit time of a context-capacity or recovery pause and its anchor.
    pub pause_at_ms: Option<Anchored<u64>>,
    /// Branch and host commit time of an active quota refusal.
    pub quota_at_ms: Option<(plakous::model::BranchId, u64)>,
}

impl SessionViewState {
    pub(super) fn directory_attention_mut(&mut self) -> &mut DirectoryAttention {
        self.directory_attention.get_or_insert_with(Box::default)
    }

    /// Distinguishes a deliberately empty imported window from actual later pruning.
    pub fn observe_retained_from(&mut self, retained_from: u64) {
        if self
            .imported_through
            .is_some_and(|cut| retained_from <= cut.saturating_add(1))
        {
            return;
        }
        if retained_from > 1 {
            self.retained_from = Some(retained_from);
        }
    }
    /// Settles historical intents without inventing feed facts.
    pub fn consume_before_retention(&mut self, intents: &ProductIntents) {
        for submission in &intents.submissions {
            if intents.submission_consumed(&submission.command_id, self.retained_from) {
                self.deliveries
                    .entry(submission.command_id.clone())
                    .or_insert(Delivery::Consumed);
            }
        }
        for request in &intents.workflow_requests {
            if intents.workflow_consumed(&request.operation_id, self.retained_from) {
                self.workflows
                    .entry(request.operation_id.clone())
                    .or_insert(WorkflowCompletion {
                        admitted_at: None,
                        settled: Some(WorkflowSettlement::Consumed),
                    });
            }
        }
    }

    /// Updates a binding only from its own branch's projected head.
    #[must_use]
    pub fn projected_locator(
        &self,
        recorded: Option<plakous::sessions::SessionLocator>,
    ) -> Option<plakous::sessions::SessionLocator> {
        let head = self.head.map(|head| {
            plakous::sessions::SessionLocator::new(
                head.session_id,
                head.branch_id,
                head.checkpoint_id,
            )
        });
        head.filter(|head| {
            recorded.is_none_or(|recorded| {
                head.session_id() == recorded.session_id()
                    && head.branch_id() == recorded.branch_id()
            })
        })
        .or(recorded)
    }

    pub(super) fn applies_own(&self, header: &plakous::sessions::feed::FeedHeader) -> bool {
        self.branch_at(header.seq.get()) == Some(header.branch_id)
            || (self.lineage.is_empty()
                && matches!(
                    header.change,
                    plakous::sessions::feed::FeedChange::Created { .. }
                ))
    }

    /// The branch a record at `seq` must be on to apply.
    #[must_use]
    pub fn branch_at(&self, seq: u64) -> Option<plakous::model::BranchId> {
        self.lineage
            .iter()
            .rev()
            .find(|step| step.from_seq <= seq)
            .map(|step| step.branch_id)
    }

    /// The branch this session follows now.
    #[must_use]
    pub fn branch(&self) -> Option<plakous::model::BranchId> {
        self.lineage.last().map(|step| step.branch_id)
    }
}

/// One product session's views: the cursor, the non-row state and the
/// projector's transcript rows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionViews {
    /// The last applied record.
    pub cursor: FeedSeq,
    /// Everything but rows.
    pub state: SessionViewState,
    /// The projector's rows (lane 0) by key.
    pub rows: BTreeMap<RowKey, TranscriptRow>,
}

impl SessionViews {
    /// Updates a binding only from its own branch's projected head. An
    /// ancestor page of a partially rebuilt successor cannot redirect it.
    #[must_use]
    pub fn projected_locator(
        &self,
        recorded: Option<plakous::sessions::SessionLocator>,
    ) -> Option<plakous::sessions::SessionLocator> {
        self.state.projected_locator(recorded)
    }

    /// Settles intents older than the retained window without inventing facts
    /// or withdrawing a historical clear's successor reservation.
    pub fn consume_before_retention(&mut self, intents: &ProductIntents) {
        self.state.consume_before_retention(intents);
    }

    /// The views of a session nothing was applied to yet.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            cursor: FeedSeq::ZERO,
            state: SessionViewState::default(),
            rows: BTreeMap::new(),
        }
    }

    /// The empty views of a fork or rebind successor, to rebuild it from its
    /// branch lineage.
    #[must_use]
    pub fn empty_with_lineage(lineage: Vec<LineageStep>) -> Self {
        let mut views = Self::empty();
        views.state.lineage = lineage;
        views
    }

    /// The transcript: the truncation marker when rows were dropped, then the
    /// projector's rows and the operator notices (imported rows among them)
    /// merged in key order. A notice older than the oldest kept projector row
    /// of a truncated transcript went with it.
    #[must_use]
    pub fn transcript(&self, intents: &ProductIntents) -> Vec<(RowKey, TranscriptRow)> {
        let mut merged: BTreeMap<RowKey, TranscriptRow> = self.rows.clone();
        for notice in &intents.notices {
            merged.insert(notice.key(), notice.row.clone());
        }
        if self.state.truncated {
            let floor = self
                .rows
                .keys()
                .find(|key| **key != RowKey::TRUNCATION)
                .copied();
            if let Some(floor) = floor {
                merged.retain(|key, _| *key >= floor);
            }
            merged.insert(RowKey::TRUNCATION, TranscriptRow::Truncated);
        }
        merged.into_iter().collect()
    }

    /// Whether child wakes are suppressed: the newest of the suppression
    /// intents and the fact-derived transitions, by anchor. An intent at
    /// anchor `a` follows record `a` and precedes record `a + 1`.
    #[must_use]
    pub fn wake_suppressed(&self, intents: &ProductIntents) -> bool {
        let fact = self
            .state
            .wake
            .as_ref()
            .map(|wake| (wake.anchor, 0_u8, wake.value));
        let intent = intents
            .wake_suppressions
            .iter()
            .map(|intent| (intent.anchor, 1_u8, true))
            .max_by_key(|(anchor, lane, _)| (*anchor, *lane));
        fact.into_iter()
            .chain(intent)
            .max_by_key(|(anchor, lane, _)| (*anchor, *lane))
            .is_some_and(|(_, _, suppressed)| suppressed)
    }

    /// The newest pause cause, by anchor, from facts and host intents.
    #[must_use]
    pub fn pause_cause(&self, intents: &ProductIntents) -> Option<PauseCause> {
        let fact = self
            .state
            .pause
            .as_ref()
            .map(|pause| ((pause.anchor, 0_u8, 0_u32), pause.value.clone()));
        let intent = intents
            .pause_causes
            .iter()
            .filter(|intent| self.active_host_pause(intents, &intent.value))
            .map(|intent| {
                (
                    (intent.anchor, 1_u8, intent.ordinal),
                    Some(PauseCause::Host(intent.value.clone())),
                )
            })
            .max_by_key(|(key, _)| *key);
        fact.into_iter()
            .chain(intent)
            .max_by_key(|(key, _)| *key)
            .and_then(|(_, cause)| cause)
    }

    pub(super) fn active_host_pause(
        &self,
        intents: &ProductIntents,
        cause: &HostPauseCause,
    ) -> bool {
        cause
            .root_preparation_refusal_command()
            .is_none_or(|command| {
                !self.state.deliveries.contains_key(command)
                    && intents
                        .latest_root_interrupt()
                        .and_then(|interrupt| intents.loss_continuation(&interrupt.value))
                        == Some(command)
            })
    }
}
