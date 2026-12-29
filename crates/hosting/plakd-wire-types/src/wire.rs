//! Wire v2: the framed protocol every frontend speaks to a host
//! (spec 02 §4.4).
//!
//! # Framing
//!
//! One JSON object per line (NDJSON) in both directions, at most
//! [`MAX_LINE_BYTES`] including the newline. A line over the cap is refused
//! before it is held in full. Every object carries `frame`, its kind.
//! Anything too large for one line travels in parts: image bytes as
//! [`BlobChunk`]s of at most [`BLOB_CHUNK_BYTES`], referenced by id from
//! the intent or observation that carries them ([`take_images`]), and
//! presentation snapshots as [`SnapshotPage`]s of one revision.
//!
//! # Handshake
//!
//! The client's first frame is [`Hello`]. The host answers [`Welcome`] or
//! [`HostFrame::Refused`] and closes; the protocol version must match
//! exactly ([`admit_hello`]). Nothing else is read before the handshake.
//!
//! # Requests and events
//!
//! A [`ClientFrame::Request`] gets exactly one [`HostFrame::Response`] with
//! its id: an answer, or a typed [`RequestRefusal`]. An intent's answer is
//! [`Answer::Accepted`], admission into the node's mailbox; what the intent
//! does comes back as observations. Observations arrive as
//! [`HostFrame::Event`]s on an attachment with the attachment's sequence
//! number and their [`ObservationClass`]. A reconnect is a fresh attach:
//! there is no replay, and the attach snapshot carries every state.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::intent::{Draft, Never, SessionIntent};
use crate::observation::{ObservationClass, SessionObservation};
use crate::views::transcript::{TranscriptItem, TranscriptScope};

mod accounts;
mod directory;
mod runner_label;
pub use accounts::{AccountChoice, AccountOption, KindAccounts};
pub use runner_label::RunnerLabel;
mod draft;
pub use draft::{ClientDraftId, InvalidClientDraftId};
mod host_lifecycle;
mod lifecycle;
pub use host_lifecycle::{BridgeUnavailableReason, HostLifecycle};
pub use lifecycle::{InvalidTitleKind, LifecycleReason, MAX_LIFECYCLE_IDS, validate_title};
mod placement;
mod tool;
mod tool_rows;
pub use directory::{
    HostedElsewhere, LiveWork, ResidentReason, SessionActivity, SessionEnvironment,
    SessionResidency, SessionRow,
};
pub use placement::{
    BindingRefusalKind, CreationModel, DiscoveredWorkspace, PlacementReason, RecentWorkspace,
    RepositoryHead, RepositoryMetadata, RunnerOptions, RunnerPhase, RunnerStatus, RunnerVersion,
    SessionOptions, WorkspaceOptions, WorkspaceProbe, WorkspaceRefusalKind,
};
pub use tool::WireToolItem;
pub use tool_rows::{FramedObservation, FramedTranscriptRow};

/// The wire protocol version; a peer with another is refused. 3 dropped
/// `hello`'s locality; 4 lets a welcome name no session and adds the
/// session directory's requests and frames; 5 adds explicit placement,
/// directory lifecycle and process-lifetime draft admission identity;
/// 6 adds attachment-free host requests and principal-bound welcome extensions.
/// 7 adds consented account/configuration writes; 8 adds bounded saved-workspace
/// Files/Changes reads and per-account credential-refresh observations.
/// 9 adds consented operator terminals, independent credited streams and residency.
/// 10 adds directory creation timestamps and detailed semantic validation issues.
/// 11 adds host state identity, advisory planned lifecycle and typed bridge refusals.
/// 12 adds session account choices, account-choice refusals, the account
/// switch, the failed-turn usage limit and console custody.
/// 13 adds retained transcript viewports, typed directory and console facts,
/// and attachment, blob and host lifecycle outcomes.
pub const WIRE_VERSION: u32 = 14;

/// The most bytes one line holds, newline included.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// The most raw bytes one blob chunk carries.
pub const BLOB_CHUNK_BYTES: usize = 1024 * 1024;

/// The most pages one snapshot takes.
pub const MAX_SNAPSHOT_PAGES: u32 = 64;

/// The most encoded row bytes one snapshot takes: twice the presentation
/// bound, for the encoding.
pub const MAX_SNAPSHOT_BYTES: usize = 2 * crate::views::presentation::MAX_PRESENTATION_BYTES;

/// Maximum JSON-encoded size of one keyed transcript item on a snapshot page.
pub const MAX_SNAPSHOT_ROW_BYTES: usize = 8 * 1024 * 1024;

/// A request's id, chosen by the client and unique on its connection.
pub type RequestId = u64;

/// An attachment's id, chosen by the host.
pub type AttachmentId = u64;

/// The node an attachment targets: the root or a child of a tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct NodeAddress {
    /// The tree.
    pub tree_id: String,
    /// The node within it; the root's own id addresses the root.
    pub agent_id: String,
}

/// The client's first frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Hello {
    /// The client's [`WIRE_VERSION`].
    pub proto: u32,
    /// The client binary's build id.
    pub binary_id: String,
    /// Optional functions the client supports.
    pub caps: Vec<String>,
}

/// The host's answer to an admitted [`Hello`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Welcome {
    /// Product capabilities for this connection; required even when null.
    #[serde(deserialize_with = "crate::required")]
    #[cfg_attr(
        feature = "schema",
        schemars(required, schema_with = "crate::nullable::<Never>")
    )]
    pub extension: Option<Never>,
    /// The host's [`WIRE_VERSION`].
    pub proto: u32,
    /// The host binary's build id.
    pub binary_id: String,
    /// This host process's generation; it changes on every host start.
    pub host_generation: u64,
    /// Native state identity; empty for an ephemeral, extension-free session host.
    pub state_key: String,
    /// Optional functions the host supports.
    pub caps: Vec<String>,
    /// The session this connection serves, when it serves one: a host of
    /// many sessions names none, and its client finds them in the
    /// session directory ([`Op::ListSessions`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<WelcomeSession>,
}

/// The one session a connection serves, as its welcome names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WelcomeSession {
    /// The durable session id.
    pub session_id: String,
    /// The session's agent tree; not always the session id (a rebound
    /// session's tree is its lineage's).
    pub tree_id: String,
    /// The session's root node, the address an attach to the root names.
    pub root: NodeAddress,
}

/// Why the host refused a handshake.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HandshakeRefusal {
    /// The bridge verified hello but could not reach a suitable host.
    BridgeUnavailable {
        /// Closed discovery classification, never raw diagnostics or paths.
        reason: BridgeUnavailableReason,
        /// Advisory retry delay, never permission to replay a request.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "host_lifecycle::retry"
        )]
        #[cfg_attr(feature = "schema", schemars(range(max = 30000)))]
        retry_after_ms: Option<u32>,
    },
    /// The versions differ; neither side adapts.
    VersionMismatch {
        /// The host's version.
        host: u32,
        /// The client's.
        client: u32,
    },
    /// The first frame was not a hello.
    Malformed {
        /// What was wrong.
        detail: String,
    },
    /// The host takes no more connections now.
    Busy,
    /// The session the connection would serve could not be opened.
    Unavailable {
        /// Why.
        detail: String,
    },
}

/// The host's answer to `hello`: [`Welcome`], or the refusal.
///
/// # Errors
///
/// [`HandshakeRefusal::VersionMismatch`] unless `hello.proto` is exactly the
/// version the endpoint advertised in `welcome`.
pub fn admit_hello(hello: &Hello, welcome: Welcome) -> Result<Welcome, HandshakeRefusal> {
    if hello.proto != welcome.proto {
        return Err(HandshakeRefusal::VersionMismatch {
            host: welcome.proto,
            client: hello.proto,
        });
    }
    Ok(welcome)
}

/// One request a client sends.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    /// Attachment-free product operation, routed outside session admission.
    Host {
        /// Product-owned closed request vocabulary.
        request: Never,
    },
    /// Attach to a node.
    Attach {
        /// The node.
        node: NodeAddress,
    },
    /// Detach; the node keeps running.
    Detach {
        /// The attachment.
        attachment: AttachmentId,
    },
    /// Send an intent to the attached node.
    Intent {
        /// The attachment.
        attachment: AttachmentId,
        /// The intent, its images' bytes taken out into `blobs`.
        intent: SessionIntent,
        /// Wire-only submission identity; required by the multi-session host
        /// for prompt, follow-up, steer and topology mail, ignored by local acceptors.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<ClientDraftId>,
        /// The blobs holding its images' bytes, in image order.
        blobs: Vec<String>,
    },
    /// Liveness.
    Ping,
    /// Re-resolve the session's binding and open it again.
    RetryAttach {
        /// The requester: the connection's root attachment.
        attachment: AttachmentId,
        /// The client's id for the request, unique among its own, echoed
        /// on every `moved` the request causes.
        request_id: String,
    },
    /// Switch the session to the user's session `session`.
    ResumeSession {
        /// The requester: the connection's root attachment.
        attachment: AttachmentId,
        /// As [`Op::RetryAttach`]'s.
        request_id: String,
        /// The durable session id.
        session: String,
    },
    /// Carry the session's history into a new session on the current
    /// root binding.
    Rebind {
        /// The requester: the connection's root attachment.
        attachment: AttachmentId,
        /// As [`Op::RetryAttach`]'s.
        request_id: String,
        /// Why exact reopen cannot continue, or the operator's own reason.
        cause: String,
    },
    /// Stop the session `session`: its running turn is cancelled with the
    /// root's `interrupt{stopped}` recorded first, its background processes
    /// are stopped, its running and held sub-agents are interrupted with
    /// cause `stopped`, and a held or pending continuation is ended, so
    /// nothing continues by itself. A host-level request, naming the
    /// session rather than an attachment, so a session nobody attaches can
    /// be stopped; a connection has one in flight. Answered `stopped` once
    /// the stop is durable, `unknown_session` for a session the host does
    /// not serve, or `session_unavailable` when the stop could not be
    /// recorded or did not finish within the host's bound. Repeating it is
    /// harmless: a stopped session's stop records nothing more.
    StopSession {
        /// The durable session id.
        session: String,
    },
    /// The host's sessions, newest first: a one-shot read of the session
    /// directory, needing no attachment.
    ListSessions {
        /// Only the sessions of this workspace, when given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        /// Pinned runner id, required for nonlocal workspace filters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runner: Option<String>,
        /// Include archived and active sessions; defaults to active only.
        #[serde(default)]
        include_archived: bool,
    },
    /// Opens the connection's one host attachment: the session directory,
    /// as a snapshot of its rows and then each row that changes.
    WatchSessions {
        /// Include archived and active rows.
        #[serde(default)]
        include_archived: bool,
    },
    /// Closes the host attachment.
    UnwatchSessions {
        /// The host attachment.
        attachment: AttachmentId,
    },
    /// Creates a session in `workspace`, dormant until attached.
    NewSession {
        /// Explicit pinned runner selection; no implicit host/client default.
        runner: RunnerLabel,
        /// An existing directory, the session's workspace.
        workspace: String,
        /// User-facing profile; cannot be combined with template or model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        /// The root template; the workspace's `[root] agent` when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        template: Option<String>,
        /// Advanced root-only model override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<CreationModel>,
        /// A uuid the client draws for each new-session action. It decides
        /// the new session's id, so a retry of the same action answers the
        /// session it created and never makes a second one.
        request_id: String,
        /// Explicit account choices, `kind` to a full account reference.
        /// Absent means the host fills each kind it uses.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accounts: Vec<AccountChoice>,
    },
    /// Creates a session of a stored project on one machine: in the
    /// project's main folder there, or in a clone the session makes first.
    /// Answered as `new_session` is.
    NewProjectSession {
        /// The paired machine.
        runner: RunnerLabel,
        /// The project's id.
        project: String,
        /// Exact profile; the project's default when neither it, `template`
        /// nor `model` is given. Not combined with those.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        /// The root template.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        template: Option<String>,
        /// Advanced root-only model override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<CreationModel>,
        /// As [`Op::NewSession`]'s: a retry of one action answers its session.
        request_id: String,
        /// As [`Op::NewSession`]'s.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accounts: Vec<AccountChoice>,
    },
    /// One bounded creation-picker read with request-scoped progress.
    SessionOptions {
        /// Optional runner-owned path validation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceProbe>,
    },
    /// Set or clear only the product title override, without opening a runtime.
    RenameSession {
        /// Full product session id.
        session: String,
        /// Null reveals the generated title again.
        #[serde(deserialize_with = "crate::required")]
        #[cfg_attr(
            feature = "schema",
            schemars(required, schema_with = "nullable_title_schema")
        )]
        title: Option<String>,
    },
    /// Reversible product visibility/read-only state, not runtime-history archival.
    ArchiveSession {
        /// Full product session id.
        session: String,
        /// Desired state; repeating it is an acknowledged no-op.
        archived: bool,
    },
    /// Confirmed guarded deletion through the product deletion service.
    DeleteSession {
        /// Full product session id.
        session: String,
        /// Explicitly abandon only this session's recovery-required children.
        #[serde(default)]
        abandon_children: bool,
        /// Archive even when a head job row has no terminal evidence.
        ///
        /// The processes are left running. Absent on an older caller, which
        /// still refuses those jobs.
        #[serde(default)]
        abandon_jobs: bool,
    },
    /// Detaches every attachment of `session` and releases it now, unless
    /// something other than an attachment keeps it resident.
    ReleaseSession {
        /// The durable session id.
        session: String,
    },
}

#[cfg(feature = "schema")]
fn nullable_title_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = crate::nullable::<String>(generator);
    schema.insert("minLength".into(), 1.into());
    schema.insert("maxLength".into(), 128.into());
    schema
}

impl Op {
    /// The op's wire name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Host { .. } => "host",
            Self::Attach { .. } => "attach",
            Self::Detach { .. } => "detach",
            Self::Intent { .. } => "intent",
            Self::Ping => "ping",
            Self::RetryAttach { .. } => "retry_attach",
            Self::ResumeSession { .. } => "resume_session",
            Self::Rebind { .. } => "rebind",
            Self::StopSession { .. } => "stop_session",
            Self::ListSessions { .. } => "list_sessions",
            Self::WatchSessions { .. } => "watch_sessions",
            Self::UnwatchSessions { .. } => "unwatch_sessions",
            Self::NewSession { .. } => "new_session",
            Self::NewProjectSession { .. } => "new_project_session",
            Self::SessionOptions { .. } => "session_options",
            Self::RenameSession { .. } => "rename_session",
            Self::ArchiveSession { .. } => "archive_session",
            Self::DeleteSession { .. } => "delete_session",
            Self::ReleaseSession { .. } => "release_session",
        }
    }
}

/// The answer to an admitted request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "answer", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    /// Private attachment-free product response.
    Host {
        /// Product-owned closed response vocabulary.
        response: Never,
    },
    /// Attached; the attach snapshot follows as events and pages.
    Attached {
        /// The new attachment.
        attachment: AttachmentId,
    },
    /// Detached.
    Detached,
    /// The intent entered the node's mailbox.
    Accepted {
        /// True certifies an identical submission was durably admitted;
        /// false means only mailbox entry.
        duplicate: bool,
    },
    /// Liveness.
    Pong,
    /// The session's work stopped, durably (`stop_session`).
    Stopped {
        /// Cancellation is durable, but runner stop effects remain unresolved.
        runner_pending: bool,
    },
    /// Aggregate bounded picker result after all progress for this request.
    Options {
        /// Runners, choices and optional workspace validation.
        options: Box<SessionOptions>,
    },
    /// The title override committed.
    Renamed {
        /// Product session id.
        session: String,
        /// Effective title after applying or clearing the override.
        title: Option<String>,
    },
    /// Product archive flag committed.
    ArchiveUpdated {
        /// Product session id.
        session: String,
        /// Authoritative archive state.
        archived: bool,
    },
    /// Guarded cleanup completed, including final product record removal.
    Deleted {
        /// Deleted product session id.
        session: String,
    },
    /// The session request switched the session to the one rooted at
    /// `node`; the requester's `moved` follows.
    Moved {
        /// The new session's root.
        node: NodeAddress,
    },
    /// The session directory's rows (`list_sessions`).
    Sessions {
        /// Newest first.
        rows: Vec<SessionRow>,
    },
    /// The host attachment is open (`watch_sessions`); its `directory`
    /// frames follow.
    Watching {
        /// The host attachment.
        attachment: AttachmentId,
    },
    /// The session `new_session` created, or had created for the same
    /// request id.
    Created {
        /// The durable session id.
        session: String,
        /// Its root node, which an attach names.
        node: NodeAddress,
        /// The environment its tools run with.
        environment: SessionEnvironment,
    },
    /// The session released (`release_session`): it is dormant.
    Released,
    /// The session stays resident (`release_session`): its attachments
    /// were detached, and this keeps it.
    Resident {
        /// What keeps it.
        reason: ResidentReason,
    },
}

/// The detail of [`RequestRefusal::Malformed`] for a request whose id the host
/// already holds for a request that differs. It does not say what became of
/// that one.
pub const REQUEST_ID_BOUND: &str = "request id is already bound to different input";

/// The detail of [`RequestRefusal::SessionUnavailable`] for a request that may
/// have been done.
pub const OUTCOME_UNKNOWN: &str = "outcome unknown; read state before retrying";

/// Why a request was refused. Nothing it asked for happened.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "refusal", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestRefusal {
    /// This connection cannot use the requested product console capability.
    CapabilityDisabled {
        /// The neutral capability, not a provider or account selector.
        capability: ConsoleCapability,
    },
    /// Console admission refused before starting work; connection stays open.
    RateLimited {
        /// Bounded delay before an explicit retry.
        retry_after_ms: u64,
    },
    /// The request expired; late completion is discarded, never retried.
    DeadlineExceeded,
    /// An identical submission still has no durable admission verdict.
    DraftPending {
        /// Submission identity, not an instruction to automatically resend.
        client_id: ClientDraftId,
    },
    /// New ids cannot enter; admitted duplicates still work without eviction.
    DraftRegistryFull {
        /// Process-generation bound, 100,000.
        limit: usize,
    },
    /// Runner/workspace admission failed before a product commit.
    PlacementRefused {
        /// Requested or saved runner identity.
        runner: RunnerLabel,
        /// Typed placement verdict.
        reason: Box<PlacementReason>,
    },
    /// Product binding failed independently of runner readiness.
    BindingRefused {
        /// Closed binding verdict.
        kind: BindingRefusalKind,
    },
    /// Directory lifecycle checks refused without execution or cleanup.
    SessionLifecycleRefused {
        /// Full product id.
        session: String,
        /// Closed lifecycle verdict.
        reason: LifecycleReason,
    },
    /// Archived sessions admit reads, but no execution or queue mutations.
    SessionArchived {
        /// Full product id.
        session: String,
    },
    /// The node's mailbox is full; try again.
    Backpressure,
    /// The same one-in-flight operation is already running.
    OneInFlight,
    /// The node is not running.
    Disconnected,
    /// The attached node's role does not take this intent.
    RefusedForRole {
        /// The intent's row in the role table.
        row: String,
    },
    /// No such node.
    UnknownNode,
    /// No such session on this host: `stop_session` named one it does not
    /// serve. A session another host serves is stopped by that host.
    UnknownSession,
    /// Another host process holds the node's tree; nothing was opened.
    TreeHostedElsewhere {
        /// The machine the holder runs on.
        host_name: String,
        /// The holder's binary id, when it recorded one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary: Option<String>,
        /// The holder's process id.
        pid: u32,
    },
    /// The node was the root of the session the connection's welcome named,
    /// which has since switched to the one rooted at `node`: attach that.
    Moved {
        /// The served session's root now.
        node: NodeAddress,
    },
    /// The node is closed: it never runs again.
    NodeClosed,
    /// The node is retiring: its host is releasing it.
    NodeRetiring,
    /// The node is outside the operator's reach: the operator reaches the
    /// nodes the tree's root may write to.
    OutOfReach,
    /// The tree refused the operator's mail; nothing was written.
    MailRefused {
        /// The tree's reason.
        detail: String,
    },
    /// No such attachment on this connection.
    NotAttached,
    /// The session request could not open its session; the session the
    /// connection serves is unchanged.
    SessionUnavailable {
        /// Why.
        detail: String,
    },
    /// The request could not be read.
    Malformed {
        /// What was wrong.
        detail: String,
    },
    /// This host does not do what the request asks yet.
    Unsupported {
        /// What it does not do.
        detail: String,
    },
    /// Creating or applying a profile needs an account choice for these kinds.
    /// Nothing was created or applied.
    AccountChoiceRequired {
        /// Kinds with no single ready account and no explicit choice.
        kinds: Vec<KindAccounts>,
    },
    /// An account choice does not name a ready account of that kind.
    /// Nothing was created, applied or switched.
    AccountChoiceInvalid {
        /// Kind the choice named.
        kind: String,
        /// Account the choice named.
        account: String,
        /// Why it was refused.
        reason: String,
    },
}

/// Closed attachment-free console read capabilities.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ConsoleCapability {
    /// Confirmed operator shell authority, independent of agent tools.
    Terminal,
    /// Read-only inspection of saved workspaces through the operator endpoint.
    FilesRead,
    /// Confirmed selected-account credential changes.
    CredentialsWrite,
    /// Confirmed, etag-checked home definition changes.
    ConfigWrite,
    /// Account status and recorded usage reads.
    AccountsRead,
    /// Home definitions, settings and metadata reads.
    ConfigRead,
}

/// A request's outcome.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Done.
    Ok(Answer),
    /// Refused.
    Refused(RequestRefusal),
}

/// One part of a blob.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BlobChunk {
    /// The blob, named by the frame that references it.
    pub id: String,
    /// Where this part starts.
    pub offset: u64,
    /// The part, standard base64.
    pub data: String,
    /// Whether this is the blob's last part.
    pub last: bool,
}

/// One page of an attachment's presentation snapshot. The pages of one
/// revision arrive in order; the last one completes the snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SnapshotPage {
    /// The attachment.
    pub attachment: AttachmentId,
    /// The snapshot's schema.
    pub schema: u32,
    /// The transcript it replaces.
    pub scope: TranscriptScope,
    /// Its revision.
    pub revision: u64,
    /// This page's position, from zero.
    pub page: u32,
    /// Its rows, in order.
    #[serde(
        serialize_with = "tool_rows::serialize_items",
        deserialize_with = "tool_rows::deserialize_items"
    )]
    #[cfg_attr(feature = "schema", schemars(with = "tool_rows::ItemsSchema"))]
    pub items: Vec<TranscriptItem>,
    /// Whether this is the last page.
    pub last: bool,
}

/// Frames a client sends.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "frame", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientFrame {
    /// The handshake.
    Hello(Hello),
    /// A request.
    Request {
        /// Its id.
        id: RequestId,
        /// What it asks.
        op: Op,
    },
    /// A blob part, sent before the request that references it.
    Blob(BlobChunk),
    /// The client is leaving.
    Bye,
}

/// Frames a host sends.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "frame", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostFrame {
    /// Advisory product lifecycle; never an acknowledgement of a client request.
    HostLifecycle {
        /// This process's generation, also carried by welcome.
        host_generation: u64,
        /// Product-owned lifecycle phase.
        phase: crate::lifecycle::HostLifecyclePhase,
        /// Product-owned planned transition reason.
        reason: crate::lifecycle::HostLifecycleReason,
        /// A validated destination, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<crate::lifecycle::HostLifecycleTarget>,
        /// Advisory retry hint, not admission or replay permission.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "host_lifecycle::retry"
        )]
        #[cfg_attr(feature = "schema", schemars(range(max = 30000)))]
        retry_after_ms: Option<u32>,
    },
    /// Private operator output, with an independent gap-free stream sequence.
    TerminalStream {
        /// Process-local terminal identity.
        terminal: String,
        /// Connection-scoped controller stream.
        stream: u64,
        /// Sequence from zero, independent of attachments.
        seq: u64,
        /// Product-owned raw-byte or lifecycle event.
        event: Never,
    },
    /// The handshake's answer.
    Welcome(Welcome),
    /// The handshake was refused; the host closes.
    Refused(HandshakeRefusal),
    /// A request's outcome.
    Response {
        /// The request's id.
        id: RequestId,
        /// Its outcome.
        outcome: Outcome,
    },
    /// One observation on an attachment.
    Event {
        /// The attachment.
        attachment: AttachmentId,
        /// Its sequence number on the attachment, from one, for gap
        /// detection; never replayed.
        seq: u64,
        /// Who receives it.
        class: ObservationClass,
        /// The observation, its images' bytes taken out into `blobs`.
        #[serde(
            serialize_with = "tool_rows::serialize_observation",
            deserialize_with = "tool_rows::deserialize_observation"
        )]
        #[cfg_attr(feature = "schema", schemars(with = "tool_rows::ObservationSchema"))]
        observation: SessionObservation,
        /// Process-local wire origin of accepted/rejected/restored drafts;
        /// never inserted in their shared bodies or stored rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<ClientDraftId>,
        /// The blobs holding its images' bytes, in image order.
        blobs: Vec<String>,
    },
    /// A page of an attachment's presentation snapshot.
    Snapshot(SnapshotPage),
    /// A blob part, sent before the event that references it.
    Blob(BlobChunk),
    /// The attachment fell behind on a required event and is detached;
    /// attach again for a fresh snapshot.
    ResyncRequired {
        /// The attachment.
        attachment: AttachmentId,
    },
    /// The session the attachment showed was replaced by another (`/new`,
    /// a resume, a rebind): the attachment has ended, and the client attaches
    /// `node`, the new session's root, fresh.
    Moved {
        /// The attachment that ended.
        attachment: AttachmentId,
        /// The node to attach next.
        node: NodeAddress,
        /// The session request that caused the switch, by its client's
        /// id; absent for a switch no session request caused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// The session directory, on the host attachment: a snapshot replaces
    /// every row the client holds, and a change replaces the rows it names.
    Directory {
        /// The host attachment.
        attachment: AttachmentId,
        /// Its sequence number on the host attachment, from one.
        seq: u64,
        /// Whether `rows` is the whole directory.
        snapshot: bool,
        /// The rows, newest first.
        rows: Vec<SessionRow>,
    },
    /// Bounded phase-change/completion progress, ending before the final response.
    OptionsProgress {
        /// The `session_options` request's connection-local frame id.
        request_id: RequestId,
        /// Canonical runner entry.
        runner: RunnerLabel,
        /// Probe phase; null denotes waiting for a probe-pool slot.
        phase: Option<RunnerPhase>,
        /// Completed runner row, emitted at most once per request/runner.
        row: Option<RunnerOptions>,
    },
    /// The attachment ended because its session is no longer resident on
    /// this host (`release_session`, or the session ended); an attach
    /// opens it again.
    Detached {
        /// The attachment that ended.
        attachment: AttachmentId,
    },
    /// The host is closing the connection.
    Bye,
}

/// A frame that could not be written or read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WireError {
    /// The line is over [`MAX_LINE_BYTES`].
    TooLarge,
    /// The line is not a frame.
    Malformed(String),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(formatter, "the frame is over {MAX_LINE_BYTES} bytes"),
            Self::Malformed(detail) => write!(formatter, "malformed frame: {detail}"),
        }
    }
}

impl std::error::Error for WireError {}

/// `frame` as one line, newline included.
///
/// # Errors
///
/// [`WireError::TooLarge`] when the line would be over the cap.
pub fn encode_line<T: Serialize>(frame: &T) -> Result<String, WireError> {
    let mut line =
        serde_json::to_string(frame).map_err(|error| WireError::Malformed(error.to_string()))?;
    line.push('\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(WireError::TooLarge);
    }
    Ok(line)
}

/// The frame one line holds, its newline optional.
///
/// # Errors
///
/// [`WireError::TooLarge`] over the cap; [`WireError::Malformed`] when it
/// is not a frame.
pub fn decode_line<T: DeserializeOwned>(line: &str) -> Result<T, WireError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(WireError::TooLarge);
    }
    serde_json::from_str(line.strip_suffix('\n').unwrap_or(line))
        .map_err(|error| WireError::Malformed(error.to_string()))
}

/// The drafts an intent carries.
fn intent_drafts(intent: &mut SessionIntent) -> Vec<&mut Draft> {
    match intent {
        SessionIntent::Prompt(draft)
        | SessionIntent::FollowUp(draft)
        | SessionIntent::Steer(draft) => {
            vec![draft]
        }
        _ => Vec::new(),
    }
}

/// Where a frame's image bytes go: the blobs, and their ids in image order.
#[derive(Debug, Default)]
pub struct TakenImages {
    /// The ids, in image order, for the frame's `blobs`.
    pub ids: Vec<String>,
    /// The chunks to send before the frame.
    pub chunks: Vec<BlobChunk>,
}

fn take_from(drafts: Vec<&mut Draft>, prefix: &str) -> TakenImages {
    use base64::Engine as _;
    let mut taken = TakenImages::default();
    for image in drafts.into_iter().flat_map(|draft| draft.images.iter_mut()) {
        let id = format!("{prefix}.{}", taken.ids.len());
        let bytes = std::mem::take(&mut image.bytes);
        let mut parts = bytes.chunks(BLOB_CHUNK_BYTES).peekable();
        let mut offset = 0_u64;
        if parts.peek().is_none() {
            taken.chunks.push(BlobChunk {
                id: id.clone(),
                offset: 0,
                data: String::new(),
                last: true,
            });
        }
        while let Some(part) = parts.next() {
            taken.chunks.push(BlobChunk {
                id: id.clone(),
                offset,
                data: base64::engine::general_purpose::STANDARD.encode(part),
                last: parts.peek().is_none(),
            });
            offset += u64::try_from(part.len()).unwrap_or(u64::MAX);
        }
        taken.ids.push(id);
    }
    taken
}

/// Takes the image bytes out of `intent` into blobs named `<prefix>.<n>`.
pub fn take_images(intent: &mut SessionIntent, prefix: &str) -> TakenImages {
    take_from(intent_drafts(intent), prefix)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod p5_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod host_tests;
