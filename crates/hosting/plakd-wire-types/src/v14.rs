//! Protocol 14 client frames and their product DTOs.

use crate::observation::ObservationClass;
use crate::views::transcript::{RowKey, TranscriptScope};
use crate::wire::{AttachmentId, ClientDraftId, NodeAddress, RequestId, RunnerLabel};
use serde::{Deserialize, Serialize};

pub use crate::lifecycle::{HostLifecyclePhase, HostLifecycleReason, HostLifecycleTarget};

mod directory;
pub use directory::*;
mod root_account;
pub use root_account::*;
#[cfg(feature = "schema")]
mod schema;
#[cfg(feature = "schema")]
pub use schema::schema;
mod service_tier;
pub use service_tier::*;
mod shared;
use shared::{
    SharedAnswer, SharedClientFrame, SharedHostFrame, SharedObservation, SharedOp, SharedRefusal,
};
mod transcript;
pub use transcript::*;
mod usage;
pub use usage::*;

/// The exact client and host handshake version.
pub use crate::wire::WIRE_VERSION;
/// The name in `caps` for `agent_transcript_stream` and `agent_activity`: a
/// client that decodes both names it in `hello`, and a host that sends them
/// answers it in `welcome`.
pub const AGENT_UPDATES: &str = "agent_updates";
/// The name in `caps` for `result` of a tree's nodes: a client that decodes it
/// names it in `hello`, and a host that sends it answers it in `welcome`.
pub const AGENT_RESULTS: &str = "agent_results";
/// The name in `caps` for a change of a queued message whose answer comes
/// after the new queue and says what became of it: accepted, or refused, as
/// [`RequestRefusalV14::QueueItemChanged`] when the message has another revision
/// or left the queue. Without it the answer comes first and says nothing yet;
/// `queue_edit_applied` or `queue_edit_refused` follows, naming the message.
pub const QUEUE_ANSWERS: &str = "queue_answers";
/// The name in `caps` for [`PageItem::origin`] and [`LiveRowLength::caught_up`]
/// in the attached node's own transcript. They replace
/// [`ObservationV14::TranscriptAdmission`], which the host then does not send.
pub const ROW_ORIGINS: &str = "row_origins";
/// The reviewed schema served by `plak wire schema` without the generator.
pub const PINNED_SCHEMA: &str = include_str!("../tests/fixtures/protocol-14-wire-schema.json");
pub const PAGE_TARGET_BYTES: usize = 256 * 1024;
pub const SESSION_PREVIEW_BYTES: usize = 160;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum ClientFrame {
    Draft(ClientFrameV14),
    Shared(Box<SharedClientFrame>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "frame", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientFrameV14 {
    Request { id: RequestId, op: Box<Op> },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Op {
    Draft(OpV14),
    Shared(Box<SharedOp>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpV14 {
    /// Enable optional metadata and typed pending creation on this socket.
    EnableExtensions,
    SessionLookup {
        session: String,
    },
    QueueItemRead {
        attachment: AttachmentId,
        id: String,
        revision: u64,
        #[serde(default)]
        offset: u64,
    },
    AgentHistory {
        attachment: AttachmentId,
        agent: String,
        cursor: HistoryCursor,
    },
    AgentTranscriptRow {
        attachment: AttachmentId,
        agent: String,
        row: RowKey,
        offset: u64,
    },
    Attach {
        node: NodeAddress,
        /// Resume only an exact retained viewport for this node in this host generation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained: Option<RetainedRevision>,
    },
    OlderHistory {
        attachment: AttachmentId,
        cursor: HistoryCursor,
    },
    ReadTranscriptRow {
        attachment: AttachmentId,
        row: RowKey,
        /// Start of the requested body slice, at a UTF-8 boundary.
        offset: u64,
    },
    AttachmentStatus {
        attachment: AttachmentId,
    },
    /// Resubmit the root turn a usage limit stopped, once, when the limit
    /// resets ([`RootLimit`]). Kept across host restarts.
    ContinueAtReset {
        attachment: AttachmentId,
        turn_id: String,
    },
    /// Withdraw that request before the host acts on it.
    CancelContinue {
        attachment: AttachmentId,
        turn_id: String,
    },
    /// Move the root from account `from` to `to` of the same kind. Refused
    /// when the root no longer runs on `from`.
    MoveRootAccount {
        attachment: AttachmentId,
        from: String,
        to: String,
        /// The turn a usage limit stopped, to resubmit once on `to`. Refused
        /// when it is no longer the [`RootLimit`]'s; absent resubmits nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum HostFrame {
    Draft(Box<HostFrameV14>),
    Shared(Box<SharedHostFrame>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "frame", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostFrameV14 {
    Response {
        id: RequestId,
        outcome: Outcome,
    },
    Event {
        attachment: AttachmentId,
        seq: u64,
        class: ObservationClass,
        observation: Box<Observation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<ClientDraftId>,
        blobs: Vec<String>,
    },
    /// Attach first page or replacement baseline. Parts are ordered from zero.
    Snapshot(Baseline),
    /// A logical older page; parts do not advance the history cursor.
    HistoryPage {
        attachment: AttachmentId,
        id: RequestId,
        part: u32,
        last: bool,
        items: Vec<PageItem>,
        has_older: bool,
        older_rows: u64,
        older_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        older_cursor: Option<HistoryCursor>,
    },
    AttachmentStatus {
        attachment: AttachmentId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<RequestId>,
        states_replaced: u64,
        events_dropped: u64,
        deltas_evicted: u64,
        patches_skipped: u64,
        baselines_sent: u64,
        seq_gaps: u64,
        bytes_queued: u64,
        queue_len: u64,
    },
    /// The blob was definitely not admitted. Silence is not this outcome.
    BlobRefused {
        id: String,
        reason: BlobRefusal,
    },
    Directory {
        attachment: AttachmentId,
        seq: u64,
        snapshot: bool,
        rows: Vec<SessionRow>,
    },
    OptionsProgress {
        request_id: RequestId,
        runner: RunnerLabel,
        phase: Option<RunnerPhase>,
        row: Option<Box<RunnerOptions>>,
    },
    /// Advisory after Welcome; not a handshake result or admission verdict.
    HostLifecycle {
        host_generation: u64,
        phase: HostLifecyclePhase,
        reason: HostLifecycleReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<HostLifecycleTarget>,
        /// At send time, from the host's monotonic deadline, not wall time.
        /// Zero means elapsed or no active countdown.
        seconds_remaining: u64,
        /// Optional wall-clock deadline (RFC 3339 UTC); for display only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
        deadline_at: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "retry_hint"
        )]
        #[cfg_attr(feature = "schema", schemars(range(max = 30000)))]
        retry_after_ms: Option<u32>,
    },
    /// Somebody signed in to a provider account through this host, sent when
    /// both sides named [`sign_in::CAPABILITY`](crate::sign_in::CAPABILITY).
    SignIn {
        account: String,
        /// Whether it is certain; otherwise the account may be signed in.
        known: bool,
    },
}

fn retry_hint<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    let value = Option::<u32>::deserialize(d)?;
    if value.is_some_and(|value| value > 30_000) {
        return Err(serde::de::Error::custom("retry_after_ms exceeds 30000"));
    }
    Ok(value)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BlobRefusal {
    Malformed,
    TooLarge,
    PendingLimit,
    Discarded,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(Box<Answer>),
    Refused(Box<RequestRefusal>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Answer {
    Draft(AnswerV14),
    Shared(Box<SharedAnswer>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "answer", rename_all = "snake_case", deny_unknown_fields)]
pub enum AnswerV14 {
    QueueItem {
        id: String,
        revision: u64,
        offset: u64,
        end: u64,
        text: String,
        last: bool,
    },
    Attached {
        attachment: AttachmentId,
        transcript: AttachTranscript,
    },
    HistoryStarted,
    TranscriptRow {
        row: RowKey,
        offset: u64,
        end: u64,
        text: String,
        last: bool,
    },
    AttachmentStatusRequested,
    Sessions {
        rows: Vec<SessionRow>,
    },
    Options {
        options: Box<SessionOptions>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum RequestRefusal {
    Draft(RequestRefusalV14),
    Shared(SharedRefusal),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "refusal", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestRefusalV14 {
    CreationPending,
    QueueItemChanged,
    /// Prune, line-head rebind, or a cursor outside the attachment's scope.
    CursorExpired,
    PlacementRefused {
        runner: RunnerLabel,
        reason: Box<PlacementReason>,
    },
    /// The answer to a refused `ContinueAtReset`, `CancelContinue` or
    /// `MoveRootAccount`. Nothing changed.
    AccountChoiceRefused {
        reason: Box<crate::AccountChoiceRefusal>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Observation {
    Shared(Box<SharedObservation>),
    Draft(ObservationV14),
}

/// Extended queue preview. Legacy snapshots still decode as Shared.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct QueueItem {
    pub id: String,
    pub revision: u64,
    pub rejected: bool,
    pub text: String,
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub image_count: usize,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "kind",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ObservationV14 {
    /// Authoritative association for a committed transcript key. Absence
    /// means the projector could not identify the originating submission.
    TranscriptAdmission {
        row: RowKey,
        client_id: ClientDraftId,
    },
    QueueSnapshot {
        items: Vec<QueueItem>,
        drain: crate::observation::QueueDrainState,
    },
    Extension(SurfaceObservation),
    TemplateReadiness(Vec<TemplateRow>),
    TranscriptStream(TranscriptStream),
    /// Live text of the open sub-agent transcript. Sent only when both sides
    /// named [`AGENT_UPDATES`].
    AgentTranscriptStream(AgentTranscriptStream),
    /// What agents are doing now, for each agent where it changed. Sent only
    /// when both sides named [`AGENT_UPDATES`]; `topology_navigator_snapshot`
    /// carries it for every agent.
    AgentActivity(Vec<AgentActivity>),
    TranscriptToolStream {
        scope: TranscriptScope,
        tool: Box<crate::wire::WireToolItem>,
    },
    UsageLimits(Box<UsageLimitsView>),
    /// State: replaces the attachment's recorded usage. Sent with a first
    /// page and whenever a finished turn changes it.
    SessionUsage(Box<SessionUsageView>),
    /// State: replaces the attachment's root account. Sent with a root
    /// attach and on every change, only to a client whose `Hello.caps` names
    /// [`ROOT_ACCOUNT_CAP`].
    RootAccount(Box<RootAccountView>),
}
