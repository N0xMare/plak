//! Product projections for protocol 14.

mod usage;
pub use usage::{accounts_usage, usage_limits};

use plakd_wire_types::{console, v14};
use plakous_host_protocol::wire::{BlobRejection, BlobRejectionReason, RequestId};

mod lifecycle;
pub use lifecycle::write_lifecycle;

/// Writes a refusal only for the named blob, without an intent verdict.
///
/// # Errors
///
/// The outcome could not be encoded or written.
pub fn write_blob_refusal(
    out: &mut dyn std::io::Write,
    BlobRejection { id, reason }: BlobRejection,
) -> crate::hosted::CliResult<()> {
    let reason = match reason {
        BlobRejectionReason::Malformed => v14::BlobRefusal::Malformed,
        BlobRejectionReason::TooLarge => v14::BlobRefusal::TooLarge,
        BlobRejectionReason::PendingLimit => v14::BlobRefusal::PendingLimit,
        BlobRejectionReason::Discarded => v14::BlobRefusal::Discarded,
    };
    write_frame(out, v14::HostFrameV14::BlobRefused { id, reason })
}

fn write_frame(
    out: &mut dyn std::io::Write,
    frame: v14::HostFrameV14,
) -> crate::hosted::CliResult<()> {
    let frame = v14::HostFrame::Draft(Box::new(frame));
    let line = plakous_host_protocol::wire::encode_line(&frame)
        .map_err(|error| crate::hosted::CliFailure::new(error.to_string()))?;
    out.write_all(line.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|_| crate::hosted::CliFailure::new("stdout failed"))
}

fn host_response(id: RequestId, response: v14::HostResponseV14) -> v14::HostFrame {
    v14::HostFrame::Draft(Box::new(v14::HostFrameV14::Response {
        id,
        outcome: v14::Outcome::Ok(Box::new(v14::Answer::Draft(v14::AnswerV14::Host {
            response: Box::new(v14::HostResponse::Draft(response)),
        }))),
    }))
}

/// Projects a known Changes version mismatch, never an untyped VCS refusal.
#[must_use]
pub fn changes_refusal(id: RequestId, response: console::HostResponse) -> Option<v14::HostFrame> {
    let console::HostResponse::Refused {
        reason:
            console::ReadRefusal::WorkspaceReadFailed {
                version: Some(reason),
                ..
            },
    } = response
    else {
        return None;
    };
    Some(host_response(
        id,
        v14::HostResponseV14::Refused {
            reason: v14::ReadRefusal::Draft(reason),
        },
    ))
}
