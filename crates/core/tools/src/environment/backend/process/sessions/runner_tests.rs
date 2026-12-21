//! The arm's async entries, awaited in place against a runner served in
//! process: what a wasm32 host, which cannot block, drives.

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use plakous_model::{AttemptId, BranchId, CallId, CancellationToken, LineId, RunId};
use tokio::io::AsyncBufReadExt as _;

use crate::environment::runner::{
    RunnerBackend, RunnerCall, RunnerCallFuture, RunnerFailure, RunnerLink, RunnerVerbFamily,
    ServeFailure, adopt_runner_process_sessions, job_capacity, line_sessions, runner_descriptor,
    runner_environment_validated, serve, serve_probe, serve_sessions,
};
use crate::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
    JoinedProcessCommand, JoinedProcessInputDisposition, JoinedProcessOutputCursor,
    JoinedProcessSessions, JoinedProcessStartRequest, JoinedProcessStatus,
    JoinedProcessTerminalMode, LineOwner, OperationClass, OperationContext, RunnerId,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The runner side in process: every call is served by `serve_sessions`,
/// `serve` or `serve_probe`, and counted. A call sent from any thread but
/// `host` is counted as sent from elsewhere.
struct Loopback {
    environment: ExecutionEnvironment,
    sessions: JoinedProcessSessions,
    host: std::thread::ThreadId,
    calls: AtomicUsize,
    probes: AtomicUsize,
    elsewhere: AtomicUsize,
    legacy_poll: AtomicBool,
}

impl RunnerLink for Loopback {
    fn open(&self, _: RunnerCall) -> crate::environment::runner::RunnerOpenFuture {
        Box::pin(std::future::pending())
    }

    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if std::thread::current().id() != self.host {
            self.elsewhere.fetch_add(1, Ordering::SeqCst);
        }
        let control = OperationContext::new(call.cancellation().clone());
        let mut payload = call.payload().clone();
        if self.legacy_poll.load(Ordering::SeqCst) && payload.get("cursor").is_some() {
            if payload.get("tail").is_some() {
                // Exercise protocol 11's strict unknown-field refusal.
                payload["unknown_to_v11"] = true.into();
            } else {
                // Split even the final two bytes across cursor pages.
                payload["max_bytes"] = 1.into();
            }
        }
        let served = match call.verb().family() {
            RunnerVerbFamily::Probe => {
                self.probes.fetch_add(1, Ordering::SeqCst);
                serve_probe(call.payload().clone(), &|_| true)
            }
            RunnerVerbFamily::Environment => serve(
                &self.environment,
                call.verb().as_str(),
                call.payload().clone(),
                control,
            ),
            RunnerVerbFamily::Sessions => serve_sessions(
                &self.environment,
                &self.sessions,
                "instance",
                call.verb().as_str(),
                payload,
                control,
            ),
            _ => return Box::pin(std::future::ready(Err(RunnerFailure::Unsupported))),
        };
        Box::pin(async move {
            served.await.map_err(|failure| match failure {
                ServeFailure::Backend { error, .. } => RunnerFailure::Backend(error),
                ServeFailure::Unsupported => RunnerFailure::Unsupported,
            })
        })
    }
}

fn scope() -> TestResult<ExecutionEnvironmentScope> {
    Ok(ExecutionEnvironmentScope::Run(RunId::from_str(
        "00000000-0000-0000-0000-0000000005a1",
    )?))
}

fn owner() -> TestResult<LineOwner> {
    Ok(LineOwner::new(
        LineId::from_str("00000000-0000-0000-0000-0000000005b1")?,
        1,
        BranchId::from_str("00000000-0000-0000-0000-0000000005c1")?,
        1,
    ))
}

fn call_control() -> TestResult<OperationContext> {
    Ok(OperationContext::new(CancellationToken::new())
        .with_owner(owner()?)
        .with_class(OperationClass::EffectCall {
            call_id: CallId::from_str("00000000-0000-0000-0000-0000000005d1")?,
            attempt_id: AttemptId::from_str("00000000-0000-0000-0000-0000000005e1")?,
        }))
}

/// A shell script whose stdin stays open for later writes.
fn shell(script: &str) -> TestResult<JoinedProcessStartRequest> {
    Ok(JoinedProcessStartRequest::new(
        JoinedProcessCommand::literal("/bin/sh", ["-c".to_owned(), script.to_owned()])?,
        ".",
        Vec::new(),
        true,
        JoinedProcessTerminalMode::Pipes,
    )?)
}

/// Everything the session printed, read from its first byte, once it ended.
async fn output_once_ended(
    sessions: &JoinedProcessSessions,
    id: crate::JoinedProcessSessionId,
    control: &OperationContext,
) -> TestResult<(String, JoinedProcessStatus)> {
    for _ in 0..500 {
        let polled = sessions
            .poll_from_async(id, JoinedProcessOutputCursor::new(0), 4096, 64, control)
            .await?;
        if polled.status().is_terminal() && !polled.more_output() {
            let mut bytes = Vec::new();
            for record in polled.records() {
                bytes.extend_from_slice(record.bytes());
            }
            return Ok((String::from_utf8(bytes)?, polled.status()));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err("the process did not end".into())
}

/// Every runner call is sent from the test's own thread: each entry awaits
/// the runner in place, as a wasm32 host must, rather than waiting for it on
/// a thread of its own as the native synchronous calls do.
#[tokio::test(flavor = "current_thread")]
async fn async_entries_run_a_runner_session_end_to_end_without_blocking() -> TestResult {
    let root = tempfile::tempdir()?;
    let runner_side = ExecutionEnvironment::host(
        scope()?,
        root.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    let runner = Arc::new(Loopback {
        sessions: line_sessions(&runner_side, &job_capacity(8))?,
        environment: runner_side.clone(),
        host: std::thread::current().id(),
        calls: AtomicUsize::new(0),
        probes: AtomicUsize::new(0),
        elsewhere: AtomicUsize::new(0),
        legacy_poll: AtomicBool::new(false),
    });
    let descriptor = runner_descriptor(&runner_side, RunnerId::new("loopback")?)?;
    let link: Arc<dyn RunnerLink> = runner.clone();
    let environment = runner_environment_validated(
        scope()?,
        runner_side.root(),
        runner_side.cwd(),
        ExecutionEnvironmentConfig::default(),
        Arc::new(RunnerBackend::new(descriptor, link)?),
    )?
    .with_line_owner(owner()?);
    // The paths were validated by the runner: construction sends nothing, and
    // the live check compares them without the runner's probe.
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    assert!(environment.is_remote());
    environment
        .verify_descriptor_async(environment.descriptor())
        .await?;
    assert_eq!(runner.probes.load(Ordering::SeqCst), 0);

    let sessions = adopt_runner_process_sessions(&environment, &tokio::runtime::Handle::current())?;
    let control = call_control()?;

    // A foreground process reads its input and ends: start, write, poll and
    // join each reach the runner's own session.
    let id = sessions
        .start_with_output_limit_async(
            shell("printf ready; read line; printf ' got:%s' \"$line\"")?,
            control.clone(),
            4096,
        )
        .await?;
    sessions
        .write_stdin_async(id, b"hi\n", JoinedProcessInputDisposition::Close)
        .await?;
    // Tail must be the first observation of exit: a cursor read would join
    // the owner and mask a missing join on the tail path.
    let local = runner.sessions.session(id)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !sessions
            .poll_tail_async(id, 2, 1, &control)
            .await?
            .status()
            .is_terminal()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        TestResult::Ok(())
    })
    .await??;
    assert!(sessions.is_drained());
    assert!(local.owner.lock().map_err(|_| "owner lock")?.is_none());
    let (output, status) = output_once_ended(&sessions, id, &control).await?;
    assert_eq!(output, "ready got:hi");
    // A contended session must yield the executor before its lock is released.
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, done) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let Ok(_operation) = local.enter() else {
            return false;
        };
        let _ = locked.send(());
        done.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    ready.await?;
    tokio::select! {
        biased;
        _ = sessions.poll_from_async(id, JoinedProcessOutputCursor::new(0), 1, 1, &control) => return Err("poll blocked executor".into()),
        () = std::future::ready(()) => release.send(())?,
    }
    assert!(holder.join().map_err(|_| "lock holder panicked")?);
    let tail = sessions.poll_tail_async(id, 2, 1, &control).await?;
    assert_eq!(tail.records()[0].bytes().as_ref(), b"hi");
    assert_eq!(tail.skipped_bytes(), 10);
    assert!(!tail.more_output());
    runner.legacy_poll.store(true, Ordering::SeqCst);
    let legacy = sessions.poll_tail_async(id, 2, 1, &control).await?;
    assert_eq!(legacy.records()[0].bytes().as_ref(), b"hi");
    assert_eq!(legacy.next_cursor().get(), 12);
    assert_eq!(legacy.skipped_bytes(), 10);
    assert!(!legacy.more_output());
    assert_eq!(legacy, tail);
    let cancelled = call_control()?;
    cancelled.cancellation().cancel();
    let before = runner.calls.load(Ordering::SeqCst);
    let error = sessions
        .poll_tail_async(id, 2, 1, &cancelled)
        .await
        .err()
        .ok_or("cancelled tail succeeded")?;
    assert_eq!(error.kind(), crate::ExecutionBackendErrorKind::Cancelled);
    assert!(
        runner.calls.load(Ordering::SeqCst) <= before + 1,
        "a cancelled fallback fetched cursor pages"
    );
    runner.legacy_poll.store(false, Ordering::SeqCst);
    assert_eq!(status, JoinedProcessStatus::Exited(Some(0)));
    assert_eq!(
        sessions.join_async(id, &control).await?,
        JoinedProcessStatus::Exited(Some(0))
    );
    assert!(sessions.joined_terminal_status(id).is_some());
    assert!(!sessions.is_promoted(id));

    // A still-running process is promoted to a job, then stopped: its end
    // reaches the service's terminal notices once the jobs are read.
    let job = sessions
        .start_with_output_limit_async(
            shell("printf started; exec sleep 30")?,
            control.clone(),
            4096,
        )
        .await?;
    let generation = sessions.job_terminal_generation();
    sessions.promote_async(job).await?;
    assert!(sessions.is_promoted(job));
    let encoded = plakous_model::hex_lower(&job.runtime_bytes());
    for (verb, session) in [("process.stop", None), ("jobs.stop", Some(encoded))] {
        let payload = serde_json::json!({"session": session, "reason":"model", "grace_ms": 100});
        assert!(matches!(
            serve_sessions(
                &runner_side,
                &runner.sessions,
                "instance",
                verb,
                payload,
                control.clone()
            )
            .await,
            Err(ServeFailure::Backend { .. })
        ));
    }
    assert!(runner.sessions.joined_terminal_status(job).is_none());
    let number = JoinedProcessSessions::job_number(job);
    assert!(
        sessions
            .jobs()
            .iter()
            .any(|view| view.number == number && view.status == crate::JobStatus::Running)
    );
    let stopped = sessions
        .stop_with_grace_async(job, crate::JobStopReason::Model, Duration::from_millis(200))
        .await?;
    assert_eq!(stopped, JoinedProcessStatus::Terminated);
    sessions.refresh_runner_jobs_async().await?;
    assert_eq!(
        sessions.terminal_jobs_since(generation),
        vec![format!("p{number}")]
    );
    assert!(runner.calls.load(Ordering::SeqCst) > 0);
    assert_eq!(runner.elsewhere.load(Ordering::SeqCst), 0);
    // Synchronous callers sharing the service must consume disjoint bytes.
    let start = std::sync::Barrier::new(2);
    let read = || {
        start.wait();
        sessions.poll(id, 3, 4).map(|poll| {
            poll.records()
                .iter()
                .flat_map(|record| record.bytes().iter().copied())
                .collect::<Vec<_>>()
        })
    };
    let (one, two) = std::thread::scope(|scope| {
        let other = scope.spawn(read);
        (read(), other.join())
    });
    let mut bytes = [one?, two.map_err(|_| "poll panicked")??];
    bytes.sort();
    assert_eq!(bytes, [b"dy ".to_vec(), b"rea".to_vec()]);
    let tail = sessions.poll_tail(id, 2, 1, None)?;
    assert_eq!(tail.records()[0].bytes().as_ref(), b"hi");
    assert_eq!(tail.skipped_bytes(), 10);
    Ok(())
}

/// A reopened owner's durable row of a job its runner still runs stays the
/// runner's job once the jobs are read first, as a reopen does by awaiting
/// them: its polls and stop reach the runner. Restored against a mirror
/// nothing has read, as a wasm32 host's synchronous read leaves it, the row
/// became a local snapshot that never reached the runner again.
#[tokio::test(flavor = "current_thread")]
async fn a_restore_after_an_awaited_job_read_keeps_a_live_job_on_the_runner() -> TestResult {
    let root = tempfile::tempdir()?;
    let runner_side = ExecutionEnvironment::host(
        scope()?,
        root.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    let runner = Arc::new(Loopback {
        sessions: line_sessions(&runner_side, &job_capacity(8))?,
        environment: runner_side.clone(),
        host: std::thread::current().id(),
        calls: AtomicUsize::new(0),
        probes: AtomicUsize::new(0),
        elsewhere: AtomicUsize::new(0),
        legacy_poll: AtomicBool::new(false),
    });
    let service = || -> TestResult<JoinedProcessSessions> {
        let link: Arc<dyn RunnerLink> = runner.clone();
        let environment = runner_environment_validated(
            scope()?,
            runner_side.root(),
            runner_side.cwd(),
            ExecutionEnvironmentConfig::default(),
            Arc::new(RunnerBackend::new(
                runner_descriptor(&runner_side, RunnerId::new("loopback")?)?,
                link,
            )?),
        )?
        .with_line_owner(owner()?);
        Ok(adopt_runner_process_sessions(
            &environment,
            &tokio::runtime::Handle::current(),
        )?)
    };
    let control = call_control()?;

    // The earlier host process started and promoted the job.
    let earlier = service()?;
    let job = earlier
        .start_with_output_limit_async(
            shell("printf started; exec sleep 30")?,
            control.clone(),
            4096,
        )
        .await?;
    // The job printed before the earlier process went away. A poll does not
    // wait, so the reopened owner's poll must return exactly this; the wait
    // reads the runner's own session, never the restored path under test.
    let mut printed = runner.sessions.session_changes(job)?;
    while runner
        .sessions
        .poll_from(job, JoinedProcessOutputCursor::new(0), 64, 8)?
        .records()
        .is_empty()
    {
        printed.changed().await?;
    }
    earlier.promote_async(job).await?;
    let rows = earlier.jobs();
    assert_eq!(rows.len(), 1);
    let handle = Arc::downgrade(earlier.runner_sessions().ok_or("runner")?);
    drop(earlier);
    tokio::task::yield_now().await;
    assert!(handle.upgrade().is_none());

    // Elapsed time alone must not produce another frame, and an idle
    // producer must release its service as soon as the reader goes.
    let owners = Arc::strong_count(&runner.sessions.inner);
    let mut frames = tokio::io::BufReader::new(crate::environment::runner::serve_jobs_watch(
        &runner.sessions,
        "instance",
    ))
    .lines();
    assert!(frames.next_line().await?.is_some());
    assert!(
        tokio::time::timeout(Duration::from_millis(250), frames.next_line())
            .await
            .is_err()
    );
    drop(frames);
    tokio::time::timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&runner.sessions.inner) > owners {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    // Restored against an unread mirror, the row is a local snapshot under
    // the runner's identity: neither its polls nor its stops reach the runner.
    let unread = service()?;
    unread.restore_job_terminals(&rows);
    unread.settle_runner_jobs();
    assert!(unread.runner_for(job).is_none());
    assert!(unread.poll_tail_async(job, 64, 8, &control).await.is_err());
    assert!(
        unread
            .stop_with_grace_async(job, crate::JobStopReason::Model, Duration::from_millis(200))
            .await
            .is_err()
    );

    // Read first, the row stays the runner's live job.
    let reopened = service()?;
    reopened.refresh_runner_jobs_async().await?;
    reopened.restore_job_terminals(&rows);
    reopened.settle_runner_jobs();
    assert!(reopened.runner_for(job).is_some());
    let generation = reopened.job_terminal_generation();
    let polled = reopened.poll_tail_async(job, 64, 8, &control).await?;
    assert_eq!(polled.status(), JoinedProcessStatus::Running);
    assert_eq!(
        polled
            .records()
            .first()
            .map(|record| record.bytes().to_vec()),
        Some(b"started".to_vec())
    );
    let stopped = reopened
        .stop_with_grace_async(job, crate::JobStopReason::Model, Duration::from_millis(200))
        .await?;
    assert_eq!(stopped, JoinedProcessStatus::Terminated);
    assert_eq!(
        runner.sessions.joined_terminal_status(job),
        Some(JoinedProcessStatus::Terminated)
    );
    reopened.refresh_runner_jobs_async().await?;
    assert_eq!(
        reopened.terminal_jobs_since(generation),
        vec![format!("p{}", JoinedProcessSessions::job_number(job))]
    );
    assert_eq!(runner.elsewhere.load(Ordering::SeqCst), 0);
    Ok(())
}
