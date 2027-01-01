//! Version-one Tree object payloads. They travel in W3 envelopes unless
//! explicitly described as latest-wins projections.

use plakous::sessions::feed::FeedRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::hosted::product::EffectOutcome;
use crate::hosted::sessions::RunnerDisplay;
use crate::hosted::sessions::projector::{ReadRequest, ReadValue, Submission};
use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::protocol::{
    ApplyAgentChangesRequest, AttemptId, ListAgentsRequest, MessageAgentRequest, NodeStatus,
    SpawnAgentRequest, StopAgentRequest, SubmitResultRequest, TopologyErrorCode, WaitAgentsRequest,
};
use crate::orchestration::tree::{AttemptRecord, MailRecord, NodeLineId, NodeRecord};
use plakd_wire_types::CompositionSelection;
use plakd_wire_types::notice_remedy::AccountTarget;

use super::{Envelope, Stream};

/// Maximum number of committed records in one line fact batch.
pub const MAX_LINE_FACT_RECORDS: usize = 32;
/// Maximum number of checkpoint reads in one line fact batch.
pub const MAX_LINE_FACT_READS: usize = 512;
/// Maximum cell answers reported by one line facts message.
pub const MAX_LINE_FACT_ANSWERS: usize = 64;
/// Most nested call reports one line facts message carries.
pub const MAX_LINE_FACT_NESTED: usize = 64;
/// Most session notices one line facts message carries.
pub const MAX_LINE_NOTICES: usize = 16;
/// Most bytes of a nested call's input or answer text a report carries.
pub const MAX_NESTED_TEXT_BYTES: usize = 8 * 1024;
/// Serialized output budget for a wait result.
pub const WAIT_OUTPUT_BYTES: usize = 256 * 1024;

/// A line control receipt uses the same explicit outcomes as a submit.
pub type ControlReply = EffectOutcome;

/// The outcome of a topology invocation, independent of protocol settlement.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TopologyReply {
    /// The call committed its result.
    Completed {
        /// Tool-specific output.
        result: Value,
    },
    /// A wait is parked; its result arrives as a line control.
    Pending,
    /// The invocation was refused without blocking the stream.
    Refused {
        /// Machine-readable domain error.
        code: TopologyErrorCode,
        /// Human-readable explanation.
        message: String,
    },
}

/// A watched child, including its attempt only when the output fits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WaitRow {
    /// Stable child identity.
    pub agent_id: String,
    /// Current node state.
    pub status: NodeStatus,
    /// Attempt details, if included.
    pub attempt: Option<AttemptRecord>,
}

/// The exact output committed for one wait, or for another parked
/// topology call. A parked adoption's output is `output` alone: it encodes
/// as that value, so the Line hands the call exactly what the Tree wrote.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct WaitResult {
    /// Watched children in request order.
    pub agents: Vec<WaitRow>,
    /// Newly read mail in arrival order.
    pub mail: Vec<MailRecord>,
    /// Whether the deadline expired.
    pub timed_out: bool,
    /// Number of withheld outputs.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_outputs: usize,
    /// Number of withheld mail envelopes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_mail: usize,
    /// The whole output of a parked call that is not a wait.
    #[serde(skip)]
    pub output: Option<Value>,
}

impl Serialize for WaitResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.output {
            Some(value) => value.serialize(serializer),
            None => Self::serialize(self, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for WaitResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ParkedOutput {
            Wait(#[serde(with = "WaitResult")] WaitResult),
            Other(Value),
        }
        Ok(match ParkedOutput::deserialize(deserializer)? {
            ParkedOutput::Wait(wait) => wait,
            ParkedOutput::Other(value) => Self {
                output: Some(value),
                ..Self::default()
            },
        })
    }
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde requires a borrowed predicate"
)]
fn is_zero(value: &usize) -> bool {
    *value == 0
}

const fn default_true() -> bool {
    true
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde requires a borrowed predicate"
)]
fn is_true(value: &bool) -> bool {
    *value
}

/// The tree's answer to facts that start past records it does not have: it
/// refused them, or a page before them, and its node can run again since. Also
/// its answer to a root line that recovered.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FactsGap {
    /// The last record the tree has. The line sends every later one again.
    pub resend_after: u64,
}

/// Immutable seed identity for a hosted fork or rebind (spec 03 §14.4).
/// The tree records it before creating the line and passes it through
/// unchanged; the line admits only a history whose facade commitment equals
/// `history_digest`, never a value recomputed from the sender's document.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistorySeed {
    /// Line that exported the history.
    pub source_line: NodeLineId,
    /// Exact checkpoint locator at export.
    pub source_head: String,
    /// The facade's seed commitment, as lowercase hex, that the source line's
    /// export reports: the source line and head, the replay account and
    /// model, every segment identity in order, each named value's canonical
    /// bytes, and any carried settled terminal job notices. The destination
    /// create operation is not part of it.
    pub history_digest: String,
    /// Set when the line takes over its source's session on another account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<MovedSession>,
}

/// What a line that takes over a session continues.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MovedSession {
    /// The last feed sequence the source published: the session's records go
    /// on from it, so its transcript keeps one order.
    pub feed_base: u64,
    /// What the line's first turn ends with, telling the root of the move.
    pub notice: String,
}

/// Input a line accepted and has not used, handed to the line that takes
/// over its session. A message carries one, since a queue can be larger than
/// a message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeldInput {
    /// A queued follow-up, as the operator last left it.
    Turn {
        /// The follow-up's command id.
        command: String,
        /// Its queue revision.
        revision: u64,
        /// The text the turn will start with.
        text: String,
        /// Whether it starts as the host's instruction.
        instruction: bool,
        /// Whether the turn waits behind a paused queue drain. Defaults to
        /// `true` for account moves, whose handed-over turns were held.
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        held: bool,
    },
    /// A recovered runner answer the next turn takes.
    Steer {
        /// Its command id.
        command: String,
        /// The answer.
        text: String,
    },
}

/// What a line answers a [`LineControl::Hold`] with, once it stands still.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HoldOutcome {
    /// It runs nothing until released, and exports exactly this head.
    Held {
        /// The committed head.
        head: String,
        /// The export's [`HistorySeed::history_digest`].
        history_digest: String,
        /// Source line's pinned composition carried across an in-place
        /// build-upgrade continuation so follow-catalog sessions do not drift.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_composition: Option<CompositionSelection>,
        /// Source line's pinned MCP server tool listings carried across an
        /// in-place build-upgrade continuation so a transient outage cannot
        /// drop tools.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_mcp: Option<std::collections::BTreeMap<String, Value>>,
    },
    /// Its history cannot be handed over; it goes on as before.
    Refused {
        /// Redacted reason.
        reason: String,
        /// Whether the refusal is terminal in place (for example a
        /// non-quiescent checkpoint on an incompatible build), so the tree
        /// must not offer `RecoverSession`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unrecoverable: bool,
    },
}

/// Line effects other than the product's untagged [`CommandEffect`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LineControl {
    /// Create a new line or return the exact existing genesis receipt.
    Create {
        /// New line identity.
        line: NodeLineId,
        /// Facade create identity; its genesis branch is this line's id.
        operation_id: String,
        /// Owning tree node.
        node: Box<NodeRecord>,
        /// Home's stable id, used for runner consent.
        home_id: String,
        /// Exactly the settings revision chosen when the tree was created.
        settings_revision: u64,
        /// Exact expected portable history, or none for clean genesis.
        seed: Option<HistorySeed>,
        /// The root profile's choice. Older creates follow the template.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        composition: Option<CompositionSelection>,
        /// The settings template the line binds from: the node's own, or
        /// the root template of its epoch. None for an explicit root bind.
        #[serde(default)]
        template: Option<String>,
        /// The session's paired runner name.
        #[serde(default)]
        runner: Option<String>,
        /// The node's granted topology tools, executed by this tree.
        #[serde(default)]
        tools: Vec<crate::orchestration::tree::tool_surface::ToolContract>,
        /// Pinned composition pre-populated from the source line across an
        /// in-place build-upgrade continuation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_composition: Option<CompositionSelection>,
        /// Pinned MCP server tool listings pre-populated from the source line
        /// across an in-place build-upgrade continuation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned_mcp: Option<std::collections::BTreeMap<String, Value>>,
    },
    /// Interrupt one exact turn.
    Interrupt {
        /// Turn id, never a request to cancel whichever turn is now active.
        turn: String,
    },
    /// Close the line, not the Durable Object or its receipts.
    Close,
    /// Stand still for move `move_no` of the session: start nothing,
    /// hand over what is queued and say which head to seed from.
    Hold {
        /// The move, counted within the tree.
        move_no: u64,
        /// Permits holding a refused quiescent root line (including one with
        /// unstarted turns) for in-place build-upgrade continuation.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_refused: bool,
        /// Discards unstarted queued turns and steers that the tree already
        /// withdrew on a prior refusal before exporting history.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        discard_unstarted: bool,
    },
    /// That move failed: go on as before the hold; or when `resume_adopted` is
    /// set on a successor line in `Phase::Open`, releases its adopted runnable
    /// turns strictly after the tree commits the move to its genesis.
    Release {
        /// The move.
        move_no: u64,
        /// Releases adopted runnable turns on the successor line once the tree
        /// commits the move (`admit: None` clears the drain pause;
        /// `admit: Some(command)` admits only that front turn).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume_adopted: bool,
        /// Optional single front command to admit ahead of a paused queue when
        /// `resume_adopted` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admit: Option<String>,
    },
    /// Take over input the session's previous line held. It arrives before
    /// the create, and waits in the paused queue until the tree commits the
    /// move.
    Adopt {
        /// The input.
        input: HeldInput,
    },
    /// Close a line whose session another line runs. What it still holds is
    /// that line's, so nothing of it is discarded.
    Retire,
    /// Send every record after `after` again and reopen the session, which
    /// closes a turn that needs it. The line says so when both are done, with
    /// [`TreeRequest::LineRecovered`].
    Recover {
        /// The last record the tree has.
        after: u64,
    },
    /// Complete a parked topology wait by its original call identity.
    WaitResult {
        /// Original call identity.
        call: String,
        /// Outcome committed by the tree.
        result: WaitResult,
    },
    /// The tree retired a Code Mode cell's parked topology wait when the
    /// turn that sent it ended: the cell's call is answered with this
    /// refusal instead of waiting on.
    WaitRefused {
        /// Original call identity.
        call: String,
        /// Refusal code.
        code: TopologyErrorCode,
        /// Refusal text the cell sees.
        message: String,
    },
}

/// A Line's response to a create, evidencing the installed seed and head.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CreatedLine {
    /// The installed line identity.
    pub line: NodeLineId,
    /// The checkpoint locator of the new line.
    pub head: String,
    /// The exact seed admitted by the line.
    pub seed: Option<HistorySeed>,
}

/// Stable operation identity inside a topology request. Transport sequence
/// deduplication is not sufficient: a Line may retry the same tool call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TopologyCall {
    /// Authored by the source line.
    pub call: String,
    /// Caller attempt, absent for the root.
    pub attempt: Option<AttemptId>,
    /// Exact tool invocation.
    pub tool: TopologyTool,
    /// Sent by a Code Mode cell nested in a tool call, under the identity
    /// of the cell's origin turn and its derived nested call id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested: bool,
}

/// The tree-owned topology requests sent by lines.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", content = "args", rename_all = "snake_case")]
pub enum TopologyTool {
    /// Spawn from the caller's frozen epoch.
    SpawnAgent(SpawnAgentRequest),
    /// Steer, re-task or write to another node; the host picks which.
    MessageAgent(MessageAgentRequest),
    /// Wait on managed children.
    WaitAgents(WaitAgentsRequest),
    /// One bounded page of the caller's visible roster.
    ListAgents(ListAgentsRequest),
    /// Interrupt a child's turn or close its subtree.
    StopAgent(StopAgentRequest),
    /// Adopt or discard a forked child's work.
    ApplyAgentChanges(ApplyAgentChangesRequest),
    /// Store a schema-bound child result for terminal finalization.
    SubmitResult(SubmitResultRequest),
}

/// A committed line feed page and the exact bounded reads it depends on.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LineFacts {
    /// Feed page in canonical sequence order.
    pub records: Vec<FeedRecord>,
    /// Exact reads at the feed checkpoints, not read from the Line's live head.
    pub reads: Vec<(ReadRequest, ReadValue)>,
    /// Topology call identities whose answers a Code Mode cell stored since
    /// the previous page: the nested equivalent of a committed tool result.
    /// A page carries them ahead of its records, so they reach the tree no
    /// later than the terminal of the turn that drove the cell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cell_answers: Vec<String>,
    /// What the line's Code Mode cells' nested calls did since the previous
    /// page, in order. A page carries them after its records, so the call
    /// that started each cell already has its row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_calls: Vec<NestedCallFact>,
    /// The composition the line resolved and presents, once it has one:
    /// `plakous-default` already resolved to what it follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<String>,
    /// When each phase of the active turn happened, as this activation saw
    /// them; on the page with the turn's terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<plakd_wire_types::v14::TurnTiming>,
    /// Warnings for the line's session: why its skills listing left skills
    /// out, sent once when the line first froze its prompt sources, why a
    /// compaction failed, or which process the user stopped. The tree posts
    /// each to the session once per message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    /// The reply that the turn whose terminal is among the records ended
    /// without. The feed holds none of its text, so only this page has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unfinished: Option<UnfinishedReply>,
    /// Whether the line sends records again when the tree answers with a
    /// [`FactsGap`]. An older line does not, so the tree never asks it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resends: bool,
}

/// What a model reply had said when its turn ended without it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UnfinishedReply {
    /// The turn.
    pub turn: String,
    /// The reply's id, which its live text names too.
    pub reply: String,
    /// Its text, bounded.
    pub text: String,
}

/// One step of a nested call a line's Code Mode cell made. A step may be
/// reported more than once; the latest of a call wins.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NestedCallFact {
    /// The call that started the cell, which the nested call belongs under.
    pub parent: String,
    /// The cell.
    pub cell: String,
    /// The nested call's derived id.
    pub call: String,
    /// The tool, by the name the cell called it.
    pub tool: String,
    /// The registered tool it runs as.
    pub canonical: String,
    /// When the line saw this step, Unix milliseconds.
    pub at_ms: u64,
    /// The step.
    pub step: NestedCallStep,
}

/// What a nested call did.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NestedCallStep {
    /// The cell made it, with this input, bounded.
    Sent {
        /// The input as JSON text, bounded.
        input: String,
    },
    /// The cell got its answer.
    Answered {
        /// The call succeeded.
        succeeded: bool,
        /// The answer or error text, bounded.
        text: String,
    },
    /// It was dropped unanswered.
    Dropped,
}

impl NestedCallStep {
    /// A nested call's input or answer as row text: a string as itself and
    /// other JSON as JSON, with each `data:` URL replaced by its media type
    /// and length, cut to [`MAX_NESTED_TEXT_BYTES`]. A row says what a call
    /// carried; an image's bytes stay out of it.
    #[must_use]
    pub fn text(value: Value) -> String {
        let mut text = match without_data(value) {
            Value::String(text) => text,
            value => value.to_string(),
        };
        text.truncate(text.floor_char_boundary(MAX_NESTED_TEXT_BYTES));
        text
    }
}

fn without_data(mut value: Value) -> Value {
    match &mut value {
        Value::String(text) => {
            let named = text.strip_prefix("data:").map(|rest| {
                let media = rest.split([';', ',']).next().unwrap_or_default();
                format!("[{media} data URL, {} bytes]", text.len())
            });
            if let Some(named) = named {
                *text = named;
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = without_data(item.take());
            }
        }
        Value::Object(fields) => {
            for item in fields.values_mut() {
                *item = without_data(item.take());
            }
        }
        _ => {}
    }
    value
}

/// The tree's accepted cross-object messages. The stream source is checked
/// independently of the body before it can exercise the named authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeRequest {
    /// Home's immutable create intent.
    CreateTree(Box<CreateTree>),
    /// Topology operation authored by a line.
    Topology(TopologyCall),
    /// Committed line facts.
    Facts(LineFacts),
    /// Root product submission authored by Home.
    Submit {
        /// The immutable queue submission and its explicit command kind.
        submission: Submission,
    },
    /// A line could not install its recorded seed and created nothing.
    SeedRefused {
        /// The refusing line.
        line: NodeLineId,
        /// Redacted reason.
        reason: String,
    },
    /// A line gave up starting or reopening its session within its bound.
    LineRefused {
        /// The refusing line.
        line: NodeLineId,
        /// Redacted reason.
        reason: String,
        /// Set when a quiescent root line failed exact reopen due to an
        /// incompatible build/harness plan and proved exportable, asking the
        /// tree to continue the session in place on a fresh seeded line.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reseed: bool,
        /// Set when the refusal cannot be repaired in place by retrying or
        /// `RecoverSession` (for example a non-quiescent incompatible-build
        /// checkpoint).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unrecoverable: bool,
    },
    /// The operator reopened a refused line in place, or an idle line's
    /// session was reopened for a recovery. The tree answers a root's with the
    /// last record it has, as a [`FactsGap`].
    LineRecovered {
        /// The recovered line.
        line: NodeLineId,
        /// The attempt it serves; a root's serves none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<AttemptId>,
    },
    /// The provider said when the usage limit that failed a root turn resets.
    /// The feed does not carry it, so the line sends it once per turn.
    LimitReset {
        /// The failed turn.
        turn: String,
        /// The reset, in whole Unix seconds.
        resets_at: u64,
    },
    /// One input the held line hands over, ahead of its `LineHeld`.
    HeldInput {
        /// The move it belongs to.
        move_no: u64,
        /// The input.
        input: HeldInput,
    },
    /// The line's answer to a hold.
    LineHeld {
        /// The move it belongs to.
        move_no: u64,
        /// Whether it stands still.
        outcome: HoldOutcome,
    },
    /// What the user asked about the root's account.
    RootAccount(RootAccountRequest),
    /// Append an explicit profile epoch from Home.
    Epoch {
        /// Frozen profile and roster.
        epoch: Box<OrchestrationSnapshot>,
    },
    /// Interrupt the root only if the exact named turn is still active.
    InterruptRoot {
        /// Exact turn id observed by Home.
        turn: String,
    },
    /// Close a managed node and its subtree on behalf of a wire attachment.
    CloseNode {
        /// Attached node whose grant authorizes the operation.
        caller: String,
        /// Exact selected node.
        target: String,
    },
    /// Interrupt a managed node's running turn on behalf of a wire attachment.
    InterruptNode {
        /// Attached node whose grant authorizes the operation.
        caller: String,
        /// Exact selected node.
        target: String,
    },
    /// Close, in postorder, every non-root node that has not ended.
    StopAll {
        /// Attached node whose grant authorizes the operation.
        caller: String,
    },
    /// The user's message to a sub-agent, sent by any of their devices.
    MessageNode {
        /// The sub-agent.
        target: String,
        /// The user's words.
        text: String,
        /// When Home took it, Unix milliseconds.
        sent_at_ms: u64,
    },
    /// The operator deleted a queued follow-up before its line started it.
    QueueWithdrawn {
        /// The line that held it.
        line: NodeLineId,
        /// The follow-up's command id.
        command: String,
    },
    /// A line's unstarted turn waits on a configure or session open that
    /// backs off a transient failure, such as a credential gateway outage.
    /// Sent again when the reason changed.
    LineDeferred {
        /// The waiting line.
        line: NodeLineId,
        /// The unstarted turn's command id.
        command: String,
        /// Redacted reason of the latest failure.
        reason: String,
        /// The account whose sign-in ends it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<AccountTarget>,
    },
}

/// A user's request about the account the root runs on.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum RootAccountRequest {
    /// Move the root to another account of its provider.
    Move {
        /// The account the user saw it run on.
        from: String,
        /// The account to go on with.
        to: String,
        /// The turn a usage limit stopped, to resubmit there.
        turn: Option<String>,
    },
    /// Resubmit the turn a usage limit stopped, once, when the limit resets.
    ContinueAtReset {
        /// The failed root turn.
        turn: String,
    },
    /// Withdraw that before the tree acted on it.
    CancelContinue {
        /// The failed root turn; none withdraws whichever is waiting.
        turn: Option<String>,
    },
}

/// Why the tree did not do what a [`RootAccountRequest`] asked.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RootAccountRefused {
    /// The reason the client is given.
    pub account_refused: plakd_wire_types::AccountChoiceRefusal,
}

/// An attachment baseline or a latest-wins frame. A skipped revision is
/// repaired by replacing the baseline, never by reconstructing a lost delta.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TreeFrame {
    /// Tree-wide committed sequence.
    pub sequence: u64,
    /// The requested node.
    pub node: String,
    /// Durable tree roster in preorder.
    pub roster: Vec<NodeRecord>,
    /// Exact committed transcript rows in key order.
    pub transcript: Vec<crate::hosted::sessions::TranscriptRow>,
    /// Current tree state.
    pub state: crate::orchestration::tree::TreeAdmissionState,
}

/// One pending delivery, with the already committed sender watermark.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TreeDelivery {
    /// The envelope to deliver unchanged.
    pub envelope: Envelope,
    /// Receipts at or below this sequence can be pruned.
    pub ack: i64,
}

/// Home's root create. The profile includes the exact frozen roster; a
/// mutable profile name alone cannot reproduce an admitted tree on reset.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTree {
    /// Stable host identity used by runner consent.
    pub home_id: String,
    /// Exact destination tree id.
    pub tree_id: String,
    /// Product session allocated by Home.
    pub session_id: String,
    /// Home's selected settings snapshot revision.
    pub settings_revision: u64,
    /// Resolved profile and working set.
    pub profile: TreeProfile,
    /// Runner placement and workspace, resolved before publication.
    pub runner: RunnerDisplay,
    /// Exact source history, absent for an empty new session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<HistorySeed>,
    /// Bounded projected root transcript rows carried into a forked session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported_rows: Vec<crate::hosted::sessions::TranscriptRow>,
    /// The repository to clone to the workspace before the root line is
    /// created there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone: Option<plakd_wire_types::projects::Repository>,
}

/// Frozen profile passed in Home's create intent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeProfile {
    /// Name selected by the operator or the default profile.
    pub name: Option<String>,
    /// Exact orchestration epoch, including the resolved roster.
    pub epoch: OrchestrationSnapshot,
    /// Product composition selection.
    pub composition: CompositionSelection,
}

/// Applied receipt for Home's create intent.
/// New variants must follow the read-before-write object protocol revision rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreateTreeReceipt {
    /// Tree genesis, root metadata, and the line create intent are committed.
    Created,
}

/// Latest-wins observational stream; never evidence of a committed effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TreeProjection<T> {
    /// Object protocol revision.
    pub proto: u32,
    /// Source and destination identities.
    pub stream: Stream,
    /// Monotone revision in this projection stream.
    pub revision: u64,
    /// Directory row or live delta batch.
    pub body: T,
}

/// One latest-wins batch of live line deltas, separate from the committed
/// fact stream. Its destination names the owning tree; the platform delivers
/// it straight to Home, which can drop it on mismatch or reset.
pub type LineDeltas = TreeProjection<Vec<Value>>;

mod actor;
mod coordinator;
pub use actor::{
    AttachOutcome, DeliverOutcome, ForgetReply, TreeActor, TreeAdmission, TreePlatform,
};
pub use coordinator::{
    DirectoryUpdate, ForkSource, OwedPublication, ProcessTarget, TreeCoordinator, VcsHost,
    refused_delivery, refused_forgetting,
};
