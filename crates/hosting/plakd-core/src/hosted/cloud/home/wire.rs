//! Protocol 14 at the hosted Home boundary. The binding routes these actions
//! and carries encoded frames; it does not parse client protocol JSON.

mod directory;
mod viewport;

use plakd_wire_types::{PlakExtension, v14};
use plakous_host_protocol::{SessionIntent, wire};
use serde::{Deserialize, Serialize};
use wire::{AttachmentId, NodeAddress, RequestId, RequestRefusal, WireError};

use super::{Home, NewSession, SessionCreation, SessionStop, SubmitSession};

pub use directory::{DirectoryRead, DirectoryWatch, list, options, watch};
pub use wire::WorkspaceProbe;
pub(in crate::hosted::cloud) use viewport::Viewport;
pub use viewport::{
    AttachmentRead, AttachmentView, LineDelta, LiveText, body_mut, draft_accepted, live, live_text,
};

type Answer = wire::Answer<PlakExtension>;
type Frame = wire::HostFrame<PlakExtension>;

/// Transport action after decoding a protocol-14 frame.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Action {
    /// Reply immediately (for example Pong or an unsupported request).
    Reply { text: String },
    /// End the socket after the reply, if any.
    Close { text: String, code: u16 },
    /// Successful first-frame admission.
    Welcome { text: String },
    /// Begin or resume an attachment against the owning Tree.
    Attach {
        node: NodeAddress,
        retained: Option<v14::RetainedRevision>,
    },
    /// Release a single attachment.
    Detach { attachment: AttachmentId },
    /// Read the directory.
    List(DirectoryRead),
    /// Subscribe to directory changes.
    Watch { include_archived: bool },
    /// Cancel a directory subscription.
    Unwatch { attachment: AttachmentId },
    /// Create or recover a creation receipt.
    Create(NewSession),
    /// Submit or recover a submission receipt.
    Submit {
        attachment: AttachmentId,
        request: SubmitSession,
    },
    /// Interrupt the exact observed root turn.
    Interrupt { attachment: AttachmentId },
    /// Close a node allowed by the attached node's topology grant.
    CloseNode {
        attachment: AttachmentId,
        target: String,
    },
    /// Stop a named session even when it is not attached.
    Stop { session: String },
    /// Release a named session, without interrupting it.
    Release { session: String },
    /// Release the currently attached session.
    Quit { attachment: AttachmentId },
    /// Read older transcript rows.
    Older {
        attachment: AttachmentId,
        cursor: v14::HistoryCursor,
    },
    /// Read an exact row body slice.
    Row {
        attachment: AttachmentId,
        row: plakous_host_protocol::views::transcript::RowKey,
        offset: u64,
    },
    /// The existing client can explicitly request a replacement baseline.
    Resync { attachment: AttachmentId },
    /// Request current delivery counters.
    Status { attachment: AttachmentId },
    /// Read paired runners, profiles and optional workspace validation.
    Options {
        workspace: Option<WorkspaceProbe>,
    },
}

/// Preserve the full u64 request identity across the JS boundary.
#[derive(Serialize)]
pub struct Dispatch {
    id: Option<String>,
    #[serde(flatten)]
    action: Action,
}

/// Consume the first protocol frame.
pub fn hello(home: &Home, line: &str, binary: &str) -> Result<Dispatch, WireError> {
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
            wire::ClientFrame::Hello(hello) => wire::admit_hello::<PlakExtension>(&hello, welcome),
            _ => Err(expected_hello()),
        },
        _ => Err(expected_hello()),
    };
    let action = match admitted {
        Ok(welcome) => Action::Welcome {
            text: text(&Frame::Welcome(welcome))?,
        },
        Err(reason) => Action::Close {
            text: text(&Frame::Refused(reason))?,
            code: 1008,
        },
    };
    Ok(Dispatch { id: None, action })
}

fn expected_hello() -> wire::HandshakeRefusal {
    wire::HandshakeRefusal::Malformed {
        detail: "expected hello".to_owned(),
    }
}

/// Decode one admitted WebSocket text message exactly as a v14 frame.
pub fn dispatch(line: &str) -> Result<Dispatch, WireError> {
    use v14::{ClientFrame, ClientFrameV14, Op, OpV14};
    let (id, op) = match wire::decode_line::<ClientFrame>(line)? {
        ClientFrame::Draft(ClientFrameV14::Request { id, op }) => (id, *op),
        ClientFrame::Shared(frame) => {
            let action = match frame.into_inner() {
                wire::ClientFrame::Bye => Action::Close {
                    text: text(&Frame::Bye)?,
                    code: 1000,
                },
                wire::ClientFrame::Blob(blob) => Action::Reply {
                    text: text(&v14::HostFrameV14::BlobRefused {
                        id: blob.id,
                        reason: v14::BlobRefusal::Discarded,
                    })?,
                },
                _ => return Err(WireError::Malformed("expected request".into())),
            };
            return Ok(Dispatch { id: None, action });
        }
    };
    let action = match op {
        Op::Draft(OpV14::Attach { node, retained }) => {
            if crate::hosted::sessions::SessionNode::parse(&node.tree_id, &node.agent_id).is_err() {
                Action::Reply {
                    text: refused(id, RequestRefusal::UnknownNode)?,
                }
            } else {
                Action::Attach { node, retained }
            }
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
        Op::Draft(OpV14::AttachmentStatus { attachment }) => Action::Status { attachment },
        Op::Draft(OpV14::Host { .. }) => unsupported(id)?,
        Op::Shared(op) => operation(id, op.into_inner())?,
    };
    Ok(Dispatch {
        id: Some(id.to_string()),
        action,
    })
}

fn operation(id: RequestId, op: wire::Op<PlakExtension>) -> Result<Action, WireError> {
    use wire::Op;
    Ok(match op {
        Op::Ping => Action::Reply {
            text: ok(id, Answer::Pong)?,
        },
        Op::Detach { attachment } => Action::Detach { attachment },
        Op::ListSessions {
            runner,
            workspace,
            include_archived,
        } => Action::List(DirectoryRead {
            runner,
            workspace,
            include_archived,
        }),
        Op::WatchSessions { include_archived } => Action::Watch { include_archived },
        Op::UnwatchSessions { attachment } => Action::Unwatch { attachment },
        Op::NewSession {
            runner,
            workspace,
            profile,
            request_id,
            template: None,
            model: None,
            accounts,
        } if accounts.is_empty() => Action::Create(NewSession {
            request_id,
            runner,
            workspace,
            profile,
        }),
        Op::SessionOptions { workspace } => Action::Options { workspace },
        Op::StopSession { session } => Action::Stop { session },
        Op::ReleaseSession { session } => Action::Release { session },
        Op::Intent {
            intent,
            attachment,
            client_id,
            blobs,
        } => match intent {
            SessionIntent::Prompt(draft) if draft.images.is_empty() && blobs.is_empty() => {
                let Some(client_id) = client_id else {
                    return Ok(Action::Reply {
                        text: refused(
                            id,
                            RequestRefusal::Malformed {
                                detail: "prompt requires client_id".into(),
                            },
                        )?,
                    });
                };
                Action::Submit {
                    attachment,
                    request: SubmitSession {
                        request_id: client_id.to_string(),
                        tree_id: String::new(),
                        text: draft.text,
                    },
                }
            }
            SessionIntent::Interrupt => Action::Interrupt { attachment },
            SessionIntent::CloseTopologyNode { agent_id } => Action::CloseNode {
                attachment,
                target: agent_id,
            },
            SessionIntent::Quit => Action::Quit { attachment },
            SessionIntent::ResyncTranscript { .. } => Action::Resync { attachment },
            _ => unsupported(id)?,
        },
        _ => unsupported(id)?,
    })
}

fn unsupported(id: RequestId) -> Result<Action, WireError> {
    Ok(Action::Reply {
        text: refused(
            id,
            RequestRefusal::Unsupported {
                detail: "not supported by the hosted home".into(),
            },
        )?,
    })
}

/// Internal binding responses whose types are unchanged from native.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Reply {
    Watching {
        attachment: AttachmentId,
    },
    Detached,
    Released,
    Resident,
    Accepted,
    Stopped,
    NotAttached,
    OneInFlight,
    UnknownNode,
    UnknownSession,
    Refused,
    Malformed,
    DuplicatePending,
    Unsupported,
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
    use super::super::tree::ControlReply;
    let reply: Reply = wire::decode_line(reply)?;
    match reply {
        Reply::Watching { attachment } => ok(id, Answer::Watching { attachment }),
        Reply::Detached => ok(id, Answer::Detached),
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
        Reply::NotAttached => refused(id, RequestRefusal::NotAttached),
        Reply::OneInFlight => refused(id, RequestRefusal::OneInFlight),
        Reply::UnknownNode => refused(id, RequestRefusal::UnknownNode),
        Reply::UnknownSession => refused(id, RequestRefusal::UnknownSession),
        Reply::Refused => reply_refused(id),
        Reply::Malformed => malformed(id, "invalid request or changed input for this request id"),
        Reply::DuplicatePending => malformed(id, "request id is already in flight"),
        Reply::Unsupported => refused(
            id,
            RequestRefusal::Unsupported {
                detail: "intent requires a root attachment".into(),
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
            result:
                SessionStop::Settled {
                    outcome: ControlReply::Accepted,
                },
            stop,
            duplicate,
            ..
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
        Reply::Control {
            result: SessionStop::Pending,
            client_id: Some(client_id),
            ..
        } => refused(id, RequestRefusal::DraftPending { client_id }),
        Reply::Control {
            result: SessionStop::Reserved,
            ..
        } => ok(id, Answer::Accepted { duplicate: false }),
        Reply::Control {
            result: SessionStop::Conflict,
            ..
        } => malformed(id, "request id is already bound to different input"),
        Reply::Control {
            result: SessionStop::Full,
            client_id,
            ..
        } => refused(
            id,
            if client_id.is_some() {
                RequestRefusal::DraftRegistryFull {
                    limit: super::sessions::CONTROL_LIMIT,
                }
            } else {
                RequestRefusal::Backpressure
            },
        ),
        Reply::Control {
            result: SessionStop::Rejected { code, message },
            ..
        } => tree_refusal(id, code, Some(&message)),
        Reply::Control {
            result:
                SessionStop::Pending
                | SessionStop::Settled {
                    outcome: ControlReply::OutcomeUnknown,
                },
            ..
        } => unavailable(id, "outcome unknown; read state before retrying"),
        Reply::Control { .. } => reply_refused(id),
    }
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

fn reply_refused(id: RequestId) -> Result<String, WireError> {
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

fn ok(id: RequestId, answer: Answer) -> Result<String, WireError> {
    // These unchanged answers serialize identically under the protocol 14 DTO.
    text(&Frame::Response {
        id,
        outcome: wire::Outcome::Ok(answer),
    })
}

fn refused(id: RequestId, reason: RequestRefusal) -> Result<String, WireError> {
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
    fn dispatch_preserves_full_request_id_and_rejects_invalid_node_addresses() {
        let line = json!({"frame":"request","id":u64::MAX,
            "op":{"op":"attach","node":{"tree_id":"tree","agent_id":"x".repeat(129)}}});
        let action = serde_json::to_value(dispatch(&line.to_string()).unwrap()).unwrap();
        assert_eq!(action["id"], u64::MAX.to_string());
        assert_eq!(
            serde_json::from_str::<Value>(action["text"].as_str().unwrap()).unwrap(),
            json!({"frame":"response","id":u64::MAX,"outcome":{"refused":{"refusal":"unknown_node"}}}),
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
