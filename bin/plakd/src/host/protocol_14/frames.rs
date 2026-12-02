use crate::hosted::host_service::wire::{ClientInput, TranscriptRead, ViewportRevision};
use plakd_wire_types::{PlakExtension, SurfaceObservation, console, v14};
use plakous_host_protocol::{SessionObservation, wire};
use wire::{ClientFrame, HostFrame, Op, WireError};

pub(in crate::host) fn decode(line: &str) -> Result<ClientInput<PlakExtension>, WireError> {
    let (id, op) = match wire::decode_line::<v14::ClientFrame>(line)? {
        v14::ClientFrame::Shared(frame) => return Ok(ClientInput::Frame(frame.into_inner(), None)),
        v14::ClientFrame::Draft(v14::ClientFrameV14::Request { id, op }) => (id, *op),
    };
    let op = match op {
        v14::Op::Shared(op) => op.into_inner(),
        v14::Op::Draft(v14::OpV14::Attach { node, retained }) => {
            let retained = retained.and_then(|r| {
                let token = uuid::Uuid::parse_str(&r.token).ok()?;
                (token.to_string() == r.token).then_some(ViewportRevision {
                    host_generation: r.host_generation,
                    revision: r.revision,
                    token,
                })
            });
            return Ok(ClientInput::Frame(
                ClientFrame::Request {
                    id,
                    op: Op::Attach { node },
                },
                retained,
            ));
        }
        v14::Op::Draft(v14::OpV14::Host { request }) => Op::Host {
            request: match *request {
                v14::HostRequest::Shared(request) => request.into_inner(),
                v14::HostRequest::Draft(v14::HostRequestV14::TemplatePut {
                    id,
                    changes,
                    if_match,
                    confirmation,
                }) => console::HostRequest::TemplatePut {
                    id,
                    changes: changes
                        .into_iter()
                        .map(|change| match change {
                            v14::TemplateChange::Shared(change) => change.into_inner(),
                            v14::TemplateChange::Draft(v14::TemplateChangeV14::ServiceTier {
                                value,
                            }) => console::TemplateChange::ServiceTier { value },
                        })
                        .collect(),
                    if_match,
                    confirmation,
                },
            },
        },
        v14::Op::Draft(v14::OpV14::OlderHistory { attachment, cursor }) => {
            return Ok(ClientInput::Transcript(
                id,
                attachment,
                TranscriptRead::Older(cursor.0),
            ));
        }
        v14::Op::Draft(v14::OpV14::ReadTranscriptRow {
            attachment,
            row,
            offset,
        }) => {
            return Ok(ClientInput::Transcript(
                id,
                attachment,
                TranscriptRead::Row(row, offset),
            ));
        }
        v14::Op::Draft(v14::OpV14::AttachmentStatus { attachment }) => {
            return Ok(ClientInput::Transcript(
                id,
                attachment,
                TranscriptRead::Status,
            ));
        }
    };
    Ok(ClientInput::Frame(ClientFrame::Request { id, op }, None))
}

pub(in crate::host) fn encode(
    frame: HostFrame<PlakExtension>,
    directory: impl FnOnce(Vec<wire::SessionRow>) -> Vec<v14::SessionRow>,
) -> Result<Option<String>, WireError> {
    use v14::HostFrameV14 as F;
    let frame = match frame {
        HostFrame::Response { id, outcome } => F::Response {
            id,
            outcome: match outcome {
                wire::Outcome::Refused(reason) => {
                    v14::Outcome::Refused(Box::new(super::options::refusal(reason)))
                }
                wire::Outcome::Ok(wire::Answer::Host { response }) => {
                    return wire::encode_line(&host_response(id, response)?).map(Some);
                }
                wire::Outcome::Ok(answer) => v14::Outcome::Ok(Box::new(match answer {
                    wire::Answer::Attached { attachment } => {
                        v14::Answer::Draft(v14::AnswerV14::Attached {
                            attachment,
                            transcript: v14::AttachTranscript::FirstPage,
                        })
                    }
                    wire::Answer::Sessions { rows } => {
                        v14::Answer::Draft(v14::AnswerV14::Sessions {
                            rows: directory(rows),
                        })
                    }
                    wire::Answer::Options { options } => {
                        v14::Answer::Draft(v14::AnswerV14::Options {
                            options: Box::new(super::options::options(*options)),
                        })
                    }
                    shared => v14::Answer::unchanged(shared).ok_or_else(invalid)?,
                })),
            },
        },
        HostFrame::Directory {
            attachment,
            seq,
            snapshot,
            rows,
        } => F::Directory {
            attachment,
            seq,
            snapshot,
            rows: directory(rows),
        },
        HostFrame::OptionsProgress {
            request_id,
            runner,
            phase,
            row,
        } => F::OptionsProgress {
            request_id,
            runner,
            phase: phase.and_then(super::options::phase),
            row: row.map(super::options::runner).map(Box::new),
        },
        HostFrame::Event {
            attachment,
            seq,
            class,
            observation,
            client_id,
            blobs,
        } => {
            let observation = event(observation).ok_or_else(invalid)?;
            F::Event {
                attachment,
                seq,
                class,
                observation: Box::new(observation),
                client_id,
                blobs,
            }
        }
        shared => {
            return wire::encode_line(&v14::HostFrame::unchanged(shared).ok_or_else(invalid)?)
                .map(Some);
        }
    };
    wire::encode_line(&frame).map(Some)
}

fn invalid() -> WireError {
    WireError::Malformed("frame has no protocol 14 projection".into())
}

fn host_response(
    id: wire::RequestId,
    response: console::HostResponse,
) -> Result<v14::HostFrame, WireError> {
    use console::HostResponse as R;
    use v14::HostResponseV14 as D;
    let response = match response {
        r @ R::AccountsUsage { .. } => {
            return crate::draft_wire::accounts_usage(id, r).ok_or_else(invalid);
        }
        r @ R::Refused {
            reason:
                console::ReadRefusal::WorkspaceReadFailed {
                    version: Some(_), ..
                },
        } => return crate::draft_wire::changes_refusal(id, r).ok_or_else(invalid),
        R::Refused { reason } => D::Refused {
            reason: v14::ReadRefusal::Shared(reason),
        },
        R::ProfilesList {
            etag,
            current,
            rows,
            diagnostics,
            page,
        } => D::ProfilesList {
            etag,
            current,
            diagnostics,
            page,
            rows: rows
                .into_iter()
                .map(|row| v14::ProfileSummary {
                    id: row.id,
                    kind: row.kind,
                    summary: super::options::profile(row.summary),
                })
                .collect(),
        },
        R::ProfilesGet { profile } => D::ProfilesGet {
            profile: Box::new(v14::ProfileDefinition {
                id: profile.id,
                kind: profile.kind,
                etag: profile.etag,
                body: profile.body,
                summary: super::options::profile(profile.summary),
                diagnostics: profile.diagnostics,
            }),
        },
        R::TemplatesList {
            etag,
            rows,
            diagnostics,
            page,
        } => D::TemplatesList {
            etag,
            diagnostics,
            page,
            rows: rows
                .into_iter()
                .map(|row| v14::TemplateSummary {
                    id: row.id,
                    source: row.source,
                    summary: super::options::definition_template(row.summary),
                })
                .collect(),
        },
        R::TemplatesGet { template } => {
            let body = template.body;
            let mut diagnostics = template.diagnostics;
            if body.resolved_tools.is_none() {
                diagnostics.push(console::Diagnostic {
                    code: "tool_resolution_unavailable".into(),
                    subject: None,
                    detail: "the template's tool menu could not be resolved".into(),
                });
            }
            D::TemplatesGet {
                template: Box::new(v14::TemplateDefinition {
                    id: template.id,
                    source: template.source,
                    etag: template.etag,
                    diagnostics,
                    body: v14::TemplateBody {
                        account: body.account,
                        model: body.model,
                        effort: body.effort,
                        service_tier: super::options::tier(body.extra.as_deref()),
                        composition: body.composition,
                        protocol: body.protocol,
                        description: body.description,
                        max_tier: body.max_tier,
                        tools: body.tools,
                        resolved_tools: body.resolved_tools.unwrap_or_default(),
                        spawns: body.spawns,
                        may_adopt: body.may_adopt,
                        delegation: body.delegation,
                        cost_tier: body.cost_tier,
                        max_turns: body.max_turns,
                        show_model: body.show_model,
                        on_mint: body.on_mint,
                        env: body.env,
                    },
                }),
            }
        }
        shared => {
            return Ok(response_frame(
                id,
                v14::HostResponse::unchanged(shared).ok_or_else(invalid)?,
            ));
        }
    };
    Ok(response_frame(id, v14::HostResponse::Draft(response)))
}

fn response_frame(id: wire::RequestId, response: v14::HostResponse) -> v14::HostFrame {
    v14::HostFrame::Draft(Box::new(v14::HostFrameV14::Response {
        id,
        outcome: v14::Outcome::Ok(Box::new(v14::Answer::Draft(v14::AnswerV14::Host {
            response: Box::new(response),
        }))),
    }))
}

pub(in crate::host) fn observes(observation: &SessionObservation<PlakExtension>) -> bool {
    !observation.is_unkeyed_text_preview()
}

fn event(observation: SessionObservation<PlakExtension>) -> Option<v14::Observation> {
    use SessionObservation as O;
    use plakous_host_protocol::views::transcript::TranscriptStreamDelta as D;
    use v14::ObservationV14 as V;
    Some(v14::Observation::Draft(match observation {
        O::TranscriptStream {
            scope,
            delta: D::Tool(tool),
        } => V::TranscriptToolStream {
            scope,
            tool: Box::new((*tool).into()),
        },
        O::TranscriptStream { delta, .. } => return super::append(delta),
        O::UsageLimits(view) => crate::draft_wire::usage_limits(view),
        O::TemplateReadiness(rows) => {
            V::TemplateReadiness(rows.into_iter().map(super::options::template).collect())
        }
        O::Extension(ext) => V::Extension(match ext {
            SurfaceObservation::Profiles(view) => v14::SurfaceObservation::Draft(
                v14::SurfaceObservationV14::Profiles(super::options::profiles(view)),
            ),
            SurfaceObservation::SessionProfile(row) => v14::SurfaceObservation::Draft(
                v14::SurfaceObservationV14::SessionProfile(Box::new(super::options::profile(row))),
            ),
            shared => v14::SurfaceObservation::unchanged(shared)?,
        }),
        shared => return v14::Observation::unchanged(shared),
    }))
}
