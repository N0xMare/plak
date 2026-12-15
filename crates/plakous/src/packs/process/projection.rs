//! The process tools the model sees: `bash`, `process_wait` and `process_stop`
//! over the canonical joined-process operations.

use super::{
    Arc, CanonicalProcessOperationV2, MenuBinding, MenuEntry, MenuOutput, MenuShape,
    PortableToolSchemaV2, Serialize, ToolProjectionLoweringV2, ToolProjectionRaisingV2,
    ToolRuntimeError, ToolRuntimeErrorKind, Value, json, object_schema, text, tool_name,
};

pub(crate) fn canonical_process_input_schema(
    operation: CanonicalProcessOperationV2,
) -> Result<PortableToolSchemaV2, ToolRuntimeError> {
    let document = match operation {
        CanonicalProcessOperationV2::Start => object_schema(
            json!({
                "command": {"type":"string"},
                "workdir": {"type":"string"},
                "login": {"type":"boolean"},
                "tty": {"type":"boolean"},
                "keep_stdin_open": {"type":"boolean"},
                "model_description": {"type":"string"},
                "hint_source": {"type":"string","enum":["default","model_hint","background"]},
                "yield_time_ms": {"type":"integer","minimum":0,"maximum":600_000},
                "max_output_bytes": {"type":"integer","minimum":1,"maximum":40000}
            }),
            &[
                "command",
                "workdir",
                "login",
                "tty",
                "keep_stdin_open",
                "yield_time_ms",
                "max_output_bytes",
            ],
        ),
        CanonicalProcessOperationV2::Write => object_schema(
            json!({
                "session_id": {"type":"integer","minimum":1},
                "input": {"type":"string"},
                "disposition": {"type":"string","enum":["keep_open","close"]},
                "yield_time_ms": {"type":"integer","minimum":0,"maximum":300_000},
                "max_output_bytes": {"type":"integer","minimum":1,"maximum":40000}
            }),
            &["session_id", "input", "disposition"],
        ),
        CanonicalProcessOperationV2::Poll => object_schema(
            json!({
                "session_id": {"type":"integer","minimum":1},
                "session_ids": {"type":"array","items":{"type":"integer","minimum":1},"minItems":1,"maxItems":128},
                "wake": {"type":"string","enum":["any"]},
                "cursor": {"type":"integer","minimum":0},
                "read_so_far": {"type":"boolean"},
                "wait_for_exit": {"type":"boolean"},
                "yield_time_ms": {"type":"integer","minimum":0,"maximum":3_600_000},
                "max_output_bytes": {"type":"integer","minimum":1,"maximum":40000},
                "max_output_records": {"type":"integer","minimum":1,"maximum":256}
            }),
            &["yield_time_ms", "max_output_bytes", "max_output_records"],
        ),
        CanonicalProcessOperationV2::Terminate => object_schema(
            json!({"session_id": {"type":"integer","minimum":1}}),
            &["session_id"],
        ),
    };
    PortableToolSchemaV2::new(document).map_err(|error| {
        ToolRuntimeError::from_sensitive_source(
            ToolRuntimeErrorKind::InvalidDefinition,
            "canonical process input schema is invalid",
            &error,
        )
    })
}

/// The process menu: `bash` starts, `process_wait` awaits and `process_stop`
/// terminates, each bound to one canonical operation.
pub(crate) fn process_menu(
    job_config: plakous_tools::JobConfig,
) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
    let bound = |name: &str| tool_name(name, "canonical process operation name is invalid");
    let entries = [
        (
            plakous_tools::BASH_TOOL_NAME,
            text::bash_description(job_config),
            bash_schema(),
            ToolProjectionLoweringV2::Bash,
            CanonicalProcessOperationV2::Start,
            plakous_tools::PROCESS_SESSION_CAPABILITY_NAME,
            process_result_schema(),
        ),
        (
            plakous_tools::PROCESS_WAIT_TOOL_NAME,
            text::PROCESS_WAIT_DESCRIPTION.to_owned(),
            process_wait_schema(),
            ToolProjectionLoweringV2::ProcessWait,
            CanonicalProcessOperationV2::Poll,
            plakous_tools::PROCESS_SESSION_POLL_NAME,
            process_rows_schema(),
        ),
        (
            plakous_tools::PROCESS_STOP_TOOL_NAME,
            text::PROCESS_STOP_DESCRIPTION.to_owned(),
            process_stop_schema(),
            ToolProjectionLoweringV2::ProcessStop,
            CanonicalProcessOperationV2::Terminate,
            plakous_tools::PROCESS_SESSION_TERMINATE_NAME,
            process_result_schema(),
        ),
    ];
    entries
        .into_iter()
        .map(
            |(name, description, schema, lowering, operation, canonical, output)| {
                let output = PortableToolSchemaV2::new(output).map_err(|error| {
                    ToolRuntimeError::from_sensitive_source(
                        ToolRuntimeErrorKind::InvalidDefinition,
                        "process output schema is invalid",
                        &error,
                    )
                })?;
                Ok(MenuEntry::new(
                    name,
                    vec![MenuBinding::exact(operation, bound(canonical)?)],
                    MenuShape::Structured {
                        description: Arc::from(description),
                        schema,
                    },
                    lowering,
                )
                .with_output(MenuOutput::Explicit(output))
                .with_raising(
                    if lowering == ToolProjectionLoweringV2::ProcessWait {
                        ToolProjectionRaisingV2::Identity
                    } else {
                        ToolProjectionRaisingV2::ProcessResult
                    },
                ))
            },
        )
        .collect()
}

fn bash_schema() -> Value {
    object_schema(
        json!({
            "command": {
                "description": "Shell command to execute",
                "type": "string"
            },
            "timeout": {
                "description": "Seconds to wait for the result before returning, not a kill timer; clamped to 600; 0 starts the command in the background",
                "type": "integer",
                "minimum": 0
            }
        }),
        &["command"],
    )
}

fn process_wait_schema() -> Value {
    object_schema(
        json!({
            "ids": {
                "description": "session_id values bash returned; omit for every unreported background process",
                "type": "array",
                "minItems": 1,
                "maxItems": 128,
                "items": {"type": "integer", "minimum": 1}
            },
            "timeout": {
                "description": "Seconds to wait; omit for 300, clamped to 3600; 0 returns a snapshot",
                "type": "integer",
                "minimum": 0
            }
        }),
        &[],
    )
}

fn process_stop_schema() -> Value {
    object_schema(
        json!({
            "id": {
                "description": "session_id bash returned",
                "type": "integer",
                "minimum": 1
            }
        }),
        &["id"],
    )
}

/// One process result: `bash` and `process_stop`.
fn process_result_schema() -> Value {
    object_schema(
        json!({
            "exit_code": {"type":"integer"},
            "session_id": {"type":"integer","minimum":1},
            "status": {"type":"string","enum":["leftover","timed_out","terminated","cancelled","output_limit","failed","outcome_unknown","released","cleanup_unresolved"]},
            "output": {"type":"string"}
        }),
        &["output"],
    )
}

/// `process_wait`: one row per process.
fn process_rows_schema() -> Value {
    object_schema(
        json!({
            "tasks": {"type":"array","items": {"type":"object","properties": {
                "session_id":{"type":"integer","minimum":1},
                "status":{"type":"string","enum":["running","leftover","exited","terminated","cancelled","timed_out","output_limit","failed","outcome_unknown","released","cleanup_unresolved","already_reported","not_found"]},
                "exit_code":{"type":"integer"},
                "output":{"type":"string"}
            }, "required":["session_id","status","output"],"additionalProperties":false}}
        }),
        &["tasks"],
    )
}

/// The result of one process observation.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ProcessProjectionResult {
    /// Exit code when the child joined during this call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exit_code: Option<i32>,
    /// Opaque allocation-local handle while the child remains running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<u64>,
    /// Ordered stdout/stderr text observed during this call.
    pub(crate) output: String,
}
