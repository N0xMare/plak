use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable};
use tokio::sync::oneshot;

use super::Runtime;

/// Aborts an owned local task on drop.
pub struct AbortOnDrop(pub AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A cancellable Send waiter for a host-local timer.
pub fn sleep_on(
    runtime: &(dyn Runtime + Send + Sync),
    duration: Duration,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    let (elapsed, waiter) = oneshot::channel();
    let (abort, registration) = AbortHandle::new_pair();
    let timer = runtime.sleep(duration);
    drop(runtime.spawn(Box::pin(async move {
        if Abortable::new(timer, registration).await.is_ok() {
            let _ = elapsed.send(());
        }
    })));
    let guard = AbortOnDrop(abort);
    Box::pin(async move {
        let _guard = guard;
        let _ = waiter.await;
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::task::{Context, Waker};

    use crate::{RuntimeSleep, RuntimeTask, SpawnedTask};

    use super::*;

    #[derive(Default)]
    struct ManualRuntime {
        task: Mutex<Option<RuntimeTask>>,
        timer_dropped: Arc<AtomicBool>,
    }

    struct Detached;
    impl SpawnedTask for Detached {
        fn abort(&self) {}
        fn is_finished(&self) -> bool {
            false
        }
    }

    struct Timer(Arc<AtomicBool>);
    impl Drop for Timer {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    impl Runtime for ManualRuntime {
        fn spawn(&self, task: RuntimeTask) -> Box<dyn SpawnedTask> {
            *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
            Box::new(Detached)
        }

        fn sleep(&self, _: Duration) -> RuntimeSleep {
            let timer = Timer(self.timer_dropped.clone());
            Box::pin(async move {
                let _timer = timer;
                pending::<()>().await;
            })
        }

        fn now(&self) -> Duration {
            Duration::ZERO
        }
    }

    #[test]
    fn dropping_waiter_aborts_polled_local_timer_task() -> Result<(), &'static str> {
        let runtime = ManualRuntime::default();
        let mut waiter = sleep_on(&runtime, Duration::from_secs(30));
        let mut task = runtime
            .task
            .lock()
            .map_err(|_| "task lock poisoned")?
            .take()
            .ok_or("runtime did not start a timer task")?;
        let mut cx = Context::from_waker(Waker::noop());

        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        assert!(!runtime.timer_dropped.load(Ordering::Relaxed));

        drop(waiter);
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert!(runtime.timer_dropped.load(Ordering::Relaxed));
        Ok(())
    }
}
