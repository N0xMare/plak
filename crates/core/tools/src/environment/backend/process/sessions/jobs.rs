use super::{
    Arc, ExecutionBackendError, ExecutionBackendErrorKind, FOREGROUND, Instant, JobObserver,
    JobOutputAdmission, JoinedProcessServiceState, JoinedProcessSessionId, JoinedProcessSessions,
    JoinedProcessStatus, JoinedSession, NonZeroU64, Ordering, PROMOTED, PROMOTING, Receiver,
    backend_error, cancel_foreground, cleanup_unresolved_error, conflict_error, io_error, lock,
    resource_error, sync_channel,
};

impl JoinedProcessSessions {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn job_terminal_times(&self) -> Vec<([u8; 16], Instant)> {
        let state = lock(&self.inner.state);
        state
            .active
            .iter()
            .chain(&state.finished)
            .filter_map(|(id, session)| {
                if session.promoted.load(Ordering::Acquire) != PROMOTED {
                    return None;
                }
                let shared = lock(&session.shared);
                if !shared.status.is_terminal() {
                    return None;
                }
                let terminal = session.started.checked_add(shared.elapsed?)?;
                Some((id.0, terminal))
            })
            .collect()
    }

    /// Installs a nonblocking host lifecycle observer before any promotion.
    /// Running snapshots reserve terminal capacity; terminal snapshots use it.
    /// `has_room` answers, without recording anything, whether `observer`
    /// would accept a promotion now. Promotion asks it before walking the
    /// jobs root; `observer`'s own answer stays authoritative.
    pub fn observe_jobs(
        &self,
        observer: impl Fn(crate::JobView) -> bool + Send + Sync + 'static,
        has_room: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        *lock(&self.inner.job_observer) = Some(JobObserver {
            record: Arc::new(observer),
            has_room: Arc::new(has_room),
        });
    }

    pub(super) fn observe_job(
        &self,
        id: JoinedProcessSessionId,
        session: &JoinedSession,
        promotion: bool,
    ) -> Result<(), ExecutionBackendError> {
        let observer = lock(&self.inner.job_observer).clone();
        if let Some(observer) = observer {
            let mut view = self.job_view(id, session);
            if promotion {
                view.status = crate::JobStatus::Running;
            }
            if !(observer.record)(view) {
                return Err(resource_error("host job observation queue is full"));
            }
        }
        Ok(())
    }

    pub(crate) fn set_unread_mail_pending(&self, pending: bool) {
        self.inner
            .unread_mail_pending
            .store(pending, Ordering::Release);
    }

    pub(crate) fn unread_mail_pending(&self) -> bool {
        self.inner.unread_mail_pending.load(Ordering::Acquire)
    }

    pub(crate) fn set_notice_delivery_available(&self, available: bool) {
        self.inner
            .notice_delivery_available
            .store(available, Ordering::Release);
    }

    pub(crate) fn notice_delivery_available(&self) -> bool {
        self.inner.notice_delivery_available.load(Ordering::Acquire)
    }

    /// Captures terminal transitions already observed for this service's jobs.
    #[must_use]
    pub fn job_terminal_generation(&self) -> u64 {
        let (observed, generation) = {
            let mut state = lock(&self.inner.state);
            let observed = Self::collect_local_job_terminals(&mut state);
            let generation = u64::try_from(state.terminal_jobs.len()).unwrap_or(u64::MAX);
            (observed, generation)
        };
        self.observe_job_terminals(&observed);
        generation
    }

    /// Subscribes before polling to wake promptly on process terminal changes.
    #[must_use]
    pub fn job_terminal_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.terminal_changes.subscribe()
    }

    pub(crate) fn session_changes(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<tokio::sync::watch::Receiver<u64>, ExecutionBackendError> {
        if let Some(arm) = self.runner_for(id) {
            return Ok(arm.session_changes(id));
        }
        Ok(lock(&self.session(id)?.shared).changes.subscribe())
    }

    /// Names unconsumed promoted jobs that became terminal after an admission
    /// generation. Consumption does not move the generation backwards.
    #[must_use]
    pub fn terminal_jobs_since(&self, generation: u64) -> Vec<String> {
        let arm = self.runner_sessions();
        let (observed, numbers) = {
            let mut state = lock(&self.inner.state);
            let observed = Self::collect_local_job_terminals(&mut state);
            let numbers = state
                .terminal_jobs
                .iter()
                .skip(usize::try_from(generation).unwrap_or(usize::MAX))
                .filter(|id| {
                    state
                        .active
                        .get(id)
                        .or_else(|| state.finished.get(id))
                        .map_or(arm.is_some(), |session| {
                            !session.consumed.load(Ordering::Acquire)
                        })
                })
                .map(|id| Self::job_number(*id))
                .collect::<Vec<_>>();
            (observed, numbers)
        };
        self.observe_job_terminals(&observed);
        numbers
            .into_iter()
            .filter(|number| arm.is_none_or(|arm| !arm.is_consumed(*number)))
            .map(|number| format!("p{number}"))
            .collect()
    }

    pub(crate) fn has_seen_job_terminal(&self, number: u32) -> bool {
        if self.reported_session_for_number(number).is_some() {
            return true;
        }
        let (observed, seen) = {
            let mut state = lock(&self.inner.state);
            let observed = Self::collect_local_job_terminals(&mut state);
            let seen = state
                .terminal_membership
                .iter()
                .any(|id| Self::job_number(*id) == number);
            (observed, seen)
        };
        self.observe_job_terminals(&observed);
        seen
    }

    fn collect_local_job_terminals(
        state: &mut JoinedProcessServiceState,
    ) -> Vec<(JoinedProcessSessionId, Arc<JoinedSession>)> {
        let newly_terminal: Vec<_> = state
            .active
            .iter()
            .chain(&state.finished)
            .filter(|(id, session)| {
                session.promoted.load(Ordering::Acquire) == PROMOTED
                    && lock(&session.shared).status.is_terminal()
                    && !state.terminal_membership.contains(id)
            })
            .map(|(id, session)| (*id, Arc::clone(session)))
            .collect();
        state
            .terminal_membership
            .extend(newly_terminal.iter().map(|(id, _)| *id));
        state
            .terminal_jobs
            .extend(newly_terminal.iter().map(|(id, _)| *id));
        newly_terminal
    }

    fn observe_job_terminals(&self, observed: &[(JoinedProcessSessionId, Arc<JoinedSession>)]) {
        for (id, session) in observed {
            let _ = self.observe_job(*id, session, false);
        }
    }

    /// Seeds the durable per-session number counter without ever moving it back.
    pub(crate) fn seed_job_counter(&self, next_id: u32) {
        if let Some(arm) = self.runner_sessions() {
            arm.seed_job_numbers(next_id);
        }
        let mut state = lock(&self.inner.state);
        state.next = state.next.max(u64::from(next_id));
    }

    pub(crate) fn restore_job_terminals(&self, views: &[crate::JobView]) {
        let arm = self.runner_sessions();
        let mut state = lock(&self.inner.state);
        for view in views {
            if state
                .active
                .keys()
                .chain(state.finished.keys())
                .any(|id| Self::job_number(*id) == view.number)
            {
                continue;
            }
            let bytes = if let Some(arm) = arm {
                // A job the runner still lists is the runner's live job, not
                // a snapshot; a job it no longer lists keeps the runner's
                // session identity, so its events and rows match it.
                if arm.lists(view.session_id) {
                    continue;
                }
                view.session_id
            } else {
                // Fresh allocation-local identity authorizes snapshot reads, never a PID.
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&self.inner.owner);
                bytes[8..].copy_from_slice(&u64::from(view.number).to_be_bytes());
                bytes
            };
            let snapshot = JoinedSession::terminal_snapshot(view, &self.inner);
            state
                .finished
                .insert(JoinedProcessSessionId(bytes), Arc::new(snapshot));
        }
    }

    /// Returns the next number to persist with a checkpoint.
    #[must_use]
    pub(crate) fn next_job_number(&self) -> u32 {
        let local = u32::try_from(lock(&self.inner.state).next).unwrap_or(u32::MAX);
        match self.runner_sessions() {
            Some(arm) => local.max(arm.next_job_number()),
            None => local,
        }
    }

    /// Binds non-secret agent attribution to this process service.
    pub(crate) fn set_job_owner(&self, owner: String) {
        let mut state = lock(&self.inner.state);
        let mut agent = lock(&self.inner.agent);
        *agent = owner;
        state.accepting_jobs = true;
    }

    /// Whether the released owner's process admission gate is closed.
    #[must_use]
    pub fn job_admission_closed(&self) -> bool {
        !lock(&self.inner.state).accepting_jobs
    }

    pub(crate) fn close_job_admission(&self, owner: &str) {
        // A released handle can outlive the new owner of this shared service.
        let mut state = lock(&self.inner.state);
        let agent = lock(&self.inner.agent);
        if *agent == owner {
            state.accepting_jobs = false;
        }
    }

    /// Returns the vendor handle of an allocation-local process identity.
    #[must_use]
    pub fn job_number(id: JoinedProcessSessionId) -> u32 {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&id.0[8..]);
        u32::try_from(u64::from_be_bytes(bytes)).unwrap_or(u32::MAX)
    }

    /// Whether this process is session-owned rather than turn-owned.
    #[must_use]
    pub fn is_promoted(&self, id: JoinedProcessSessionId) -> bool {
        if let Some(arm) = self.runner_for(id) {
            return arm.is_promoted(id);
        }
        self.session(id)
            .is_ok_and(|session| session.promoted.load(Ordering::Acquire) == PROMOTED)
    }

    /// Leader exit and the observed live-member count for a leftover job.
    /// This allocation-local fact is not authority to recover or signal a PID.
    #[must_use]
    pub fn leftover(&self, id: JoinedProcessSessionId) -> Option<(Option<i32>, usize)> {
        let session = self.session(id).ok()?;
        let shared = lock(&session.shared);
        shared.leftover.map(|job| (job.exit_code, job.processes))
    }

    /// Explicitly gives up ownership of leftover jobs. Their output readers
    /// close, and no later stop, release, or hard cap can reach their groups.
    ///
    /// # Errors
    /// Returns an error if a supervisor cannot finish relinquishing ownership.
    pub fn disown_leftovers(&self) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            return arm.wait(arm.disown_leftovers());
        }
        let deadline = Instant::now() + self.inner.limits.cleanup_duration();
        let sessions = lock(&self.inner.state)
            .active
            .iter()
            .map(|(id, session)| (*id, Arc::clone(session)))
            .collect::<Vec<_>>();
        let mut pending = Vec::new();
        for (id, session) in sessions {
            let mut shared = lock(&session.shared);
            if session.promoted.load(Ordering::Acquire) != PROMOTED
                || shared.leftover.is_none()
                || shared.status.is_terminal()
            {
                continue;
            }
            shared.disowned = true;
            drop(shared);
            pending.push((id, session));
        }
        for (id, session) in pending {
            let shared = lock(&session.shared);
            let terminal = Arc::clone(&shared.terminal);
            let (shared, _) = terminal
                .wait_timeout_while(
                    shared,
                    deadline.saturating_duration_since(Instant::now()),
                    |shared| !shared.status.is_terminal(),
                )
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !shared.status.is_terminal() {
                return Err(cleanup_unresolved_error());
            }
            let status = shared.status;
            drop(shared);
            let _operation = session.enter_until(deadline)?;
            session.join_finished_owner_until(status, deadline)?;
            self.retire(id, status);
            if status == JoinedProcessStatus::Failed {
                return Err(io_error(
                    "released output handoff failed; the group was stopped",
                ));
            }
        }
        Ok(())
    }

    /// Whether an exact active session or terminal snapshot is still retained.
    #[must_use]
    pub fn retains_session(&self, id: JoinedProcessSessionId) -> bool {
        if let Some(arm) = self.runner_sessions()
            && arm.knows(id)
        {
            return true;
        }
        self.session(id).is_ok()
    }

    /// Promotes a process and detaches dispatch cancellation before producing its handle.
    /// It blocks on the jobs root's retention sweep and budget; async callers
    /// reserve on the blocking pool and promote with [`Self::promote_reserved`].
    ///
    /// # Errors
    /// Rejects a foreign session or an exhausted bounded notice ledger.
    pub(crate) fn promote(&self, id: JoinedProcessSessionId) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            return arm.wait(self.promote_on_runner(arm, id));
        }
        let fits = self.reserve_job_output(id);
        self.promote_reserved(id, fits)
    }

    /// State-only promotion refusal checks, run under `self.inner.state`.
    /// Host observer callbacks run outside the mutex via [`Self::observer_has_room`].
    pub(super) fn promotion_state_refusal(
        state: &JoinedProcessServiceState,
        session: &JoinedSession,
    ) -> Option<Result<(), ExecutionBackendError>> {
        match session.promoted.load(Ordering::Acquire) {
            PROMOTED => return Some(Ok(())),
            PROMOTING => {
                return Some(Err(conflict_error("job promotion is already in progress")));
            }
            _ => {}
        }
        if !state.accepting_jobs {
            return Some(Err(backend_error(
                ExecutionBackendErrorKind::Cancelled,
                "process owner is releasing; job promotion is closed",
            )));
        }
        if cancel_foreground(&session.promoted, &session.foreground_control) {
            return Some(Err(backend_error(
                ExecutionBackendErrorKind::Cancelled,
                "foreground cancellation won before job promotion",
            )));
        }
        let rows = state
            .active
            .values()
            .chain(state.finished.values())
            .filter(|session| {
                matches!(
                    session.promoted.load(Ordering::Acquire),
                    PROMOTED | PROMOTING
                )
            })
            .count();
        if rows >= 128 {
            return Some(Err(
                resource_error("unconsumed job row limit was reached").with_proven_no_effect(false)
            ));
        }
        None
    }

    pub(super) fn observer_has_room(&self) -> Result<(), ExecutionBackendError> {
        let observer = lock(&self.inner.job_observer).clone();
        if observer.is_some_and(|observer| !(observer.has_room)()) {
            return Err(
                resource_error("host job observation queue is full").with_proven_no_effect(false)
            );
        }
        Ok(())
    }

    /// Promotes after [`Self::reserve_job_output`]: publication, the job's
    /// file (when it fit) and its monitor, with no root walk, so async callers
    /// run it inline and nothing can drop them between publication and their
    /// result. The monitor starts before publication, so a failure publishes
    /// nothing.
    ///
    /// # Errors
    /// Rejects a foreign session, an exhausted bounded notice ledger or a
    /// monitor that could not start.
    pub(crate) fn promote_reserved(
        &self,
        id: JoinedProcessSessionId,
        fits: bool,
    ) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            return arm.wait(self.promote_on_runner(arm, id));
        }
        let session = self.session(id)?;
        // The monitor waits for `published`; dropping it unsent ends the
        // monitor without touching the foreground session.
        let (published, gate) = sync_channel::<()>(1);
        {
            let state = lock(&self.inner.state);
            if let Some(refusal) = Self::promotion_state_refusal(&state, &session) {
                return refusal;
            }
            if session
                .promoted
                .compare_exchange(FOREGROUND, PROMOTING, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(backend_error(
                    ExecutionBackendErrorKind::Cancelled,
                    "foreground cancellation won before job promotion",
                ));
            }
        }
        if let Err(error) = self.observer_has_room() {
            session.promoted.store(FOREGROUND, Ordering::Release);
            return Err(error);
        }
        if let Err(error) = self.spawn_job_monitor(id, &session, gate) {
            session.promoted.store(FOREGROUND, Ordering::Release);
            return Err(error);
        }
        if let Err(error) = self.observe_job(id, &session, true) {
            session.promoted.store(FOREGROUND, Ordering::Release);
            return Err(error.with_proven_no_effect(false));
        }
        session.promoted.store(PROMOTED, Ordering::Release);
        if fits {
            self.spool_promoted(id, &session);
        }
        let _ = published.send(());
        Ok(())
    }

    /// Starts a promoted job's monitor, which acts only once `gate` reports
    /// publication: it joins the job once terminal and then closes its spool.
    pub(super) fn spawn_job_monitor(
        &self,
        id: JoinedProcessSessionId,
        session: &JoinedSession,
        gate: Receiver<()>,
    ) -> Result<(), ExecutionBackendError> {
        let weak = Arc::downgrade(&self.inner);
        let shared = Arc::clone(&session.shared);
        let terminal = Arc::clone(&lock(&shared).terminal);
        // Waiting owns only the status buffer, not the service or process
        // supervisor. A private owner drop still stops its process groups.
        std::thread::Builder::new()
            .name(String::from("plak-job-monitor"))
            .spawn(move || {
                if gate.recv().is_err() {
                    return;
                }
                let status = terminal
                    .wait_while(lock(&shared), |state| {
                        state.status == JoinedProcessStatus::Running && !state.released
                    })
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let joined = !status.released && status.status.is_terminal();
                drop(status);
                // Unresolved cleanup has no more supervisor events; retain
                // its owner for recovery rather than leaking a waiter.
                if joined && let Some(inner) = weak.upgrade() {
                    let _ = Self { inner }.join(id);
                }
                // Closing the spool ends the file; consumption marks it later.
                lock(&shared).spool = None;
            })
            .map(drop)
            .map_err(|_| resource_error("job monitor could not start").with_proven_no_effect(false))
    }

    /// Decides the read exception for `path`; `None` leaves it to containment.
    pub(in crate::environment::backend) fn admit_job_output(
        &self,
        path: &str,
    ) -> Option<JobOutputAdmission> {
        lock(&self.inner.outputs)
            .as_ref()
            .and_then(|outputs| outputs.admit(path))
    }

    /// Whether the service retains any promoted running or unconsumed job.
    #[must_use]
    pub fn has_jobs(&self) -> bool {
        if let Some(arm) = self.runner_sessions()
            && !arm.unconsumed_jobs().is_empty()
        {
            return true;
        }
        let state = lock(&self.inner.state);
        state
            .active
            .values()
            .chain(state.finished.values())
            .any(|session| session.promoted.load(Ordering::Acquire) == PROMOTED)
    }

    /// Counts promoted running jobs without copying retained output.
    #[must_use]
    pub fn running_job_count(&self) -> usize {
        let runner = self
            .runner_sessions()
            .map_or(0, |arm| arm.running_job_count());
        if runner != 0 {
            return runner;
        }
        lock(&self.inner.state)
            .active
            .values()
            .filter(|session| {
                session.promoted.load(Ordering::Acquire) == PROMOTED
                    && !lock(&session.shared).status.is_terminal()
            })
            .count()
    }

    /// Whether a promoted job ended and its terminal notice is still
    /// unconsumed. A job whose notice was consumed stays listed by
    /// [`Self::jobs`] with its terminal status until its owner joins it, so a
    /// terminal status alone does not mean unreported.
    #[must_use]
    pub fn has_unreported_terminal_job(&self) -> bool {
        if let Some(arm) = self.runner_sessions()
            && arm.has_unreported_terminal_job()
        {
            return true;
        }
        let state = lock(&self.inner.state);
        state
            .active
            .values()
            .chain(state.finished.values())
            .any(|session| {
                session.promoted.load(Ordering::Acquire) == PROMOTED
                    && !session.consumed.load(Ordering::Acquire)
                    && lock(&session.shared).status.is_terminal()
            })
    }

    /// Returns bounded live and pending-notice snapshots.
    #[must_use]
    pub fn jobs(&self) -> Vec<crate::JobView> {
        let state = lock(&self.inner.state);
        let mut jobs: Vec<crate::JobView> = state
            .active
            .iter()
            .chain(&state.finished)
            .filter(|(_, session)| session.promoted.load(Ordering::Acquire) == PROMOTED)
            .map(|(id, session)| self.job_view(*id, session))
            .collect();
        drop(state);
        if let Some(arm) = self.runner_sessions() {
            // The runner's live view of a job wins over a restored snapshot.
            let live = arm.unconsumed_jobs();
            jobs.retain(|job| {
                !live
                    .iter()
                    .any(|runner| runner.session_id == job.session_id)
            });
            jobs.extend(live);
        }
        jobs
    }

    pub(super) fn job_view(
        &self,
        id: JoinedProcessSessionId,
        session: &JoinedSession,
    ) -> crate::JobView {
        let shared = lock(&session.shared);
        let status = match shared.status {
            JoinedProcessStatus::Running => crate::JobStatus::Running,
            JoinedProcessStatus::Exited(code) => crate::JobStatus::Exited(code),
            JoinedProcessStatus::TimedOut => {
                crate::JobStatus::Stopped(crate::JobStopReason::HardCap)
            }
            JoinedProcessStatus::Terminated => lock(&session.stopped_by)
                .map_or(crate::JobStatus::OutcomeUnknown, crate::JobStatus::Stopped),
            JoinedProcessStatus::Released => crate::JobStatus::Released,
            _ => crate::JobStatus::OutcomeUnknown,
        };
        let mut bytes = shared
            .output
            .records
            .iter()
            .rev()
            .flat_map(|record| record.bytes.iter().rev().copied())
            .take(4096)
            .collect::<Vec<_>>();
        bytes.reverse();
        let produced = shared.output.total_stdout_bytes + shared.output.total_stderr_bytes;
        let cut = produced > u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let tail = crate::internal::output_tail(&String::from_utf8_lossy(&bytes), cut);
        crate::JobView {
            number: Self::job_number(id),
            command: session.command.clone(),
            started_at: session.started_at,
            owner: lock(&self.inner.agent).clone(),
            elapsed: shared.elapsed.unwrap_or_else(|| session.started.elapsed()),
            status,
            output: tail,
            session_id: id.0,
            owner_generation: self.inner.owner_generation.get(),
        }
    }

    /// Resolves a number in the service's ownership inventory, including
    /// a locally consumed terminal until its owner is retired.
    #[must_use]
    pub fn session_for_number(&self, number: u32) -> Option<JoinedProcessSessionId> {
        self.find_session_for_number(number, true)
    }

    pub(crate) fn live_session_for_number(&self, number: u32) -> Option<JoinedProcessSessionId> {
        self.find_session_for_number(number, false)
    }

    fn find_session_for_number(
        &self,
        number: u32,
        include_consumed: bool,
    ) -> Option<JoinedProcessSessionId> {
        if let Some(arm) = self.runner_sessions()
            && let Some(id) = arm.unconsumed_session_for_number(number)
        {
            return Some(id);
        }
        let state = lock(&self.inner.state);
        state
            .active
            .iter()
            .chain(state.finished.iter())
            .find(|(id, session)| {
                Self::job_number(**id) == number
                    && (include_consumed || !session.consumed.load(Ordering::Acquire))
            })
            .map(|(id, _)| *id)
    }

    /// Resolves an already-reported job while its bounded terminal tombstone remains.
    #[must_use]
    pub(crate) fn reported_session_for_number(
        &self,
        number: u32,
    ) -> Option<(JoinedProcessSessionId, JoinedProcessStatus)> {
        if let Some(arm) = self.runner_sessions()
            && let Some(reported) = arm.reported_session_for_number(number)
        {
            return Some(reported);
        }
        let state = lock(&self.inner.state);
        if let Some(reported) = state
            .tombstones
            .iter()
            .find(|(id, _)| Self::job_number(*id) == number)
        {
            return Some(*reported);
        }
        let (id, session) = state.active.iter().find(|(id, session)| {
            Self::job_number(**id) == number && session.consumed.load(Ordering::Acquire)
        })?;
        let status = lock(&session.shared).status;
        status.is_terminal().then_some((*id, status))
    }

    pub(crate) fn runtime_owner_generation(&self) -> NonZeroU64 {
        self.inner.owner_generation
    }
}
