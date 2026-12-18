//! Task owner over the agent's scoped executor.

use std::future::{Future, poll_fn};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use futures_util::FutureExt as _;
use futures_util::future::{AbortHandle, Abortable};
use plakous_tools::{ToolOutcome, ToolRuntimeError, ToolRuntimeErrorKind};

use super::{ToolTaskFuture, ToolTaskOwnerStatus};

/// Runs dispatched tool futures as tasks of the current executor and keeps
/// each one until it ends, so a caller that stops waiting cannot abandon
/// running work. Clones share one owner.
#[derive(Clone, Default)]
pub(crate) struct ExecutorToolTaskOwner {
    inner: Arc<Mutex<OwnerState>>,
}

#[derive(Default)]
struct OwnerState {
    active: Vec<Arc<Task>>,
    closed: bool,
    waiters: Vec<Waker>,
}

#[derive(Default)]
struct Task {
    state: Mutex<TaskState>,
}

#[derive(Default)]
struct TaskState {
    result: Option<Result<ToolOutcome, ToolRuntimeError>>,
    abort: Option<AbortHandle>,
    joiner: Option<Waker>,
}

/// Records a task's terminal result when its future ends, or an error when
/// the executor drops the future first, and wakes its joiner and drainers.
struct Completion {
    task: Arc<Task>,
    owner: Arc<Mutex<OwnerState>>,
    result: Option<Result<ToolOutcome, ToolRuntimeError>>,
}

impl Completion {
    fn finish(mut self, result: Result<ToolOutcome, ToolRuntimeError>) {
        self.result = Some(result);
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        let result = self.result.take().unwrap_or_else(|| {
            Err(execution_error(
                "tool task supervision ended before terminal observation",
            ))
        });
        let joiner = {
            let mut state = locked(&self.task.state);
            state.result = Some(result);
            state.abort = None;
            state.joiner.take()
        };
        joiner.into_iter().for_each(Waker::wake);
        let drainers = {
            let mut owner = locked(&self.owner);
            owner.active.retain(|task| !Arc::ptr_eq(task, &self.task));
            std::mem::take(&mut owner.waiters)
        };
        drainers.into_iter().for_each(Waker::wake);
    }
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
    /// Starts `future` as a task of the current executor and returns its
    /// terminal result. Dropping the returned future leaves the task running
    /// under this owner.
    ///
    /// # Errors
    ///
    /// The owner is shut down.
    pub(crate) fn spawn(
        &self,
        future: ToolTaskFuture,
    ) -> Result<
        impl Future<Output = Result<ToolOutcome, ToolRuntimeError>> + Send + 'static,
        ToolRuntimeError,
    > {
        let (abort, registration) = AbortHandle::new_pair();
        let task = Arc::new(Task::default());
        locked(&task.state).abort = Some(abort);
        {
            let mut owner = locked(&self.inner);
            if owner.closed {
                return Err(execution_error("tool task owner is closed"));
            }
            owner.active.push(Arc::clone(&task));
        }
        let completion = Completion {
            task: Arc::clone(&task),
            owner: Arc::clone(&self.inner),
            result: None,
        };
        drop(crate::executor::Executor::current().spawn(async move {
            let run = Abortable::new(future, registration);
            completion.finish(match AssertUnwindSafe(run).catch_unwind().await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(execution_error(
                    "supervised tool task was aborted before producing a terminal result",
                )),
                Err(_) => Err(execution_error(
                    "supervised tool task panicked before producing a terminal result",
                )),
            });
        }));
        Ok(poll_fn(move |context| {
            let mut state = locked(&task.state);
            if let Some(result) = state.result.take() {
                return Poll::Ready(result);
            }
            state.joiner = Some(context.waker().clone());
            Poll::Pending
        }))
    }

    /// Completes once every task started so far has ended. Admission stays
    /// open.
    pub(crate) fn drain(&self) -> impl Future<Output = ToolTaskOwnerStatus> + Send + 'static {
        let owner = self.clone();
        poll_fn(move |context| {
            let mut state = locked(&owner.inner);
            if state.active.is_empty() {
                return Poll::Ready(ToolTaskOwnerStatus {
                    active: 0,
                    closed: state.closed,
                });
            }
            register(&mut state.waiters, context.waker());
            Poll::Pending
        })
    }

    /// Closes admission for this owner and every clone, aborts the active
    /// tasks, and completes once they have ended.
    pub(crate) fn shutdown(&self) -> impl Future<Output = ToolTaskOwnerStatus> + Send + 'static {
        let tasks = {
            let mut owner = locked(&self.inner);
            owner.closed = true;
            owner.active.clone()
        };
        for task in &tasks {
            if let Some(abort) = &locked(&task.state).abort {
                abort.abort();
            }
        }
        self.drain()
    }
}
