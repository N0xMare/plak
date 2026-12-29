//! Protocol 14 at the hosted Home boundary: the requests Home decodes from
//! client frames and the frames it encodes. `socket` routes the requests;
//! the host only carries the encoded text.

mod directory;
mod viewport;

use crate::hosted::cloud::line::QueueEdit;
use crate::hosted::cloud::tree::RootAccountRequest;
use plakd_wire_types::projects::CAPABILITY;
use plakd_wire_types::v14;
use plakd_wire_types::views::transcript::TranscriptScope;
use plakd_wire_types::{AccountChoiceRefusal, SessionIntent, SurfaceIntent, wire};
use serde::Serialize;
use wire::{AttachmentId, NodeAddress, RequestId, RequestRefusal, WireError};

use super::{
    Home, MAX_IMAGES_PER_SUBMIT, NewSession, SessionCreation, SessionStop, SubmitMode,
    SubmitSession,
};

pub(super) use directory::DirectoryWatch;
pub use directory::{DirectoryRead, GatewayAccount, RunnerPresence, kind_of, list, options, watch};
pub(crate) use viewport::draft_accepted;
pub(in crate::hosted::cloud) use viewport::{
    AgentCursor, HistoryRead, LineDelta, LiveText, Viewport,
};
pub use viewport::{
    AgentRead, AgentView, AttachmentRead, AttachmentView, LiveReply, agent_activity, agent_text,
    call_detail, live_text, prompt_correlation_reset, queue_edit, queue_snapshot, request_wait,
    topology_snapshot,
};
pub(super) use viewport::{Keyed, live, queue_preview};
use wire::WorkspaceProbe;

type Answer = wire::Answer;
type Frame = wire::HostFrame;

pub(super) const MAX_DIRECTORY_BYTES: usize = 1_048_576;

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

/// A decoded request, routed by [`super::socket::HomeSockets`].
pub(super) enum Request {
    EnableExtensions,
    Lookup(String),
    QueueItemRead {
        attachment: AttachmentId,
        id: String,
        revision: u64,
        offset: u64,
    },
    /// Begin or resume an attachment against the owning Tree.
    Attach {
        node: NodeAddress,
        retained: Option<v14::RetainedRevision>,
    },
    /// Change one queued follow-up under its observed revision.
    Queue {
        attachment: AttachmentId,
        edit: QueueEdit,
    },
    /// Replace the baseline of the root, or of the open child transcript.
    Resync {
        attachment: AttachmentId,
        agent: Option<String>,
    },
    /// Show one child's transcript on the root attachment.
    OpenAgent {
        attachment: AttachmentId,
        agent: String,
    },
    /// Answer `text` at once, after refusing the blobs it discards.
    Reply {
        text: String,
        discard: Vec<String>,
    },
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
    Close {
        text: String,
        code: u16,
    },
    /// Subscribe to directory changes.
    Watch {
        include_archived: bool,
    },
    /// Cancel a directory subscription.
    Unwatch {
        attachment: AttachmentId,
    },
    /// Release a single attachment.
    Detach {
        attachment: AttachmentId,
    },
    /// Release the currently attached session.
    Quit {
        attachment: AttachmentId,
    },
    /// Stop showing the open child transcript.
    CloseAgent {
        attachment: AttachmentId,
    },
    /// Request current delivery counters.
    Status {
        attachment: AttachmentId,
    },
    /// Re-send the committed tree even when its revision has not moved.
    Topology {
        attachment: AttachmentId,
    },
    /// Read older transcript rows, or an exact row body slice.
    History {
        attachment: AttachmentId,
        agent: Option<String>,
        read: HistoryRead,
    },
    /// Read one call's input and result from the root's or a child's history.
    CallDetail {
        attachment: AttachmentId,
        session_id: String,
        call_id: String,
        agent_id: Option<String>,
    },
    /// Guarded deletion of an idle session.
    Delete {
        session: String,
    },
    /// Compact the attached line's head once it is idle.
    Compact {
        attachment: AttachmentId,
    },
    /// Fork the attached idle root into a new session.
    Fork {
        attachment: AttachmentId,
        client_id: wire::ClientDraftId,
        account: Option<String>,
    },
    /// Read the directory.
    List(DirectoryRead),
    /// Read paired runners, profiles and optional workspace validation.
    Options {
        workspace: Option<WorkspaceProbe>,
    },
    /// Rename or clear a session's user title override.
    Rename {
        session: String,
        title: Option<String>,
    },
    /// Archive or unarchive a session.
    Archive {
        session: String,
        archived: bool,
    },
    /// Create or recover a creation receipt.
    Create(NewSession),
    /// Stop a named session even when it is not attached.
    Stop {
        session: String,
    },
    /// Release a named session, without interrupting it.
    Release {
        session: String,
    },
    /// Interrupt the exact observed root turn.
    Interrupt {
        attachment: AttachmentId,
    },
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
    /// Act on the attached root's account.
    RootAccount {
        attachment: AttachmentId,
        request: RootAccountRequest,
    },
    /// Close every non-root node that has not ended.
    StopAll {
        attachment: AttachmentId,
    },
    /// Stop one process, or every one, of the root (`agent` unset) or of a
    /// child. Home resolves the node's line through its Tree; the Line
    /// stops its own jobs.
    StopProcesses {
        attachment: AttachmentId,
        agent: Option<String>,
        process: Option<String>,
        interrupt: bool,
    },
}

impl Request {
    fn reply(text: String, discard: Vec<String>) -> Self {
        Self::Reply { text, discard }
    }
}

/// The optional functions this host serves, by the names `hello` and
/// `welcome` give them.
const CAPS: &[&str] = &[v14::AGENT_UPDATES, CAPABILITY, v14::ROOT_ACCOUNT_CAP];

/// Admits the first protocol frame: the `welcome` frame and the optional
/// functions both sides named, or the `refused` frame to send before closing.
pub(super) fn hello(
    home: &Home,
    line: &str,
    binary: &str,
) -> Result<Result<(String, Vec<String>), String>, WireError> {
    let mut welcome = wire::Welcome {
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
            wire::ClientFrame::Hello(hello) => {
                welcome.caps = CAPS
                    .iter()
                    .filter(|cap| hello.caps.iter().any(|named| named == *cap))
                    .map(ToString::to_string)
                    .collect();
                wire::admit_hello(&hello, welcome)
            }
            _ => Err(expected_hello()),
        },
        _ => Err(expected_hello()),
    };
    Ok(match admitted {
        Ok(welcome) => {
            let caps = welcome.caps.clone();
            Ok((text(&Frame::Welcome(welcome))?, caps))
        }
        Err(reason) => Err(text(&Frame::Refused(reason))?),
    })
}

fn expected_hello() -> wire::HandshakeRefusal {
    wire::HandshakeRefusal::Malformed {
        detail: "expected hello".to_owned(),
    }
}

/// Decode one admitted WebSocket text message exactly as a v14 frame.
pub(super) fn request(line: &str) -> Result<(Option<RequestId>, Request), WireError> {
    use v14::{ClientFrame, ClientFrameV14, Op, OpV14};
    let (id, op) = match wire::decode_line::<ClientFrame>(line)? {
        ClientFrame::Draft(ClientFrameV14::Request { id, op }) => (id, *op),
        ClientFrame::Shared(frame) => {
            let request = match frame.into_inner() {
                wire::ClientFrame::Bye => Request::Close {
                    text: text(&Frame::Bye)?,
                    code: 1000,
                },
                wire::ClientFrame::Blob(blob) => Request::Blob(Chunk {
                    blob: blob.id,
                    offset: blob.offset,
                    data: blob.data,
                    last: blob.last,
                }),
                _ => return Err(WireError::Malformed("expected request".into())),
            };
            return Ok((None, request));
        }
    };
    let request = match op {
        Op::Draft(OpV14::Attach { node, retained }) => {
            if crate::hosted::sessions::SessionNode::parse(&node.tree_id, &node.agent_id).is_err() {
                let text = refused(id, RequestRefusal::UnknownNode)?;
                return Ok((Some(id), Request::reply(text, Vec::new())));
            }
            Request::Attach { node, retained }
        }
        Op::Draft(OpV14::EnableExtensions) => Request::EnableExtensions,
        Op::Draft(OpV14::SessionLookup { session }) => Request::Lookup(session),
        Op::Draft(OpV14::QueueItemRead {
            attachment,
            id,
            revision,
            offset,
        }) => Request::QueueItemRead {
            attachment,
            id,
            revision,
            offset,
        },
        Op::Draft(OpV14::AgentHistory {
            attachment,
            agent,
            cursor,
        }) => Request::History {
            attachment,
            agent: Some(agent),
            read: HistoryRead::Older { cursor },
        },
        Op::Draft(OpV14::AgentTranscriptRow {
            attachment,
            agent,
            row,
            offset,
        }) => Request::History {
            attachment,
            agent: Some(agent),
            read: HistoryRead::Row { row, offset },
        },
        Op::Draft(OpV14::OlderHistory { attachment, cursor }) => {
            let read = HistoryRead::Older { cursor };
            Request::History {
                attachment,
                read,
                agent: None,
            }
        }
        Op::Draft(OpV14::ReadTranscriptRow {
            attachment,
            row,
            offset,
        }) => {
            let read = HistoryRead::Row { row, offset };
            Request::History {
                attachment,
                read,
                agent: None,
            }
        }
        Op::Draft(OpV14::AttachmentStatus { attachment }) => {
            return Ok((Some(id), Request::Status { attachment }));
        }
        Op::Draft(OpV14::ContinueAtReset {
            attachment,
            turn_id: turn,
        }) => Request::RootAccount {
            attachment,
            request: RootAccountRequest::ContinueAtReset { turn },
        },
        Op::Draft(OpV14::CancelContinue {
            attachment,
            turn_id,
        }) => Request::RootAccount {
            attachment,
            request: RootAccountRequest::CancelContinue {
                turn: Some(turn_id),
            },
        },
        Op::Draft(OpV14::MoveRootAccount { .. }) => {
            return Ok((Some(id), Request::reply(not_supported(id)?, Vec::new())));
        }
        Op::Shared(op) => return Ok((Some(id), operation(id, op.into_inner())?)),
    };
    Ok((Some(id), request))
}

fn operation(id: RequestId, op: wire::Op) -> Result<Request, WireError> {
    use wire::Op;
    Ok(match op {
        Op::Ping => return Ok(Request::reply(ok(id, Answer::Pong)?, Vec::new())),
        Op::Detach { attachment } => return Ok(Request::Detach { attachment }),
        Op::ListSessions {
            runner,
            workspace,
            include_archived,
        } => {
            return Ok(Request::List(DirectoryRead {
                runner,
                workspace,
                include_archived,
            }));
        }
        Op::WatchSessions { include_archived } => {
            return Ok(Request::Watch { include_archived });
        }
        Op::UnwatchSessions { attachment } => return Ok(Request::Unwatch { attachment }),
        Op::NewSession {
            profile: Some(_),
            template: Some(_),
            ..
        }
        | Op::NewSession {
            profile: Some(_),
            model: Some(_),
            ..
        }
        | Op::NewProjectSession {
            profile: Some(_),
            template: Some(_),
            ..
        }
        | Op::NewProjectSession {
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
        } => {
            return Ok(Request::Create(NewSession {
                request_id,
                runner,
                workspace,
                profile,
                template,
                model,
                accounts,
                project: None,
            }));
        }
        Op::NewProjectSession {
            runner,
            project,
            profile,
            template,
            model,
            request_id,
            accounts,
        } => {
            return Ok(Request::Create(NewSession {
                request_id,
                runner,
                workspace: String::new(),
                profile,
                template,
                model,
                accounts,
                project: Some(project),
            }));
        }
        Op::SessionOptions { workspace } => return Ok(Request::Options { workspace }),
        Op::RenameSession { session, title } => {
            return Ok(Request::Rename { session, title });
        }
        Op::ArchiveSession { session, archived } => {
            return Ok(Request::Archive { session, archived });
        }
        Op::DeleteSession { session, .. } => return Ok(Request::Delete { session }),
        Op::StopSession { session } => return Ok(Request::Stop { session }),
        Op::ReleaseSession { session } => return Ok(Request::Release { session }),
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
            SessionIntent::Interrupt => return Ok(Request::Interrupt { attachment }),
            SessionIntent::CloseTopologyNode { agent_id } => {
                return Ok(Request::CloseNode {
                    attachment,
                    target: agent_id,
                });
            }
            SessionIntent::InterruptTopologyNode { agent_id } => {
                return Ok(Request::InterruptNode {
                    attachment,
                    target: agent_id,
                });
            }
            SessionIntent::StopAllTopology => return Ok(Request::StopAll { attachment }),
            SessionIntent::RefreshTopologyTree | SessionIntent::OpenTopologyNavigator => {
                return Ok(Request::Topology { attachment });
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
                });
            }
            SessionIntent::StopProcesses {
                id: process,
                interrupt,
            } => return stop_processes(id, attachment, None, process, interrupt),
            SessionIntent::StopTopologyNodeProcesses {
                agent_id,
                id: process,
            } => return stop_processes(id, attachment, Some(agent_id), process, false),
            SessionIntent::Compact => return Ok(Request::Compact { attachment }),
            // The fork's own compaction is a separate request once it attaches.
            SessionIntent::ForkSession {
                account,
                compact: false,
            } => match client_id {
                Some(client_id) => {
                    return Ok(Request::Fork {
                        attachment,
                        client_id,
                        account,
                    });
                }
                None => {
                    return Ok(Request::reply(
                        malformed(id, "fork requires client_id")?,
                        blobs,
                    ));
                }
            },
            SessionIntent::EditQueued { id, revision, text } => Request::Queue {
                attachment,
                edit: QueueEdit::Edit { id, revision, text },
            },
            SessionIntent::DeleteQueued { id, revision } => Request::Queue {
                attachment,
                edit: QueueEdit::Delete { id, revision },
            },
            SessionIntent::SendQueuedNow { id, revision } => Request::Queue {
                attachment,
                edit: QueueEdit::SendNow { id, revision },
            },
            SessionIntent::MoveQueued {
                id,
                revision,
                new_index,
            } => Request::Queue {
                attachment,
                edit: QueueEdit::Move {
                    id,
                    revision,
                    new_index,
                },
            },
            SessionIntent::ResumeQueueDrain => Request::Queue {
                attachment,
                edit: QueueEdit::Resume,
            },
            SessionIntent::Recover => Request::Queue {
                attachment,
                edit: QueueEdit::Recover,
            },
            SessionIntent::Quit => return Ok(Request::Quit { attachment }),
            SessionIntent::ResyncTranscript { scope } => Request::Resync {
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
            } => {
                return Ok(Request::CallDetail {
                    attachment,
                    session_id,
                    call_id,
                    agent_id,
                });
            }
            SessionIntent::OpenAgentTranscript { agent_id } => Request::OpenAgent {
                attachment,
                agent: agent_id,
            },
            SessionIntent::CloseAgentTranscript => {
                return Ok(Request::CloseAgent { attachment });
            }
            SessionIntent::Extension(SurfaceIntent::ChooseAccount {
                kind,
                account,
                continue_failed,
            }) => {
                let kind = serde_json::to_value(kind).ok();
                let kind = kind.as_ref().and_then(serde_json::Value::as_str);
                if kind != kind_of(&account).as_deref() {
                    let reason = AccountChoiceRefusal::AccountChoiceInvalid {
                        kind: kind.unwrap_or_default().to_owned(),
                        account,
                        reason: "it is not an account of that kind".to_owned(),
                    };
                    return Ok(Request::reply(account_refused(id, reason)?, Vec::new()));
                }
                Request::RootAccount {
                    attachment,
                    request: RootAccountRequest::Choose {
                        account,
                        continue_failed,
                    },
                }
            }
            _ => return Ok(Request::reply(not_supported(id)?, blobs)),
        },
        _ => return Ok(Request::reply(not_supported(id)?, Vec::new())),
    })
}

/// A process is `<line>:p<number>` and an agent an exact agent id; anything
/// longer names nothing Home could stop.
fn stop_processes(
    id: RequestId,
    attachment: AttachmentId,
    agent: Option<String>,
    process: Option<String>,
    interrupt: bool,
) -> Result<Request, WireError> {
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
    Ok(Request::StopProcesses {
        attachment,
        agent,
        process,
        interrupt,
    })
}

fn submit(
    id: RequestId,
    attachment: AttachmentId,
    client_id: Option<wire::ClientDraftId>,
    mode: SubmitMode,
    draft: plakd_wire_types::Draft,
    blobs: Vec<String>,
) -> Result<Request, WireError> {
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
    })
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
/// The refusal of a request whose id is still in flight.
pub(super) fn duplicate_pending(id: RequestId) -> Result<String, WireError> {
    malformed(id, "request id is already in flight")
}

/// The answer to a creation receipt, of a new session or a fork.
pub(super) fn creation(
    id: RequestId,
    result: SessionCreation,
    extended: bool,
) -> Result<String, WireError> {
    match result {
        SessionCreation::Pending { .. } if extended => {
            draft_refusal(id, v14::RequestRefusalV14::CreationPending)
        }
        SessionCreation::Pending { .. } => unknown_outcome(id),
        SessionCreation::Refused { code, message } => match code {
            Some(code) => tree_refusal(id, code, message.as_deref()),
            None => match message {
                Some(message) => unavailable(id, &message),
                None => reply_refused(id),
            },
        },
        SessionCreation::Created {
            tree_id,
            session_id,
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
    }
}

/// The refusal of a request whose outcome Home cannot tell yet.
pub(super) fn unknown_outcome(id: RequestId) -> Result<String, WireError> {
    unavailable(id, "outcome unknown; read state before retrying")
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
            None => unknown_outcome(id),
        },
        SessionStop::Reserved => match client_id {
            Some(client_id) => refused(id, RequestRefusal::DraftPending { client_id }),
            None => ok(id, Answer::Accepted { duplicate: false }),
        },
        SessionStop::Conflict => malformed(id, wire::REQUEST_ID_BOUND),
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
        SessionStop::AccountRefused { reason } => account_refused(id, reason),
        SessionStop::Settled {
            outcome: ControlReply::OutcomeUnknown,
        } => unknown_outcome(id),
        _ => reply_refused(id),
    }
}

/// Names the accounts the root could move to in `frame`, which shows a limit
/// of its account: the ready ones of the same provider.
pub(super) fn offer_accounts(
    frame: &str,
    accounts: &[GatewayAccount],
) -> Result<String, WireError> {
    let mut frame: v14::HostFrame = wire::decode_line(frame)?;
    if let v14::HostFrame::Draft(draft) = &mut frame
        && let v14::HostFrameV14::Event { observation, .. } = &mut **draft
        && let v14::Observation::Draft(v14::ObservationV14::RootAccount(view)) = &mut **observation
        && let Some(limit) = &mut view.limit
    {
        limit.alternatives = accounts
            .iter()
            .filter(|row| {
                row.ready
                    && row.account != view.account
                    && kind_of(&row.account).as_ref() == Some(&view.kind)
            })
            .map(|row| row.account.clone())
            .collect();
    }
    text(&frame)
}

pub(super) fn account_refused(
    id: RequestId,
    reason: AccountChoiceRefusal,
) -> Result<String, WireError> {
    draft_refusal(
        id,
        v14::RequestRefusalV14::AccountChoiceRefused {
            reason: Box::new(reason),
        },
    )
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
pub(crate) fn status(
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

pub(super) fn unavailable(id: RequestId, detail: &str) -> Result<String, WireError> {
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

pub(super) fn draft_refusal(
    id: RequestId,
    reason: v14::RequestRefusalV14,
) -> Result<String, WireError> {
    text(&v14::HostFrameV14::Response {
        id,
        outcome: v14::Outcome::Refused(Box::new(v14::RequestRefusal::Draft(reason))),
    })
}

pub(super) fn answer(id: RequestId, answer: v14::AnswerV14) -> Result<String, WireError> {
    text(&v14::HostFrameV14::Response {
        id,
        outcome: v14::Outcome::Ok(Box::new(v14::Answer::Draft(answer))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::cloud::runner::workspace::WorkspaceVerdict;
    use plakd_wire_types::wire::WorkspaceRefusalKind;
    use serde_json::{Value, json};

    #[test]
    fn queue_frames_carry_stable_ids_and_revisions() {
        let frame: Value = serde_json::from_str(
            &queue_snapshot(
                4,
                7,
                &queue_preview(
                    serde_json::from_str(
                        r#"{"items":[{"id":"q","revision":2,"text":"later"}],"paused":false}"#,
                    )
                    .unwrap(),
                    &std::collections::BTreeMap::new(),
                )
                .unwrap(),
                false,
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
                &queue_preview(
                    serde_json::from_str(
                        r#"{"items":[{"id":"q","revision":2,"text":"later"}],"paused":true}"#,
                    )
                    .unwrap(),
                    &std::collections::BTreeMap::from([("q".into(), 2)]),
                )
                .unwrap(),
                true,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(paused["observation"]["body"]["drain"], "restored_paused");
        assert_eq!(paused["observation"]["body"]["items"][0]["image_count"], 2);
        serde_json::from_value::<v14::HostFrame>(paused).unwrap();
        let refused: Value =
            serde_json::from_str(&queue_edit(4, 8, "q".into(), false).unwrap()).unwrap();
        assert_eq!(
            refused["observation"],
            json!({"kind":"queue_edit_refused","body":{"id":"q"}})
        );
    }

    #[test]
    fn pending_drafts_and_typed_tree_refusals_keep_the_native_outcome_shape() {
        let pending = creation(
            1,
            SessionCreation::Pending {
                tree_id: "tree".into(),
            },
            true,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&pending).unwrap()["outcome"]["refused"]["refusal"],
            "creation_pending"
        );
        let control = |result: Value| {
            let client = "00000000-0000-4000-8000-000000000001".parse().unwrap();
            let result = serde_json::from_value(result).unwrap();
            let frame = control(3, result, false, Some(client), false).unwrap();
            serde_json::from_str::<Value>(&frame).unwrap()["outcome"].clone()
        };
        assert_eq!(
            control(json!({"kind":"reserved"})),
            control(json!({"kind":"pending"}))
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
        let refused = serde_json::from_value(json!({"kind":"refused","code":"capacity"})).unwrap();
        let creation = creation(4, refused, true).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&creation).unwrap()["outcome"]["refused"]["refusal"],
            "backpressure"
        );
        // A runner's workspace refusal carries no topology code; its verdict
        // and correction reach the client, never the submitted path.
        let detail = |refusal, canonical: Option<&str>| {
            let verdict = WorkspaceVerdict::Refused {
                refusal,
                canonical: canonical.map(str::to_owned),
            };
            let refused = super::super::sessions::workspace_refusal("tars1", &verdict)
                .unwrap()
                .unwrap();
            let frame =
                serde_json::from_str::<Value>(&super::creation(5, refused, true).unwrap()).unwrap();
            assert_eq!(
                frame["outcome"]["refused"]["refusal"],
                "session_unavailable"
            );
            frame["outcome"]["refused"]["detail"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            detail(WorkspaceRefusalKind::NotFound, None),
            "runner `tars1` refused the workspace: not_found"
        );
        assert_eq!(
            detail(WorkspaceRefusalKind::NotCanonical, Some("/srv/work/app")),
            "runner `tars1` refused the workspace: not_canonical; resubmit it as `/srv/work/app`"
        );
    }
}
