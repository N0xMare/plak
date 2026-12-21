use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;

use tokio::sync::watch;

use super::*;

#[test]
fn an_old_watch_cannot_lose_a_new_promotion_or_revive_an_exit()
-> Result<(), Box<dyn std::error::Error>> {
    let mut mirror = Mirror::default();
    let prior = BTreeSet::new();
    let mut job = JobView {
        number: 1,
        command: "true".into(),
        started_at: plakous_model::Timestamp::new(10, 0)?,
        owner: "line".into(),
        elapsed: Duration::ZERO,
        status: JobStatus::Running,
        output: String::new(),
        session_id: 1_u128.to_be_bytes(),
        owner_generation: 1,
    };
    mirror.snapshot("one", vec![job.clone()], &prior);
    mirror.snapshot("one", vec![], &prior);
    assert_eq!(mirror.jobs(), [job.clone()]);
    let running = job.clone();
    job.status = JobStatus::Exited(Some(3));
    mirror.snapshot("one", vec![job.clone()], &prior);
    mirror.snapshot("two", vec![running.clone()], &prior);
    mirror.snapshot("one", vec![running], &prior);
    assert_eq!(mirror.jobs(), [job]);
    Ok(())
}

fn snapshot(status: JoinedProcessStatus) -> JoinedProcessCursorPollResult {
    JoinedProcessCursorPollResult {
        records: Arc::from([]),
        status,
        next_cursor: JoinedProcessOutputCursor::new(0),
        more_output: false,
        skipped_bytes: 0,
    }
}

async fn pending<T>(mut future: std::pin::Pin<&mut impl Future<Output = T>>) {
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_silent_poll_reads_once_then_waits_for_its_deadline() -> Result<(), ExecutionBackendError>
{
    let (_changes, rx) = watch::channel(0);
    let control = OperationContext::new(CancellationToken::new());
    let reads = Cell::new(0);
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut result = pin!(poll_on_change(rx, deadline, &control, || async {
        reads.set(reads.get() + 1);
        Ok(snapshot(JoinedProcessStatus::Running))
    }));
    pending(result.as_mut()).await;
    for _ in 0..3 {
        tokio::time::advance(Duration::from_millis(250)).await;
        pending(result.as_mut()).await;
        assert_eq!(reads.get(), 1);
    }
    assert_eq!(result.await?.status(), JoinedProcessStatus::Running);
    assert_eq!(Instant::now(), deadline);
    assert_eq!(reads.get(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn terminal_notification_during_the_first_read_is_not_lost()
-> Result<(), ExecutionBackendError> {
    let (changes, rx) = watch::channel(0);
    let control = OperationContext::new(CancellationToken::new());
    let now = Instant::now();
    let first = Cell::new(true);
    let result = poll_on_change(rx, now + Duration::from_secs(30), &control, || async {
        if first.take() {
            changes.send_replace(1);
            Ok(snapshot(JoinedProcessStatus::Running))
        } else {
            Ok(snapshot(JoinedProcessStatus::Exited(Some(0))))
        }
    })
    .await?;
    assert_eq!(result.status(), JoinedProcessStatus::Exited(Some(0)));
    assert_eq!(Instant::now(), now);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_waiting_poll_answers_notice_and_cancellation_without_a_timer()
-> Result<(), ExecutionBackendError> {
    for notice in [true, false] {
        let (_changes, rx) = watch::channel(0);
        let (preempt, signal) = watch::channel(ToolPreempt::None);
        let control = OperationContext::new(CancellationToken::new()).with_preempt(signal);
        let now = Instant::now();
        let mut result = pin!(poll_on_change(
            rx,
            now + Duration::from_secs(30),
            &control,
            || async { Ok(snapshot(JoinedProcessStatus::Running)) },
        ));
        pending(result.as_mut()).await;
        if notice {
            preempt.send_replace(ToolPreempt::Notice(true));
        } else {
            control.cancellation().cancel();
        }
        assert_eq!(result.await?.status(), JoinedProcessStatus::Running);
        assert_eq!(Instant::now(), now);
    }
    Ok(())
}
