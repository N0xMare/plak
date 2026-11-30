//! The bounded blocking lane every synchronous filesystem operation runs on.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, LazyLock};
#[cfg(not(target_arch = "wasm32"))]
use tokio::sync::Semaphore;

#[cfg(not(target_arch = "wasm32"))]
use super::io_error;
use super::{ExecutionBackendError, ExecutionBackendFuture};

#[cfg(target_arch = "wasm32")]
pub(super) fn run_filesystem_blocking<T, F>(_: F) -> ExecutionBackendFuture<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ExecutionBackendError> + Send + 'static,
{
    super::ready_error(
        super::backend_error(
            super::ExecutionBackendErrorKind::Unsupported,
            "host has no filesystem authority",
        )
        .with_proven_no_effect(true),
    )
}

#[cfg(not(target_arch = "wasm32"))]
const MAX_BLOCKING_FILESYSTEM_OPERATIONS: usize = 8;

#[cfg(not(target_arch = "wasm32"))]
static FILESYSTEM_BLOCKING_LANES: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_BLOCKING_FILESYSTEM_OPERATIONS)));

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn run_filesystem_blocking<T, F>(operation: F) -> ExecutionBackendFuture<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ExecutionBackendError> + Send + 'static,
{
    Box::pin(async move {
        let permit = Arc::clone(&FILESYSTEM_BLOCKING_LANES)
            .acquire_owned()
            .await
            .map_err(|_| io_error("filesystem blocking lane closed"))?;
        let result = tokio::task::spawn_blocking(operation)
            .await
            .map_err(|_| io_error("filesystem blocking operation failed to join"))?;
        drop(permit);
        result
    })
}
