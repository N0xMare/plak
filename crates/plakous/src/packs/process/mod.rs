//! Joined process sessions: the one exclusive-resource executor.
//!
//! The four canonical operations, the PTY backend, and the `bash`,
//! `process_wait` and `process_stop` tools that drive them.

#![forbid(unsafe_code)]

mod canonical;
#[cfg(all(test, unix))]
#[path = "jobs_tests.rs"]
mod jobs;
mod minimize;
mod ops;
mod output;
mod pack;
#[cfg(all(test, unix))]
mod placement_hold_tests;
mod program;
mod projection;
#[cfg(all(test, unix))]
#[path = "quiet_poll_tests.rs"]
mod quiet_poll;
mod session;
mod text;

pub use text::output_omitted_marker;

pub use pack::{ProcessPackConfig, ProcessToolPack};
use projection::ProcessProjectionResult;
pub use session::ProcessSessionTools;

#[cfg(not(target_arch = "wasm32"))]
use canonical::process_backend;
use canonical::{
    CanonicalProcessTerminateRequest, await_process_change, classify_process_outcome,
    execute_process_await, process_observation_labels, raised_stop_result,
    validate_canonical_poll_shape,
};
use output::{
    HeadTailPage, MAX_DRAIN_READS, append_output_file, drain_process_utf8_bounded,
    exited_session_refusal, lock_pending_process_utf8, lock_process_cursor, process_status_label,
    status_exit_code,
};
use projection::canonical_process_input_schema;
use session::{BoundProcessSession, ObservationWait, ProcessExecutionResult, StartedProcessGuard};

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use plakous_model::{
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
    Utf8TextContractV1,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use plakous_tools::FrozenToolRegistry;
use plakous_tools::PROCESS_OBSERVATION_BYTES;
use plakous_tools::internal::{
    ProcessHintSource, ProcessOperationKind, ProcessTelemetry, process_session_active,
    process_session_joined,
};
use plakous_tools::object_schema;
use plakous_tools::{
    CanonicalProcessOperationV2, JoinedProcessCommand, JoinedProcessInputDisposition,
    JoinedProcessOutputCursor, JoinedProcessSessionId, JoinedProcessSessions,
    JoinedProcessShellProfile, JoinedProcessStartRequest, JoinedProcessStatus,
    JoinedProcessTerminalMode, OperationContext, PortableToolSchemaV2, RegisteredToolId,
    RegisteredToolIdentity, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolProjectionLoweringV2, ToolProjectionRaisingV2,
    ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
};
use plakous_tools::{MenuBinding, MenuEntry, MenuOutput, MenuShape, ToolPack, tool_name};

use plakous_tools::{
    PROCESS_SESSION_CAPABILITY_NAME, PROCESS_SESSION_CAPABILITY_REVISION,
    PROCESS_SESSION_EXECUTOR_ID, PROCESS_SESSION_POLL_NAME,
    PROCESS_SESSION_POLL_REGISTERED_TOOL_ID, PROCESS_SESSION_REGISTERED_TOOL_ID,
    PROCESS_SESSION_TERMINATE_NAME, PROCESS_SESSION_TERMINATE_REGISTERED_TOOL_ID,
    PROCESS_SESSION_WRITE_NAME, PROCESS_SESSION_WRITE_REGISTERED_TOOL_ID,
};
use plakous_tools::{
    backend_runtime_error, deserialize_optional_semantic_u64, deserialize_semantic_u64,
    deserialize_semantic_usize, operation_context, projection_arguments,
};

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
