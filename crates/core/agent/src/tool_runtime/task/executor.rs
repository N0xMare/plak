//! Task owner over the agent's scoped executor.

use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use futures_util::future::{AbortHandle, Abortable};
use plakous_tools::{ToolOutcome, ToolRuntimeError, ToolRuntimeErrorKind};

use super::{
    ToolTask, ToolTaskDrain, ToolTaskFuture, ToolTaskHandle, ToolTaskJoin, ToolTaskOwner,
    ToolTaskOwnerStatus, ToolTaskStatus,
};

/// Task owner over the agent's scoped executor, used where no Tokio task
/// supervision exists (wasm hosts).
#[derive(Clone, Default)]
pub(crate) struct ExecutorToolTaskOwner {
    inner: Arc<Mutex<ExecutorOwnerState>>,
}

#[derive(Default)]
struct ExecutorOwnerState {
    active: Vec<Arc<ExecutorTask>>,
    closed: bool,
    waiters: Vec<Waker>,
}

#[derive(Default)]
struct ExecutorTaskState {
    result: Option<Result<ToolOutcome, ToolRuntimeError>>,
    abort: Option<AbortHandle>,
    abort_requested: bool,
    waiters: Vec<Waker>,
}

#[derive(Default)]
struct ExecutorTask {
    state: Mutex<ExecutorTaskState>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Registers `waker` once, so repeated polls do not grow the list.
fn register(waiters: &mut Vec<Waker>, waker: &Waker) {
    if !waiters.iter().any(|waiter| waiter.will_wake(waker)) {
        waiters.push(waker.clone());
    }
}

fn execution_error(message: &'static str) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, message)
}

impl ExecutorToolTaskOwner {
    fn status_of(state: &ExecutorOwnerState) -> ToolTaskOwnerStatus {
        let abort_requested = state
            .active
            .iter()
            .filter(|task| locked(&task.state).abort_requested)
            .count();
        ToolTaskOwnerStatus::new(state.active.len(), abort_requested).with_closed(state.closed)
    }

    fn drained(&self) -> ToolTaskDrain {
        let inner = Arc::clone(&self.inner);
        Box::pin(poll_fn(move |context| {
            let mut state = locked(&inner);
            if state.active.is_empty() {
                return Poll::Ready(Self::status_of(&state));
            }
            register(&mut state.waiters, context.waker());
            Poll::Pending
        }))
    }
}

impl ToolTaskOwner for ExecutorToolTaskOwner {
    fn spawn(&self, future: ToolTaskFuture) -> Result<ToolTaskHandle, ToolRuntimeError> {
        use futures_util::FutureExt as _;
        let (abort, registration) = AbortHandle::new_pair();
        let task = Arc::new(ExecutorTask::default());
        locked(&task.state).abort = Some(abort);
        {
            let mut state = locked(&self.inner);
            if state.closed {
                return Err(execution_error("tool task owner is closed"));
            }
            state.active.push(Arc::clone(&task));
        }
        let owner = Arc::clone(&self.inner);
        let finished = Arc::clone(&task);
        drop(crate::executor::Executor::current().spawn(async move {
            let run = Abortable::new(future, registration);
            let result = match std::panic::AssertUnwindSafe(run).catch_unwind().await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(execution_error(
                    "supervised tool task was aborted before producing a terminal result",
                )),
                Err(_) => Err(execution_error(
                    "supervised tool task panicked before producing a terminal result",
                )),
            };
            let joiners = {
                let mut state = locked(&finished.state);
                state.result = Some(result);
                state.abort = None;
                std::mem::take(&mut state.waiters)
            };
            joiners.into_iter().for_each(Waker::wake);
            let drainers = {
                let mut state = locked(&owner);
                state.active.retain(|task| !Arc::ptr_eq(task, &finished));
                std::mem::take(&mut state.waiters)
            };
            drainers.into_iter().for_each(Waker::wake);
        }));
        Ok(Arc::new(ExecutorTaskHandle(task)))
    }

    fn status(&self) -> ToolTaskOwnerStatus {
        Self::status_of(&locked(&self.inner))
    }

    fn request_abort_all(&self) -> usize {
        let tasks = locked(&self.inner).active.clone();
        for task in &tasks {
            task.request_abort();
        }
        tasks.len()
    }

    fn drain(&self) -> ToolTaskDrain {
        self.drained()
    }

    fn shutdown(&self) -> ToolTaskDrain {
        let tasks = {
            let mut state = locked(&self.inner);
            state.closed = true;
            state.active.clone()
        };
        for task in &tasks {
            task.request_abort();
        }
        self.drained()
    }
}

struct ExecutorTaskHandle(Arc<ExecutorTask>);

impl ExecutorTask {
    fn request_abort(&self) {
        let mut state = locked(&self.state);
        if state.result.is_some() {
            return;
        }
        state.abort_requested = true;
        if let Some(abort) = &state.abort {
            abort.abort();
        }
    }

    fn status(&self) -> ToolTaskStatus {
        let state = locked(&self.state);
        if state.result.is_some() {
            ToolTaskStatus::Completed
        } else if state.abort_requested {
            ToolTaskStatus::AbortRequested
        } else {
            ToolTaskStatus::Running
        }
    }
}

impl ToolTask for ExecutorTaskHandle {
    /// Every joiner waits for the terminal result; only the first takes the
    /// executor value, as with the Tokio owner.
    fn join(&self) -> ToolTaskJoin {
        let task = Arc::clone(&self.0);
        Box::pin(poll_fn(move |context| {
            let mut state = locked(&task.state);
            if let Some(result) = state.result.as_mut() {
                let value = result.as_mut().ok().and_then(ToolOutcome::take_value);
                return Poll::Ready(match (result.clone(), value) {
                    (Ok(outcome), Some(value)) => outcome.with_value(value),
                    (result, _) => result,
                });
            }
            register(&mut state.waiters, context.waker());
            Poll::Pending
        }))
    }

    fn request_abort(&self) {
        self.0.request_abort();
    }

    fn status(&self) -> ToolTaskStatus {
        self.0.status()
    }
}
