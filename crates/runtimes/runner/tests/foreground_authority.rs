//! Foreground calls keep a reconnecting instance, never a lost authority.

#![allow(clippy::unwrap_used, reason = "isolated process fixture")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use plakous_runner::protocol::{Bind, VersionTriple};
use plakous_runner::{ClientWindows, RunnerClient, RunnerIdentity, RunnerLimits, RunnerService};
use plakous_tools::internal::runner::{RunnerBackend, RunnerSessions, runner_environment};
use plakous_tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
    JoinedProcessCommand, JoinedProcessOutputCursor, JoinedProcessStartRequest,
    JoinedProcessTerminalMode, LineOwner, OperationClass, OperationContext, RunnerId,
};
use tokio::task::AbortHandle;

fn version() -> VersionTriple {
    VersionTriple::current("foreground-authority", "test")
}
fn owner(fence: u64) -> LineOwner {
    LineOwner::new(
        "00000000-0000-0000-0000-0000000000a1".parse().unwrap(),
        1,
        "00000000-0000-0000-0000-0000000000b1".parse().unwrap(),
        fence,
    )
}
fn control() -> OperationContext {
    OperationContext::new(plakous_model::CancellationToken::new())
}
fn environment(root: &Path) -> ExecutionEnvironment {
    ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000001".parse().unwrap()),
        root,
        ".",
        ExecutionEnvironmentConfig::default(),
    )
    .unwrap()
}

struct Fixture {
    root: tempfile::TempDir,
    service: RunnerService,
    pids: std::sync::Mutex<Vec<i32>>,
}
impl Fixture {
    fn new(lease: Duration) -> Self {
        Self::with_clock(lease, None)
    }

    fn with_clock(
        lease: Duration,
        lease_clock: Option<Arc<plakous_runner::RunnerLeaseClock>>,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let service = RunnerService::with_options(
            environment(root.path()),
            RunnerIdentity {
                runner_id: RunnerId::new("foreground").unwrap(),
                version: version(),
                boot_id: "boot".into(),
                binary_id: None,
            },
            plakous_runner::RunnerOptions {
                lease_clock,
                limits: RunnerLimits {
                    owner_lease: lease,
                    ..RunnerLimits::default()
                },
                ..plakous_runner::RunnerOptions::default()
            },
        )
        .unwrap();
        Self {
            root,
            service,
            pids: std::sync::Mutex::default(),
        }
    }
    fn marker(&self) -> PathBuf {
        self.root.path().join("foreground.marker")
    }
    fn pid(&self) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(self.marker())
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "the process did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    async fn start(
        &self,
        link: &Link,
    ) -> (Arc<RunnerSessions>, plakous_tools::JoinedProcessSessionId) {
        self.start_call(
            link,
            "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        )
        .await
    }

    async fn start_call(
        &self,
        link: &Link,
        call_id: plakous_model::CallId,
    ) -> (Arc<RunnerSessions>, plakous_tools::JoinedProcessSessionId) {
        let env = runner_environment(
            environment(self.root.path()).descriptor().scope(),
            self.root.path(),
            ".",
            ExecutionEnvironmentConfig::default(),
            link.backend.clone(),
        )
        .unwrap();
        let sessions = Arc::new(RunnerSessions::new(&link.backend, &env, owner(1)));
        let script = format!(
            "echo $$ > '{}'; n=0; while [ ! -f '{}' ]; do [ \"$n\" -lt 3000 ] || exit 1; n=$((n + 1)); sleep 0.01; done",
            self.marker().display(),
            self.root.path().join("release").display()
        );
        let id = sessions
            .start(
                JoinedProcessStartRequest::new(
                    JoinedProcessCommand::literal("/bin/sh", ["-c".into(), script]).unwrap(),
                    ".",
                    Vec::new(),
                    false,
                    JoinedProcessTerminalMode::Pipes,
                )
                .unwrap(),
                control().with_class(OperationClass::EffectCall {
                    call_id,
                    attempt_id: "00000000-0000-0000-0000-000000000002".parse().unwrap(),
                }),
            )
            .await
            .unwrap();
        self.pids.lock().unwrap().push(self.pid());
        (sessions, id)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let marker = self.marker().display().to_string();
        for pid in self.pids.get_mut().unwrap() {
            let Some(pid) = rustix::process::Pid::from_raw(*pid) else {
                continue;
            };
            let command = std::process::Command::new("ps")
                .args(["-o", "command=", "-p", &pid.as_raw_pid().to_string()])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&command.stdout).contains(&marker) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_awake_clock_excludes_suspend_then_expires_once() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let ticks = Arc::new(AtomicU64::new(0));
    let origin = Instant::now();
    let clock = {
        let ticks = ticks.clone();
        Arc::new(move || origin + Duration::from_millis(ticks.load(Ordering::SeqCst)))
    };
    let fixture = Fixture::with_clock(Duration::from_millis(80), Some(clock));
    let mut link = Link::new(&fixture.service, "before").await;
    let (jobs, job) = fixture.start(&link).await;
    let promoted = fixture.pid();
    jobs.promote(job).await.unwrap();
    // Distinct process-start keys; the foreground is never promoted.
    std::fs::remove_file(fixture.marker()).unwrap();
    fixture
        .start_call(
            &link,
            "00000000-0000-0000-0000-000000000003".parse().unwrap(),
        )
        .await;
    let foreground = fixture.pid();
    link.relay.abort();
    link.client.closed().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = fixture.service.is_idle();
    assert!(
        alive(foreground) && alive(promoted),
        "suspend time consumed the awake lease"
    );
    ticks.store(1000, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(foreground) {
        let _ = fixture.service.is_idle();
        assert!(
            Instant::now() < deadline,
            "awake lapse did not stop foreground"
        );
        tokio::task::yield_now().await;
    }
    assert!(alive(promoted), "lease lapse killed a promoted job");
    link.reconnect(&fixture.service).await;
    let lines = link.client.lines().await.unwrap();
    assert!(!lines[0].adopted && !lines[0].foreground);
    let report = link.client.transfer_owner(&owner(1)).await.unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].pid, foreground.cast_unsigned());
    // Receipt cuts before acknowledgement cannot retire the report.
    for _ in 0..2 {
        link.reconnect(&fixture.service).await;
        assert_eq!(link.client.transfer_owner(&owner(1)).await.unwrap(), report);
    }
    link.client
        .acknowledge_stopped_foreground(&owner(1).line().to_string(), &report[0]);
    link.client.lines().await.unwrap();
    link.reconnect(&fixture.service).await;
    assert_eq!(link.client.transfer_owner(&owner(1)).await.unwrap(), []);
    assert_eq!(jobs.jobs().await.unwrap().len(), 1);
    jobs.stop_jobs(plakous_tools::JobStopReason::User, Duration::ZERO)
        .await
        .unwrap();
}

struct Link {
    client: RunnerClient,
    backend: Arc<RunnerBackend>,
    relay: AbortHandle,
}
impl Link {
    async fn new(service: &RunnerService, instance: &str) -> Self {
        Self::with_renewals(service, instance, None).await
    }

    async fn with_renewals(
        service: &RunnerService,
        instance: &str,
        renewals: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    ) -> Self {
        let (stream, relay) = transport(service, renewals);
        let (client, hello) = RunnerClient::connect(
            stream,
            Bind {
                host_id: "home".into(),
                host_instance: instance.into(),
                version: version(),
                inspect: false,
            },
            ClientWindows::default(),
        )
        .await
        .unwrap();
        let backend =
            Arc::new(RunnerBackend::new(hello.descriptor, Arc::new(client.clone())).unwrap());
        Self {
            client,
            backend,
            relay,
        }
    }
    async fn reconnect(&mut self, service: &RunnerService) {
        self.relay.abort();
        let (stream, relay) = transport(service, None);
        self.relay = relay;
        self.client.reconnect(stream).await.unwrap();
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        self.relay.abort();
    }
}
fn transport(
    service: &RunnerService,
    renewals: Option<tokio::sync::mpsc::UnboundedSender<()>>,
) -> (tokio::io::DuplexStream, AbortHandle) {
    let (host, mut from_host) = tokio::io::duplex(65536);
    let (runner, mut from_runner) = tokio::io::duplex(65536);
    let service = service.clone();
    tokio::spawn(async move { service.serve_connection(runner).await });
    let relay = tokio::spawn(async move {
        if let Some(renewals) = renewals {
            use plakous_runner::protocol::{RunnerFrame, frame};
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut reader, mut host) = tokio::io::split(from_host);
            let (mut runner, mut writer) = tokio::io::split(from_runner);
            let replies = async {
                while let Ok(length) = runner.read_u32().await {
                    let mut body = vec![0; length as usize];
                    runner.read_exact(&mut body).await.unwrap();
                    host.write_u32(length).await.unwrap();
                    host.write_all(&body).await.unwrap();
                    if matches!(
                        frame::decode::<RunnerFrame>(&body).unwrap(),
                        RunnerFrame::OwnerLeaseRenewed { renewed: true, .. }
                    ) {
                        let _ = renewals.send(());
                    }
                }
            };
            tokio::select! {
                () = replies => {}
                _ = tokio::io::copy(&mut reader, &mut writer) => {}
            }
        } else {
            let _ = tokio::io::copy_bidirectional(&mut from_host, &mut from_runner).await;
        }
    });
    (host, relay.abort_handle())
}
fn alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_owner_stops_and_reports_foreground_but_preserves_promoted_jobs() {
    for promoted in [false, true] {
        let fixture = Fixture::new(Duration::from_secs(10));
        let before = Link::new(&fixture.service, "before").await;
        let (sessions, id) = fixture.start(&before).await;
        if promoted {
            sessions.promote(id).await.unwrap();
        }
        let after = Link::new(&fixture.service, "after").await;
        let stopped = after.client.transfer_owner(&owner(2)).await.unwrap();
        assert_eq!(stopped.len(), usize::from(!promoted));
        assert_eq!(alive(fixture.pid()), promoted);
        if promoted {
            let env = runner_environment(
                environment(fixture.root.path()).descriptor().scope(),
                fixture.root.path(),
                ".",
                ExecutionEnvironmentConfig::default(),
                after.backend.clone(),
            )
            .unwrap();
            RunnerSessions::new(&after.backend, &env, owner(2))
                .stop_jobs(
                    plakous_tools::JobStopReason::User,
                    Duration::from_millis(200),
                )
                .await
                .unwrap();
        } else {
            assert_eq!(stopped[0].pid, fixture.pid().cast_unsigned());
            assert_eq!(
                stopped[0].call_key,
                "00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002"
            );
            let third = Link::new(&fixture.service, "third").await;
            let repeated = third.client.transfer_owner(&owner(3)).await.unwrap();
            assert_eq!(
                repeated, stopped,
                "a newer owner cannot retire an unacknowledged diagnostic"
            );
            third
                .client
                .acknowledge_stopped_foreground(&owner(3).line().to_string(), &repeated[0]);
            third.client.lines().await.unwrap();
            let fourth = Link::new(&fixture.service, "fourth").await;
            assert_eq!(fourth.client.transfer_owner(&owner(4)).await.unwrap(), []);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_owner_lease_expiry_stops_without_a_successor() {
    let fixture = Fixture::new(Duration::from_millis(80));
    let link = Link::new(&fixture.service, "before").await;
    let _ = fixture.start(&link).await;
    link.relay.abort();
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive(fixture.pid()) {
        let _ = fixture.service.is_idle();
        assert!(
            Instant::now() < deadline,
            "foreground survived its authority's lease"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The next bind itself must notice a lapsed lease even without idle ticks.
    let fixture = Fixture::new(Duration::from_millis(80));
    let mut link = Link::new(&fixture.service, "late-reconnect").await;
    let _ = fixture.start(&link).await;
    link.relay.abort();
    tokio::time::sleep(Duration::from_millis(300)).await;
    link.reconnect(&fixture.service).await;
    let stopped = link.client.transfer_owner(&owner(1)).await.unwrap();
    assert_eq!(stopped.len(), 1);
    assert!(!alive(fixture.pid()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_implicit_transfer_delivers_each_foreground_report_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = Fixture::new(Duration::from_secs(10));
    let before = Link::new(&fixture.service, "before").await;
    fixture.start(&before).await;
    let mut after = Link::new(&fixture.service, "after").await;
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    after.client.report_foreground_with(move |line, stopped| {
        assert_eq!(line, owner(2).line().to_string());
        assert_ne!(stopped.call_key, "");
        assert_ne!(stopped.pid, 0);
        seen.fetch_add(1, Ordering::Relaxed);
    });
    let env = runner_environment(
        environment(fixture.root.path()).descriptor().scope(),
        fixture.root.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
        after.backend.clone(),
    )
    .unwrap();
    RunnerSessions::new(&after.backend, &env, owner(2))
        .jobs()
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(after.client.transfer_owner(&owner(2)).await.unwrap(), []);
    after.reconnect(&fixture.service).await;
    assert_eq!(after.client.transfer_owner(&owner(2)).await.unwrap(), []);
    after.client.lines().await.unwrap();
    let third = Link::new(&fixture.service, "third").await;
    assert_eq!(third.client.transfer_owner(&owner(3)).await.unwrap(), []);
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert!(!alive(fixture.pid()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_blip_within_the_lease_preserves_the_foreground_call() {
    let fixture = Fixture::new(Duration::from_secs(10));
    let mut link = Link::new(&fixture.service, "same-instance").await;
    let (sessions, id) = fixture.start(&link).await;
    let poll = sessions.poll_from(
        id,
        JoinedProcessOutputCursor::new(0),
        8192,
        64,
        Duration::from_secs(5),
        control(),
    );
    tokio::pin!(poll);
    std::future::poll_fn(|cx| {
        assert!(poll.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    link.reconnect(&fixture.service).await;
    assert!(alive(fixture.pid()));
    std::fs::write(fixture.root.path().join("release"), b"done").unwrap();
    assert_eq!(
        poll.await.unwrap().status(),
        plakous_tools::JoinedProcessStatus::Exited(Some(0))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_link_renews_foreground_until_the_runner_clock_exhausts_the_lease() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let ticks = Arc::new(AtomicU64::new(0));
    let origin = Instant::now();
    let clock = {
        let ticks = ticks.clone();
        Arc::new(move || origin + Duration::from_millis(ticks.load(Ordering::SeqCst)))
    };
    let lease = Duration::from_millis(300);
    let fixture = Fixture::with_clock(lease, Some(clock));
    let (renewals, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let link = Link::with_renewals(&fixture.service, "holder", Some(renewals)).await;
    let (jobs, job) = fixture.start(&link).await;
    let promoted = fixture.pid();
    jobs.promote(job).await.unwrap();
    std::fs::remove_file(fixture.marker()).unwrap();
    fixture
        .start_call(
            &link,
            "00000000-0000-0000-0000-000000000003".parse().unwrap(),
        )
        .await;
    let foreground = fixture.pid();

    for renewal in 1..=12 {
        ticks.store(renewal * 100, Ordering::SeqCst);
        while observed.try_recv().is_ok() {}
        // At most one grant can still be in flight from before this step.
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), observed.recv())
                .await
                .unwrap()
                .unwrap();
        }
        let lines = link.client.lines().await.unwrap();
        assert!(
            lines[0].adopted && lines[0].foreground,
            "renewal keeps foreground authority"
        );
    }
    // Advance just the runner's lease clock. The connected host has not
    // sent another renewal; subsequent renewal must refuse instead of reviving it.
    ticks.store(1_600, Ordering::SeqCst);
    assert!(!link.client.lines().await.unwrap()[0].adopted);
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(foreground) {
        assert!(
            Instant::now() < deadline,
            "the orphaned foreground survived"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(link.client.is_connected());
    assert!(alive(promoted));
    let reports = loop {
        let reports = link.client.transfer_owner(&owner(1)).await.unwrap();
        if !reports.is_empty() {
            break reports;
        }
        assert!(
            Instant::now() < deadline,
            "the rejected renewal did not invalidate the transfer cache"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(reports[0].pid, foreground.cast_unsigned());
    assert_eq!(jobs.jobs().await.unwrap().len(), 1);
    jobs.stop_jobs(plakous_tools::JobStopReason::User, Duration::ZERO)
        .await
        .unwrap();
}
