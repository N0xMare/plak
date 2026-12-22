//! A process-session service whose processes run on another runner: every
//! process operation goes to one line's [`RunnerSessions`] on that runner
//! (spec 01 §8.5), and this service keeps only the line's job notices. The
//! local path never reaches this module.
//!
//! A native synchronous caller waits on the runner on a thread of its own; a
//! wasm32 host cannot block, so its callers await the async entries, it
//! follows no job events in the background, and its background waits run on
//! the agent's scoped runtime.

use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Weak;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use super::JoinedProcessServiceInner;
use super::{
    ExecutionBackendError, JoinedProcessCursorPollResult, JoinedProcessInputDisposition,
    JoinedProcessOutputCursor, JoinedProcessSessionId, JoinedProcessSessions,
    JoinedProcessStartRequest, JoinedProcessStatus, OperationContext, lock,
};
use crate::environment::runner::RunnerSessions;
use crate::{JobStatus, JobStopReason, JobView};

#[cfg(all(test, unix))]
#[path = "runner_tests.rs"]
mod tests;

impl JoinedProcessSessions {
    /// The service of an environment whose operations run on another
    /// runner, over that runner's sessions of the environment's line, whose
    /// link runs on `runtime`. It reads the line's job events from the
    /// runner for as long as it lives.
    ///
    /// A wasm32 host has no runtime to name and follows no job events: it reads the line's jobs with
    /// [`Self::refresh_runner_jobs_async`].
    pub(crate) fn runner(
        environment: &crate::ExecutionEnvironment,
        sessions: RunnerSessions,
        #[cfg(not(target_arch = "wasm32"))] runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<Self, ExecutionBackendError> {
        let service = Self::refusing(environment)?;
        #[cfg(not(target_arch = "wasm32"))]
        let sessions = match runtime {
            Some(runtime) => sessions.on_runtime(runtime),
            None => sessions,
        };
        let sessions = Arc::new(sessions);
        let _ = service.inner.runner.set(Arc::clone(&sessions));
        #[cfg(not(target_arch = "wasm32"))]
        if runtime.is_some() {
            let mut lifetime = service.job_terminal_changes();
            let watch = watch_jobs(Arc::downgrade(&sessions), Arc::downgrade(&service.inner));
            sessions.spawn(async move {
                // The service owns the last terminal sender, even on an idle link.
                tokio::select! {
                    () = watch => {},
                    _ = lifetime.wait_for(|_| false) => {},
                }
            });
        }
        Ok(service)
    }

    pub(super) fn runner_sessions(&self) -> Option<&Arc<RunnerSessions>> {
        self.inner.runner.get()
    }

    /// Whether this service runs on a runner whose effects must be awaited in
    /// place rather than blocked on a worker thread (true for all runner
    /// sessions on `wasm32`, and on native hosts for validated hosted runner
    /// sessions without a blocking runtime).
    pub(crate) fn awaits_runner_in_place(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            self.runner_sessions().is_some()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.runner_sessions()
                .is_some_and(|runner| !runner.has_blocking_runtime())
        }
    }

    /// Whether a job's end reaches [`Self::job_terminal_changes`] by itself:
    /// always for a local service, and for a runner's while the line's job
    /// events stream. A waiter on a service that follows none, as on a
    /// wasm32 host, reads the jobs with [`Self::refresh_runner_jobs_async`].
    pub(crate) fn follows_job_events(&self) -> bool {
        self.runner_sessions()
            .is_none_or(|runner| runner.follows_events())
    }

    /// The runner sessions a session's operations go to: none for a session
    /// this service holds itself, such as a restored terminal snapshot of a
    /// job the runner no longer lists.
    pub(super) fn runner_for(&self, id: JoinedProcessSessionId) -> Option<&Arc<RunnerSessions>> {
        let runner = self.runner_sessions()?;
        let state = lock(&self.inner.state);
        (!state.active.contains_key(&id) && !state.finished.contains_key(&id)).then_some(runner)
    }

    /// Reads the line's jobs from the runner before a restore matches them
    /// against durable rows. Nothing for a local service.
    ///
    /// # Errors
    ///
    /// The runner did not answer: a restore against what it does not know
    /// would report its jobs twice or not at all.
    ///
    /// A wasm32 host cannot wait here and reads nothing: its restore reads
    /// the jobs with [`Self::refresh_runner_jobs_async`] first.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(clippy::unnecessary_wraps, reason = "only the native read can fail")
    )]
    pub(crate) fn refresh_runner_jobs(&self) -> Result<(), ExecutionBackendError> {
        if let Some(runner) = self.runner_sessions() {
            #[cfg(not(target_arch = "wasm32"))]
            if !self.awaits_runner_in_place() {
                runner.wait(runner.refresh())?;
            }
            self.on_runner_jobs(runner, &runner.cached_jobs());
        }
        Ok(())
    }

    /// Reads the line's jobs from the runner and, once the restore settled,
    /// reports what changed, as one job event would. Nothing for a local
    /// service. A host that follows no job events calls it to learn of jobs
    /// that ended.
    ///
    /// # Errors
    ///
    /// The runner did not answer.
    pub(crate) async fn refresh_runner_jobs_async(&self) -> Result<(), ExecutionBackendError> {
        if let Some(runner) = self.runner_sessions() {
            runner.refresh().await?;
            self.on_runner_jobs(runner, &runner.cached_jobs());
        }
        Ok(())
    }

    /// Lets the line's job events report once the restore is done; the jobs
    /// the mirror holds report at once. Nothing for a local service.
    pub(crate) fn settle_runner_jobs(&self) {
        if let Some(runner) = self.runner_sessions() {
            runner.settle();
            self.on_runner_jobs(runner, &runner.cached_jobs());
        }
    }

    /// Applies one report of the line's jobs: each newly running job is
    /// reported to the host's observer, and each newly ended one joins the
    /// service's terminal notices and wakes their subscribers.
    fn on_runner_jobs(&self, runner: &RunnerSessions, jobs: &[JobView]) {
        let observer = lock(&self.inner.job_observer).clone();
        let mut changed = false;
        for (job, first) in runner.take_job_news(jobs) {
            if first && let Some(observer) = &observer {
                let mut running = job.clone();
                running.status = JobStatus::Running;
                let _ = (observer.record)(running);
            }
            if job.status == JobStatus::Running {
                continue;
            }
            let id = JoinedProcessSessionId(job.session_id);
            let mut state = lock(&self.inner.state);
            if state.terminal_membership.insert(id) {
                state.terminal_jobs.push(id);
                drop(state);
                if let Some(observer) = &observer {
                    let _ = (observer.record)(job);
                }
                changed = true;
            }
        }
        if changed {
            self.inner
                .terminal_changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }

    /// After a stop: reads the line's jobs again and reports what ended, so
    /// a stop's terminals are known when it returns rather than at the next
    /// job event, which a host about to exit may never see. A failed read
    /// leaves the stop's terminals to the next job event.
    pub(super) fn report_runner_stop<T>(
        &self,
        runner: &RunnerSessions,
        stopped: Result<T, ExecutionBackendError>,
    ) -> Result<T, ExecutionBackendError> {
        if runner.settled() {
            let _ = runner.wait(runner.refresh());
            self.on_runner_jobs(runner, &runner.cached_jobs());
        }
        stopped
    }

    async fn report_runner_stop_async<T>(
        &self,
        runner: &RunnerSessions,
        stopped: Result<T, ExecutionBackendError>,
    ) -> Result<T, ExecutionBackendError> {
        if runner.settled() {
            let _ = runner.refresh().await;
            self.on_runner_jobs(runner, &runner.cached_jobs());
        }
        stopped
    }

    /// Promotes a runner session to a job and reports the line's jobs: a
    /// turn may finish and release before the watch delivers this one.
    pub(super) async fn promote_on_runner(
        &self,
        runner: &RunnerSessions,
        id: JoinedProcessSessionId,
    ) -> Result<(), ExecutionBackendError> {
        runner.promote(id).await?;
        let jobs = runner.jobs().await.map_err(|_| {
            super::recovery_required_error(
                "runner promoted the session but its job snapshot is unavailable",
            )
        })?;
        self.on_runner_jobs(runner, &jobs);
        Ok(())
    }

    /// [`Self::start_with_output_limit`], awaiting a runner in place. A
    /// local service starts inline, as the synchronous call does.
    pub(crate) async fn start_with_output_limit_async(
        &self,
        mut request: JoinedProcessStartRequest,
        control: OperationContext,
        max_output_bytes: usize,
    ) -> Result<JoinedProcessSessionId, ExecutionBackendError> {
        request.output_spool_threshold = Some(max_output_bytes);
        match self.runner_sessions() {
            Some(runner) => runner.start(request, control).await,
            None => self.start(request, control),
        }
    }

    /// [`Self::write_stdin`], awaiting a runner in place.
    pub(crate) async fn write_stdin_async(
        &self,
        id: JoinedProcessSessionId,
        bytes: &[u8],
        disposition: JoinedProcessInputDisposition,
    ) -> Result<(), ExecutionBackendError> {
        match self.runner_for(id) {
            Some(runner) => runner.write_stdin(id, bytes, disposition, fresh()).await,
            None => self.write_stdin(id, bytes, disposition),
        }
    }

    /// A tool call's [`Self::poll_tail`], awaiting a runner in place.
    pub(crate) async fn poll_tail_async(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
        observer: &OperationContext,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        match self.runner_for(id) {
            Some(runner) => {
                runner
                    .tail(id, max_bytes, max_records, Some(observer))
                    .await
            }
            None => self.poll_tail(id, max_bytes, max_records, Some(observer)),
        }
    }

    /// A tool call's [`Self::poll_from`], awaiting a runner in place.
    pub(crate) async fn poll_from_async(
        &self,
        id: JoinedProcessSessionId,
        cursor: JoinedProcessOutputCursor,
        max_bytes: usize,
        max_records: usize,
        observer: &OperationContext,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        match self.runner_for(id) {
            Some(runner) => {
                runner
                    .observe(id, cursor, max_bytes, max_records, Some(observer))
                    .await
            }
            None => self.poll_from_observed(id, cursor, max_bytes, max_records, Some(observer)),
        }
    }

    /// A tool call's [`Self::join`], awaiting a runner in place.
    pub(crate) async fn join_async(
        &self,
        id: JoinedProcessSessionId,
        observer: &OperationContext,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        match self.runner_for(id) {
            Some(runner) => runner.join(id, Some(observer)).await,
            None => self.join_observed(id, Some(observer)),
        }
    }

    /// [`Self::stop_with_grace`], awaiting a runner in place.
    pub(crate) async fn stop_with_grace_async(
        &self,
        id: JoinedProcessSessionId,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        match self.runner_for(id) {
            Some(runner) => {
                let stopped = runner.stop_with_grace(id, by, grace).await;
                self.report_runner_stop_async(runner, stopped).await
            }
            None => self.stop_with_grace(id, by, grace),
        }
    }

    /// [`Self::terminate`], awaiting a runner in place.
    pub(crate) async fn terminate_async(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        match self.runner_for(id) {
            Some(runner) => {
                let stopped = runner.terminate(id).await;
                self.report_runner_stop_async(runner, stopped).await
            }
            None => self.terminate(id),
        }
    }

    /// [`Self::promote`], awaiting a runner in place.
    pub(crate) async fn promote_async(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<(), ExecutionBackendError> {
        match self.runner_sessions() {
            Some(runner) => self.promote_on_runner(runner, id).await,
            None => self.promote(id),
        }
    }

    /// [`Self::stop_jobs_for_owner`], awaiting a runner in place: a session
    /// exit's job stop on a host that cannot wait for the runner. A local
    /// service stops inline, as the synchronous call does.
    pub(crate) async fn stop_jobs_for_owner_async(
        &self,
        owner: &str,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        let Some(runner) = self.runner_sessions() else {
            return self.stop_jobs_for_owner(owner, by, grace);
        };
        if *lock(&self.inner.agent) != owner {
            return Ok(());
        }
        let stopped = runner.stop_jobs(by, grace).await;
        self.report_runner_stop_async(runner, stopped).await
    }
}

fn fresh() -> OperationContext {
    OperationContext::new(plakous_model::CancellationToken::new())
}

/// Follows the line's job events while the service lives, reopening the
/// stream after a lost link.
#[cfg(not(target_arch = "wasm32"))]
async fn watch_jobs(runner: Weak<RunnerSessions>, inner: Weak<JoinedProcessServiceInner>) {
    loop {
        let Some(sessions) = runner.upgrade() else {
            return;
        };
        let events = {
            let runner = runner.clone();
            let inner = inner.clone();
            move |jobs: Vec<JobView>| {
                if let (Some(runner), Some(inner)) = (runner.upgrade(), inner.upgrade()) {
                    runner.set_follows_events(true);
                    JoinedProcessSessions { inner }.on_runner_jobs(&runner, &jobs);
                }
            }
        };
        let _ = sessions.watch(events).await;
        sessions.set_follows_events(false);
        drop(sessions);
        if inner.upgrade().is_none() {
            return;
        }
        crate::environment::runner::pause().await;
    }
}
