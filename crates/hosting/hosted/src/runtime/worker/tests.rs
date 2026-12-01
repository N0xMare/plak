use super::*;

#[test]
fn resident_admission_leaves_half_the_blocking_pool_free_and_refuses_the_next_open() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let workers = SharedSessionWorkers::new(runtime.handle().clone());
    // Hold all resident slots without starting hundreds of test threads.
    let reserved = workers
        .resident
        .try_acquire_many(u32::try_from(SharedSessionWorkers::BLOCKING_THREADS / 2).unwrap())
        .unwrap();
    let start = || HostWorkerHandle::spawn_task(&workers, |_| async { Ok(Ok(())) });
    let refused = start().unwrap_err();
    assert!(matches!(
        refused.wire_refusal(),
        Some(plakous_host_protocol::wire::RequestRefusal::SessionUnavailable { detail })
            if detail.contains("retry after a session becomes dormant")
    ));
    drop(reserved);
    assert_eq!(
        start().unwrap().join().unwrap().unwrap(),
        HostQuitOutcome::Clean
    );
}

#[test]
fn escalation_is_available_before_cleanup_finishes_and_clean_completion_stays_clean() {
    let clean = HostWorkerHandle::spawn(|| Ok(()));
    assert_eq!(clean.join().unwrap().unwrap(), HostQuitOutcome::Clean);
    let (selected, selection) = std::sync::mpsc::channel();
    let (release, cleanup) = std::sync::mpsc::channel();
    let worker = HostWorkerHandle::spawn_with_receipt(move |receipt| {
        receipt.escalate();
        selected.send(()).unwrap();
        cleanup.recv().unwrap();
        Ok(())
    });
    selection.recv().unwrap();
    assert!(!worker.is_finished());
    assert_eq!(worker.quit_outcome(), HostQuitOutcome::Escalated);
    release.send(()).unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), HostQuitOutcome::Escalated);
}

#[test]
fn a_panicked_shared_worker_settles_without_stopping_its_peer() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let async_thread = runtime
        .block_on(runtime.spawn(async { thread::current().id() }))
        .unwrap();
    let workers = SharedSessionWorkers::new(runtime.handle().clone());
    let (started, ready) = std::sync::mpsc::sync_channel(1);
    let (resume, parked) = tokio::sync::oneshot::channel();
    let peer = HostWorkerHandle::spawn_task(&workers, move |receipt| async move {
        Ok(run_session_task(async move {
            assert_ne!(thread::current().id(), async_thread);
            assert!(SharedSessionWorkers::is_running_session());
            started.send(()).unwrap();
            parked.await.unwrap();
            receipt.escalate();
            Ok(())
        })
        .await
        .unwrap())
    })
    .unwrap();
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let failed = HostWorkerHandle::spawn_task(&workers, |_| async {
        run_session_task(async { std::panic::resume_unwind(Box::new("test panic")) })
            .await
            .map_err(JoinError::into_panic)
    })
    .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !failed.is_finished() {
        assert!(std::time::Instant::now() < until);
        thread::yield_now();
    }
    assert_eq!(
        failed.join().unwrap_err().downcast_ref::<&str>(),
        Some(&"test panic")
    );
    assert!(!peer.is_finished());
    resume.send(()).unwrap();
    assert_eq!(peer.join().unwrap().unwrap(), HostQuitOutcome::Escalated);
    workers.close();
}
