//! The workerd tests' `exec_js` and `wait_js`: a yield window over the same
//! cell session a later presentation binds, so a stage can end the `exec`
//! call, reset or release the line, and resume the cell with `wait` in a
//! later turn. Built only with `runner-fixture`, in place of `code_js` and
//! `code_py`; never deployed.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use plakous::codemode::{
    CellSession, CellSessionOptions, CellState, CellStore, Language, NestedTool, Observation,
    OutputItem,
};
use plakous::model::{
    Clock, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract,
};
use plakous::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolPolicy, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::{Value, json};

use super::CellJournal;

const PREFIX: &str = "plak.hosted.code-mode-fixture";

/// `exec_js` and `wait_js` over one session in `journal`.
pub(crate) fn registrations(
    journal: &CellJournal,
    clock: &Arc<dyn Clock>,
    nested: Vec<NestedTool>,
    policy: &Arc<dyn ToolPolicy>,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    let session = Arc::new(CellSession::new(
        Arc::new(journal.clone()) as Arc<dyn CellStore>,
        Arc::clone(clock),
        nested,
        Arc::clone(policy),
        CellSessionOptions::default(),
    )?);
    let window = json!({ "type": "integer", "minimum": 0 });
    [
        (
            "exec_js",
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": { "code": { "type": "string", "minLength": 1 }, "yield_ms": window },
                "required": ["code", "yield_ms"],
                "additionalProperties": false
            }),
        ),
        (
            "wait_js",
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {
                    "cell_id": { "type": "string" },
                    "yield_ms": window,
                    "terminate": { "type": "boolean" }
                },
                "required": ["cell_id", "yield_ms"],
                "additionalProperties": false
            }),
        ),
    ]
    .into_iter()
    .map(|(name, schema)| {
        let invalid =
            |error: String| ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidDefinition, error);
        let namespace = format!("{PREFIX}.v1");
        let definition = ToolDefinition::new(
            ToolName::new(name).map_err(|error| invalid(error.to_string()))?,
            namespace.clone(),
            format!("Test fixture {name}."),
            ToolInputContract::structured(schema).map_err(|error| invalid(error.to_string()))?,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::Mutating,
        )
        .map_err(|error| invalid(error.to_string()))?;
        let mut identity: Vec<&[u8]> = vec![namespace.as_bytes(), name.as_bytes()];
        identity.extend(session.nested().iter().map(|tool| tool.name().as_bytes()));
        Ok(ToolRegistration::new(
            RegisteredToolId::new(format!("{PREFIX}.{name}.v1"))?,
            ToolExecutorId::new(format!("{PREFIX}.{name}.executor.v1"))?,
            ToolExecutorBindingIdentity::new(1, &identity)?,
            definition,
            Arc::new(Fixture {
                wait: name == "wait_js",
                session: Arc::clone(&session),
            }),
        )
        .nested_eligible())
    })
    .collect()
}

struct Fixture {
    wait: bool,
    session: Arc<CellSession>,
}

impl ToolExecutor for Fixture {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let input = invocation.arguments().value();
            let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
            let window =
                Duration::from_millis(input.get("yield_ms").and_then(Value::as_u64).unwrap_or(0));
            let observed = if self.wait {
                let terminate = input
                    .get("terminate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.session
                    .wait(text("cell_id"), Some(window), terminate, &context)
                    .await
            } else {
                self.session
                    .exec(Language::JavaScript, text("code"), Some(window), &context)
                    .await
            };
            match observed {
                Ok(observation) => present(&observation),
                Err(error) => ToolOutcome::failure_text(error.to_string()),
            }
        })
    }
}

fn present(observation: &Observation) -> Result<ToolOutcome, ToolRuntimeError> {
    let mut text = String::new();
    for item in &observation.output {
        if let OutputItem::Text { text: part } | OutputItem::Notify { text: part } = item {
            let _ = writeln!(text, "{part}");
        }
    }
    let failed = match &observation.state {
        CellState::Running => {
            let _ = writeln!(text, "Script running with cell ID {}", observation.cell);
            false
        }
        CellState::Done(completion) => {
            if let Some(error) = &completion.error {
                let _ = writeln!(text, "Script failed: {error}");
            }
            completion.error.is_some()
        }
        CellState::Terminated => {
            text.push_str("Script terminated\n");
            false
        }
        CellState::Lost => {
            text.push_str("Script lost\n");
            true
        }
    };
    if failed {
        ToolOutcome::failure_text(text)
    } else {
        ToolOutcome::success_text(text)
    }
}
