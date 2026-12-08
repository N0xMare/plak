//! The hosted line's shell tool: one keyed `process.execute` effect call on
//! the line's runner per model call (chapter 02 §4.8 runners). The executor
//! only queues the call to the line object, which journals and sends it.

use std::sync::Arc;

use futures_channel::{mpsc, oneshot};
use plakous::model::{
    Digest, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract,
};
use plakous::runner::protocol::{LineOwner, Operation, verbs};
use plakous::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::{Value, json};

use super::runner::Placement;

/// The tool's model-facing name.
pub const SHELL_TOOL: &str = "shell";
/// The executor's stable identity; recovery binds retained outcomes to it.
pub const SHELL_EXECUTOR: &str = "plak.hosted.shell.executor.v1";
/// Output bytes kept from each stream.
const OUTPUT_BYTES: usize = 32 * 1024;

/// The runner tools a line adds to its registry, and where they run. A line
/// whose session names no runner has none.
pub struct RunnerTools {
    /// The shell tool, when the line is placed on a runner.
    pub registrations: Vec<ToolRegistration>,
    /// The runner workspace the tools run in.
    pub placement: Option<Placement>,
}

/// One queued effect call.
pub struct ToolJob {
    /// The owner the call runs for.
    pub owner: LineOwner,
    /// The tool call.
    pub call: String,
    /// The call's attempt.
    pub attempt: String,
    /// The operation to run.
    pub operation: Operation,
    /// The session's claim evidence for this effect, if it claimed one.
    pub claim: Option<Digest>,
    /// The tool's outcome.
    pub reply: oneshot::Sender<Result<ToolOutcome, ToolRuntimeError>>,
}

/// The shell tool's registration over the line's job queue.
///
/// # Errors
/// Returns an error if a fixed identity does not validate.
pub fn registration(
    placement: &Placement,
    jobs: mpsc::UnboundedSender<ToolJob>,
) -> Result<ToolRegistration, Box<dyn std::error::Error>> {
    let definition = ToolDefinition::new(
        ToolName::new(SHELL_TOOL)?,
        "plak.hosted.shell.v1",
        "Run one command with /bin/sh in the session's workspace on its runner and return \
         its exit code, stdout and stderr. Commands run once; a retried call returns the \
         first outcome.",
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"command": {"type": "string", "minLength": 1}},
            "required": ["command"],
            "additionalProperties": false
        }))?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        ToolEffect::Mutating,
    )?;
    Ok(ToolRegistration::new(
        RegisteredToolId::new("plak.hosted.shell.v1")?,
        ToolExecutorId::new(SHELL_EXECUTOR)?,
        ToolExecutorBindingIdentity::new(
            1,
            &[placement.root.as_bytes(), placement.cwd.as_bytes()],
        )?,
        definition,
        Arc::new(Shell {
            placement: placement.clone(),
            jobs,
        }),
    )
    .nested_eligible())
}

struct Shell {
    placement: Placement,
    jobs: mpsc::UnboundedSender<ToolJob>,
}

fn refused(message: &str) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidArguments, message)
        .with_proven_no_effect(true)
}

impl ToolExecutor for Shell {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        let command = invocation
            .arguments()
            .value()
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let owner = context.environment().line_owner();
        let (Some(command), Some(owner)) = (command, owner) else {
            return Box::pin(std::future::ready(Err(refused(
                "the shell tool needs a command and a line owner",
            ))));
        };
        let (reply, answer) = oneshot::channel();
        let job = ToolJob {
            owner: LineOwner {
                line: owner.line().to_string(),
                generation: owner.generation(),
                branch: owner.branch().to_string(),
                fence: owner.fence(),
            },
            call: invocation.call_id().to_string(),
            attempt: invocation.attempt_id().to_string(),
            operation: operation(&self.placement, &command),
            claim: claim_evidence(&invocation),
            reply,
        };
        if self.jobs.unbounded_send(job).is_err() {
            return Box::pin(std::future::ready(Err(refused(
                "the line's runner channel is gone",
            ))));
        }
        Box::pin(async move {
            answer.await.unwrap_or_else(|_| {
                Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    "the line stopped before the runner answered; the outcome is unknown",
                ))
            })
        })
    }
}

/// The session's claim evidence for a durably claimed effect.
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the facade does not name the binding type"
)]
fn claim_evidence(invocation: &ToolInvocation) -> Option<Digest> {
    invocation
        .effect_dispatch()
        .map(|binding| binding.claim_evidence_digest())
}

/// The `process.execute` operation for one command, in the runner
/// execution environment's request envelope.
#[must_use]
pub fn operation(placement: &Placement, command: &str) -> Operation {
    Operation {
        verb: verbs::EXECUTE_LITERAL_PROCESS.to_owned(),
        payload: json!({
            "root": placement.root,
            "cwd": placement.cwd,
            "request": {
                "program": "/bin/sh",
                "arguments": ["-c", command],
                // Relative to the envelope's working directory.
                "cwd": ".",
                "stdin": "",
                "destructive": true,
                "network": true,
            },
        }),
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

fn bounded(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(OUTPUT_BYTES)]).into_owned();
    if bytes.len() > OUTPUT_BYTES {
        format!(
            "{text}\n[{} more bytes omitted]",
            bytes.len() - OUTPUT_BYTES
        )
    } else {
        text
    }
}

/// The tool outcome of a runner result payload.
///
/// # Errors
/// Returns an error for a payload outside the process result schema.
pub fn result_outcome(payload: &Value) -> Result<ToolOutcome, ToolRuntimeError> {
    let (text, succeeded) = result_text(payload)?;
    if succeeded {
        ToolOutcome::success_text(text)
    } else {
        ToolOutcome::failure_text(text)
    }
}

/// The model-facing text of a runner process result, and whether it
/// exited 0.
pub fn result_text(payload: &Value) -> Result<(String, bool), ToolRuntimeError> {
    let malformed = || {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            "the runner's process result is malformed",
        )
    };
    let stdout = payload
        .get("stdout")
        .and_then(Value::as_str)
        .and_then(unhex)
        .ok_or_else(malformed)?;
    let stderr = payload
        .get("stderr")
        .and_then(Value::as_str)
        .and_then(unhex)
        .ok_or_else(malformed)?;
    let code = payload.get("exit_code").and_then(Value::as_i64);
    let text = format!(
        "exit code: {}\nstdout:\n{}\nstderr:\n{}",
        code.map_or_else(|| "none (signalled)".to_owned(), |code| code.to_string()),
        bounded(&stdout),
        bounded(&stderr),
    );
    Ok((text, code == Some(0)))
}
