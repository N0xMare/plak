//! Session-owned tasks, with an executor only at the standalone application edge.

use std::time::Duration;

use plakous::application::{ApplicationExecutor, ApplicationExecutorError};

/// How long the end of a session waits for its aborted tasks to drop.
const SESSION_TASKS_JOIN_BOUND: Duration = Duration::from_millis(250);

/// One attachment's task set. Standalone callers also own their executor;
/// shared workers close and join their set before reporting completion.
pub(in crate::hosted::runtime) struct SessionExecutor {
    tasks: crate::hosted::TaskSet,
    executor: Option<ApplicationExecutor>,
}

#[derive(Debug)]
pub(in crate::hosted::runtime) enum SessionExecutionError {
    SharedExecutor,
    Standalone(ApplicationExecutorError),
}

impl std::fmt::Display for SessionExecutionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SharedExecutor => formatter.write_str("the session uses the shared host runtime"),
            Self::Standalone(error) => error.fmt(formatter),
        }
    }
}

impl SessionExecutor {
    pub(in crate::hosted::runtime) fn new() -> Result<Self, ApplicationExecutorError> {
        Ok(Self {
            tasks: crate::hosted::TaskSet::new(),
            executor: Some(ApplicationExecutor::new()?),
        })
    }

    pub(in crate::hosted::runtime) fn shared() -> Self {
        Self {
            tasks: crate::hosted::TaskSet::new(),
            executor: None,
        }
    }

    pub(super) fn shared_tasks(&self) -> Option<&crate::hosted::TaskSet> {
        self.executor.is_none().then_some(&self.tasks)
    }

    /// Aborts the session's tasks and waits for them within the join bound,
    /// including when a shared worker never reaches release.
    pub(in crate::hosted::runtime) async fn end_tasks(&self) {
        let _ = self.tasks.close(SESSION_TASKS_JOIN_BOUND).await;
    }

    /// The session's task set; every clone names the same set.
    pub(in crate::hosted::runtime) fn tasks(&self) -> &crate::hosted::TaskSet {
        &self.tasks
    }
}

impl SessionExecutor {
    pub(in crate::hosted::runtime) fn block_on<F: Future>(
        &self,
        future: F,
    ) -> Result<F::Output, SessionExecutionError> {
        self.executor
            .as_ref()
            .ok_or(SessionExecutionError::SharedExecutor)?
            .block_on(future)
            .map_err(SessionExecutionError::Standalone)
    }
}

impl Drop for SessionExecutor {
    fn drop(&mut self) {
        let joined = self.block_on(self.tasks.close(SESSION_TASKS_JOIN_BOUND));
        // The shared worker joins explicitly; this is the fallback on drop.
        if joined.is_err() {
            self.tasks.abort_all();
        }
    }
}

#[cfg(test)]
mod tests;
