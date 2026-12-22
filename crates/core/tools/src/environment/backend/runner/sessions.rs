//! One agent line's process sessions on a runner: the host handle that sends
//! the session verbs, and the runner side that answers them from that line's
//! own [`JoinedProcessSessions`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plakous_model::CancellationToken;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::super::{
    ExecutionBackendError, ExecutionBackendErrorKind, ExecutionWorkspace,
    JoinedProcessCursorPollResult, JoinedProcessHostCapacity, JoinedProcessInputDisposition,
    JoinedProcessOutputCursor, JoinedProcessOutputRecord, JoinedProcessPollResult,
    JoinedProcessSessionId, JoinedProcessSessions, JoinedProcessStartRequest, JoinedProcessStatus,
    LineOwner, OperationContext, backend_error, conflict_error,
};
use super::sessions_wire::{
    AckWire, PollWire, SessionWire, StartedWire, StopWire, WriteWire, decode_polled, decode_reason,
    decode_session, decode_snapshot, decode_start, decode_status, encode_polled, encode_reason,
    encode_session, encode_snapshot, encode_start, encode_status,
};
use super::wire::{self, from_value, hex, to_value, unhex};
use super::{
    RunnerBackend, RunnerCall, RunnerClass, RunnerLink, RunnerVerb, RunnerVerbFamily, ServeFailure,
    ServeFuture, backend_failure, effect_failed, failure_error,
};
use crate::internal::{ProcessQuietPollState, ProcessSessionProjectionState};
use crate::{ExecutionEnvironment, JobStatus, JobStopReason, JobView, ToolPreempt};

/// How often a job event stream looks for a change no terminal announces.
const WATCH_TICK: Duration = Duration::from_millis(100);
/// How long one background wait for a session's output lasts, and the pause
/// before a background wait tries the runner again.
const CHANGE_WAIT: Duration = Duration::from_secs(1);
/// How long a stop may wait for its process group, as a local stop.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// A bounded read for the background change wait.
const CHANGE_BYTES: usize = 64 * 1024;

/// A host handle on one agent line's process sessions on a runner. Every
/// call names the handle's owner, so the runner fences it and keeps the
/// line's jobs across the host's owner changes; a read of the line's jobs
/// marks every job a restarted runner no longer holds as of unknown outcome.
///
/// An environment whose operations run on another runner keeps one in its
/// process-session service, which sends every process operation here
/// (spec 01 §8.5). Every effect is an async method that awaits the runner in
/// place; a native synchronous caller waits for it on a thread of its own,
/// and a wasm32 host, which cannot block, awaits the async entries.
pub struct RunnerSessions {
    link: Arc<dyn RunnerLink>,
    workspace: ExecutionWorkspace,
    owner: Mutex<LineOwner>,
    mirror: Mutex<Mirror>,
    /// Bumped whenever a read of the line's jobs finds one newly ended.
    terminal_changes: tokio::sync::watch::Sender<u64>,
    /// The executor a synchronous caller waits on and background work runs
    /// on, once a process service holds this handle.
    #[cfg(not(target_arch = "wasm32"))]
    runtime: Option<tokio::runtime::Handle>,
    /// Boxed: a handle used without a process service never fills it.
    host: Box<Mutex<HostState>>,
    /// The line's job events are streaming, so a job's end reaches the
    /// service's terminal notices without a read. Never on a wasm32 host.
    events: AtomicBool,
    change_bytes: usize,
}

/// What the host knows of one session beyond the runner's job list,
/// including a retained job observed from another owner.
struct HostSession {
    status: JoinedProcessStatus,
    /// Only a successful start through this handle confers foreground
    /// cleanup ownership.
    started_here: bool,
    promoted: bool,
    projection: ProcessSessionProjectionState,
    changes: tokio::sync::watch::Sender<u64>,
    watching: bool,
    polled: Arc<Mutex<u64>>,
}

impl HostSession {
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
            polled: Arc::default(),
        }
    }
}

/// The host's own bookkeeping of the line's sessions. Lock order: this,
/// then the mirror.
#[derive(Default)]
struct HostState {
    /// The runner's identity, named in what a failed job read reports.
    runner: String,
    sessions: BTreeMap<JoinedProcessSessionId, HostSession>,
    /// Job numbers the agent consumed: still listed by the runner, never
    /// reported again here.
    consumed: BTreeSet<u32>,
    pending: BTreeSet<u32>,
    reported: VecDeque<(JoinedProcessSessionId, JoinedProcessStatus)>,
    /// Session identities of jobs already reported running to the observer.
    observed: BTreeSet<[u8; 16]>,
    finished: VecDeque<JoinedProcessSessionId>,
    /// Whether the service's owner has restored its durable jobs, after
    /// which the line's job events report to the observer and the terminal
    /// notices. Before it they only keep the mirror current, so a job an
    /// earlier host process already reported and consumed is not reported
    /// again ahead of the restore that retires it.
    settled: bool,
}

fn process_status(status: JobStatus) -> JoinedProcessStatus {
    match status {
        JobStatus::Running => JoinedProcessStatus::Running,
        JobStatus::Exited(code) => JoinedProcessStatus::Exited(code),
        JobStatus::Released => JoinedProcessStatus::Released,
        JobStatus::Stopped(_) => JoinedProcessStatus::Terminated,
        JobStatus::OutcomeUnknown => JoinedProcessStatus::OutcomeUnknown,
    }
}

/// The jobs this handle has seen, by the runner instance that held them and
/// their number there, and the lowest number no session of the line has
/// taken that the host knows of.
#[derive(Default)]
struct Mirror {
    /// Each instance's jobs, oldest instance first; the last is current.
    instances: Vec<(String, BTreeMap<u32, JobView>)>,
    next: u32,
}

impl Mirror {
    fn snapshot(&mut self, instance: &str, jobs: Vec<JobView>, prior: &BTreeSet<[u8; 16]>) {
        self.observe(instance);
        let Some(((latest, current), earlier)) = self.instances.split_last_mut() else {
            return;
        };
        if latest != instance {
            return;
        }
        for old in current.values_mut() {
            if old.status == JobStatus::Running
                && prior.contains(&old.session_id)
                && !jobs.iter().any(|job| job.session_id == old.session_id)
            {
                old.status = JobStatus::OutcomeUnknown;
            }
        }
        for job in jobs {
            let known = current.get(&job.number).or_else(|| {
                earlier.iter().rev().find_map(|(_, rows)| {
                    rows.get(&job.number)
                        .filter(|old| old.session_id == job.session_id)
                })
            });
            if known.is_some_and(|old| {
                old.session_id == job.session_id
                    && old.status != JobStatus::Running
                    && (job.status == JobStatus::Running || old.status != JobStatus::OutcomeUnknown)
            }) {
                continue;
            }
            current.insert(job.number, job);
        }
    }

    /// Remember an instance only once, even for a late reply. Jobs an earlier
    /// instance held that had not ended are of unknown outcome: the restart
    /// lost them.
    fn observe(&mut self, instance: &str) {
        if self
            .instances
            .iter()
            .any(|(current, _)| current == instance)
        {
            return;
        }
        for (_, jobs) in &mut self.instances {
            for job in jobs.values_mut() {
                if job.status == JobStatus::Running {
                    job.status = JobStatus::OutcomeUnknown;
                }
            }
        }
        self.instances.push((instance.to_owned(), BTreeMap::new()));
    }

    fn jobs(&self) -> Vec<JobView> {
        // One allocation is one job: the newest instance's fact about it wins.
        let mut allocations = BTreeMap::new();
        for (_, jobs) in &self.instances {
            for job in jobs.values() {
                allocations.insert(job.session_id, job.clone());
            }
        }
        let mut jobs = allocations.into_values().collect::<Vec<_>>();
        jobs.sort_by_key(|job| job.number);
        jobs
    }

    /// Records that a session took `number`.
    fn see(&mut self, number: u32) {
        self.next = self.next.max(number.saturating_add(1));
    }

    /// The lowest number a new session may take: past every seeded and seen
    /// number, and never 0.
    fn next_number(&self) -> u32 {
        self.instances
            .iter()
            .flat_map(|(_, jobs)| jobs.keys())
            .map(|number| number.saturating_add(1))
            .fold(self.next.max(1), u32::max)
    }
}

impl std::fmt::Debug for RunnerSessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunnerSessions")
            .finish_non_exhaustive()
    }
}

impl RunnerSessions {
    /// The sessions of `owner`'s line on `backend`'s runner, over
    /// `environment`'s workspace.
    #[must_use]
    pub fn new(
        backend: &RunnerBackend,
        environment: &ExecutionEnvironment,
        owner: LineOwner,
    ) -> Self {
        Self::from_link(backend.link(), environment, owner)
    }

    /// The sessions of `owner`'s line on the runner behind `link`, over
    /// `environment`'s workspace.
    #[must_use]
    pub fn from_link(
        link: Arc<dyn RunnerLink>,
        environment: &ExecutionEnvironment,
        owner: LineOwner,
    ) -> Self {
        Self {
            link,
            workspace: ExecutionWorkspace::from_environment(environment),
            owner: Mutex::new(owner),
            mirror: Mutex::default(),
            terminal_changes: tokio::sync::watch::channel(0).0,
            #[cfg(not(target_arch = "wasm32"))]
            runtime: None,
            host: Box::new(Mutex::new(HostState {
                runner: environment
                    .backend()
                    .runner_id()
                    .map_or_else(String::new, |runner| runner.as_str().to_owned()),
                ..HostState::default()
            })),
            events: AtomicBool::new(false),
            change_bytes: CHANGE_BYTES.min(
                usize::try_from(environment.config().limits().max_combined_output_bytes())
                    .unwrap_or(usize::MAX),
            ),
        }
    }

    /// These sessions as a process service holds them: synchronous callers
    /// wait on `runtime`, and background work runs there.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub(in crate::environment) fn on_runtime(mut self, runtime: &tokio::runtime::Handle) -> Self {
        self.runtime = Some(runtime.clone());
        self
    }

    /// Follows the line's job events until the stream ends: each report
    /// updates the mirror, and `on_jobs` receives the jobs it now holds.
    ///
    /// # Errors
    ///
    /// The stream could not be opened.
    pub async fn watch(
        &self,
        on_jobs: impl Fn(Vec<JobView>) + Send,
    ) -> Result<(), ExecutionBackendError> {
        use tokio::io::AsyncBufReadExt as _;
        // The envelope names the line's workspace, should this open the
        // line's sessions on the runner.
        let payload = wire::envelope(&self.workspace, json!({}))?;
        let call = RunnerCall::new(RunnerVerb::JobsWatch, payload, &self.controlled())
            .with_class(RunnerClass::Unkeyed);
        let mut prior = self.running_allocations();
        let (_, streams) = self.link.open(call).await.map_err(failure_error)?;
        self.retry_acks().await;
        let mut lines = tokio::io::BufReader::new(streams.output).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(snapshot) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Ok((instance, jobs)) = decode_snapshot(snapshot) else {
                continue;
            };
            on_jobs(self.merge_snapshot(&instance, jobs, &prior));
            // Only the initial frame is known to postdate the jobs at open.
            prior.clear();
        }
        Ok(())
    }

    /// The line head this handle acts for.
    #[must_use]
    pub fn owner(&self) -> LineOwner {
        *lock(&self.owner)
    }

    fn control(&self, control: &OperationContext) -> OperationContext {
        control.clone().with_owner(self.owner())
    }

    fn controlled(&self) -> OperationContext {
        OperationContext::new(CancellationToken::new()).with_owner(self.owner())
    }

    async fn send(
        &self,
        verb: RunnerVerb,
        payload: Value,
        control: &OperationContext,
        class: Option<RunnerClass>,
    ) -> Result<Value, ExecutionBackendError> {
        let mut call = RunnerCall::new(verb, payload, &self.control(control));
        if let Some(class) = class {
            call = call.with_class(class);
        }
        self.link.call(call).await.map_err(failure_error)
    }

    /// Starts one process under the caller's key.
    ///
    /// # Errors
    ///
    /// The runner's start error, or the link's failure.
    pub async fn start(
        &self,
        request: JoinedProcessStartRequest,
        control: OperationContext,
    ) -> Result<JoinedProcessSessionId, ExecutionBackendError> {
        let next = self.next_job_number();
        let payload = wire::envelope(&self.workspace, encode_start(&request, next, None)?)?;
        let started: StartedWire = from_value(
            self.send(RunnerVerb::ProcessStart, payload, &control, None)
                .await?,
        )
        .map_err(effect_failed)?;
        let id = decode_session(&started.session).map_err(effect_failed)?;
        {
            let mut mirror = lock(&self.mirror);
            mirror.observe(&started.instance);
            mirror.see(JoinedProcessSessions::job_number(id));
        }
        self.host_session(id, |session| session.started_here = true);
        Ok(id)
    }

    /// Never lets a new session of the line take a number below `next`: the
    /// host's durable counter, which a runner restart does not reset.
    pub fn seed_job_numbers(&self, next: u32) {
        let mut mirror = lock(&self.mirror);
        mirror.next = mirror.next.max(next);
    }

    /// The lowest number a new session of the line may take, as far as this
    /// handle knows: past the seed and every number it has seen.
    #[must_use]
    pub fn next_job_number(&self) -> u32 {
        lock(&self.mirror).next_number()
    }

    /// Writes to a session's stdin, and closes it when asked.
    ///
    /// # Errors
    ///
    /// The runner's write error, or the link's failure.
    pub async fn write_stdin(
        &self,
        id: JoinedProcessSessionId,
        bytes: &[u8],
        disposition: JoinedProcessInputDisposition,
        control: OperationContext,
    ) -> Result<(), ExecutionBackendError> {
        let payload = to_value(&WriteWire {
            session: encode_session(id),
            bytes: hex(bytes),
            close: disposition == JoinedProcessInputDisposition::Close,
        })?;
        self.send(RunnerVerb::ProcessWrite, payload, &control, None)
            .await
            .map(drop)
    }

    /// Output from `cursor`, waiting up to `wait` for some to arrive or for
    /// the process to end. A yield on the caller's control ends the wait.
    ///
    /// # Errors
    ///
    /// The runner's poll error, or the link's failure.
    pub async fn poll_from(
        &self,
        id: JoinedProcessSessionId,
        cursor: JoinedProcessOutputCursor,
        max_bytes: usize,
        max_records: usize,
        wait: Duration,
        control: OperationContext,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        self.read_poll(
            id,
            PollWire {
                session: encode_session(id),
                tail: false,
                cursor: cursor.get(),
                max_bytes,
                max_records,
                wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            },
            control,
        )
        .await
    }

    pub(in crate::environment) async fn tail(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        let result = self
            .read_poll(
                id,
                PollWire {
                    session: encode_session(id),
                    tail: true,
                    cursor: 0,
                    max_bytes,
                    max_records,
                    wait_ms: 0,
                },
                Self::observing(observer),
            )
            .await;
        // Older protocol-11 runners reject the extra field before reading.
        // A cursor page can still have more output after the process exits.
        if let Err(error) = &result
            && error.kind() == ExecutionBackendErrorKind::InvalidRequest
            && error.message() == wire::malformed().message()
        {
            return self
                .legacy_tail(id, max_bytes, max_records, Self::observing(observer))
                .await;
        }
        let result = result?;
        self.update(id, result.status());
        Ok(result)
    }

    async fn legacy_tail(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
        control: OperationContext,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        let mut cursor = JoinedProcessOutputCursor::new(0);
        let mut tail: VecDeque<JoinedProcessOutputRecord> = VecDeque::new();
        // Read full pages even for a one-byte status probe. Never chase a
        // continuously writing process indefinitely or report a prefix as its tail.
        for _ in 0..256 {
            control.check_cancelled()?;
            let mut page = self
                .poll_from(
                    id,
                    cursor,
                    self.change_bytes,
                    super::super::MAX_JOINED_PROCESS_SESSION_POLL_RECORDS,
                    Duration::ZERO,
                    control.clone(),
                )
                .await?;
            let next = page.next_cursor();
            if next.get() < cursor.get() || (page.more_output() && next == cursor) {
                return Err(wire::malformed());
            }
            if page.skipped_bytes() != 0 {
                tail.clear();
            }
            let floor = next.get().saturating_sub(max_bytes as u64);
            for record in page.records() {
                let mut record = record.clone();
                // A byte boundary may split a single record across pages.
                if let Some(previous) = tail.back()
                    && previous.sequence == record.sequence
                {
                    record.cursor = previous.cursor;
                    record.bytes = [previous.bytes.as_ref(), record.bytes.as_ref()]
                        .concat()
                        .into();
                    tail.pop_back();
                }
                tail.push_back(record);
                if tail.len() > max_records {
                    tail.pop_front();
                }
            }
            while let Some(first) = tail.front_mut() {
                let cut = usize::try_from(floor.saturating_sub(first.cursor)).unwrap_or(usize::MAX);
                if cut < first.bytes.len() {
                    if cut != 0 {
                        first.bytes = Arc::from(&first.bytes[cut..]);
                        first.cursor = floor;
                    }
                    break;
                }
                tail.pop_front();
            }
            if !page.more_output() {
                page.skipped_bytes = tail.front().map_or(next.get(), |record| record.cursor);
                page.records = Vec::from(tail).into();
                self.update(id, page.status());
                return Ok(page);
            }
            cursor = next;
        }
        Err(backend_error(
            ExecutionBackendErrorKind::ResourceLimit,
            "runner output exceeded the tail page limit",
        ))
    }

    async fn read_poll(
        &self,
        id: JoinedProcessSessionId,
        poll: PollWire,
        control: OperationContext,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        let payload = to_value(&poll)?;
        let class = RunnerClass::Observation {
            job: JoinedProcessSessions::job_number(id),
            cursor: poll.cursor,
        };
        decode_polled(
            self.send(RunnerVerb::ProcessPoll, payload, &control, Some(class))
                .await?,
        )
    }

    /// Stops one session with a bounded grace.
    ///
    /// # Errors
    ///
    /// The runner's stop error, or the link's failure.
    pub async fn stop_with_grace(
        &self,
        id: JoinedProcessSessionId,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        let payload = stop(Some(id), by, grace)?;
        let status = self
            .send(
                RunnerVerb::ProcessStop,
                payload,
                &self.controlled(),
                Some(RunnerClass::Control),
            )
            .await?;
        let status = decode_status(&status).map_err(effect_failed)?;
        self.update(id, status);
        Ok(status)
    }

    /// Promotes a foreground session to a job of the line.
    ///
    /// # Errors
    ///
    /// The runner's promotion refusal, or the link's failure.
    pub async fn promote(&self, id: JoinedProcessSessionId) -> Result<(), ExecutionBackendError> {
        let payload = to_value(&SessionWire {
            session: encode_session(id),
        })?;
        self.send(
            RunnerVerb::ProcessPromote,
            payload,
            &self.controlled(),
            Some(RunnerClass::Control),
        )
        .await?;
        if let Some(session) = lock(&self.host).sessions.get_mut(&id) {
            session.promoted = true;
        }
        Ok(())
    }

    /// Acknowledge terminal facts only after their host-side consumption commits.
    ///
    /// # Errors
    /// Refuses invalid numbers, running jobs, or a lost owner/link. Repeating a
    /// committed acknowledgement never starts, stops or replays work.
    pub async fn acknowledge_jobs(&self, numbers: Vec<u32>) -> Result<(), ExecutionBackendError> {
        let payload = to_value(&AckWire::new(numbers.clone())?)?;
        self.send(
            RunnerVerb::JobsAck,
            payload,
            &self.controlled(),
            Some(RunnerClass::Control),
        )
        .await?;
        let mut mirror = lock(&self.mirror);
        mirror.next = mirror.next_number();
        for (_, jobs) in &mut mirror.instances {
            jobs.retain(|number, _| !numbers.contains(number));
        }
        Ok(())
    }

    fn running_allocations(&self) -> BTreeSet<[u8; 16]> {
        lock(&self.mirror)
            .instances
            .last()
            .into_iter()
            .flat_map(|(_, jobs)| jobs.values())
            .filter(|job| job.status == JobStatus::Running)
            .map(|job| job.session_id)
            .collect()
    }

    /// The line's jobs: every job this handle saw on an earlier runner
    /// instance, as of unknown outcome unless it had ended, then the current
    /// instance's view. Numbers repeat across instances.
    ///
    /// # Errors
    ///
    /// The link's failure.
    pub async fn jobs(&self) -> Result<Vec<JobView>, ExecutionBackendError> {
        self.retry_acks().await;
        let prior = self.running_allocations();
        let snapshot = self
            .send(
                RunnerVerb::JobsSnapshot,
                wire::envelope(&self.workspace, json!({}))?,
                &self.controlled(),
                Some(RunnerClass::Unkeyed),
            )
            .await?;
        let (instance, jobs) = decode_snapshot(snapshot)?;
        Ok(self.merge_snapshot(&instance, jobs, &prior))
    }

    fn merge_snapshot(
        &self,
        instance: &str,
        mut jobs: Vec<JobView>,
        prior: &BTreeSet<[u8; 16]>,
    ) -> Vec<JobView> {
        // A watch frame can be queued before consumption and arrive after ACK.
        let host = lock(&self.host);
        jobs.retain(|job| !host.consumed.contains(&job.number));
        let mut mirror = lock(&self.mirror);
        drop(host);
        let ended = |mirror: &Mirror| {
            mirror
                .instances
                .iter()
                .flat_map(|(_, rows)| rows.values())
                .filter(|job| job.status != JobStatus::Running)
                .count()
        };
        let before = ended(&mirror);
        mirror.snapshot(instance, jobs, prior);
        if ended(&mirror) != before {
            self.terminal_changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
        mirror.jobs()
    }

    /// The line's jobs as the last read found them, without asking the
    /// runner.
    #[must_use]
    pub fn cached_jobs(&self) -> Vec<JobView> {
        lock(&self.mirror).jobs()
    }

    pub(crate) fn cached_job_status(&self, id: JoinedProcessSessionId) -> Option<JobStatus> {
        let number = JoinedProcessSessions::job_number(id);
        lock(&self.mirror)
            .instances
            .iter()
            .rev()
            .find_map(|(_, jobs)| {
                let job = jobs.get(&number)?;
                (job.session_id == id.runtime_bytes()).then_some(job.status)
            })
    }

    /// The revision [`Self::jobs`] bumps when it finds a job newly ended.
    #[must_use]
    pub fn terminal_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.terminal_changes.subscribe()
    }

    /// The session of the current instance's job `number`, when a read saw
    /// it.
    #[must_use]
    pub fn session_for_number(&self, number: u32) -> Option<JoinedProcessSessionId> {
        let mirror = lock(&self.mirror);
        let (_, jobs) = mirror.instances.last()?;
        jobs.get(&number)
            .map(|job| JoinedProcessSessionId::from_runtime_bytes(job.session_id))
    }

    /// Stops every job of the line.
    ///
    /// # Errors
    ///
    /// The runner's stop error, or the link's failure.
    pub async fn stop_jobs(
        &self,
        by: JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        let payload = stop(None, by, grace)?;
        self.send(
            RunnerVerb::JobsStop,
            payload,
            &self.controlled(),
            Some(RunnerClass::Control),
        )
        .await
        .map(drop)
    }
}

/// The host side of a process service on a runner: the bookkeeping a local
/// service keeps in its own sessions, kept here for the runner's.
impl RunnerSessions {
    /// A synchronous caller's wait for one effect, on the runtime the
    /// service named.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::environment) fn wait<T: Send>(
        &self,
        effect: impl Future<Output = Result<T, ExecutionBackendError>> + Send,
    ) -> Result<T, ExecutionBackendError> {
        let Some(runtime) = &self.runtime else {
            return Err(cannot_wait());
        };
        super::wait_on(runtime, effect)?
    }

    /// A wasm32 host cannot block on the runner: a synchronous caller is
    /// refused before anything is sent, and the async entries carry the
    /// effect instead.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::unused_self,
        reason = "keeps the native wait's signature for the shared callers"
    )]
    pub(in crate::environment) fn wait<T>(
        &self,
        effect: impl Future<Output = Result<T, ExecutionBackendError>>,
    ) -> Result<T, ExecutionBackendError> {
        drop(effect);
        Err(cannot_wait())
    }

    /// Runs background work beside the caller.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(clippy::unused_self, reason = "the scoped runtime is the agent's")
    )]
    pub(in crate::environment) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(runtime) = &self.runtime {
            drop(runtime.spawn(task));
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn(task));
        }
        #[cfg(target_arch = "wasm32")]
        spawn_scoped(task);
    }

    fn fresh() -> OperationContext {
        OperationContext::new(CancellationToken::new())
    }

    /// The context an observation is sent under: a model tool call's own
    /// (its line owner, call key and cancellation), so a held placement
    /// keeps the observation and reads it again after release (spec 01
    /// §8.4), or a fresh unkeyed one for the host's own reads, which fail
    /// fast. A yield signal is never forwarded on an observation.
    fn observing(observer: Option<&OperationContext>) -> OperationContext {
        observer.map_or_else(Self::fresh, |observer| {
            observer
                .clone()
                .with_preempt(tokio::sync::watch::channel(ToolPreempt::None).1)
        })
    }

    fn host_session<T>(
        &self,
        id: JoinedProcessSessionId,
        apply: impl FnOnce(&mut HostSession) -> T,
    ) -> T {
        apply(
            lock(&self.host)
                .sessions
                .entry(id)
                .or_insert_with(HostSession::new),
        )
    }

    fn update(&self, id: JoinedProcessSessionId, status: JoinedProcessStatus) {
        let mut host = lock(&self.host);
        if host
            .consumed
            .contains(&JoinedProcessSessions::job_number(id))
        {
            return;
        }
        let session = host.sessions.entry(id).or_insert_with(HostSession::new);
        if !session.status.is_terminal() && session.status != status {
            session.status = status;
            session
                .changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
            if status.is_terminal() && !session.promoted {
                host.finished.push_back(id);
                if host.finished.len() > super::super::MAX_JOINED_PROCESS_SESSIONS
                    && let Some(old) = host.finished.pop_front()
                {
                    host.sessions.remove(&old);
                }
            }
        }
    }

    /// Whether this handle holds a dedicated runtime for synchronous `wait`
    /// calls. Validated hosted lines on native hosts hold none and await async
    /// runner operations in place.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::environment) const fn has_blocking_runtime(&self) -> bool {
        self.runtime.is_some()
    }

    /// Whether the line's job events are streaming.
    pub(in crate::environment) fn follows_events(&self) -> bool {
        self.events.load(Ordering::Acquire)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::environment) fn set_follows_events(&self, streaming: bool) {
        self.events.store(streaming, Ordering::Release);
    }

    /// Whether the service's owner has restored its durable jobs.
    pub(in crate::environment) fn settled(&self) -> bool {
        lock(&self.host).settled
    }

    pub(in crate::environment) fn settle(&self) {
        lock(&self.host).settled = true;
    }

    /// Applies one report of the line's jobs to the host's bookkeeping, once
    /// the restore settled: each job not consumed, in order, and whether it
    /// is newly observed. Nothing before the restore settled.
    pub(in crate::environment) fn take_job_news(&self, jobs: &[JobView]) -> Vec<(JobView, bool)> {
        let mut host = lock(&self.host);
        if !host.settled {
            return Vec::new();
        }
        let mut news = Vec::new();
        for job in jobs {
            let id = JoinedProcessSessionId(job.session_id);
            if let Some(session) = host.sessions.get_mut(&id) {
                session.promoted = true;
            }
            if host.consumed.contains(&job.number) {
                continue;
            }
            let first = host.observed.insert(job.session_id);
            if let Some(session) = host.sessions.get_mut(&id) {
                let status = process_status(job.status);
                if !session.status.is_terminal() && session.status != status {
                    session.status = status;
                    session
                        .changes
                        .send_modify(|revision| *revision = revision.wrapping_add(1));
                }
            }
            news.push((job.clone(), first));
        }
        news
    }

    /// Reads the line's jobs from the runner into the mirror, reporting
    /// nothing. A failed read leaves the mirror as the job events left it.
    pub(in crate::environment) async fn refresh(&self) -> Result<(), ExecutionBackendError> {
        self.jobs().await.map(drop).map_err(|error| {
            ExecutionBackendError::new(
                error.kind(),
                format!(
                    "runner {} did not answer the job read: {}",
                    lock(&self.host).runner,
                    error.message()
                ),
            )
            .with_proven_no_effect(error.proven_no_effect())
        })
    }

    /// Whether the runner lists the session as one of the line's jobs.
    pub(in crate::environment) fn lists(&self, session_id: [u8; 16]) -> bool {
        lock(&self.mirror)
            .jobs()
            .iter()
            .any(|job| job.session_id == session_id)
    }

    /// The runner's jobs the host has not consumed.
    pub(in crate::environment) fn unconsumed_jobs(&self) -> Vec<JobView> {
        let consumed = lock(&self.host).consumed.clone();
        self.cached_jobs()
            .into_iter()
            .filter(|job| !consumed.contains(&job.number))
            .collect()
    }

    /// Marks `numbers` consumed and acknowledges them to the runner in the
    /// background.
    pub(in crate::environment) fn consume(
        self: &Arc<Self>,
        numbers: &[u32],
        reported_limit: usize,
    ) {
        if numbers.is_empty() {
            return;
        }
        let jobs = self.cached_jobs();
        {
            let mut host = lock(&self.host);
            for &number in numbers {
                if !host.consumed.insert(number) {
                    continue;
                }
                host.pending.insert(number);
                // The ACK can remove a re-adopted job from the mirror, which
                // may be this service's only copy of its exact terminal.
                let known = self.known_session(&host, number);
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
                        let status = host.sessions.get(&id)?.status;
                        status.is_terminal().then_some((id, status))
                    });
                if let Some((id, status)) = terminal {
                    host.sessions.remove(&id);
                    host.observed.remove(&id.runtime_bytes());
                    host.reported.push_back((id, status));
                }
            }
            while host.reported.len() > reported_limit {
                host.reported.pop_front();
            }
        }
        let this = Arc::clone(self);
        self.spawn(async move { this.retry_acks().await });
    }

    async fn retry_acks(&self) {
        let numbers: Vec<_> = lock(&self.host).pending.iter().copied().collect();
        for chunk in numbers.chunks(128) {
            if self.acknowledge_jobs(chunk.to_vec()).await.is_ok() {
                let mut host = lock(&self.host);
                for number in chunk {
                    host.pending.remove(number);
                }
                test_support::acknowledged(chunk);
            }
        }
    }

    pub(in crate::environment) fn has_unreported_terminal_job(&self) -> bool {
        self.unconsumed_jobs()
            .iter()
            .any(|job| job.status != JobStatus::Running)
    }

    pub(in crate::environment) fn running_job_count(&self) -> usize {
        self.unconsumed_jobs()
            .iter()
            .filter(|job| job.status == JobStatus::Running)
            .count()
    }

    /// A session's number is its id's, as for the local service; a job this
    /// host did not start is found through the line's job events.
    pub(in crate::environment) fn unconsumed_session_for_number(
        &self,
        number: u32,
    ) -> Option<JoinedProcessSessionId> {
        let host = lock(&self.host);
        if host.consumed.contains(&number) {
            return None;
        }
        self.known_session(&host, number)
    }

    fn known_session(&self, host: &HostState, number: u32) -> Option<JoinedProcessSessionId> {
        let known = host
            .sessions
            .keys()
            .find(|id| JoinedProcessSessions::job_number(**id) == number)
            .copied();
        known.or_else(|| self.session_for_number(number))
    }

    pub(in crate::environment) fn reported_session_for_number(
        &self,
        number: u32,
    ) -> Option<(JoinedProcessSessionId, JoinedProcessStatus)> {
        lock(&self.host)
            .reported
            .iter()
            .find(|(id, _)| JoinedProcessSessions::job_number(*id) == number)
            .copied()
    }

    pub(in crate::environment) fn is_consumed(&self, number: u32) -> bool {
        lock(&self.host).consumed.contains(&number)
    }

    /// Output from `cursor` without waiting, under an observation's context,
    /// recording the session's status.
    pub(in crate::environment) async fn observe(
        &self,
        id: JoinedProcessSessionId,
        cursor: JoinedProcessOutputCursor,
        max_bytes: usize,
        max_records: usize,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
        let result = self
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

    /// A destructive poll over the host's own cursor for the session.
    pub(in crate::environment) fn poll_consuming(
        &self,
        id: JoinedProcessSessionId,
        max_bytes: usize,
        max_records: usize,
    ) -> Result<JoinedProcessPollResult, ExecutionBackendError> {
        let polled = self.host_session(id, |session| Arc::clone(&session.polled));
        let mut cursor = lock(&polled);
        let result = self.wait(self.observe(
            id,
            JoinedProcessOutputCursor::new(*cursor),
            max_bytes,
            max_records,
            None,
        ))?;
        *cursor = result.next_cursor().get();
        Ok(JoinedProcessPollResult {
            records: result.records.clone(),
            status: result.status(),
            more_output: result.more_output,
        })
    }

    pub(in crate::environment) fn projection_state(
        &self,
        id: JoinedProcessSessionId,
    ) -> ProcessSessionProjectionState {
        let projection = self.host_session(id, |session| session.projection.clone());
        test_support::terminal_projection(self, id);
        projection
    }

    /// Subscribes to the session's output and status, which a background
    /// wait on the runner keeps current.
    pub(in crate::environment) fn session_changes(
        self: &Arc<Self>,
        id: JoinedProcessSessionId,
    ) -> tokio::sync::watch::Receiver<u64> {
        let (receiver, start) = self.host_session(id, |session| {
            let start = !session.watching;
            session.watching = true;
            (session.changes.subscribe(), start)
        });
        if start {
            self.spawn(watch_session(Arc::downgrade(self), id));
        }
        receiver
    }

    pub(in crate::environment) fn joined_terminal_status(
        &self,
        id: JoinedProcessSessionId,
    ) -> Option<JoinedProcessStatus> {
        let host = lock(&self.host);
        host.sessions
            .get(&id)
            .map(|session| session.status)
            .filter(|status| status.is_terminal())
            .or_else(|| {
                host.reported
                    .iter()
                    .find(|(known, _)| *known == id)
                    .map(|(_, status)| *status)
            })
            .or_else(|| {
                self.cached_job_status(id)
                    .map(process_status)
                    .filter(|status| status.is_terminal())
            })
    }

    pub(in crate::environment) fn active_session_ids(&self) -> Vec<JoinedProcessSessionId> {
        lock(&self.host)
            .sessions
            .iter()
            .filter(|(_, session)| session.started_here && !session.status.is_terminal())
            .map(|(id, _)| *id)
            .collect()
    }

    pub(in crate::environment) fn is_promoted(&self, id: JoinedProcessSessionId) -> bool {
        let projected = lock(&self.host)
            .sessions
            .get(&id)
            .is_some_and(|session| session.promoted);
        // A re-adopted job can be known only to the mirror, before the new
        // owner creates its first projection state for the job.
        projected || self.cached_job_status(id).is_some()
    }

    pub(in crate::environment) fn knows(&self, id: JoinedProcessSessionId) -> bool {
        lock(&self.host).sessions.contains_key(&id)
    }

    pub(in crate::environment) async fn terminate(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.stop_with_grace(id, JobStopReason::Model, STOP_GRACE)
            .await
    }

    pub(in crate::environment) async fn join(
        &self,
        id: JoinedProcessSessionId,
        observer: Option<&OperationContext>,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        let polled = self
            .observe(id, JoinedProcessOutputCursor::new(0), 1, 1, observer)
            .await?;
        if !polled.status().is_terminal() {
            return Err(conflict_error("process is still running"));
        }
        Ok(polled.status())
    }

    /// The live sessions started here that are not jobs: what a local
    /// service's foreground stop and shutdown join stop.
    pub(in crate::environment) fn foreground(&self) -> Vec<JoinedProcessSessionId> {
        lock(&self.host)
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.started_here && !session.promoted && !session.status.is_terminal()
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Stops [`Self::foreground`]. Jobs stay on the runner.
    pub(in crate::environment) async fn stop_foreground(
        &self,
    ) -> Result<(), ExecutionBackendError> {
        let mut failure = None;
        for id in self.foreground() {
            if let Err(error) = self.terminate(id).await {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

fn cannot_wait() -> ExecutionBackendError {
    backend_error(
        ExecutionBackendErrorKind::Unsupported,
        "this host awaits runner effects and cannot wait for one synchronously",
    )
    .with_proven_no_effect(true)
}

/// Waits on the runner for each new piece of a session's output or its end,
/// and wakes the session's subscribers, until it ends or the service goes.
async fn watch_session(sessions: std::sync::Weak<RunnerSessions>, id: JoinedProcessSessionId) {
    let mut cursor = 0;
    loop {
        let Some(strong) = sessions.upgrade() else {
            return;
        };
        let changes = {
            let mut host = lock(&strong.host);
            let Some(session) = host.sessions.get_mut(&id) else {
                return;
            };
            if session.changes.receiver_count() == 0 || session.status.is_terminal() {
                session.watching = false;
                return;
            }
            session.changes.clone()
        };
        let polled = tokio::select! {
            () = changes.closed() => continue,
            result = strong.poll_from(
                id,
                JoinedProcessOutputCursor::new(cursor),
                strong.change_bytes,
                64,
                CHANGE_WAIT,
                RunnerSessions::fresh(),
            ) => result,
        };
        let polled = match polled {
            Ok(polled) => polled,
            Err(error)
                if matches!(
                    error.kind(),
                    ExecutionBackendErrorKind::Io
                        | ExecutionBackendErrorKind::ResourceLimit
                        | ExecutionBackendErrorKind::RecoveryRequired
                        | ExecutionBackendErrorKind::TimedOut
                ) =>
            {
                drop(strong);
                tokio::select! {
                    () = changes.closed() => {},
                    () = pause() => {},
                }
                continue;
            }
            Err(_) => {
                if let Some(session) = lock(&strong.host).sessions.get_mut(&id) {
                    session.watching = false;
                    session
                        .changes
                        .send_modify(|revision| *revision = revision.wrapping_add(1));
                }
                return;
            }
        };
        let advanced = polled.next_cursor().get() != cursor;
        cursor = polled.next_cursor().get();
        if polled.status().is_terminal() {
            strong.update(id, polled.status());
        } else if advanced {
            changes.send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }
}

/// The pause before a background wait tries the runner again.
pub(in crate::environment) async fn pause() {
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

#[cfg(feature = "test-support")]
mod test_support;
#[cfg(not(feature = "test-support"))]
mod test_support {
    pub(super) const fn acknowledged(_: &[u32]) {}

    pub(super) const fn terminal_projection(
        _: &super::RunnerSessions,
        _: super::JoinedProcessSessionId,
    ) {
    }
}

fn stop(
    id: Option<JoinedProcessSessionId>,
    by: JobStopReason,
    grace: Duration,
) -> Result<Value, ExecutionBackendError> {
    to_value(&StopWire {
        session: id.map(encode_session),
        reason: encode_reason(by).to_owned(),
        grace_ms: u64::try_from(grace.as_millis()).unwrap_or(u64::MAX),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A shared bound of `limit` running processes across every line a runner
/// serves: the job bound its hello announces.
#[must_use]
pub fn job_capacity(limit: usize) -> JoinedProcessHostCapacity {
    JoinedProcessHostCapacity::with_limit(limit)
}

/// A new process-session service for one line on a runner, counted against
/// the runner's `capacity`.
///
/// # Errors
///
/// Refuses an environment that is not a host environment.
pub fn line_sessions(
    environment: &ExecutionEnvironment,
    capacity: &JoinedProcessHostCapacity,
) -> Result<JoinedProcessSessions, ExecutionBackendError> {
    let sessions = JoinedProcessSessions::new(environment)?;
    sessions.bind_host_capacity(capacity.clone());
    Ok(sessions)
}

/// The line's job events as the runner side of [`RunnerVerb::JobsWatch`]
/// sends them: one line of JSON with the instance and the jobs at once, and
/// another whenever they change. The stream ends when its reader goes.
#[must_use]
pub fn serve_jobs_watch(
    sessions: &JoinedProcessSessions,
    instance: &str,
) -> std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (reader, mut writer) = tokio::io::duplex(64 * 1024);
    let sessions = sessions.clone();
    let instance = instance.to_owned();
    tokio::spawn(async move {
        let mut last = None;
        let mut changes = sessions.job_terminal_changes();
        loop {
            let service = sessions.clone();
            let Ok((revision, jobs)) = tokio::task::spawn_blocking(move || {
                let revision = service.job_revisions();
                let jobs = (last.as_ref() != Some(&revision)).then(|| service.jobs());
                (revision, jobs)
            })
            .await
            else {
                return;
            };
            last = Some(revision);
            if let Some(jobs) = jobs {
                let Ok(mut line) =
                    encode_snapshot(&instance, &jobs).map(|snapshot| snapshot.to_string())
                else {
                    return;
                };
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
            // A terminal change wakes the report at once; a promotion is
            // seen at the next tick.
            tokio::select! {
                _ = writer.read_u8() => return,
                _ = changes.changed() => {},
                () = tokio::time::sleep(WATCH_TICK) => {},
            }
        }
    });
    Box::pin(reader)
}

/// The jobs a `jobs.snapshot` answer names, with the runner instance that
/// answered: what a runner's line table carries for each line.
///
/// # Errors
///
/// The value is not a snapshot.
pub fn decode_jobs_snapshot(value: Value) -> Result<(String, Vec<JobView>), ExecutionBackendError> {
    decode_snapshot(value)
}

/// Answers one session verb from a line's `sessions`, as the runner side of
/// a link; `instance` names this runner process in starts and snapshots. A
/// verb of another family is [`ServeFailure::Unsupported`].
///
/// A runner starts processes in its own environment: a start that carries
/// its host's process facts is refused with no effect.
pub fn serve_sessions(
    environment: &ExecutionEnvironment,
    sessions: &JoinedProcessSessions,
    instance: &str,
    verb: &str,
    payload: Value,
    control: OperationContext,
) -> ServeFuture {
    // The job event stream is a stream the runner opens itself.
    let Some(verb) = RunnerVerb::parse(verb).filter(|verb| {
        verb.family() == RunnerVerbFamily::Sessions && *verb != RunnerVerb::JobsWatch
    }) else {
        return Box::pin(std::future::ready(Err(ServeFailure::Unsupported)));
    };
    let environment = environment.clone();
    let sessions = sessions.clone();
    let instance = instance.to_owned();
    Box::pin(async move {
        let answer = match verb {
            RunnerVerb::ProcessPoll => poll(&sessions, payload, &control).await,
            RunnerVerb::JobsSnapshot => {
                tokio::task::spawn_blocking(move || encode_snapshot(&instance, &sessions.jobs()))
                    .await
                    .map_err(effect_failed)
                    .and_then(std::convert::identity)
            }
            _ => {
                // Starts, writes, stops and promotions block on the child.
                tokio::task::spawn_blocking(move || {
                    effect(&environment, &sessions, &instance, verb, payload, control)
                })
                .await
                .unwrap_or_else(|error| Err(effect_failed(error)))
            }
        };
        answer.map_err(|error| backend_failure(&error))
    })
}

fn effect(
    environment: &ExecutionEnvironment,
    sessions: &JoinedProcessSessions,
    instance: &str,
    verb: RunnerVerb,
    payload: Value,
    control: OperationContext,
) -> Result<Value, ExecutionBackendError> {
    match verb {
        RunnerVerb::ProcessStart => {
            let (request, next, process) =
                decode_start(wire::open_envelope(environment, payload)?)?;
            if process.is_some() {
                return Err(super::super::invalid_request(
                    "a runner starts processes in its own environment",
                ));
            }
            // A line keeps the root it bound: once that root is replaced, a
            // new start refuses as file operations do. Running jobs go on.
            environment.verify_operation_backend()?;
            // The line numbers past every number its host has seen, so a
            // restarted runner never reuses one.
            sessions.seed_job_counter(next);
            let id = sessions.start(request, control)?;
            to_value(&StartedWire {
                session: encode_session(id),
                instance: instance.to_owned(),
            })
            .map_err(effect_failed)
        }
        RunnerVerb::ProcessWrite => {
            let write: WriteWire = from_value(payload)?;
            let disposition = if write.close {
                JoinedProcessInputDisposition::Close
            } else {
                JoinedProcessInputDisposition::KeepOpen
            };
            sessions.write_stdin(
                decode_session(&write.session)?,
                &unhex(&write.bytes)?,
                disposition,
            )?;
            Ok(json!({}))
        }
        RunnerVerb::ProcessStop | RunnerVerb::JobsStop => {
            let stop: StopWire = from_value(payload)?;
            let by = decode_reason(&stop.reason)?;
            let grace = Duration::from_millis(stop.grace_ms);
            match (verb, stop.session) {
                (RunnerVerb::ProcessStop, Some(session)) => sessions
                    .stop_with_grace(decode_session(&session)?, by, grace)
                    .map(encode_status),
                (RunnerVerb::JobsStop, None) => sessions.stop_jobs(by, grace).map(|()| json!({})),
                _ => Err(wire::malformed()),
            }
        }
        RunnerVerb::ProcessPromote => {
            let session: SessionWire = from_value(payload)?;
            sessions.promote(decode_session(&session.session)?)?;
            Ok(json!({}))
        }
        RunnerVerb::JobsAck => {
            let ack: AckWire = from_value(payload)?;
            let ack = AckWire::new(ack.numbers)?;
            if sessions.jobs().iter().any(|job| {
                ack.numbers.contains(&job.number)
                    && sessions
                        .session_for_number(job.number)
                        .and_then(|id| sessions.joined_terminal_status(id))
                        .is_none()
            }) {
                return Err(super::super::invalid_request(
                    "running jobs cannot be acknowledged",
                ));
            }
            sessions.consume_jobs(&ack.numbers);
            Ok(json!({}))
        }
        _ => Err(backend_error(
            ExecutionBackendErrorKind::Unsupported,
            "the verb is not a process-session effect",
        )),
    }
}

async fn poll(
    sessions: &JoinedProcessSessions,
    payload: Value,
    control: &OperationContext,
) -> Result<Value, ExecutionBackendError> {
    let poll: PollWire = from_value(payload)?;
    let id = decode_session(&poll.session)?;
    let read = || async move {
        let sessions = sessions.clone();
        tokio::task::spawn_blocking(move || {
            if poll.tail {
                return sessions.poll_tail(id, poll.max_bytes, poll.max_records, None);
            }
            sessions.poll_from(
                id,
                JoinedProcessOutputCursor::new(poll.cursor),
                poll.max_bytes,
                poll.max_records,
            )
        })
        .await
        .map_err(effect_failed)?
    };
    let result = if poll.wait_ms == 0 {
        read().await?
    } else {
        let deadline = Instant::now() + Duration::from_millis(poll.wait_ms);
        let service = sessions.clone();
        let changes = tokio::task::spawn_blocking(move || service.session_changes(id))
            .await
            .map_err(effect_failed)??;
        poll_on_change(changes, deadline, control, read).await?
    };
    encode_polled(&result)
}

async fn poll_on_change<
    F: Future<Output = Result<JoinedProcessCursorPollResult, ExecutionBackendError>>,
>(
    mut changes: tokio::sync::watch::Receiver<u64>,
    deadline: Instant,
    control: &OperationContext,
    mut read: impl FnMut() -> F,
) -> Result<JoinedProcessCursorPollResult, ExecutionBackendError> {
    let mut preempt = control.preempt().clone();
    let mut changes_open = true;
    let mut preempt_open = preempt.has_changed().is_ok();
    loop {
        // Read after marking the notification seen; a concurrent append is
        // either included in this read or leaves the watch ready.
        changes.borrow_and_update();
        let result = read().await?;
        if !result.records().is_empty()
            || result.status().is_terminal()
            || Instant::now() >= deadline
            || *preempt.borrow() != ToolPreempt::None
            || control.cancellation().is_cancelled()
        {
            return Ok(result);
        }
        tokio::select! {
            update = changes.changed(), if changes_open => changes_open = update.is_ok(),
            update = preempt.wait_for(|signal| *signal != ToolPreempt::None), if preempt_open => {
                preempt_open = update.is_ok();
            }
            () = control.cancellation().cancelled() => {}
            () = tokio::time::sleep_until(deadline) => {}
        }
    }
}

#[cfg(test)]
mod tests;
