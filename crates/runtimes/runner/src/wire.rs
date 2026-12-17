//! Owner encoding and canonical operation digests shared by both runner call paths.

use crate::protocol::{LineOwner, Operation, Refusal, Request, RequestClass, RunnerFrame};
use plakous_tools::internal::runner::{RunnerCall, RunnerClass, RunnerFailure};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

pub(super) fn wire_owner(owner: &plakous_tools::LineOwner) -> LineOwner {
    LineOwner {
        line: owner.line().to_string(),
        generation: owner.generation(),
        branch: owner.branch().to_string(),
        fence: owner.fence(),
    }
}

/// Lowercase hex SHA-256 of the operation's canonical (RFC 8785) JSON.
pub(crate) fn digest(operation: &Operation) -> String {
    use std::fmt::Write as _;
    let bytes = serde_json_canonicalizer::to_vec(operation).unwrap_or_default();
    let mut text = String::with_capacity(64);
    for byte in Sha256::digest(&bytes) {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

pub(crate) fn request(
    call: &RunnerCall,
    owner: Option<LineOwner>,
    next_id: impl Fn(&str) -> String,
) -> Request {
    let operation = Operation {
        verb: call.verb().as_str().to_owned(),
        payload: call.payload().clone(),
    };
    Request {
        request_id: next_id("r"),
        class: match call.class() {
            RunnerClass::Effect {
                call_id,
                attempt_id,
            } => RequestClass::EffectCall {
                call_id: call_id.to_string(),
                attempt_id: attempt_id.to_string(),
            },
            RunnerClass::Observation { job, cursor } => RequestClass::ProcessObservation {
                job: *job,
                cursor: *cursor,
            },
            RunnerClass::Control => RequestClass::OwnerControl {
                control_id: next_id("c"),
            },
            RunnerClass::RecordedControl(control_id) => RequestClass::OwnerControl {
                control_id: control_id.clone(),
            },
            RunnerClass::Tree {
                tree_id,
                operation_id,
            } => RequestClass::TreeOperation {
                tree_id: tree_id.clone(),
                operation_id: operation_id.clone(),
            },
            RunnerClass::Unkeyed => RequestClass::BuildRead,
        },
        owner,
        deadline_ms: call.budget().map(|deadline| {
            deadline
                .seconds()
                .saturating_mul(1000)
                .saturating_add(u64::from(deadline.nanoseconds() / 1_000_000))
                .saturating_sub(plakous_model::now_unix_millis())
        }),
        digest: digest(&operation),
        replay: false,
        age_ms: None,
        operation,
    }
}

/// The request a runner frame answers, its answer, and whether the runner
/// keeps that answer until it is acknowledged. `InProgress` (the answer
/// still comes), `Pong` and frames without a request id answer nothing.
pub(super) fn request_answer(
    frame: RunnerFrame,
) -> Option<(String, Result<Value, RunnerFailure>, bool)> {
    Some(match frame {
        RunnerFrame::Result {
            request_id,
            payload,
        } => (request_id, Ok(payload), true),
        RunnerFrame::Error { request_id, error } => {
            (request_id, Err(RunnerFailure::Backend(error.error)), true)
        }
        RunnerFrame::NotSeen { request_id } => (
            request_id,
            Err(RunnerFailure::Unavailable(
                "the runner never saw the call; nothing ran".into(),
            )),
            false,
        ),
        RunnerFrame::Spent { request_id } => (request_id, Err(RunnerFailure::Spent), false),
        RunnerFrame::Expired { request_id } => (
            request_id,
            Err(RunnerFailure::OutcomeUnknown(
                "the call is older than the runner keeps answers, so whether it ran is unknown"
                    .into(),
            )),
            false,
        ),
        RunnerFrame::StaleRequest { request_id } => (
            request_id,
            Err(RunnerFailure::Refused(
                "the runner holds another request under this call's key".into(),
            )),
            false,
        ),
        RunnerFrame::StaleOwner {
            request_id: Some(request_id),
            ..
        } => (request_id, Err(RunnerFailure::StaleOwner), false),
        RunnerFrame::Refused {
            request_id: Some(request_id),
            refusal,
        } => (
            request_id,
            Err(match refusal {
                Refusal::Unsupported { .. } => RunnerFailure::Unsupported,
                Refusal::OwnerNotTransferred => RunnerFailure::NotHolder,
                other => RunnerFailure::Refused(format!("{other:?}")),
            }),
            false,
        ),
        _ => return None,
    })
}
