//! The skill-root read exception (spec 04 §2.1) on a runner: the read tool
//! collects a skill file's slices from the runner that holds the user skill
//! root. The local rules live in `plakous_tools::internal::runner::skill_files`.

use std::path::Path;

use plakous_tools::internal::runner::skill_files::SkillFileIdentity;
use plakous_tools::{
    MAX_STANDARD_TEXT_BYTES, MAX_WORKSPACE_FILE_BYTES, ToolRuntimeError, ToolRuntimeErrorKind,
};

pub(super) async fn read_on_runner(
    context: &plakous_tools::ToolContext,
    runner: &plakous_tools::internal::runner::RunnerServices,
    root: &Path,
    path: &Path,
    wanted_lines: u64,
) -> Result<(Vec<u8>, bool), ToolRuntimeError> {
    use plakous_tools::internal::runner::{RunnerCall, hex};
    let mut bytes = Vec::new();
    let mut newlines = 0_u64;
    let mut pinned = None;
    loop {
        context.check_cancelled()?;
        let payload = serde_json::json!({
            "op": "read_skill_slice", "path": hex(path.as_os_str().as_encoded_bytes()),
            "root": hex(root.as_os_str().as_encoded_bytes()), "offset": bytes.len(),
        });
        let control = plakous_tools::operation_context(context);
        let call = RunnerCall::read_instructions(payload, &control);
        let answer = await_read(context, runner.backend().link().call(call)).await?;
        let (slice, complete, identity) = decode_slice(&answer)?;
        if pinned.is_some_and(|pinned| pinned != identity) {
            return Err(refusal("skill file changed between read slices".into()));
        }
        pinned = Some(identity);
        if slice.len() as u64 > MAX_STANDARD_TEXT_BYTES
            || bytes.len() as u64 + slice.len() as u64 > MAX_WORKSPACE_FILE_BYTES
            || (slice.is_empty() && !complete)
        {
            return Err(refusal(
                "the runner returned an invalid skill read bound".into(),
            ));
        }
        newlines += slice
            .iter()
            .fold(0_u64, |count, byte| count + u64::from(*byte == b'\n'));
        bytes.extend(slice);
        if complete || newlines >= wanted_lines || bytes.len() as u64 >= MAX_WORKSPACE_FILE_BYTES {
            return Ok((bytes, complete));
        }
    }
}

fn decode_slice(
    answer: &serde_json::Value,
) -> Result<(Vec<u8>, bool, SkillFileIdentity), ToolRuntimeError> {
    let invalid = || refusal("the runner returned an invalid skill read".into());
    let bytes = answer
        .get("bytes")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(invalid)?;
    let bytes = plakous_tools::internal::runner::unhex(bytes).map_err(|_| invalid())?;
    let complete = answer
        .get("complete")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(invalid)?;
    let identity = serde_json::from_value(answer["identity"].clone()).map_err(|_| invalid())?;
    Ok((bytes, complete, identity))
}

async fn await_read(
    context: &plakous_tools::ToolContext,
    mut answer: plakous_tools::internal::runner::RunnerCallFuture,
) -> Result<serde_json::Value, ToolRuntimeError> {
    use std::future::Future as _;
    use std::task::Poll;
    let mut cancelled = std::pin::pin!(context.cancellation().cancelled());
    std::future::poll_fn(|cx| {
        // Poll the link too so it can forward cancellation before we stop
        // waiting; an unavailable peer need not acknowledge Stop first.
        let result = answer.as_mut().poll(cx);
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Cancelled,
                "tool execution was cancelled",
            )));
        }
        result.map(|result| result.map_err(runner_refusal))
    })
    .await
}

fn runner_refusal(failure: plakous_tools::internal::runner::RunnerFailure) -> ToolRuntimeError {
    use plakous_tools::internal::runner::RunnerFailure;
    let reason = match failure {
        RunnerFailure::Backend(value) => value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the runner refused the skill read")
            .to_owned(),
        RunnerFailure::Unavailable(reason)
        | RunnerFailure::NotSent(reason)
        | RunnerFailure::ReadInterrupted(reason)
        | RunnerFailure::OutcomeUnknown(reason)
        | RunnerFailure::Refused(reason) => reason,
        _ => "the runner cannot answer the skill read".into(),
    };
    let reason: String = reason.chars().take(512).collect();
    refusal(format!(
        "skill file could not be read on the runner: {reason}"
    ))
}

fn refusal(message: String) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::WorkspacePolicy, message)
        .with_proven_no_effect(true)
}
