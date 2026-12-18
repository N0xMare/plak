//! Executor-neutral runtime interfaces and their native implementations.
//!
//! [`Runtime`] spawns, sleeps and reads monotonic time; [`HttpTransport`]
//! sends one HTTP exchange; wall-clock time is [`crate::model::Clock`].
//! `TokioRuntime` and, with an HTTP-capable feature, `http::NativeHttpTransport`
//! implement them on Tokio and the bounded Plakous transport; on `wasm32`
//! with `wasm-runtime`, `WasmRuntime` and `WasmUtcClock` implement them on a
//! JavaScript host's event loop.

#[cfg(not(target_arch = "wasm32"))]
pub use plakous_agent::TokioRuntime;
pub use plakous_model::{
    HttpBody, HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind, MaybeSend, MaybeSync, Runtime, RuntimeBlockingTask, RuntimeSleep,
    RuntimeTask, SpawnedTask,
};

/// Runs host-side session workflows on an explicitly scoped runtime where
/// no native executor exists. Match the runtime and UTC clock supplied to the
/// agent builder.
#[cfg(target_arch = "wasm32")]
pub use plakous_model::local_runtime::scope;

/// Runs `work` to completion. Natively it is awaited in place; on `wasm32` a
/// host Fetch future is `!Send`, so it runs on the scoped local runtime and
/// only its owned result crosses back, keeping callers' futures `Send`.
/// Dropping the caller aborts the work. `None` is work that never finished.
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "mcp", feature = "external-agents")
))]
pub(crate) async fn detached<T>(work: impl Future<Output = T>) -> Option<T> {
    Some(work.await)
}

#[cfg(all(
    target_arch = "wasm32",
    any(feature = "external-agents", feature = "mcp", feature = "web-fetch")
))]
pub(crate) fn detached<T: Send + 'static>(
    work: impl Future<Output = T> + 'static,
) -> impl Future<Output = Option<T>> + Send {
    use futures_util::future::{AbortHandle, Abortable};
    struct AbortOnDrop(AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (abort, registration) = AbortHandle::new_pair();
    let guard = AbortOnDrop(abort);
    let task = Abortable::new(
        async move {
            let _ = sender.send(work.await);
        },
        registration,
    );
    drop(
        plakous_model::local_runtime::current().spawn(Box::pin(async move {
            let _ = task.await;
        })),
    );
    async move {
        let _guard = guard;
        receiver.await.ok()
    }
}

/// The JavaScript-host runtime on `wasm32`.
#[cfg(all(target_arch = "wasm32", feature = "wasm-runtime"))]
mod wasm;
#[cfg(all(target_arch = "wasm32", feature = "wasm-runtime"))]
pub use wasm::{WasmRuntime, WasmUtcClock, sleep, yield_now};

/// The native [`HttpTransport`], present with any HTTP-capable feature.
#[cfg(any(
    feature = "anthropic",
    feature = "claude",
    feature = "codex",
    feature = "grok",
    feature = "mcp",
    feature = "openai",
    feature = "openrouter",
    feature = "web-fetch",
    feature = "xai"
))]
#[cfg(not(target_arch = "wasm32"))]
pub mod http;

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
