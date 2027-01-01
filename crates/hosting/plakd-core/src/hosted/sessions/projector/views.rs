//! Feed-derived views (spec 02 §2.6): rebuildable from empty, written only by
//! the projector.

use std::collections::BTreeMap;

use plakd_wire_types::v14::{AttentionReason, RowOrigin};
use plakous::sessions::feed::{FeedLocator, FeedSeq};
use serde::{Deserialize, Serialize};

use super::intents::{HostPauseCause, OperatorNotice, ProductIntents};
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
    /// Its prompt segment was applied. The host's notices of ended processes
    /// can come before it.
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
    /// decision, until its response is appended, its attempt is folded or
    /// the next round starts: the round's prose is keyed there, ahead of its
    /// tool rows, as it streamed live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_anchor: Option<u64>,
    /// An operator cancel naming the turn was accepted: its `Cancelled`
    /// terminal is the operator's interrupt, whatever closure settled the
    /// work it left in flight.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_requested: bool,
    /// The provider attempt of the current model round, which names its reply.
    /// None for a turn that a build which only reads store revision 4 went on
    /// with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    /// The commands of the accepted steers not applied yet, in the order the
    /// runtime applies them. None once that order is not known, as after a
    /// build that only reads store revision 4 went on with the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steers: Option<Vec<String>>,
}

/// What a row came from, as it is stored.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Origin {
    /// The message or the reply.
    #[serde(flatten)]
    pub of: RowOrigin,
    /// The turn that the message started or joined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

impl Origin {
    /// Of a row that names no turn.
    pub const fn of(of: RowOrigin) -> Self {
        Self { of, turn: None }
    }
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

/// One branch the session follows, from the record sequence it starts at.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LineageStep {
    /// The branch.
    pub branch_id: plakous::model::BranchId,
    /// The record sequence it starts at; 0 for the session's own first
    /// branch.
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
    /// its line reported it. Presentation only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<plakd_wire_types::v14::TurnTiming>,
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
    /// Branch and host commit time of the first quota refusal since a turn
    /// completed or the operator prompted.
    pub quota_at_ms: Option<(plakous::model::BranchId, u64)>,
    /// The root turn that met the limit of `quota_at_ms`. Both are written and
    /// cleared together; a limit from before this field has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_turn: Option<String>,
}

impl DirectoryAttention {
    pub(super) fn end_limit(&mut self) {
        self.quota_at_ms = None;
        self.quota_turn = None;
    }
}

impl SessionViewState {
    /// Whether the root is under a usage limit.
    pub fn is_limited(&self) -> bool {
        let times = self.directory_attention.as_deref();
        times.is_some_and(|times| times.quota_at_ms.is_some())
    }

    /// The root turn that met the limit the root is under. A turn the host
    /// starts later does not replace it. `None` without a limit, and under one
    /// from before its turn was stored when nothing proves which it was.
    pub fn limited_turn(&self) -> Option<&str> {
        let times = self.directory_attention.as_deref()?;
        times.quota_at_ms?;
        times.quota_turn.as_deref().or_else(|| {
            // An operator's prompt ends a limit by starting. While its turn is
            // the newest, the limit there is since is that turn's. A host
            // wake's place of the prompt counts as seen from its start, and it
            // has no prompt.
            let last = self.last_root_turn.as_ref()?;
            let operator = (last.prompt.is_some() || !last.history_seen)
                && !super::is_root_loss_command(&last.command_id);
            (operator && last.outcome == Some(LastRootOutcome::Failed)).then_some(&*last.turn_id)
        })
    }

    pub(super) fn directory_attention_mut(&mut self) -> &mut DirectoryAttention {
        self.directory_attention.get_or_insert_with(Box::default)
    }

    /// Why the directory says the session needs its operator: the queue's
    /// joined pause cause, then a usage limit of `account`, with the time the
    /// host goes on by itself when the user asked for it. A pause stored
    /// without its time dates from `updated_at_ms`.
    #[must_use]
    pub fn attention(
        &self,
        intents: &ProductIntents,
        account: &str,
        updated_at_ms: u64,
        continue_at: Option<u64>,
    ) -> Vec<AttentionReason> {
        let times = self.directory_attention.as_deref();
        let paused_at = times.and_then(|times| times.pause_at_ms.as_ref());
        let since = paused_at.map_or(updated_at_ms, |at| at.value) / 1000;
        let pause = match self.pause_cause(intents) {
            Some(PauseCause::ContextCapacity { .. }) => {
                Some(AttentionReason::ContextCapacity { since })
            }
            Some(PauseCause::RecoveryRequired { .. }) => {
                Some(AttentionReason::RecoveryRequired { since })
            }
            _ => None,
        };
        let limit =
            times
                .and_then(|times| times.quota_at_ms)
                .map(|(_, at)| AttentionReason::UsageLimit {
                    account: account.to_owned(),
                    since: at / 1000,
                    continue_at,
                });
        pause.into_iter().chain(limit).collect()
    }

    /// The newest pause cause, by anchor, from facts and host intents.
    #[must_use]
    pub fn pause_cause(&self, intents: &ProductIntents) -> Option<PauseCause> {
        let fact = self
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
                !self.deliveries.contains_key(command)
                    && intents
                        .latest_root_interrupt()
                        .and_then(|interrupt| intents.loss_continuation(&interrupt.value))
                        == Some(command)
            })
    }

    /// Follows another runtime session from its genesis on, whose records are
    /// numbered from `from`. Clears any active usage limit when `end_limit` is
    /// true (account moves); same-account build continuations preserve it.
    pub fn follow(
        &mut self,
        genesis: plakous::sessions::SessionLocator,
        from: FeedSeq,
        end_limit: bool,
    ) {
        self.runtime_session_id = Some(genesis.session_id());
        self.lineage.push(LineageStep {
            branch_id: genesis.branch_id(),
            from_seq: from.get(),
        });
        if end_limit && let Some(times) = &mut self.directory_attention {
            times.end_limit();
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
    /// Where those that name it came from.
    pub origins: BTreeMap<RowKey, Origin>,
}

impl SessionViews {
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
            origins: BTreeMap::new(),
        }
    }

    /// The empty views of a fork successor, to rebuild it from its branch
    /// lineage.
    #[cfg(test)]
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
    pub(crate) fn transcript(mut self, notices: Vec<OperatorNotice>) -> Self {
        let floor = self
            .rows
            .keys()
            .find(|key| **key != RowKey::TRUNCATION)
            .copied();
        for notice in notices {
            if !self.state.truncated || Some(notice.key()) >= floor {
                let key = notice.key();
                // It covers a row under its key, and what that came from.
                match notice.origin {
                    Some(of) => self.origins.insert(key, Origin::of(of)),
                    None => self.origins.remove(&key),
                };
                self.rows.insert(key, notice.row);
            }
        }
        if self.state.truncated {
            self.rows
                .insert(RowKey::TRUNCATION, TranscriptRow::Truncated);
        }
        self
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
}
