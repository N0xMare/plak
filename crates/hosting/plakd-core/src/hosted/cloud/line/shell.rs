//! The one-command shell tool of a line created before its runner facts
//! were frozen (store revision 5 and earlier). Its session froze this tool
//! under the exact registration below, so the line reopens only with it.
//! Each call is one keyed `process.execute` on the line's runner, sent
//! through the line's runner link and journaled like every effect call
//! (chapter 01 §8.4).

use std::sync::Arc;

use plakous::model::{
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
};
use plakous::tools::runner::{RunnerCall, RunnerFailure, RunnerLink as _, RunnerVerb};
use plakous::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind, operation_context,
};
use serde_json::{Value, json};

use super::link::LineRunnerLink;
use super::runner::Placement;

/// The tool's model-facing name.
pub const SHELL_TOOL: &str = "shell";
/// The executor's stable identity; recovery binds retained outcomes to it.
pub const SHELL_EXECUTOR: &str = "plak.hosted.shell.executor.v1";
/// Output bytes kept from each stream.
const OUTPUT_BYTES: usize = 32 * 1024;

/// The shell tool a line created before its runner facts were frozen keeps,
/// and the workspace its prompt names.
pub struct LegacyShell {
    /// The runner workspace the shell runs in.
    pub placement: Placement,
    /// The registration its session froze.
    pub registration: ToolRegistration,
}

/// The shell tool's registration, as its session froze it, over the line's
/// runner link.
///
/// # Errors
/// Returns an error if a fixed identity does not validate.
pub fn registration(
    placement: &Placement,
    link: Arc<LineRunnerLink>,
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
            link,
        }),
    )
    .nested_eligible())
}

struct Shell {
    placement: Placement,
    link: Arc<LineRunnerLink>,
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
        let (Some(command), Some(_)) = (command, context.environment().line_owner()) else {
            return Box::pin(std::future::ready(Err(refused(
                "the shell tool needs a command and a line owner",
            ))));
        };
        // Keyed by the tool call, with its owner and claim evidence.
        let call = RunnerCall::new(
            RunnerVerb::ExecuteLiteralProcess,
            payload(&self.placement, &command),
            &operation_context(&context),
        );
        let answer = self.link.call(call);
        Box::pin(async move { outcome(answer.await) })
    }
}

/// The `process.execute` payload for one command, exactly as the shell
/// tool always sent it, so a retried call replays under the same digest.
fn payload(placement: &Placement, command: &str) -> Value {
    json!({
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
    })
}

/// The tool's outcome for the runner seam's answer.
fn outcome(answer: Result<Value, RunnerFailure>) -> Result<ToolOutcome, ToolRuntimeError> {
    match answer {
        Ok(payload) => {
            let (text, succeeded) = result_text(&payload)?;
            if succeeded {
                ToolOutcome::success_text(text)
            } else {
                ToolOutcome::failure_text(text)
            }
        }
        Err(RunnerFailure::Backend(error)) => ToolOutcome::failure_text(format!(
            "the runner refused or failed the command: {}",
            error
                .as_str()
                .map_or_else(|| error.to_string(), str::to_owned)
        )),
        Err(
            failure @ (RunnerFailure::NotSent(_)
            | RunnerFailure::Unavailable(_)
            | RunnerFailure::StaleOwner
            | RunnerFailure::NotHolder
            | RunnerFailure::Unsupported
            | RunnerFailure::Refused(_)),
        ) => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            format!("the runner did not run the command: {failure:?}"),
        )
        .with_proven_no_effect(true)),
        Err(failure) => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            format!("the command's outcome is unknown: {failure:?}"),
        )),
    }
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

/// The model-facing text of a runner process result, and whether it
/// exited 0.
fn result_text(payload: &Value) -> Result<(String, bool), ToolRuntimeError> {
    let stream = |name: &str| {
        payload
            .get(name)
            .and_then(Value::as_str)
            .and_then(|text| plakous::tools::runner::unhex(text).ok())
            .ok_or_else(|| {
                ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    "the runner's process result is malformed",
                )
            })
    };
    let (stdout, stderr) = (stream("stdout")?, stream("stderr")?);
    let code = payload.get("exit_code").and_then(Value::as_i64);
    let text = format!(
        "exit code: {}\nstdout:\n{}\nstderr:\n{}",
        code.map_or_else(|| "none (signalled)".to_owned(), |code| code.to_string()),
        bounded(&stdout),
        bounded(&stderr),
    );
    Ok((text, code == Some(0)))
}
