use crate::views::ChildProgress;
use crate::views::transcript::{RowKey, TranscriptScope};
use crate::wire::{AttachmentId, ClientDraftId, FramedTranscriptRow};
use serde::{Deserialize, Serialize};

/// Opaque stable position before a whole turn, scoped to session and line
/// head. Appends and same-key re-exec do not invalidate it; prune does.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct HistoryCursor(pub String);

/// A retained viewport, never valid across host generations or nodes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RetainedRevision {
    pub host_generation: u64,
    pub revision: u64,
    /// Host-allocated token for the exact scope, line head and viewport.
    pub token: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttachTranscript {
    /// Replace from a full newest page even if a retained revision was sent.
    FirstPage,
    /// Apply only when the client still holds this exact starting revision.
    Replay {
        from: RetainedRevision,
        to: RetainedRevision,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Baseline {
    pub attachment: AttachmentId,
    pub scope: TranscriptScope,
    pub revision: RetainedRevision,
    pub part: u32,
    pub last: bool,
    /// Ascending transcript order within this logical page.
    pub items: Vec<PageItem>,
    pub has_older: bool,
    pub older_rows: u64,
    /// UTF-8 body bytes in all rows strictly before the logical page.
    pub older_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_cursor: Option<HistoryCursor>,
    /// Lengths of live rows on this part, in UTF-8 bytes. All parts together
    /// give the lengths of every live row at the baseline boundary.
    pub live_rows: Vec<LiveRowLength>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PageItem {
    pub key: RowKey,
    pub row: FramedTranscriptRow,
    /// Omitted UTF-8 body bytes. Read the untruncated body by key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_bytes: Option<u64>,
    /// Where the row came from. Sent only when both sides named
    /// [`ROW_ORIGINS`](super::ROW_ORIGINS); a row without one tells nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RowOrigin>,
    /// On a `user` or `steer` row whose origin is a message: the turn that the
    /// message started or joined, as `turn_lifecycle` names it. None where the
    /// host did not know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

/// What a transcript row came from.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RowOrigin {
    /// The message of this `client_id`: its user or steer row, or the notice
    /// that says it was not taken.
    Message(ClientDraftId),
    /// The model reply of this id: its live row, the rows it was stored as and
    /// those of the tools it called itself.
    Reply(String),
}

impl RowOrigin {
    /// The message that root command `id` carries. Other commands have ids of
    /// another form.
    #[must_use]
    pub fn message(id: &str) -> Option<Self> {
        id.parse().ok().map(Self::Message)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LiveRowLength {
    pub row: RowKey,
    pub len: u64,
    /// The stored rows hold all that came before this reply: an earlier one
    /// that is not among them was given up. Sent only when both sides named
    /// [`ROW_ORIGINS`](super::ROW_ORIGINS).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub caught_up: bool,
}

/// Assistant or reasoning text at a stable row in this attachment's scope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TranscriptStream {
    pub row: RowKey,
    /// Inclusive byte offset before this delta.
    pub offset: u64,
    /// Exclusive byte offset after this delta: offset + UTF-8 length of text.
    pub end: u64,
    pub text: String,
}

/// Assistant text a sub-agent is streaming, for the sub-agent transcript this
/// attachment has open. Text at offset zero starts a live row at `row`, which
/// sorts after every committed row. The patch that saves or drops the text
/// deletes that key; a snapshot of the agent drops the row without naming it,
/// and text still streaming then starts again at offset zero.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentTranscriptStream {
    /// The open sub-agent, as its transcript scope names it.
    pub agent: String,
    pub row: RowKey,
    /// Inclusive byte offset before this delta.
    pub offset: u64,
    /// Exclusive byte offset after this delta: offset + UTF-8 length of text.
    pub end: u64,
    pub text: String,
}

/// What one agent of the attached tree is doing now.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AgentActivity {
    /// The agent's `agent_id` in the tree.
    pub agent: String,
    /// Replaces the node's `live_progress`; null once its turn ended.
    pub progress: Option<ChildProgress>,
}
