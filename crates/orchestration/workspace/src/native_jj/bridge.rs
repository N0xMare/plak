use std::cell::Cell;
use std::future::Future;
use std::sync::OnceLock;

use tokio::runtime::{Builder, Handle, Runtime};

const WORKERS: usize = 8;
static ADMISSION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(WORKERS);

thread_local! {
    static VCS_WORKER: Cell<bool> = const { Cell::new(false) };
}

fn sync_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    // The bridge futures use local blocking IO and wakers, not Tokio IO/timers.
    RUNTIME.get_or_init(|| {
        Builder::new_current_thread()
            .max_blocking_threads(WORKERS)
            .thread_name("plak-jj-sync")
            .build()
            .unwrap_or_else(|error| {
                panic!("cannot create the shared synchronous JJ bridge: {error}")
            })
    })
}

pub(crate) fn on_worker<T>(work: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            VCS_WORKER.set(self.0);
        }
    }
    let _reset = Reset(VCS_WORKER.replace(true));
    work()
}

pub(crate) async fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let permit = ADMISSION
        .acquire()
        .await
        .unwrap_or_else(|_| panic!("private JJ admission closed"));
    let runtime = Handle::try_current().unwrap_or_else(|_| sync_runtime().handle().clone());
    runtime
        .spawn_blocking(move || {
            let _permit = permit;
            on_worker(work)
        })
        .await
}

pub(super) fn drive<F: Future>(future: F) -> F::Output {
    if VCS_WORKER.get() {
        Handle::current().block_on(future)
    } else {
        // Direct synchronous internal helpers are exercised by repository unit
        // tests. Public synchronous entry points instead join run_sync().
        sync_runtime().handle().block_on(future)
    }
}

pub(super) fn run_sync<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    if VCS_WORKER.get() {
        return work();
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    sync_runtime().spawn_blocking(move || {
        let _permit = Handle::current()
            .block_on(ADMISSION.acquire())
            .unwrap_or_else(|_| panic!("private JJ admission closed"));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_worker(work)));
        let _ = send.send(result);
    });
    match receive
        .recv()
        .unwrap_or_else(|_| panic!("synchronous JJ bridge stopped"))
    {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
