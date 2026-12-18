use std::time::Duration;

use plakous_tools::{ToolOutcome, ToolRuntimeError, ToolRuntimeErrorKind};

use super::ExecutorToolTaskOwner;

fn pending() -> super::ToolTaskFuture {
    Box::pin(std::future::pending())
}

#[tokio::test]
async fn the_joiner_takes_the_executor_value_without_copying() -> Result<(), ToolRuntimeError> {
    use plakous_tools::{ExecutionValue, ProcessValue};
    let output = "executor payload".repeat(100);
    let pointer = output.as_ptr();
    let owner = ExecutorToolTaskOwner::default();
    let mut outcome = owner
        .spawn(Box::pin(async move {
            ToolOutcome::success_text("same text")?.with_value(ExecutionValue::Process(
                ProcessValue {
                    job_id: 1,
                    omitted_bytes: 0,
                    status: "exited".into(),
                    exit_code: Some(0),
                    session_id: None,
                    output,
                    truncated: false,
                    full_output: None,
                    program: None,
                },
            ))
        }))?
        .await?;
    let Some(ExecutionValue::Process(value)) = outcome.take_value() else {
        panic!("the joiner lost the value");
    };
    assert_eq!(value.output.as_ptr(), pointer);
    Ok(())
}

#[tokio::test]
async fn a_panicking_task_is_an_execution_error_and_drains() -> Result<(), ToolRuntimeError> {
    let owner = ExecutorToolTaskOwner::default();
    let joined = owner
        .spawn(Box::pin(async {
            panic!("intentional task panic");
            #[allow(
                unreachable_code,
                reason = "the expression fixes the async output type"
            )]
            ToolOutcome::success_text("unreachable")
        }))?
        .await;
    assert_eq!(
        joined.map(|_| ()).map_err(|error| error.kind()),
        Err(ToolRuntimeErrorKind::Execution)
    );
    assert!(owner.drain().await.is_drained());
    Ok(())
}

#[tokio::test]
async fn a_dropped_join_leaves_the_task_running_and_drain_waits_for_it()
-> Result<(), ToolRuntimeError> {
    let owner = ExecutorToolTaskOwner::default();
    let (release, gate) = tokio::sync::oneshot::channel::<()>();
    let (finished, done) = tokio::sync::oneshot::channel::<()>();
    drop(owner.spawn(Box::pin(async move {
        let _ = gate.await;
        let _ = finished.send(());
        ToolOutcome::success_text("done")
    }))?);
    let (first, second) = (owner.drain(), owner.drain());
    tokio::pin!(first, second);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut first)
            .await
            .is_err(),
        "drain completed while the task still ran"
    );
    let _ = release.send(());
    let (first, second) = tokio::join!(first, second);
    assert!(first.is_drained() && second.is_drained() && !first.is_closed());
    assert!(done.await.is_ok(), "the task ran to its end");
    Ok(())
}

#[tokio::test]
async fn shutdown_closes_every_clone_aborts_and_drains() -> Result<(), ToolRuntimeError> {
    let owner = ExecutorToolTaskOwner::default();
    let clone = owner.clone();
    let open = owner.spawn(pending())?;
    let shutdown = owner.shutdown();
    assert!(clone.spawn(pending()).is_err());
    let status = shutdown.await;
    assert!(status.is_closed() && status.is_drained());
    assert_eq!(
        open.await.map(|_| ()).map_err(|error| error.kind()),
        Err(ToolRuntimeErrorKind::Execution)
    );
    let repeated = clone.shutdown().await;
    assert!(repeated.is_closed() && repeated.is_drained());
    Ok(())
}

/// A task its runtime drops before it ends still reaches its joiner and
/// its owner, as an error.
#[test]
fn a_task_its_runtime_drops_ends_as_an_error() -> Result<(), Box<dyn std::error::Error>> {
    let owner = ExecutorToolTaskOwner::default();
    let doomed = tokio::runtime::Builder::new_current_thread().build()?;
    let joined = doomed.block_on(async { owner.spawn(pending()) })?;
    drop(doomed);
    let observer = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let (joined, drained) = observer.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            (joined.await, owner.drain().await)
        })
        .await
    })?;
    assert_eq!(
        joined.map(|_| ()).map_err(|error| error.kind()),
        Err(ToolRuntimeErrorKind::Execution)
    );
    assert!(drained.is_drained());
    Ok(())
}
