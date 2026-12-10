//! The runner arm of a process-session service: an environment whose
//! operations run on another runner keeps this service for its job
//! bookkeeping, and every process operation goes to one line's sessions on
//! that runner (spec 01 §8.5). The local arm never reaches this module.
//!
//! Every effect is an async method that awaits the runner in place. A native
//! synchronous caller waits for it on a thread of its own; a wasm32 host
//! cannot block, so its callers await the async entries, it follows no job
//! events in the background, and its background waits run on the agent's
//! scoped runtime.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use super::JoinedProcessServiceInner;
use super::{
    ExecutionBackendError, JoinedProcessCursorPollResult, JoinedProcessInputDisposition,
    JoinedProcessOutputCursor, JoinedProcessPollResult, JoinedProcessSessionId,
    JoinedProcessSessions, JoinedProcessStartRequest, JoinedProcessStatus, OperationContext,
    conflict_error, lock,
};
#[cfg(target_arch = "wasm32")]
use super::{ExecutionBackendErrorKind, backend_error};
use crate::environment::runner::RunnerSessions;
#[cfg(not(target_arch = "wasm32"))]
use crate::environment::runner::wait_on;
use crate::internal::{ProcessQuietPollState, ProcessSessionProjectionState};
use crate::{JobStatus, JobStopReason, JobView};

#[cfg(feature = "test-support")]
mod test_support;
#[cfg(all(test, unix))]
mod tests;
#[cfg(not(feature = "test-support"))]
mod test_support {
    pub(super) const fn acknowledged(_: &[u32]) {}

    pub(super) const fn terminal_projection(
        _: &super::RunnerSessions,
        _: super::JoinedProcessSessionId,
    ) {
    }
}

/// How long one background wait for a session's output lasts.
const CHANGE_WAIT: Duration = Duration::from_secs(1);
/// How long a stop may wait for its process group, as a local stop.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// A bounded read for the background change wait.
const CHANGE_BYTES: usize = 64 * 1024;

fn process_status(status: JobStatus) -> JoinedProcessStatus {
    match status {
        JobStatus::Running => JoinedProcessStatus::Running,
        JobStatus::Exited(code) => JoinedProcessStatus::Exited(code),
        JobStatus::Released => JoinedProcessStatus::Released,
        JobStatus::Stopped(_) => JoinedProcessStatus::Terminated,
        JobStatus::OutcomeUnknown => JoinedProcessStatus::OutcomeUnknown,
    }
}

/// Cached state for one session, including retained jobs observed from another owner.
struct ArmSession {
    status: JoinedProcessStatus,
    /// Only a successful start on this arm confers foreground cleanup ownership.
    started_here: bool,
    promoted: bool,
    projection: ProcessSessionProjectionState,
    changes: tokio::sync::watch::Sender<u64>,
    watching: bool,
}

impl ArmSession {
    fn new() -> Self {
        Self {
            status: JoinedProcessStatus::Running,
            started_here: false,
            promoted: false,
            projection: (
                Arc::new(Mutex::new(JoinedProcessOutputCursor::new(0))),
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(ProcessQuietPollState::default())),
            ),
            changes: tokio::sync::watch::channel(0).0,
            watching: false,
        }
    }
}

#[derive(Default)]
struct ArmState {
    sessions: BTreeMap<JoinedProcessSessionId, ArmSession>,
    /// Job numbers the agent consumed: still listed by the runner, never
    /// reported again here.
    consumed: BTreeSet<u32>,
    reported: VecDeque<(JoinedProcessSessionId, JoinedProcessStatus)>,
    /// Session identities of jobs already reported running to the observer.
    observed: BTreeSet<[u8; 16]>,
    /// A destructive poll's cursor per session.
    polled: BTreeMap<JoinedProcessSessionId, u64>,
    /// Whether the service's owner has restored its durable jobs, after
    /// which the line's job events report to the observer and the terminal
    /// notices. Before it they only keep the mirror current, so a job an
    /// earlier host process already reported and consumed is not reported
    /// again ahead of the restore that retires it.
    settled: bool,
}

/// One line's sessions on a runner, behind this process's service.
pub(in crate::environment::backend) struct RunnerArm {
    /// The runner's identity, named in what the arm reports of it.
    runner: String,
    sessions: Arc<RunnerSessions>,
    /// The executor the link runs on: synchronous callers wait on it and
    /// background waits run there.
    #[cfg(not(target_arch = "wasm32"))]
    runtime: tokio::runtime::Handle,
    state: Mutex<ArmState>,
    /// The line's job events are streaming, so a job's end reaches the
    /// terminal notices without a read. Never on a wasm32 host.
    events: AtomicBool,
}

impl RunnerArm {
    /// A synchronous caller's wait for one effect.
    #[cfg(not(target_arch = "wasm32"))]
    fn wait<T: Send>(
        &self,
        effect: impl Future<Output = Result<T, ExecutionBackendError>> + Send,
    ) -> Result<T, ExecutionBackendError> {
        wait_on(&self.runtime, effect)?
    }

    /// A wasm32 host cannot block on the runner: a synchronous caller is
    /// refused before anything is sent, and the async entries carry the
    /// effect instead.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::unused_self,
        reason = "keeps the native wait's signature for the shared callers"
    )]
    fn wait<T>(
        &self,
        effect: impl Future<Output = Result<T, ExecutionBackendError>>,
    ) -> Result<T, ExecutionBackendError> {
        drop(effect);
        Err(backend_error(
            ExecutionBackendErrorKind::Unsupported,
            "this host awaits runner effects and cannot wait for one synchronously",
        )
        .with_proven_no_effect(true))
    }

    /// Runs background work beside the caller.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(clippy::unused_self, reason = "the scoped runtime is the agent's")
    )]
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        #[cfg(not(target_arch = "wasm32"))]
        drop(self.runtime.spawn(task));
        #[cfg(target_arch = "wasm32")]
        spawn_scoped(task);
    }

    fn control() -> OperationContext {
        OperationContext::new(plakous_model::CancellationToken::new())
    }

    /// The context an observation is sent under: a model tool call's own
    /// (its line owner, call key and cancellation), so a held placement
    /// keeps the observation and reads it again after release (spec 01
    /// §8.4), or a fresh unkeyed one for the host's own reads, which fail
    /// fast. A yield signal is never forwarded on an observation.
    fn observing(observer: Option<&OperationContext>) -> OperationContext {
        observer.map_or_else(Self::control, |observer| {
            observer
                .clone()
                .with_preempt(tokio::sync::watch::channel(crate::ToolPreempt::None).1)
        })
    }

    fn update(&self, id: JoinedProcessSessionId, status: JoinedProcessStatus) {
        let mut state = lock(&self.state);
        let session = state.sessions.entry(id).or_insert_with(ArmSession::new);
        if session.status != status {
            session.status = status;
            session
                .changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }

    fn status(&self, id: JoinedProcessSessionId) -> Option<JoinedProcessStatus> {
        lock(&self.state)
            .sessions
            .get(&id)
            .map(|session| session.status)
    }
}

impl JoinedProcessSessions {
    /// The service of an environment whose operations run on another
    /// runner, over that runner's sessions of the environment's line, whose
    /// link runs on `runtime`. It reads the line's job events from the
    /// runner for as long as it lives.
    ///
    /// A wasm32 host has no runtime to name and follows no job events: it
    /// reads the line's jobs with [`Self::refresh_runner_jobs_async`].
    pub(crate) fn runner(
        environment: &crate::ExecutionEnvironment,
        sessions: RunnerSessions,
        #[cfg(not(target_arch = "wasm32"))] runtime: &tokio::runtime::Handle,
    ) -> Result<Self, ExecutionBackendError> {
        let service = Self::refusing(environment)?;
        let arm = Arc::new(RunnerArm {
            runner: environment
                .backend()
                .runner_id()
                .map_or_else(String::new, |runner| runner.as_str().to_owned()),
            sessions: Arc::new(sessions),
            #[cfg(not(target_arch = "wasm32"))]
            runtime: runtime.clone(),
            state: Mutex::default(),
            events: AtomicBool::new(false),
        });
        let _ = service.inner.runner.set(Arc::clone(&arm));
        #[cfg(not(target_arch = "wasm32"))]
        runtime.spawn(watch_jobs(
            Arc::downgrade(&arm),
            Arc::downgrade(&service.inner),
        ));
        Ok(service)
    }

    pub(super) fn runner_arm(&self) -> Option<&Arc<RunnerArm>> {
        self.inner.runner.get()
    }

    /// Whether a job's end reaches [`Self::job_terminal_changes`] by itself:
    /// always for a local service, and for a runner's while the line's job
    /// events stream. A waiter on a service that follows none, as on a
    /// wasm32 host, reads the jobs with [`Self::refresh_runner_jobs_async`].
    pub(crate) fn follows_job_events(&self) -> bool {
        self.runner_arm()
            .is_none_or(|arm| arm.events.load(Ordering::Acquire))
    }

    /// The runner arm a session's operations go to: none for a session this
    /// service holds itself, such as a restored terminal snapshot of a job
    /// the runner no longer lists.
    pub(super) fn arm_for(&self, id: JoinedProcessSessionId) -> Option<&Arc<RunnerArm>> {
        let arm = self.runner_arm()?;
        let state = lock(&self.inner.state);
        (!state.active.contains_key(&id) && !state.finished.contains_key(&id)).then_some(arm)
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
        if let Some(arm) = self.runner_arm() {
            #[cfg(not(target_arch = "wasm32"))]
            arm.refresh()?;
            arm.on_jobs(self, &arm.sessions.cached_jobs());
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
        if let Some(arm) = self.runner_arm() {
            arm.refresh_async().await?;
            arm.on_jobs(self, &arm.sessions.cached_jobs());
        }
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
        match self.runner_arm() {
            Some(arm) => arm.start_async(request, control).await,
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
        match self.arm_for(id) {
            Some(arm) => arm.write_stdin_async(id, bytes, disposition).await,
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
        match self.arm_for(id) {
            Some(arm) => {
                arm.poll_tail_async(id, max_bytes, max_records, Some(observer))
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
        match self.arm_for(id) {
            Some(arm) => {
                arm.poll_from_async(id, cursor, max_bytes, max_records, Some(observer))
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
        match self.arm_for(id) {
            Some(arm) => arm.join_async(id, Some(observer)).await,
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
        match self.arm_for(id) {
            Some(arm) => {
                let stopped = arm.stop_with_grace_async(id, by, grace).await;
                arm.report_async(self).await;
                stopped
            }
            None => self.stop_with_grace(id, by, grace),
        }
    }

    /// [`Self::terminate`], awaiting a runner in place.
    pub(crate) async fn terminate_async(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        match self.arm_for(id) {
            Some(arm) => {
                let stopped = arm.terminate_async(id).await;
                arm.report_async(self).await;
                stopped
            }
            None => self.terminate(id),
        }
    }

    /// [`Self::promote`], awaiting a runner in place.
    pub(crate) async fn promote_async(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<(), ExecutionBackendError> {
        match self.runner_arm() {
            Some(arm) => arm.promote_async(self, id).await,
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
        let Some(arm) = self.runner_arm() else {
            return self.stop_jobs_for_owner(owner, by, grace);
        };
        if *lock(&self.inner.agent) != owner {
            return Ok(());
        }
        let stopped = arm.stop_jobs_async(by, grace).await;
        arm.report_async(self).await;
        stopped
    }

    /// Lets the line's job events report once the restore is done. Nothing
    /// for a local service.
    pub(crate) fn settle_runner_jobs(&self) {
        if let Some(arm) = self.runner_arm() {
            arm.settle(self);
        }
    }
}

/// Follows the line's job events while the service lives, reopening the
/// stream after a lost link.
#[cfg(not(target_arch = "wasm32"))]
async fn watch_jobs(arm: Weak<RunnerArm>, inner: Weak<JoinedProcessServiceInner>) {
    loop {
        let Some(sessions) = arm.upgrade().map(|arm| Arc::clone(&arm.sessions)) else {
            return;
        };
        let events = {
            let arm = arm.clone();
            let inner = inner.clone();
            move |jobs: Vec<JobView>| {
                if let (Some(arm), Some(inner)) = (arm.upgrade(), inner.upgrade()) {
                    arm.events.store(true, Ordering::Release);
                    arm.on_jobs(&JoinedProcessSessions { inner }, &jobs);
                }
            }
        };
        let _ = sessions.watch(events).await;
        if let Some(arm) = arm.upgrade() {
            arm.events.store(false, Ordering::Release);
        }
        if inner.upgrade().is_none() {
            return;
        }
        pause().await;
    }
}

/// The pause before a background wait tries the runner again.
async fn pause() {
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep(CHANGE_WAIT).await;
    #[cfg(target_arch = "wasm32")]
    plakous_model::local_runtime::sleep(CHANGE_WAIT).await;
}

/// Runs `task` on the agent's scoped runtime. Outside an agent's scope there
/// is nowhere to run it, and it is dropped before it sends anything.
#[cfg(target_arch = "wasm32")]
fn spawn_scoped(task: impl Future<Output = ()> + Send + 'static) {
    if plakous_model::local_runtime::clock().is_some() {
        drop(plakous_model::local_runtime::current().spawn(Box::pin(task)));
    }
}

impl RunnerArm {
    /// Applies one report of the line's jobs: each newly running job is
    /// reported to the host's observer, and each newly ended one joins the
    /// service's terminal notices and wakes their subscribers.
    fn on_jobs(&self, service: &JoinedProcessSessions, jobs: &[JobView]) {
        if !lock(&self.state).settled {
            return;
        }
        let observer = lock(&service.inner.job_observer).clone();
        let mut changed = false;
        for job in jobs {
            let id = JoinedProcessSessionId(job.session_id);
            let status = process_status(job.status);
            {
                let mut state = lock(&self.state);
                if let Some(session) = state.sessions.get_mut(&id) {
                    session.promoted = true;
                }
                if state.consumed.contains(&job.number) {
                    continue;
                }
                let first = state.observed.insert(job.session_id);
                drop(state);
                if first && let Some(observer) = &observer {
                    let mut running = job.clone();
                    running.status = JobStatus::Running;
                    let _ = (observer.record)(running);
                }
            }
            if lock(&self.state).sessions.contains_key(&id) {
                self.update(id, status);
            }
            if job.status != JobStatus::Running {
                let mut state = lock(&service.inner.state);
                if state.terminal_membership.insert(id) {
                    state.terminal_jobs.push(id);
                    drop(state);
                    if let Some(observer) = &observer {
                        let _ = (observer.record)(job.clone());
                    }
                    changed = true;
                }
            }
        }
        if changed {
            service
                .inner
                .terminal_changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }

    /// Reads the line's jobs from the runner into the mirror, reporting
    /// nothing. A failed read leaves the mirror as the job events left it.
    pub(super) fn refresh(&self) -> Result<(), ExecutionBackendError> {
        self.wait(self.refresh_async())
    }

    async fn refresh_async(&self) -> Result<(), ExecutionBackendError> {
        self.sessions.jobs().await.map(drop).map_err(|error| {
            ExecutionBackendError::new(
                error.kind(),
                format!(
                    "runner {} did not answer the job read: {}",
                    self.runner,
                    error.message()
                ),
            )
            .with_proven_no_effect(error.proven_no_effect())
        })
    }

    /// From now on the line's job events report; the jobs the mirror holds
    /// report at once.
    pub(super) fn settle(&self, service: &JoinedProcessSessions) {
        lock(&self.state).settled = true;
        self.on_jobs(service, &self.sessions.cached_jobs());
    }

    /// After a stop: reads the line's jobs again and reports what ended, so
    /// a stop's terminals are known when it returns rather than at the next
    /// job event, which a host about to exit may never see.
    pub(super) fn report(&self, service: &JoinedProcessSessions) {
        if !lock(&self.state).settled {
            return;
        }
        // A failed read leaves the stop's terminals to the next job event.
        let _ = self.refresh();
        self.on_jobs(service, &self.sessions.cached_jobs());
    }

    async fn report_async(&self, service: &JoinedProcessSessions) {
        if !lock(&self.state).settled {
            return;
        }
        let _ = self.refresh_async().await;
        self.on_jobs(service, &self.sessions.cached_jobs());
    }

    /// Whether the runner lists the session as one of the line's jobs.
    pub(super) fn lists(&self, session_id: [u8; 16]) -> bool {
        self.sessions
            .cached_jobs()
            .iter()
            .any(|job| job.session_id == session_id)
    }

    /// The runner's jobs this service has not consumed.
    pub(super) fn jobs(&self) -> Vec<JobView> {
        let consumed = lock(&self.state).consumed.clone();
        self.sessions
            .cached_jobs()
            .into_iter()
            .filter(|job| !consumed.contains(&job.number))
            .collect()
    }

    pub(super) fn consume(&self, numbers: &[u32], reported_limit: usize) {
        if numbers.is_empty() {
            return;
        }
        let jobs = self.sessions.cached_jobs();
        {
            let mut state = lock(&self.state);
            for &number in numbers {
                if !state.consumed.insert(number) {
                    continue;
                }
                // The ACK can remove a re-adopted job from the mirror, which
                // may be this service's only copy of its exact terminal.
                let known = self.known_session(&state, number);
                let terminal = jobs
                    .iter()
                    .find(|job| {
                        job.number == number
                            && known.is_none_or(|id| job.session_id == id.0)
                            && job.status != JobStatus::Running
                    })
                    .map(|job| {
                        (
                            JoinedProcessSessionId(job.session_id),
                            process_status(job.status),
                        )
                    })
                    .or_else(|| {
                        let id = known?;
                        let status = state.sessions.get(&id)?.status;
                        status.is_terminal().then_some((id, status))
                    });
                if let Some(terminal) = terminal {
                    state.reported.push_back(terminal);
                }
            }
            while state.reported.len() > reported_limit {
                state.reported.pop_front();
            }
        }
        let sessions = Arc::clone(&self.sessions);
        let numbers = numbers.to_vec();
        self.spawn(async move {
            for chunk in numbers.chunks(128) {
                if sessions.acknowledge_jobs(chunk.to_vec()).await.is_ok() {
                    test_support::acknowledged(chunk);
                }
            }
        });
    }

    pub(super) fn has_unreported_terminal_job(&self) -> bool {
        self.jobs()
            .iter()
            .any(|job| job.status != JobStatus::Running)
    }

    pub(super) fn running_job_count(&self) -> usize {
        self.jobs()
            .iter()
            .filter(|job| job.status == JobStatus::Running)
            .count()
    }

    /// A session's number is its id's, as for the local service; a job this
    /// service did not start is found through the line's job events.
    pub(super) fn session_for_number(&self, number: u32) -> Option<JoinedProcessSessionId> {
        let state = lock(&self.state);
        if state.consumed.contains(&number) {
            return None;
        }
        self.known_session(&state, number)
    }

    fn known_session(&self, state: &ArmState, number: u32) -> Option<JoinedProcessSessionId> {
        let known = state
            .sessions
            .keys()
            .find(|id| JoinedProcessSessions::job_number(**id) == number)
            .copied();
        known.or_else(|| self.sessions.session_for_number(number))
    }

    pub(super) fn reported_session_for_number(
        &self,
        number: u32,
    ) -> Option<(JoinedProcessSessionId, JoinedProcessStatus)> {
        lock(&self.state)
            .reported
            .iter()
            .find(|(id, _)| JoinedProcessSessions::job_number(*id) == number)
            .copied()
    }

    pub(super) fn is_consumed(&self, number: u32) -> bool {
        lock(&self.state).consumed.contains(&number)
    }

    pub(super) fn seed_job_numbers(&self, next: u32) {
        self.sessions.seed_job_numbers(next);
    }

    pub(super) fn next_job_number(&self) -> u32 {
        self.sessions.next_job_number()
    }

    pub(super) fn start(
        &self,
        request: JoinedProcessStartRequest,
        control: OperationContext,
    ) -> Result<JoinedProcessSessionId, ExecutionBackendError> {
        self.wait(self.start_async(request, control))
    }

    async fn start_async(
        &self,
        request: JoinedProcessStartRequest,
        control: OperationContext,
    ) -> Result<JoinedProcessSessionId, ExecutionBackendError> {
        let id = self.sessions.start(request, control).await?;
        lock(&self.state)
            .sessions
            .entry(id)
            .or_insert_with(ArmSession::new)
            .started_here = true;
        Ok(id)
    }

    pub(super) fn write_stdin(
        &self,
        id: JoinedProcessSessionId,
        bytes: &[u8],
        disposition: JoinedProcessInputDisposition,
    ) -> Result<(), ExecutionBackendError> {
        self.wait(self.write_stdin_async(id, bytes, disposition))
    }

    async fn write_stdin_async(
        &self,
        id: JoinedProcessSessionId,
        bytes: &[u8],
        disposition: JoinedProcessInputDisposition,
    ) -> Result<(), ExecutionBackendError> {
        self.sessions
            .write_stdin(id, bytes, disposition, Self::control())
            .await
    }

    pub(super) fn poll_from(
        &self,
        id: JoinedProcessSessionId,
        cursor: JoinedProcessOutputCursor,
        max_bytes: usize,
        max_records: usize,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        self.wait(self.poll_from_async(id, cursor, max_bytes, max_records, observer))
    }

    async fn poll_from_async(
        &self,
        id: JoinedProcessSessionId,
        cursor: JoinedProcessOutputCursor,
        max_bytes: usize,
        max_records: usize,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        let result = self
            .sessions
            .poll_from(
                id,
                cursor,
                max_bytes,
                max_records,
                Duration::ZERO,
                Self::observing(observer),
            )
            .await?;
        self.update(id, result.status());
        Ok(result)
    }

    /// A destructive poll over this service's own cursor for the session.
    pub(super) fn poll(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
    ) -> Result<JoinedProcessPollResult, ExecutionBackendError> {
        let cursor = lock(&self.state).polled.get(&id).copied().unwrap_or(0);
        let result = self.poll_from(
            id,
            JoinedProcessOutputCursor::new(cursor),
            max_bytes,
            max_records,
            None,
        )?;
        lock(&self.state)
            .polled
            .insert(id, result.next_cursor().get());
        Ok(JoinedProcessPollResult {
            records: result.records.clone(),
            status: result.status(),
            more_output: result.more_output,
        })
    }

    /// The latest output within the bounds: the window from the oldest
    /// retained record, so a caller sees what the session kept.
    pub(super) fn poll_tail(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        self.poll_from(
            id,
            JoinedProcessOutputCursor::new(0),
            max_bytes,
            max_records,
            observer,
        )
    }

    async fn poll_tail_async(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        self.poll_from_async(
            id,
            JoinedProcessOutputCursor::new(0),
            max_bytes,
            max_records,
            observer,
        )
        .await
    }

    pub(super) fn projection_state(
        &self,
        id: JoinedProcessSessionId,
    ) -> ProcessSessionProjectionState {
        let projection = lock(&self.state)
            .sessions
            .entry(id)
            .or_insert_with(ArmSession::new)
            .projection
            .clone();
        test_support::terminal_projection(&self.sessions, id);
        projection
    }

    /// Subscribes to the session's output and status, which a background
    /// wait on the runner keeps current.
    pub(super) fn session_changes(
        self: &Arc<Self>,
        id: JoinedProcessSessionId,
    ) -> tokio::sync::watch::Receiver<u64> {
        let mut state = lock(&self.state);
        let session = state.sessions.entry(id).or_insert_with(ArmSession::new);
        let receiver = session.changes.subscribe();
        if !session.watching {
            session.watching = true;
            self.spawn(watch_session(Arc::downgrade(self), id));
        }
        receiver
    }

    pub(super) fn joined_terminal_status(
        &self,
        id: JoinedProcessSessionId,
    ) -> Option<JoinedProcessStatus> {
        self.status(id)
            .filter(|status| status.is_terminal())
            .or_else(|| {
                self.sessions
                    .cached_job_status(id)
                    .map(process_status)
                    .filter(|status| status.is_terminal())
            })
    }

    pub(super) fn active_session_ids(&self) -> Vec<JoinedProcessSessionId> {
        lock(&self.state)
            .sessions
            .iter()
            .filter(|(_, session)| session.started_here && !session.status.is_terminal())
            .map(|(id, _)| *id)
            .collect()
    }

    pub(super) fn is_promoted(&self, id: JoinedProcessSessionId) -> bool {
        let projected = lock(&self.state)
            .sessions
            .get(&id)
            .is_some_and(|session| session.promoted);
        // A re-adopted job can be known only to the mirror, before the new
        // owner creates its first projection state for the job.
        projected || self.sessions.cached_job_status(id).is_some()
    }

    pub(super) fn knows(&self, id: JoinedProcessSessionId) -> bool {
        lock(&self.state).sessions.contains_key(&id)
    }

    pub(super) fn stop_with_grace(
        &self,
        id: JoinedProcessSessionId,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.wait(self.stop_with_grace_async(id, by, grace))
    }

    async fn stop_with_grace_async(
        &self,
        id: JoinedProcessSessionId,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        let status = self.sessions.stop_with_grace(id, by, grace).await?;
        self.update(id, status);
        Ok(status)
    }

    pub(super) fn terminate(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.wait(self.terminate_async(id))
    }

    async fn terminate_async(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.stop_with_grace_async(id, JobStopReason::Model, STOP_GRACE)
            .await
    }

    pub(super) fn join(
        &self,
        id: JoinedProcessSessionId,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.wait(self.join_async(id, observer))
    }

    async fn join_async(
        &self,
        id: JoinedProcessSessionId,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        let polled = self
            .poll_from_async(id, JoinedProcessOutputCursor::new(0), 1, 1, observer)
            .await?;
        if !polled.status().is_terminal() {
            return Err(conflict_error("process is still running"));
        }
        Ok(polled.status())
    }

    pub(super) fn promote(
        &self,
        service: &JoinedProcessSessions,
        id: JoinedProcessSessionId,
    ) -> Result<(), ExecutionBackendError> {
        self.wait(self.promote_async(service, id))
    }

    async fn promote_async(
        &self,
        service: &JoinedProcessSessions,
        id: JoinedProcessSessionId,
    ) -> Result<(), ExecutionBackendError> {
        self.sessions.promote(id).await?;
        if let Some(session) = lock(&self.state).sessions.get_mut(&id) {
            session.promoted = true;
        }
        let jobs = self.sessions.jobs().await?;
        // A turn may finish and release before the watch delivers this job.
        self.on_jobs(service, &jobs);
        Ok(())
    }

    pub(super) fn stop_jobs(
        &self,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        self.wait(self.stop_jobs_async(by, grace))
    }

    async fn stop_jobs_async(
        &self,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        self.sessions.stop_jobs(by, grace).await
    }

    /// Stops the sessions it started that are not jobs: what a local
    /// service's foreground stop and shutdown join stop. Jobs stay on the
    /// runner.
    pub(super) fn stop_foreground(&self) -> Result<(), ExecutionBackendError> {
        let foreground = lock(&self.state)
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.started_here && !session.promoted && !session.status.is_terminal()
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        let mut failure = None;
        for id in foreground {
            if let Err(error) = self.terminate(id) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(super) fn disown_leftovers(&self) -> Result<(), ExecutionBackendError> {
        self.wait(self.sessions.disown_leftovers())
    }
}

/// Waits on the runner for each new piece of a session's output or its end,
/// and wakes the session's subscribers, until it ends or the service goes.
async fn watch_session(arm: Weak<RunnerArm>, id: JoinedProcessSessionId) {
    let mut cursor = 0;
    loop {
        let Some(strong) = arm.upgrade() else {
            return;
        };
        let sessions = Arc::clone(&strong.sessions);
        drop(strong);
        let polled = sessions
            .poll_from(
                id,
                JoinedProcessOutputCursor::new(cursor),
                CHANGE_BYTES,
                64,
                CHANGE_WAIT,
                RunnerArm::control(),
            )
            .await;
        let Some(strong) = arm.upgrade() else {
            return;
        };
        let Ok(polled) = polled else {
            pause().await;
            continue;
        };
        let advanced = polled.next_cursor().get() != cursor;
        cursor = polled.next_cursor().get();
        let terminal = polled.status().is_terminal();
        let mut state = lock(&strong.state);
        if let Some(session) = state.sessions.get_mut(&id) {
            if advanced || session.status != polled.status() {
                session.status = polled.status();
                session
                    .changes
                    .send_modify(|revision| *revision = revision.wrapping_add(1));
            }
            if terminal {
                session.watching = false;
                return;
            }
        } else {
            return;
        }
    }
}
