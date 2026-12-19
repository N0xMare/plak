#![allow(clippy::unwrap_used, reason = "isolated native job-ack fixture")]

use super::*;
use plakous_tools::{JobStatus, JoinedProcessOutputCursor};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_job_ack_keeps_running_and_consumes_terminal_once() {
    use plakous_tools::{
        JoinedProcessCommand, JoinedProcessInputDisposition, JoinedProcessStartRequest,
        JoinedProcessTerminalMode,
    };
    let root = tempfile::tempdir().unwrap();
    let (service, link, port, owner) = port(root.path()).await;
    let control =
        OperationContext::new(CancellationToken::new()).with_class(OperationClass::EffectCall {
            call_id: "00000000-0000-0000-0000-000000000002".parse().unwrap(),
            attempt_id: "00000000-0000-0000-0000-000000000003".parse().unwrap(),
        });
    let request = JoinedProcessStartRequest::new(
        JoinedProcessCommand::literal(test_program("cat"), Vec::<String>::new()).unwrap(),
        ".",
        Vec::new(),
        true,
        JoinedProcessTerminalMode::Pipes,
    )
    .unwrap();
    let process = port.start(request, control.clone()).await.unwrap();
    port.promote(process).await.unwrap();
    let number = JoinedProcessSessions::job_number(process);
    let running_ack = port.acknowledge_jobs(vec![number]).await;
    let running = port.jobs().await.unwrap()[0].status;
    port.write_stdin(
        process,
        b"kept",
        JoinedProcessInputDisposition::Close,
        control,
    )
    .await
    .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let output = port
            .poll_from(
                process,
                JoinedProcessOutputCursor::new(0),
                1024,
                8,
                Duration::from_millis(20),
                OperationContext::new(CancellationToken::new()),
            )
            .await
            .unwrap();
        if output.status().is_terminal() {
            break;
        }
        assert!(Instant::now() < until);
    }
    port.acknowledge_jobs(vec![number]).await.unwrap();
    let actual = lock(&service.inner.lines)
        .get(&("home".into(), owner.line().to_string()))
        .unwrap()
        .0
        .clone();
    assert!(!actual.has_unreported_terminal_job());
    assert_eq!(port.cached_jobs(), Vec::new());
    port.acknowledge_jobs(vec![number]).await.unwrap();
    // Ack consumes the notice immediately. Inventory keeps the terminal
    // until the job monitor has joined its owner, even after the last poll.
    while actual.active_session_ids().contains(&process) {
        assert!(
            Instant::now() < until,
            "the job monitor did not retire the owner"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(port.jobs().await.unwrap(), Vec::new());
    link.sever();
    service.shutdown().await;
    assert!(running_ack.is_err());
    assert_eq!(running, JobStatus::Running);
    assert!(!actual.has_unreported_terminal_job());
    assert_eq!(
        plakous_tools::internal::next_job_number(&actual),
        number + 1
    );
}

pub(crate) async fn port(
    root: &Path,
) -> (
    RunnerService,
    crate::Loopback,
    plakous_tools::internal::runner::RunnerSessions,
    plakous_tools::LineOwner,
) {
    use plakous_tools::internal::runner::{RunnerSessions, runner_environment};
    use plakous_tools::{
        ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentLimits,
        ExecutionEnvironmentScope, RunnerId,
    };
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse().unwrap());
    let limits = ExecutionEnvironmentLimits::new(
        1024 * 1024,
        1024 * 1024,
        2 * 1024 * 1024,
        1024 * 1024,
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .unwrap()
    .with_session_duration(Duration::from_secs(30))
    .unwrap();
    let config = ExecutionEnvironmentConfig::new(limits);
    let environment = ExecutionEnvironment::host(scope, root, ".", config.clone()).unwrap();
    let version = VersionTriple::current("ack-fixture", "test");
    let service = RunnerService::new(
        environment,
        RunnerIdentity {
            runner_id: RunnerId::new("ack").unwrap(),
            version: version.clone(),
            boot_id: "boot".into(),
            binary_id: None,
        },
    )
    .unwrap();
    let link = crate::Loopback::join(
        service.clone(),
        Bind {
            host_id: "home".into(),
            host_instance: "first".into(),
            version,
            inspect: false,
        },
        crate::ClientWindows::default(),
    )
    .await
    .unwrap();
    let backend = link.backend();
    let environment = runner_environment(scope, root, ".", config, backend.clone()).unwrap();
    let owner = plakous_tools::LineOwner::new(
        "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
        1,
        "00000000-0000-0000-0000-0000000000b1".parse().unwrap(),
        1,
    );
    let port = RunnerSessions::new(&backend, &environment, owner);
    (service, link, port, owner)
}

/// An exited job whose terminal its host has not read keeps the daemon from
/// idling after the host has gone; the host's ack lets it idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_job_terminal_keeps_the_daemon_from_idling() {
    use plakous_tools::{
        JoinedProcessCommand, JoinedProcessInputDisposition, JoinedProcessStartRequest,
        JoinedProcessTerminalMode,
    };
    let root = tempfile::tempdir().unwrap();
    let (service, link, port, owner) = port(root.path()).await;
    let control =
        OperationContext::new(CancellationToken::new()).with_class(OperationClass::EffectCall {
            call_id: "00000000-0000-0000-0000-000000000004".parse().unwrap(),
            attempt_id: "00000000-0000-0000-0000-000000000005".parse().unwrap(),
        });
    let request = JoinedProcessStartRequest::new(
        JoinedProcessCommand::literal(test_program("cat"), Vec::<String>::new()).unwrap(),
        ".",
        Vec::new(),
        true,
        JoinedProcessTerminalMode::Pipes,
    )
    .unwrap();
    let process = port.start(request, control.clone()).await.unwrap();
    port.promote(process).await.unwrap();
    let number = JoinedProcessSessions::job_number(process);
    port.write_stdin(process, b"", JoinedProcessInputDisposition::Close, control)
        .await
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !matches!(port.jobs().await.unwrap()[..], [ref job] if job.status != JobStatus::Running) {
        assert!(Instant::now() < until, "the job did not exit");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    link.sever();
    // Every other hold ends: the severed link, its answers and the process.
    let settled = Instant::now() + Duration::from_secs(2);
    while Instant::now() < settled {
        assert!(
            !service.is_idle(),
            "an unread job terminal let the daemon idle"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let link = crate::Loopback::join(
        service.clone(),
        Bind {
            host_id: "home".into(),
            host_instance: "first".into(),
            version: service.hello().version.clone(),
            inspect: false,
        },
        crate::ClientWindows::default(),
    )
    .await
    .unwrap();
    let returned = plakous_tools::internal::runner::RunnerSessions::new(
        &link.backend(),
        &plakous_tools::internal::runner::runner_environment(
            plakous_tools::ExecutionEnvironmentScope::Run(
                "00000000-0000-0000-0000-000000000001".parse().unwrap(),
            ),
            root.path(),
            ".",
            plakous_tools::ExecutionEnvironmentConfig::default(),
            link.backend(),
        )
        .unwrap(),
        owner,
    );
    returned.acknowledge_jobs(vec![number]).await.unwrap();
    // The runner takes frames in order: once this read is answered, it has
    // the host's Ack of the answer above, which a sever could otherwise lose.
    assert_eq!(returned.jobs().await.unwrap(), Vec::new());
    link.sever();
    let until = Instant::now() + Duration::from_secs(5);
    while !service.is_idle() {
        assert!(
            Instant::now() < until,
            "an acknowledged terminal held the daemon"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    service.shutdown().await;
}
