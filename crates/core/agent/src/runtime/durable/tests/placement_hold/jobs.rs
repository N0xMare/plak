use super::*;

#[derive(Default)]
struct ObservedJobHost {
    service: Mutex<Option<plakous_tools::JoinedSessionsPort>>,
    observations: Arc<Mutex<Vec<plakous_tools::JobView>>>,
}

impl plakous_tools::JobHost for ObservedJobHost {
    fn service(&self, _: plakous_model::LineId) -> Option<plakous_tools::JoinedSessionsPort> {
        lock_mutex(&self.service).clone()
    }

    fn attach(
        &self,
        _: plakous_tools::JobOwner,
        fresh: plakous_tools::JoinedSessionsPort,
    ) -> Result<plakous_tools::JoinedSessionsPort, plakous_tools::ExecutionBackendError> {
        let observations = self.observations.clone();
        fresh.observe_jobs(
            move |job| {
                lock_mutex(&observations).push(job);
                true
            },
            || true,
        );
        *lock_mutex(&self.service) = Some(fresh.clone());
        Ok(fresh)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_release_without_a_job_host_stops_jobs() -> TestResult {
    release(Release::Stop).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_release_with_a_job_host_transfers_jobs() -> TestResult {
    release(Release::Transfer).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joined_shutdown_reuses_a_started_job_stop() -> TestResult {
    release(Release::AlreadyStopping).await
}

#[tokio::test]
async fn dropping_agent_with_in_place_runner_job_outside_tokio_does_not_panic() -> TestResult {
    release(Release::DropUnbound).await
}

#[tokio::test]
async fn dropping_bound_agent_off_tokio_stops_runner_job_after_driver_abort() -> TestResult {
    release(Release::DropBound).await
}

enum Release {
    DropBound,
    DropUnbound,
    Stop,
    Transfer,
    AlreadyStopping,
}

async fn release(release: Release) -> TestResult {
    let directory = tempfile::tempdir()?;
    let (services, runner) = placed(directory.path())?;
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            147_000,
            false,
        )
        .with_tool_first(),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::Promoted)?;
    let mut builder = session_update_builder(
        Arc::new(WorkspacePolicy::host(directory.path(), ".")?),
        model,
        registry,
    )?;
    if matches!(release, Release::DropBound | Release::DropUnbound) {
        builder = builder.with_runner_backend(Arc::new((*services.backend()).clone().validated()));
        if matches!(release, Release::DropUnbound) {
            builder = builder.runtime(crate::TokioRuntime::shared());
        }
    } else {
        builder = builder.with_runner_services(services);
    }
    let host = Arc::new(ObservedJobHost::default());
    let retained = matches!(release, Release::Transfer);
    if retained {
        builder = builder.job_host(host.clone());
    }
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions.create("create:runner-release", builder).await?;
    if matches!(release, Release::DropBound | Release::DropUnbound) {
        return drop_outside_tokio(agent, &runner).await;
    }
    agent.prompt("start a job").await?.result().await?;
    let service = lock_mutex(&tool.sessions).clone().ok_or("service")?;
    let port = plakous_tools::JoinedSessionsPort::runner(service.clone());
    port.refresh_jobs()?;
    let before = port.jobs();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].status, plakous_tools::JobStatus::Running);
    if retained {
        // This link has no watch stream: the promotion answer must report
        // custody before the caller can finish its turn and release.
        let observations = lock_mutex(&host.observations);
        assert_eq!(observations.len(), 1, "promotion waited for the job watch");
        assert_eq!(observations[0].session_id, before[0].session_id);
    }
    let already_stopping = matches!(release, Release::AlreadyStopping);
    if already_stopping {
        agent.begin_job_stop();
    }
    agent.shutdown().await?;
    if already_stopping {
        assert_eq!(
            runner.job_stops.load(Ordering::SeqCst),
            1,
            "joined shutdown must use the stop already sent by begin_job_stop"
        );
    }
    port.refresh_jobs()?;
    let after = port.jobs();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].number, before[0].number);
    assert_eq!(after[0].owner_generation, before[0].owner_generation);
    let checkpoint = agent.checkpoint();
    let terminal = &checkpoint.jobs().rows()[0].terminal;
    if retained {
        assert_eq!(after[0].status, plakous_tools::JobStatus::Running);
        assert!(terminal.is_none());
        service.stop_jobs(
            plakous_tools::JobStopReason::User,
            Duration::from_millis(200),
        )?;
    } else {
        assert_eq!(
            after[0].status,
            plakous_tools::JobStatus::Stopped(plakous_tools::JobStopReason::SessionExit)
        );
        assert_eq!(
            terminal.as_ref().ok_or("terminal")?.stopper,
            Some(plakous_tools::JobStopReason::SessionExit)
        );
    }
    Ok(())
}

async fn drop_outside_tokio(agent: Agent, runner: &InProcessRunner) -> TestResult {
    use plakous_tools::{
        JoinedProcessCommand, JoinedProcessStartRequest, JoinedProcessTerminalMode, internal,
    };

    let sessions = &agent.inner.job_sessions;
    assert!(internal::awaits_runner_in_place(sessions));
    let job = internal::start_process_awaited(
        sessions,
        JoinedProcessStartRequest::new(
            JoinedProcessCommand::literal(
                "/bin/sh",
                ["-c".to_owned(), "exec sleep 30".to_owned()],
            )?,
            ".",
            Vec::new(),
            true,
            JoinedProcessTerminalMode::Pipes,
        )?,
        plakous_tools::OperationContext::new(CancellationToken::new()),
        4096,
    )
    .await?;
    internal::promote_awaited(sessions, job).await?;
    assert_eq!(sessions.jobs()[0].status, plakous_tools::JobStatus::Running);
    // Only Drop can stop the job once the driver has lost its completion sender.
    let mut completion = agent.inner.completion.clone();
    agent.abort_driver_for_test();
    assert!(completion.changed().await.is_err());
    assert!(*lock_mutex(&agent.inner.job_release_mode) == crate::runtime::JobReleaseMode::Pending);
    let mut terminal = runner.sessions.job_terminal_changes();
    assert_eq!(
        runner.sessions.jobs()[0].status,
        plakous_tools::JobStatus::Running
    );
    std::thread::spawn(move || drop(agent))
        .join()
        .map_err(|_| "agent drop panicked")?;
    tokio::time::timeout(Duration::from_secs(5), terminal.changed()).await??;
    assert_eq!(
        runner.sessions.jobs()[0].status,
        plakous_tools::JobStatus::Stopped(plakous_tools::JobStopReason::SessionExit)
    );
    Ok(())
}
