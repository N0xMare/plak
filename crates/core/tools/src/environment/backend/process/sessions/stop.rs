use super::{
    Arc, Duration, ExecutionBackendError, Instant, JoinedProcessSessionId, JoinedProcessSessions,
    JoinedProcessStatus, Ordering, PROMOTED, cleanup_unresolved_error, conflict_error,
    invalid_request, lock, recovery_required_error, redacted_command,
};

impl JoinedProcessSessions {
    pub(crate) fn live_processes(&self) -> Vec<crate::internal::LiveProcess> {
        let active: Vec<_> = lock(&self.inner.state).active.values().cloned().collect();
        active
            .iter()
            .filter(|session| !lock(&session.shared).status.is_terminal())
            .map(|session| crate::internal::LiveProcess {
                pid: session.pid,
                command: session
                    .redacted
                    .get_or_init(|| {
                        session
                            .source
                            .as_ref()
                            .map_or_else(String::new, redacted_command)
                    })
                    .clone(),
                promoted: session.promoted.load(Ordering::Acquire) == PROMOTED,
            })
            .collect()
    }

    pub(crate) fn live_foreground(&self) -> Vec<(String, u32)> {
        lock(&self.inner.state)
            .active
            .values()
            .filter(|session| {
                !lock(&session.shared).status.is_terminal()
                    && session.promoted.load(Ordering::Acquire) != PROMOTED
            })
            .map(|session| {
                let call_key = match session.foreground_control.class() {
                    crate::OperationClass::EffectCall {
                        call_id,
                        attempt_id,
                    } => format!("{call_id}:{attempt_id}"),
                    _ => "unkeyed".to_owned(),
                };
                (call_key, session.pid)
            })
            .collect()
    }

    pub(crate) fn stop_foreground_after_owner_loss(
        &self,
    ) -> crate::internal::ForegroundProcessStops {
        self.stop_foreground_matching(None)
    }

    pub(crate) fn stop_foreground_matching(
        &self,
        key: Option<(&str, u32)>,
    ) -> crate::internal::ForegroundProcessStops {
        let foreground = {
            let state = lock(&self.inner.state);
            state
                .active
                .iter()
                .filter(|(_, session)| {
                    let identity_matches = key.is_none_or(|(key, pid)| {
                        session.pid == pid
                            && match session.foreground_control.class() {
                                crate::OperationClass::EffectCall {
                                    call_id,
                                    attempt_id,
                                } => key == format!("{call_id}:{attempt_id}"),
                                _ => key == "unkeyed",
                            }
                    });
                    identity_matches
                        && !lock(&session.shared).status.is_terminal()
                        && matches!(
                            session.promoted.compare_exchange(
                                super::FOREGROUND,
                                super::CANCELLING,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ),
                            Ok(_) | Err(super::CANCELLING)
                        )
                })
                .map(|(id, session)| (*id, Arc::clone(session)))
                .collect::<Vec<_>>()
        };
        let result = self.stop_job_ids(
            foreground.iter().map(|(id, _)| *id).collect(),
            crate::JobStopReason::SessionExit,
            Duration::from_millis(200),
        );
        let mut stopped = Vec::new();
        for (_, session) in foreground {
            if lock(&session.owner).is_some() {
                continue;
            }
            let call_key = match session.foreground_control.class() {
                crate::OperationClass::EffectCall {
                    call_id,
                    attempt_id,
                } => format!("{call_id}:{attempt_id}"),
                _ => "unkeyed".to_owned(),
            };
            stopped.push(crate::internal::ForegroundProcessStop {
                call_key,
                pid: session.pid,
                status: lock(&session.shared).status,
            });
        }
        crate::internal::ForegroundProcessStops {
            stopped,
            failure: result.err(),
        }
    }

    /// Joins exactly one exited process without signalling another process.
    ///
    /// # Errors
    /// Rejects running/foreign sessions or a failed supervisor join.
    pub fn join(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.join_observed(id, None)
    }

    /// [`Self::join`] under a model tool call's `observer` context, which a
    /// held runner placement keeps.
    pub(crate) fn join_observed(
        &self,
        id: JoinedProcessSessionId,
        observer: Option<&crate::OperationContext>,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        if let Some(arm) = self.runner_for(id) {
            return arm.wait(arm.join(id, observer));
        }
        let session = self.session(id)?;
        let _operation = session.enter()?;
        let status = lock(&session.shared).status;
        if !status.is_terminal() {
            return Err(conflict_error("process is still running"));
        }
        session.join_finished_owner(status)?;
        self.retire(id, status);
        Ok(status)
    }

    /// Stops one process with recorded attribution.
    ///
    /// # Errors
    /// Rejects foreign sessions or unresolved cleanup.
    pub fn stop(
        &self,
        id: JoinedProcessSessionId,
        by: crate::JobStopReason,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        self.stop_with_grace(id, by, Duration::from_secs(2))
    }

    /// Stops one process with a bounded TERM grace (200 ms for confirmed quit).
    ///
    /// # Errors
    /// Rejects foreign sessions, invalid grace, or unresolved cleanup.
    pub fn stop_with_grace(
        &self,
        id: JoinedProcessSessionId,
        by: crate::JobStopReason,
        grace: Duration,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        if let Some(arm) = self.runner_for(id) {
            let stopped = arm.wait(arm.stop_with_grace(id, by, grace));
            return self.report_runner_stop(arm, stopped);
        }
        if grace > Duration::from_secs(2) {
            return Err(invalid_request("process stop grace exceeds two seconds"));
        }
        {
            let session = self.session(id)?;
            if !lock(&session.shared).status.is_terminal() {
                lock(&session.stopped_by).get_or_insert(by);
                session.stop_grace_millis.store(
                    u64::try_from(grace.as_millis()).unwrap_or(2000),
                    Ordering::Release,
                );
            }
        }
        self.terminate(id)
    }

    /// Stops promoted jobs concurrently under the service cleanup bound.
    ///
    /// # Errors
    /// Reports any unresolved process-group join after attempting every job.
    pub fn stop_jobs(
        &self,
        by: crate::JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            let stopped = arm.wait(arm.stop_jobs(by, grace));
            return self.report_runner_stop(arm, stopped);
        }
        let ids = self
            .active_session_ids()
            .into_iter()
            .filter(|id| self.is_promoted(*id))
            .collect();
        self.stop_job_ids(ids, by, grace)
    }

    pub(crate) fn stop_jobs_for_owner(
        &self,
        owner: &str,
        by: crate::JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            if *lock(&self.inner.agent) != owner {
                return Ok(());
            }
            let stopped = arm.wait(arm.stop_jobs(by, grace));
            return self.report_runner_stop(arm, stopped);
        }
        let ids = {
            let state = lock(&self.inner.state);
            if *lock(&self.inner.agent) != owner {
                return Ok(());
            }
            {
                state
                    .active
                    .iter()
                    .filter(|(_, session)| session.promoted.load(Ordering::Acquire) == PROMOTED)
                    .map(|(id, _)| *id)
                    .collect()
            }
        };
        self.stop_job_ids(ids, by, grace)
    }

    pub(super) fn stop_job_ids(
        &self,
        ids: Vec<JoinedProcessSessionId>,
        by: crate::JobStopReason,
        grace: Duration,
    ) -> Result<(), ExecutionBackendError> {
        let mut workers = Vec::new();
        let mut failure = None;
        for id in ids {
            let sessions = self.clone();
            match std::thread::Builder::new().spawn(move || sessions.stop_with_grace(id, by, grace))
            {
                Ok(worker) => workers.push(worker),
                Err(_) => {
                    if let Err(error) = self.stop_with_grace(id, by, grace) {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        for worker in workers {
            match worker.join() {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(_) => {
                    failure.get_or_insert_with(cleanup_unresolved_error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Stops only foreground sessions before a host transfers this service.
    ///
    /// # Errors
    /// Reports the first unresolved cleanup after attempting all foreground ids.
    pub fn stop_foreground(&self) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            // Nothing to stop sends nothing, so a wasm32 host, which cannot
            // wait on the runner, still opens and transfers its sessions.
            let stopped = if arm.foreground().is_empty() {
                Ok(())
            } else {
                arm.wait(arm.stop_foreground())
            };
            return self.report_runner_stop(arm, stopped);
        }
        let mut failure = None;
        for id in self
            .active_session_ids()
            .into_iter()
            .filter(|id| !self.is_promoted(*id))
        {
            if let Err(error) = self.terminate(id) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Terminates and joins one exact session, then retains a bounded tombstone.
    ///
    /// # Errors
    ///
    /// Rejects foreign/stale sessions or reports a failed supervisor join.
    pub fn terminate(
        &self,
        id: JoinedProcessSessionId,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        if let Some(arm) = self.runner_for(id) {
            let stopped = arm.wait(arm.terminate(id));
            return self.report_runner_stop(arm, stopped);
        }
        let deadline = Instant::now() + self.inner.limits.cleanup_duration();
        let session = self.session(id)?;
        let _operation = session.enter_until(deadline)?;
        if !lock(&session.shared).status.is_terminal() {
            lock(&session.stopped_by).get_or_insert(crate::JobStopReason::Model);
        }
        lock(&session.input).take();
        let mut owner = lock(&session.owner);
        let joined = if let Some(owner) = owner.as_mut() {
            owner.request_stop();
            owner.join_until(deadline)?
        } else {
            true
        };
        if !joined {
            return Err(cleanup_unresolved_error());
        }
        owner.take();
        drop(owner);
        let status = lock(&session.shared).status;
        if status == JoinedProcessStatus::CleanupUnresolved {
            return Err(recovery_required_error(
                "joined process cleanup remains unresolved",
            ));
        }
        self.retire(id, status);
        Ok(status)
    }

    /// Confirms this host has no running sessions to join.
    ///
    /// # Errors
    /// Refuses if process cleanup is not already settled.
    #[cfg(target_arch = "wasm32")]
    pub fn join_all(&self) -> Result<(), ExecutionBackendError> {
        if self.is_drained() {
            Ok(())
        } else {
            Err(cleanup_unresolved_error())
        }
    }

    /// Terminates and joins every active session owned by this service.
    ///
    /// The joins run concurrently under one cleanup deadline. Walking the
    /// sessions serially charges every supervisor's scheduling delay against
    /// that same window, so a full running set returns `CleanupUnresolved`
    /// under load even though each group would have joined on its own. Stop is
    /// still requested only after that session's operation lock is held, so a
    /// busy session stays active for a retry.
    ///
    /// # Errors
    ///
    /// Returns the first join failure after attempting every active session.
    /// A worker panic is resumed after the others have been joined; it is not
    /// a retryable `CleanupUnresolved`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn join_all(&self) -> Result<(), ExecutionBackendError> {
        if let Some(arm) = self.runner_sessions() {
            if self.awaits_runner_in_place() {
                return if self.is_drained() {
                    Ok(())
                } else {
                    Err(cleanup_unresolved_error())
                };
            }
            let stopped = arm.wait(arm.stop_foreground());
            return self.report_runner_stop(arm, stopped);
        }
        let ids = lock(&self.inner.state)
            .active
            .keys()
            .copied()
            .collect::<Vec<_>>();
        let deadline = Instant::now() + self.inner.limits.cleanup_duration();
        // `retire` releases job outputs on the caller's runtime. These workers
        // are fresh threads, so enter that runtime and the sweep matches the
        // serial path instead of always running inline.
        let runtime = tokio::runtime::Handle::try_current().ok();
        let mut workers = Vec::with_capacity(ids.len());
        let mut failure = None;
        for id in ids {
            let sessions = self.clone();
            let runtime = runtime.clone();
            match std::thread::Builder::new()
                .name("plak-join".to_owned())
                .spawn(move || {
                    let _entered = runtime.as_ref().map(|handle| handle.enter());
                    sessions.terminate_until(id, deadline)
                }) {
                Ok(worker) => workers.push(worker),
                Err(_) => {
                    if let Err(error) = self.terminate_until(id, deadline) {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        let mut panicked = None;
        for worker in workers {
            match worker.join() {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(payload) => {
                    panicked.get_or_insert(payload);
                }
            }
        }
        if let Some(payload) = panicked {
            std::panic::resume_unwind(payload);
        }
        failure.map_or(Ok(()), Err)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn terminate_until(
        &self,
        id: JoinedProcessSessionId,
        deadline: Instant,
    ) -> Result<JoinedProcessStatus, ExecutionBackendError> {
        let session = self.session(id)?;
        let _operation = session.enter_until(deadline)?;
        if !lock(&session.shared).status.is_terminal() {
            lock(&session.stopped_by).get_or_insert(crate::JobStopReason::SessionExit);
        }
        lock(&session.input).take();
        let mut owner = lock(&session.owner);
        if let Some(owner) = owner.as_mut() {
            owner.request_stop();
            if !owner.join_until(deadline)? {
                return Err(cleanup_unresolved_error());
            }
        }
        owner.take();
        drop(owner);
        let status = lock(&session.shared).status;
        if status == JoinedProcessStatus::CleanupUnresolved {
            return Err(recovery_required_error(
                "joined process cleanup remains unresolved",
            ));
        }
        self.retire(id, status);
        Ok(status)
    }
}
