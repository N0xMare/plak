//! The process backend operations a tool call awaits.
//!
//! Natively a local service's operations block, so each runs on the blocking
//! pool, where a runner service waits for its runner on a thread of its own.
//! A wasm32 host cannot block: its only service is a runner's, whose effects
//! are awaited in place, and its timers are the agent's scoped runtime's.

#[cfg(target_arch = "wasm32")]
pub(crate) use plakous_model::local_runtime::{Instant, sleep_until};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use tokio::time::{Instant, sleep_until};

use super::backend_runtime_error;
#[cfg(not(target_arch = "wasm32"))]
use super::process_backend;
use super::{
    JoinedProcessInputDisposition, JoinedProcessOutputCursor, JoinedProcessSessionId,
    JoinedProcessSessions, JoinedProcessStartRequest, JoinedProcessStatus, OperationContext,
    ToolRuntimeError,
};
use plakous_tools::JobStopReason;
use plakous_tools::internal as backend;

/// The grace a model's stop gives a process group, as the local stop.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

pub(crate) async fn start(
    sessions: &JoinedProcessSessions,
    request: JoinedProcessStartRequest,
    control: OperationContext,
    max_output_bytes: usize,
) -> Result<JoinedProcessSessionId, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let sessions = sessions.clone();
        return process_backend(move || {
            backend::start_process_with_output_limit(&sessions, request, control, max_output_bytes)
        })
        .await;
    }
    backend::start_process_awaited(sessions, request, control, max_output_bytes)
        .await
        .map_err(backend_runtime_error)
}

pub(crate) async fn write_stdin(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
    bytes: Vec<u8>,
    disposition: JoinedProcessInputDisposition,
) -> Result<(), ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let sessions = sessions.clone();
        return process_backend(move || sessions.write_stdin(id, &bytes, disposition)).await;
    }
    backend::write_process_stdin_awaited(sessions, id, &bytes, disposition)
        .await
        .map_err(backend_runtime_error)
}

/// A tool call's observation of the latest output within the bounds.
pub(crate) async fn observe_tail(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
    max_bytes: usize,
    max_records: usize,
    control: &OperationContext,
) -> Result<plakous_tools::JoinedProcessCursorPollResult, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let (sessions, control) = (sessions.clone(), control.clone());
        return process_backend(move || {
            backend::observe_process_tail(&sessions, id, max_bytes, max_records, &control)
        })
        .await;
    }
    backend::observe_process_tail_awaited(sessions, id, max_bytes, max_records, control)
        .await
        .map_err(backend_runtime_error)
}

/// A tool call's observation from `cursor`.
pub(crate) async fn observe_from(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
    cursor: JoinedProcessOutputCursor,
    max_bytes: usize,
    max_records: usize,
    control: &OperationContext,
) -> Result<plakous_tools::JoinedProcessCursorPollResult, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let (sessions, control) = (sessions.clone(), control.clone());
        return process_backend(move || {
            backend::observe_process_from(&sessions, id, cursor, max_bytes, max_records, &control)
        })
        .await;
    }
    backend::observe_process_from_awaited(sessions, id, cursor, max_bytes, max_records, control)
        .await
        .map_err(backend_runtime_error)
}

/// A tool call's join of a process that ended.
pub(crate) async fn join(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
    control: &OperationContext,
) -> Result<JoinedProcessStatus, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let (sessions, control) = (sessions.clone(), control.clone());
        return process_backend(move || backend::join_observed_process(&sessions, id, &control))
            .await;
    }
    backend::join_observed_process_awaited(sessions, id, control)
        .await
        .map_err(backend_runtime_error)
}

/// The model's stop of one process.
pub(crate) async fn stop(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
) -> Result<JoinedProcessStatus, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let sessions = sessions.clone();
        return process_backend(move || {
            sessions.stop_with_grace(id, JobStopReason::Model, STOP_GRACE)
        })
        .await;
    }
    backend::stop_process_awaited(sessions, id, JobStopReason::Model, STOP_GRACE)
        .await
        .map_err(backend_runtime_error)
}

/// Terminates a process its starting call no longer keeps.
pub(crate) async fn terminate(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
) -> Result<JoinedProcessStatus, ToolRuntimeError> {
    #[cfg(not(target_arch = "wasm32"))]
    if !backend::awaits_runner_in_place(sessions) {
        let sessions = sessions.clone();
        return process_backend(move || sessions.terminate(id)).await;
    }
    backend::terminate_process_awaited(sessions, id)
        .await
        .map_err(backend_runtime_error)
}

/// Promotes a foreground process to a job through the runner when awaiting in
/// place. Local services promote inline with their output reservation.
pub(crate) async fn promote(
    sessions: &JoinedProcessSessions,
    id: JoinedProcessSessionId,
) -> Result<(), plakous_tools::ExecutionBackendError> {
    backend::promote_awaited(sessions, id).await
}

/// Terminates an abandoned started process in the background: a dropped
/// call cannot await its cleanup.
pub(crate) fn terminate_detached(sessions: JoinedProcessSessions, id: JoinedProcessSessionId) {
    #[cfg(not(target_arch = "wasm32"))]
    if backend::awaits_runner_in_place(&sessions) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn(async move {
                let _ = backend::refresh_runner_jobs(&sessions).await;
                if !sessions.is_promoted(id) {
                    let _ = backend::terminate_process_awaited(&sessions, id).await;
                }
            }));
        }
    } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn_blocking(move || sessions.terminate(id));
    } else {
        let _ = sessions.terminate(id);
    }
    // A dropped call may have been awaiting its promotion, which can land on
    // the runner after the drop: a job the runner lists stays its own.
    // Outside an agent's runtime scope there is nowhere to run it; the
    // driver's turn-end cleanup still owns the process.
    #[cfg(target_arch = "wasm32")]
    if plakous_model::local_runtime::clock().is_some() {
        drop(
            plakous_model::local_runtime::current().spawn(Box::pin(async move {
                let _ = backend::refresh_runner_jobs(&sessions).await;
                if !sessions.is_promoted(id) {
                    let _ = backend::terminate_process_awaited(&sessions, id).await;
                }
            })),
        );
    }
}
