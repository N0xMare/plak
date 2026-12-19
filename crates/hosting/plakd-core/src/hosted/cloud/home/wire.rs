//! Protocol 14 at the hosted Home boundary. The binding routes these actions
//! and carries encoded frames; it does not parse client protocol JSON.

mod directory;
mod viewport;

use crate::hosted::cloud::line::QueueEdit;
use plakd_wire_types::v14;
use plakd_wire_types::views::transcript::TranscriptScope;
use plakd_wire_types::{SessionIntent, wire};
use serde::{Deserialize, Serialize};
use wire::{AttachmentId, NodeAddress, RequestId, RequestRefusal, WireError};

use super::{
    Home, MAX_IMAGES_PER_SUBMIT, NewSession, SessionCreation, SessionStop, SubmitMode,
    SubmitSession,
};

pub(super) use directory::DirectoryWatch;
pub use directory::{DirectoryRead, GatewayAccount, list, options, watch};
pub(in crate::hosted::cloud) use viewport::{AgentCursor, Viewport};
pub use viewport::{
    AgentRead, AgentView, AttachmentRead, AttachmentView, call_detail, draft_accepted, live,
    live_text, prompt_correlation_reset, queue_edit, queue_snapshot, request_wait,
    topology_snapshot,
};
pub use wire::WorkspaceProbe;

type Answer = wire::Answer;
type Frame = wire::HostFrame;

/// One uploaded chunk of a forthcoming intent's image.
pub(super) struct Chunk {
    pub(super) blob: String,
    pub(super) offset: u64,
    pub(super) data: String,
    pub(super) last: bool,
}

/// Non-byte metadata for an attached image paired with a staged blob id.
pub(super) struct ImageMeta {
    pub(super) name: String,
    pub(super) media_type: String,
}

/// Transport action after decoding a protocol-14 frame.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Action {
    /// A request Home routes itself; the binding passes the frame on.
    Routed,
    /// Begin or resume an attachment against the owning Tree.
    Attach {
        node: NodeAddress,
        retained: Option<v14::RetainedRevision>,
    },
    /// Create or recover a creation receipt.
    Create(NewSession),
    /// Guarded deletion of an idle session.
    Delete { session: String },
    /// Interrupt the exact observed root turn.
    Interrupt { attachment: AttachmentId },
    /// Close a node allowed by the attached node's topology grant.
    CloseNode {
        attachment: AttachmentId,
        target: String,
    },
    /// Interrupt a node allowed by the attached node's topology grant.
    InterruptNode {
        attachment: AttachmentId,
        target: String,
    },
    /// Close every non-root node that has not ended.
    StopAll { attachment: AttachmentId },
    /// Stop one process, or every one, of the root (`agent` unset) or of a
    /// child. The binding hands it to `Home.stopProcesses`, which resolves
    /// the node's line through its Tree; the Line stops its own jobs.
    StopProcesses {
        attachment: AttachmentId,
        agent: Option<String>,
        process: Option<String>,
        interrupt: bool,
    },
    /// Re-send the committed tree even when its revision has not moved.
    Topology { attachment: AttachmentId },
    /// Compact the attached line's head once it is idle.
    Compact { attachment: AttachmentId },
    /// Fork the attached idle root into a new session.
    Fork {
        attachment: AttachmentId,
        client_id: wire::ClientDraftId,
        account: Option<String>,
    },
    /// Change one queued follow-up under its observed revision.
    Queue {
        attachment: AttachmentId,
        edit: QueueEdit,
    },
    /// Stop a named session even when it is not attached.
    Stop { session: String },
    /// Release a named session, without interrupting it.
    Release { session: String },
    /// Read older transcript rows.
    Older {
        attachment: AttachmentId,
        cursor: v14::HistoryCursor,
    },
    /// Read an exact row body slice.
    Row {
        attachment: AttachmentId,
        row: plakd_wire_types::views::transcript::RowKey,
        offset: u64,
    },
    /// The existing client can explicitly request a replacement baseline,
    /// of the root or of the agent transcript it has open.
    Resync {
        attachment: AttachmentId,
        agent: Option<String>,
    },
    /// Read one call's input and result from the root's or a child's history.
    CallDetail {
        attachment: AttachmentId,
        session_id: String,
        call_id: String,
        agent_id: Option<String>,
    },
    /// Show one child's transcript on the root attachment.
    OpenAgent {
        attachment: AttachmentId,
        agent: String,
    },
}

/// A request Home routes itself, by [`super::socket::HomeSockets`].
pub(super) enum Request {
    /// Answer `text` at once, after refusing the blobs it discards.
    Reply { text: String, discard: Vec<String> },
    /// One uploaded binary chunk belonging to a forthcoming intent.
    Blob(Chunk),
    /// Submit or recover a submission receipt.
    Submit {
        attachment: AttachmentId,
        client_id: wire::ClientDraftId,
        request: SubmitSession,
        blobs: Vec<String>,
        images: Vec<ImageMeta>,
    },
    /// Operator mail to one node, delivered as a root submission.
    Mail {
        attachment: AttachmentId,
        target: String,
        text: String,
        urgent: bool,
        client_id: Option<wire::ClientDraftId>,
    },
    /// End the socket after sending `text`.
    Close { text: String, code: u16 },
    /// Subscribe to directory changes.
    Watch { include_archived: bool },
    /// Cancel a directory subscription.
    Unwatch { attachment: AttachmentId },
    /// Release a single attachment.
    Detach { attachment: AttachmentId },
    /// Release the currently attached session.
    Quit { attachment: AttachmentId },
    /// Stop showing the open child transcript.
    CloseAgent { attachment: AttachmentId },
    /// Request current delivery counters.
    Status { attachment: AttachmentId },
    /// Read the directory.
    List(DirectoryRead),
    /// Read paired runners, profiles and optional workspace validation.
    Options { workspace: Option<WorkspaceProbe> },
    /// Rename or clear a session's user title override.
    Rename {
        session: String,
        title: Option<String>,
    },
    /// Archive or unarchive a session.
    Archive { session: String, archived: bool },
}

impl Request {
    fn reply(text: String, discard: Vec<String>) -> Step {
        Step::Here(Self::Reply { text, discard })
    }
}

/// Who routes a decoded request.
pub(super) enum Step {
    /// Home, in Rust.
    Here(Request),
    /// The binding, from the action it is given.
    Binding(Action),
}

impl From<Action> for Step {
    fn from(action: Action) -> Self {
        Self::Binding(action)
    }
}

impl From<Request> for Step {
    fn from(request: Request) -> Self {
        Self::Here(request)
    }
}

/// Preserve the full u64 request identity across the JS boundary.
#[derive(Serialize)]
pub struct Dispatch {
    id: Option<String>,
    #[serde(flatten)]
    action: Action,
}

/// Admits the first protocol frame: the `welcome` frame, or the `refused`
/// frame to send before closing.
pub(super) fn hello(
    home: &Home,
    line: &str,
    binary: &str,
) -> Result<Result<String, String>, WireError> {
    let welcome = wire::Welcome {
        extension: None,
        proto: v14::WIRE_VERSION,
        binary_id: binary.to_owned(),
        host_generation: home.generation(),
        state_key: format!("hosted:{}", home.id()),
        caps: Vec::new(),
        session: None,
    };
    let admitted = match wire::decode_line::<v14::ClientFrame>(line) {
        Ok(v14::ClientFrame::Shared(frame)) => match frame.into_inner() {
            wire::ClientFrame::Hello(hello) => wire::admit_hello(&hello, welcome),
            _ => Err(expected_hello()),
        },
        _ => Err(expected_hello()),
    };
    Ok(match admitted {
        Ok(welcome) => Ok(text(&Frame::Welcome(welcome))?),
        Err(reason) => Err(text(&Frame::Refused(reason))?),
    })
}

fn expected_hello() -> wire::HandshakeRefusal {
    wire::HandshakeRefusal::Malformed {
        detail: "expected hello".to_owned(),
    }
}

/// Decode one admitted WebSocket text message exactly as a v14 frame.
pub fn dispatch(line: &str) -> Result<Dispatch, WireError> {
    let (id, step) = request(line)?;
    Ok(Dispatch {
        id: id.map(|id| id.to_string()),
        action: match step {
            Step::Here(_) => Action::Routed,
            Step::Binding(action) => action,
        },
    })
}

/// Decode one admitted WebSocket text message exactly as a v14 frame.
pub(super) fn request(line: &str) -> Result<(Option<RequestId>, Step), WireError> {
    use v14::{ClientFrame, ClientFrameV14, Op, OpV14};
    let (id, op) = match wire::decode_line::<ClientFrame>(line)? {
        ClientFrame::Draft(ClientFrameV14::Request { id, op }) => (id, *op),
        ClientFrame::Shared(frame) => {
            let step = match frame.into_inner() {
                wire::ClientFrame::Bye => Step::Here(Request::Close {
                    text: text(&Frame::Bye)?,
                    code: 1000,
                }),
                wire::ClientFrame::Blob(blob) => Step::Here(Request::Blob(Chunk {
                    blob: blob.id,
                    offset: blob.offset,
                    data: blob.data,
                    last: blob.last,
                })),
                _ => return Err(WireError::Malformed("expected request".into())),
            };
            return Ok((None, step));
        }
    };
    let step = match op {
        Op::Draft(OpV14::Attach { node, retained }) => {
            if crate::hosted::sessions::SessionNode::parse(&node.tree_id, &node.agent_id).is_err() {
                let text = refused(id, RequestRefusal::UnknownNode)?;
                return Ok((Some(id), Request::reply(text, Vec::new())));
            }
            Action::Attach { node, retained }
        }
        Op::Draft(OpV14::OlderHistory { attachment, cursor }) => {
            Action::Older { attachment, cursor }
        }
        Op::Draft(OpV14::ReadTranscriptRow {
            attachment,
            row,
            offset,
        }) => Action::Row {
            attachment,
            row,
            offset,
        },
        Op::Draft(OpV14::AttachmentStatus { attachment }) => {
            return Ok((Some(id), Request::Status { attachment }.into()));
        }
        Op::Shared(op) => return Ok((Some(id), operation(id, op.into_inner())?)),
    };
    Ok((Some(id), step.into()))
}

fn operation(id: RequestId, op: wire::Op) -> Result<Step, WireError> {
    use wire::Op;
    Ok(match op {
        Op::Ping => return Ok(Request::reply(ok(id, Answer::Pong)?, Vec::new())),
        Op::Detach { attachment } => return Ok(Request::Detach { attachment }.into()),
        Op::ListSessions {
            runner,
            workspace,
            include_archived,
        } => {
            return Ok(Request::List(DirectoryRead {
                runner,
                workspace,
                include_archived,
            })
            .into());
        }
        Op::WatchSessions { include_archived } => {
            return Ok(Request::Watch { include_archived }.into());
        }
        Op::UnwatchSessions { attachment } => return Ok(Request::Unwatch { attachment }.into()),
        Op::NewSession {
            profile: Some(_),
            template: Some(_),
            ..
        }
        | Op::NewSession {
            profile: Some(_),
            model: Some(_),
            ..
        } => {
            let text = malformed(id, "profile cannot be combined with template or model")?;
            return Ok(Request::reply(text, Vec::new()));
        }
        Op::NewSession {
            runner,
            workspace,
            profile,
            request_id,
            template,
            model,
            accounts,
        } => Action::Create(NewSession {
            request_id,
            runner,
            workspace,
            profile,
            template,
            model,
            accounts,
        }),
        Op::SessionOptions { workspace } => return Ok(Request::Options { workspace }.into()),
        Op::RenameSession { session, title } => {
            return Ok(Request::Rename { session, title }.into());
        }
        Op::ArchiveSession { session, archived } => {
            return Ok(Request::Archive { session, archived }.into());
        }
        Op::DeleteSession { session, .. } => Action::Delete { session },
        Op::StopSession { session } => Action::Stop { session },
        Op::ReleaseSession { session } => Action::Release { session },
        Op::Intent {
            intent,
            attachment,
            client_id,
            blobs,
        } => match intent {
            SessionIntent::Prompt(draft) => {
                return submit(id, attachment, client_id, SubmitMode::Prompt, draft, blobs);
            }
            SessionIntent::FollowUp(draft) => {
                return submit(
                    id,
                    attachment,
                    client_id,
                    SubmitMode::FollowUp,
                    draft,
                    blobs,
                );
            }
            SessionIntent::Steer(draft) => {
                return submit(id, attachment, client_id, SubmitMode::Steer, draft, blobs);
            }
            SessionIntent::Interrupt => Action::Interrupt { attachment },
            SessionIntent::CloseTopologyNode { agent_id } => Action::CloseNode {
                attachment,
                target: agent_id,
            },
            SessionIntent::InterruptTopologyNode { agent_id } => Action::InterruptNode {
                attachment,
                target: agent_id,
            },
            SessionIntent::StopAllTopology => Action::StopAll { attachment },
            SessionIntent::RefreshTopologyTree | SessionIntent::OpenTopologyNavigator => {
                Action::Topology { attachment }
            }
            SessionIntent::MailTopologyNode {
                agent_id,
                message,
                urgent,
            } if !message.trim().is_empty() && message.len() <= 256 * 1024 => {
                return Ok(Request::Mail {
                    attachment,
                    target: agent_id,
                    text: message,
                    urgent,
                    client_id,
                }
                .into());
            }
            SessionIntent::StopProcesses {
                id: process,
                interrupt,
            } => return stop_processes(id, attachment, None, process, interrupt),
            SessionIntent::StopTopologyNodeProcesses {
                agent_id,
                id: process,
            } => return stop_processes(id, attachment, Some(agent_id), process, false),
            SessionIntent::Compact => Action::Compact { attachment },
            // The fork's own compaction is a separate request once it attaches.
            SessionIntent::ForkSession {
                account,
                compact: false,
            } => match client_id {
                Some(client_id) => Action::Fork {
                    attachment,
                    client_id,
                    account,
                },
                None => {
                    return Ok(Request::reply(
                        malformed(id, "fork requires client_id")?,
                        blobs,
                    ));
                }
            },
            SessionIntent::EditQueued { id, revision, text } => Action::Queue {
                attachment,
                edit: QueueEdit::Edit { id, revision, text },
            },
            SessionIntent::DeleteQueued { id, revision } => Action::Queue {
                attachment,
                edit: QueueEdit::Delete { id, revision },
            },
            SessionIntent::SendQueuedNow { id, revision } => Action::Queue {
                attachment,
                edit: QueueEdit::SendNow { id, revision },
            },
            SessionIntent::MoveQueued {
                id,
                revision,
                new_index,
            } => Action::Queue {
                attachment,
                edit: QueueEdit::Move {
                    id,
                    revision,
                    new_index,
                },
            },
            SessionIntent::ResumeQueueDrain => Action::Queue {
                attachment,
                edit: QueueEdit::Resume,
            },
            SessionIntent::Recover => Action::Queue {
                attachment,
                edit: QueueEdit::Recover,
            },
            SessionIntent::Quit => return Ok(Request::Quit { attachment }.into()),
            SessionIntent::ResyncTranscript { scope } => Action::Resync {
                attachment,
                agent: match scope {
                    TranscriptScope::Root => None,
                    TranscriptScope::Agent(agent) => Some(agent),
                },
            },
            SessionIntent::RequestCallDetail {
                call_id,
                agent_id,
                session_id,
            } => Action::CallDetail {
                attachment,
                session_id,
                call_id,
                agent_id,
            },
            SessionIntent::OpenAgentTranscript { agent_id } => Action::OpenAgent {
                attachment,
                agent: agent_id,
            },
            SessionIntent::CloseAgentTranscript => {
                return Ok(Request::CloseAgent { attachment }.into());
            }
            _ => return Ok(Request::reply(not_supported(id)?, blobs)),
        },
        _ => return Ok(Request::reply(not_supported(id)?, Vec::new())),
    }
    .into())
}

/// A process is `<line>:p<number>` and an agent an exact agent id; anything
/// longer names nothing Home could stop.
fn stop_processes(
    id: RequestId,
    attachment: AttachmentId,
    agent: Option<String>,
    process: Option<String>,
    interrupt: bool,
) -> Result<Step, WireError> {
    if agent
        .as_ref()
        .is_some_and(|agent| agent.is_empty() || agent.len() > 128)
        || process
            .as_ref()
            .is_some_and(|process| process.is_empty() || process.len() > 128)
    {
        let text = malformed(id, "invalid process or agent id")?;
        return Ok(Request::reply(text, Vec::new()));
    }
    Ok(Action::StopProcesses {
        attachment,
        agent,
        process,
        interrupt,
    }
    .into())
}

fn submit(
    id: RequestId,
    attachment: AttachmentId,
    client_id: Option<wire::ClientDraftId>,
    mode: SubmitMode,
    draft: plakd_wire_types::Draft,
    blobs: Vec<String>,
) -> Result<Step, WireError> {
    let Some(client_id) = client_id else {
        let text = malformed(id, "submission requires client_id")?;
        return Ok(Request::reply(text, blobs));
    };
    if draft.images.len() != blobs.len() || blobs.len() > MAX_IMAGES_PER_SUBMIT {
        let text = malformed(id, "invalid image attachment count")?;
        return Ok(Request::reply(text, blobs));
    }
    let images: Vec<ImageMeta> = draft
        .images
        .iter()
        .map(|image| ImageMeta {
            name: image.name.clone(),
            media_type: image.media_type.clone(),
        })
        .collect();
    let has_images = !images.is_empty();
    let text_body = if draft.text.trim().is_empty() && has_images {
        images
            .iter()
            .map(|img| {
                let label = if img.name.trim().is_empty() {
                    img.media_type.as_str()
                } else {
                    img.name.trim()
                };
                format!("[image: {label}]")
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        draft.text
    };
    Ok(Request::Submit {
        attachment,
        client_id,
        request: SubmitSession {
            request_id: client_id.to_string(),
            tree_id: String::new(),
            text: text_body,
            mode,
            target_turn_id: None,
            has_images,
            images_digest: None,
        },
        blobs,
        images,
    }
    .into())
}

/// Encode a `blob_refused` host frame when a staged upload chunk fails validation or bounds.
pub(super) fn blob_refused(id: String, reason: v14::BlobRefusal) -> Result<String, WireError> {
    text(&v14::HostFrameV14::BlobRefused { id, reason })
}

fn not_supported(id: RequestId) -> Result<String, WireError> {
    refused(
        id,
        RequestRefusal::Unsupported {
            detail: "not supported by the hosted home".into(),
        },
    )
}

/// Internal binding responses whose types are unchanged from native.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Reply {
    Released,
    Resident,
    Accepted,
    Stopped,
    Deleted {
        session: String,
    },
    BusySession {
        session: String,
    },
    NotAttached,
    RefusedForRole {
        row: String,
    },
    MailRefused {
        detail: String,
    },
    CompactBusy,
    NothingToCompact,
    ForkBusy,
    ForkProcesses,
    /// A created fork; any other result answers as a `creation`.
    Forked {
        tree_id: String,
    },
    UnknownNode,
    UnknownSession,
    Refused,
    Malformed,
    DuplicatePending,
    Unsupported,
    /// A request this Home routes but whose object does not serve it yet,
    /// such as a process stop before the Line stops jobs.
    NotServed,
    Unknown,
    Creation {
        result: SessionCreation,
    },
    Control {
        result: SessionStop,
        stop: bool,
        client_id: Option<wire::ClientDraftId>,
        #[serde(default)]
        duplicate: bool,
    },
}

/// Encode a binding response using the same response algebra as native.
pub fn reply(id: RequestId, reply: &str) -> Result<String, WireError> {
    let reply: Reply = wire::decode_line(reply)?;
    match reply {
        Reply::Released => ok(id, Answer::Released),
        Reply::Resident => ok(
            id,
            Answer::Resident {
                reason: wire::ResidentReason::Work,
            },
        ),
        Reply::Accepted => ok(id, Answer::Accepted { duplicate: false }),
        Reply::Stopped => ok(
            id,
            Answer::Stopped {
                runner_pending: false,
            },
        ),
        Reply::Deleted { session } => ok(id, Answer::Deleted { session }),
        Reply::BusySession { session } => refused(
            id,
            RequestRefusal::SessionLifecycleRefused {
                session,
                reason: wire::LifecycleReason::Busy {
                    turn: true,
                    children: Vec::new(),
                    children_truncated: false,
                    processes: Vec::new(),
                    processes_truncated: false,
                    state_unknown: false,
                },
            },
        ),
        Reply::NotAttached => refused(id, RequestRefusal::NotAttached),
        Reply::MailRefused { detail } => refused(id, RequestRefusal::MailRefused { detail }),
        Reply::CompactBusy => unavailable(id, "compaction waits for an idle session"),
        Reply::NothingToCompact => unavailable(id, "nothing to compact yet"),
        Reply::ForkBusy => unavailable(id, "fork waits for an idle session"),
        Reply::ForkProcesses => unavailable(
            id,
            "fork waits for the session's background processes to end",
        ),
        Reply::Forked { tree_id } => ok(
            id,
            Answer::Moved {
                node: NodeAddress {
                    agent_id: tree_id.clone(),
                    tree_id,
                },
            },
        ),
        Reply::RefusedForRole { row } => refused(id, RequestRefusal::RefusedForRole { row }),
        Reply::UnknownNode => refused(id, RequestRefusal::UnknownNode),
        Reply::UnknownSession => refused(id, RequestRefusal::UnknownSession),
        Reply::Refused => reply_refused(id),
        Reply::Malformed => malformed_input(id),
        Reply::DuplicatePending => malformed(id, "request id is already in flight"),
        Reply::Unsupported => refused(
            id,
            RequestRefusal::Unsupported {
                detail: "intent requires a root attachment".into(),
            },
        ),
        Reply::NotServed => refused(
            id,
            RequestRefusal::Unsupported {
                detail: "not supported by the hosted home".into(),
            },
        ),
        Reply::Unknown
        | Reply::Creation {
            result: SessionCreation::Pending { .. },
        } => unavailable(id, "outcome unknown; read state before retrying"),
        Reply::Creation {
            result: SessionCreation::Refused { code, message },
        } => match code {
            Some(code) => tree_refusal(id, code, message.as_deref()),
            None => reply_refused(id),
        },
        Reply::Creation {
            result:
                SessionCreation::Created {
                    tree_id,
                    session_id,
                },
        } => ok(
            id,
            Answer::Created {
                session: session_id,
                node: NodeAddress {
                    agent_id: tree_id.clone(),
                    tree_id,
                },
                environment: wire::SessionEnvironment::Host,
            },
        ),
        Reply::Control {
            result,
            stop,
            client_id,
            duplicate,
        } => control(id, result, stop, client_id, duplicate),
    }
}

/// The answer to a control receipt: of a submission (with its client id),
/// an interrupt, or a stop (`stop`) that has settled when accepted.
pub(super) fn control(
    id: RequestId,
    result: SessionStop,
    stop: bool,
    client_id: Option<wire::ClientDraftId>,
    duplicate: bool,
) -> Result<String, WireError> {
    use super::super::tree::ControlReply;
    match result {
        SessionStop::Settled {
            outcome: ControlReply::Accepted,
        } => ok(
            id,
            if stop {
                Answer::Stopped {
                    runner_pending: false,
                }
            } else {
                Answer::Accepted { duplicate }
            },
        ),
        // A draft still waiting names its client id; anything else is unknown.
        SessionStop::Pending => match client_id {
            Some(client_id) => refused(id, RequestRefusal::DraftPending { client_id }),
            None => unavailable(id, "outcome unknown; read state before retrying"),
        },
        SessionStop::Reserved => ok(id, Answer::Accepted { duplicate: false }),
        SessionStop::Conflict => malformed(id, "request id is already bound to different input"),
        SessionStop::Full => refused(
            id,
            if client_id.is_some() {
                RequestRefusal::DraftRegistryFull {
                    limit: super::sessions::CONTROL_LIMIT,
                }
            } else {
                RequestRefusal::Backpressure
            },
        ),
        SessionStop::Rejected { code, message } => tree_refusal(id, code, Some(&message)),
        SessionStop::Settled {
            outcome: ControlReply::OutcomeUnknown,
        } => unavailable(id, "outcome unknown; read state before retrying"),
        _ => reply_refused(id),
    }
}

/// End an attachment whose session a fork replaced; the client attaches the
/// fork's root `tree_id` next.
pub fn moved(
    attachment: AttachmentId,
    tree_id: String,
    request_id: Option<String>,
) -> Result<String, WireError> {
    text(&Frame::Moved {
        attachment,
        node: NodeAddress {
            agent_id: tree_id.clone(),
            tree_id,
        },
        request_id,
    })
}

/// Notify a peer that release ended its attachment.
pub fn detached(attachment: AttachmentId) -> Result<String, WireError> {
    text(&Frame::Detached { attachment })
}

/// The transport delivers synchronously or closes the connection; a pending
/// reliable-frame backlog is never exposed as attachment state.
pub fn status(
    id: RequestId,
    attachment: AttachmentId,
    baselines_sent: u64,
) -> Result<Vec<String>, WireError> {
    Ok(vec![
        answer(id, v14::AnswerV14::AttachmentStatusRequested)?,
        text(&v14::HostFrameV14::AttachmentStatus {
            attachment,
            request_id: Some(id),
            states_replaced: 0,
            events_dropped: 0,
            deltas_evicted: 0,
            patches_skipped: 0,
            baselines_sent,
            seq_gaps: 0,
            bytes_queued: 0,
            queue_len: 0,
        })?,
    ])
}

/// The refusal of a request whose input is invalid or changed for its id.
pub(super) fn malformed_input(id: RequestId) -> Result<String, WireError> {
    malformed(id, "invalid request or changed input for this request id")
}

fn malformed(id: RequestId, detail: &str) -> Result<String, WireError> {
    refused(
        id,
        RequestRefusal::Malformed {
            detail: detail.into(),
        },
    )
}

fn tree_refusal(
    id: RequestId,
    code: crate::orchestration::protocol::TopologyErrorCode,
    message: Option<&str>,
) -> Result<String, WireError> {
    use crate::orchestration::protocol::TopologyErrorCode as Code;
    match code {
        Code::RequestKeyConflict | Code::SchemaMismatch | Code::UnknownField => {
            malformed(id, message.unwrap_or("invalid Tree request"))
        }
        Code::Capacity | Code::MailboxFull | Code::BoundExceeded => {
            refused(id, RequestRefusal::Backpressure)
        }
        Code::RecipientClosed => refused(id, RequestRefusal::NodeClosed),
        Code::GrantDenied => refused(id, RequestRefusal::OutOfReach),
        _ => {
            let encoded = text(&code)?;
            unavailable(
                id,
                &format!(
                    "{}: {}",
                    encoded.trim_matches('"'),
                    message.unwrap_or("Tree request refused")
                ),
            )
        }
    }
}

pub(super) fn reply_refused(id: RequestId) -> Result<String, WireError> {
    unavailable(id, "hosted session operation refused")
}

fn unavailable(id: RequestId, detail: &str) -> Result<String, WireError> {
    refused(
        id,
        RequestRefusal::SessionUnavailable {
            detail: detail.into(),
        },
    )
}

fn text(frame: &impl Serialize) -> Result<String, WireError> {
    let mut line = wire::encode_line(frame)?;
    line.pop();
    Ok(line)
}

pub(super) fn ok(id: RequestId, answer: Answer) -> Result<String, WireError> {
    // These unchanged answers serialize identically under the protocol 14 DTO.
    text(&Frame::Response {
        id,
        outcome: wire::Outcome::Ok(answer),
    })
}

pub(super) fn refused(id: RequestId, reason: RequestRefusal) -> Result<String, WireError> {
    text(&Frame::Response {
        id,
        outcome: wire::Outcome::Refused(reason),
    })
}

fn answer(id: RequestId, answer: v14::AnswerV14) -> Result<String, WireError> {
    text(&v14::HostFrameV14::Response {
        id,
        outcome: v14::Outcome::Ok(Box::new(v14::Answer::Draft(answer))),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "v14 DTO fixtures")]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn dispatch_preserves_full_request_id() {
        let line = json!({"frame":"request","id":u64::MAX,
            "op":{"op":"attach","node":{"tree_id":"tree","agent_id":"tree"}}});
        let action = serde_json::to_value(dispatch(&line.to_string()).unwrap()).unwrap();
        assert_eq!(action["id"], u64::MAX.to_string());
    }

    #[test]
    fn topology_compact_and_queue_intents_route_instead_of_unsupported() {
        let route = |intent: Value| {
            let line = json!({"frame":"request","id":9,
                "op":{"op":"intent","attachment":2,"intent":intent,"blobs":[],
                    "client_id":"00000000-0000-4000-8000-000000000009"}});
            serde_json::to_value(dispatch(&line.to_string()).unwrap()).unwrap()
        };
        assert_eq!(
            route(json!({"kind":"refresh_topology_tree"}))["kind"],
            "topology"
        );
        assert_eq!(
            route(json!({"kind":"stop_all_topology"}))["kind"],
            "stop_all"
        );
        assert_eq!(route(json!({"kind":"compact"}))["kind"], "compact");
        let interrupt = route(json!({"kind":"interrupt_topology_node","body":{"agent_id":"c1"}}));
        assert_eq!(
            (&interrupt["kind"], &interrupt["target"]),
            (&json!("interrupt_node"), &json!("c1"))
        );
        let mail = route(json!({"kind":"mail_topology_node",
            "body":{"agent_id":"c1","message":"look","urgent":true}}));
        assert_eq!(mail["kind"], "routed");
        let moved =
            route(json!({"kind":"move_queued","body":{"id":"q","revision":3,"new_index":0}}));
        assert_eq!(
            moved["edit"],
            json!({"op":"move","id":"q","revision":3,"new_index":0})
        );
        let edit = route(json!({"kind":"edit_queued","body":{"id":"q","revision":2,"text":"t"}}));
        assert_eq!(
            edit["edit"],
            json!({"op":"edit","id":"q","revision":2,"text":"t"})
        );
        assert_eq!(
            route(json!({"kind":"resume_queue_drain"}))["edit"],
            json!({"op":"resume"})
        );
        assert_eq!(
            route(json!({"kind":"recover"}))["edit"],
            json!({"op":"recover"})
        );
        let outcome = |input: Value| {
            serde_json::from_str::<Value>(&reply(5, &input.to_string()).unwrap()).unwrap()["outcome"].clone()
        };
        assert_eq!(
            outcome(json!({"kind":"mail_refused","detail":"root only"})),
            json!({"refused":{"refusal":"mail_refused","detail":"root only"}})
        );
        assert_eq!(
            outcome(json!({"kind":"compact_busy"}))["refused"]["refusal"],
            "session_unavailable"
        );
    }

    #[test]
    fn process_stops_route_to_the_line_boundary_instead_of_unsupported() {
        let route = |intent: Value| {
            let line = json!({"frame":"request","id":7,
                "op":{"op":"intent","attachment":3,"intent":intent,"blobs":[]}});
            serde_json::to_value(dispatch(&line.to_string()).unwrap()).unwrap()
        };
        assert_eq!(
            route(json!({"kind":"stop_processes","body":{"id":null,"interrupt":false}})),
            json!({"id":"7","kind":"stop_processes","attachment":3,"agent":null,
                "process":null,"interrupt":false}),
            "every root process; the request id is not displaced"
        );
        let root = route(json!({"kind":"stop_processes","body":{"id":"l:p1","interrupt":true}}));
        assert_eq!(
            (
                &root["id"],
                &root["process"],
                &root["agent"],
                &root["interrupt"]
            ),
            (&json!("7"), &json!("l:p1"), &Value::Null, &json!(true))
        );
        let child = route(json!({"kind":"stop_topology_node_processes",
            "body":{"agent_id":"c1","id":null}}));
        assert_eq!(
            (&child["kind"], &child["agent"], &child["interrupt"]),
            (&json!("stop_processes"), &json!("c1"), &json!(false))
        );
        let long = route(json!({"kind":"stop_processes",
            "body":{"id":"x".repeat(129),"interrupt":false}}));
        assert_eq!(long["kind"], "routed");
        let outcome = |input: Value| {
            serde_json::from_str::<Value>(&reply(5, &input.to_string()).unwrap()).unwrap()["outcome"].clone()
        };
        assert_eq!(
            outcome(json!({"kind":"not_served"}))["refused"]["refusal"],
            "unsupported"
        );
        assert_eq!(
            outcome(json!({"kind":"accepted"}))["ok"]["answer"],
            "accepted"
        );
    }

    #[test]
    fn new_session_carries_inline_choices_and_keeps_the_placement_only_shape() {
        let route = |extra: Value| {
            let mut op = json!({"op":"new_session","request_id":"00000000-0000-4000-8000-000000000009",
                "runner":{"name":"remote","runner_id":"machine"},"workspace":"/work"});
            op.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let line = json!({"frame":"request","id":9,"op":op});
            serde_json::to_value(dispatch(&line.to_string()).unwrap()).unwrap()
        };
        // A placement-only request reaches Home exactly as before.
        let plain = route(json!({"profile":"main"}));
        assert_eq!(
            plain,
            json!({"id":"9","kind":"create","request_id":"00000000-0000-4000-8000-000000000009",
                "runner":{"name":"remote","runner_id":"machine"},"workspace":"/work","profile":"main"})
        );
        let chosen = route(
            json!({"accounts":[{"kind":"claude","account":"claude/work"}],
            "template":"coder","model":{"account":"claude","model":"claude-sonnet-5"}}),
        );
        assert_eq!(chosen["kind"], "create");
        assert_eq!(
            (&chosen["accounts"], &chosen["template"], &chosen["model"]),
            (
                &json!([{"kind":"claude","account":"claude/work"}]),
                &json!("coder"),
                &json!({"account":"claude","model":"claude-sonnet-5"})
            )
        );
        for conflict in [
            json!({"profile":"main","template":"coder"}),
            json!({"profile":"main","model":{"account":"claude","model":"m"}}),
        ] {
            // Home refuses it itself; `home::socket` tests the refusal.
            assert_eq!(route(conflict)["kind"], "routed");
        }
    }

    #[test]
    fn call_detail_and_agent_transcript_intents_route_on_the_root_attachment() {
        let route = |intent: Value| {
            let line = json!({"frame":"request","id":9,
                "op":{"op":"intent","attachment":2,"intent":intent,"blobs":[]}});
            serde_json::to_value(dispatch(&line.to_string()).unwrap()).unwrap()
        };
        assert_eq!(
            route(json!({"kind":"request_call_detail",
                "body":{"session_id":"s","call_id":"c","agent_id":"a1"}})),
            json!({"id":"9","kind":"call_detail","attachment":2,"session_id":"s",
                "call_id":"c","agent_id":"a1"})
        );
        assert_eq!(
            route(json!({"kind":"request_call_detail","body":{"session_id":"s","call_id":"c"}}))["agent_id"],
            Value::Null
        );
        assert_eq!(
            route(json!({"kind":"open_agent_transcript","body":{"agent_id":"a1"}})),
            json!({"id":"9","kind":"open_agent","attachment":2,"agent":"a1"})
        );
        assert_eq!(
            route(json!({"kind":"close_agent_transcript"})),
            json!({"id":"9","kind":"routed"})
        );
        assert_eq!(
            route(json!({"kind":"resync_transcript","body":{"scope":{"agent":"a1"}}}))["agent"],
            "a1"
        );
        assert_eq!(
            route(json!({"kind":"resync_transcript","body":{"scope":"root"}}))["agent"],
            Value::Null
        );
        let refused: Value = serde_json::from_str(
            &reply(7, r#"{"kind":"refused_for_role","row":"transcript"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(
            refused["outcome"],
            json!({"refused":{"refusal":"refused_for_role","row":"transcript"}})
        );
    }

    #[test]
    fn queue_frames_carry_stable_ids_and_revisions() {
        let frame: Value = serde_json::from_str(
            &queue_snapshot(
                4,
                7,
                r#"{"items":[{"id":"q","revision":2,"text":"later"}],"paused":false}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(frame["seq"], 7);
        assert_eq!(frame["observation"]["kind"], "queue_snapshot");
        assert_eq!(
            frame["observation"]["body"],
            json!({"items":[{"rejected":false,"id":"q","revision":2,"text":"later","images":[]}],
                "drain":"live_auto_drain"})
        );
        // A drain held after an interrupt shows paused until Resume.
        let paused: Value = serde_json::from_str(
            &queue_snapshot(
                4,
                8,
                r#"{"items":[{"id":"q","revision":2,"text":"later"}],"paused":true}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(paused["observation"]["body"]["drain"], "restored_paused");
        let refused: Value =
            serde_json::from_str(&queue_edit(4, 8, "q".into(), false).unwrap()).unwrap();
        assert_eq!(
            refused["observation"],
            json!({"kind":"queue_edit_refused","body":{"id":"q"}})
        );
    }

    #[test]
    fn pending_drafts_and_typed_tree_refusals_keep_the_native_outcome_shape() {
        let control = |result: Value| {
            let input = json!({"kind":"control","result":result,"stop":false,
                "client_id":"00000000-0000-4000-8000-000000000001"});
            serde_json::from_str::<Value>(&reply(3, &input.to_string()).unwrap()).unwrap()["outcome"].clone()
        };
        assert_eq!(
            control(json!({"kind":"reserved"})),
            json!({"ok":{"answer":"accepted","duplicate":false}})
        );
        assert_eq!(
            control(json!({"kind":"pending"}))["refused"]["refusal"],
            "draft_pending"
        );
        assert_eq!(
            control(json!({"kind":"conflict"}))["refused"]["refusal"],
            "malformed"
        );
        assert_eq!(
            control(json!({"kind":"rejected","code":"recipient_closed","message":"closed"})),
            json!({"refused":{"refusal":"node_closed"}})
        );
        let creation = reply(
            4,
            r#"{"kind":"creation","result":{"kind":"refused","code":"capacity"}}"#,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&creation).unwrap()["outcome"]["refused"]["refusal"],
            "backpressure"
        );
    }
}
