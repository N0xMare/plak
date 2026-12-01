use std::cell::Cell;
use std::future::Future;
use std::path::PathBuf;
use std::sync::OnceLock;

use tokio::runtime::{Builder, Handle};

use super::handles::JjWorkspaceHandle;

const WORKERS: usize = 8;
static ADMISSION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(WORKERS);
static IDENTITY_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

thread_local! {
    static VCS_WORKER: Cell<bool> = const { Cell::new(false) };
}

fn sync_runtime() -> &'static Handle {
    static RUNTIME: OnceLock<Handle> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("plak-jj-dispatch".to_owned())
            .spawn(move || {
                let runtime = Builder::new_current_thread()
                    .max_blocking_threads(WORKERS + 4)
                    .thread_name("plak-jj-sync")
                    .build()
                    .unwrap_or_else(|error| panic!("create synchronous JJ bridge: {error}"));
                if send.send(runtime.handle().clone()).is_ok() {
                    runtime.block_on(std::future::pending::<()>());
                }
            })
            .unwrap_or_else(|error| panic!("spawn synchronous JJ dispatcher: {error}"));
        receive
            .recv()
            .unwrap_or_else(|_| panic!("synchronous JJ dispatcher stopped"))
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

pub(crate) async fn run_for<T: Send + 'static>(
    path: PathBuf,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let runtime = Handle::try_current().unwrap_or_else(|_| sync_runtime().clone());
    let permit = IDENTITY_READS
        .acquire()
        .await
        .unwrap_or_else(|_| panic!("JJ identity queue closed"));
    let identity = runtime
        .spawn_blocking(move || {
            let _permit = permit;
            JjWorkspaceHandle::admit(&path).ok()
        })
        .await?;
    run_admitted(identity, work).await
}

pub(super) async fn run_admitted<T: Send + 'static>(
    identity: Option<JjWorkspaceHandle>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    // Queue before a global execution slot is held. The operation still
    // re-admits its paths and takes the mutation lock before touching state.
    let queued = match identity {
        Some(handle) => Some(handle.queue().await),
        None => None,
    };
    run(move || {
        let _queued = queued;
        work()
    })
    .await
}

pub(super) async fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let permit = ADMISSION
        .acquire()
        .await
        .unwrap_or_else(|_| panic!("private JJ admission closed"));
    let runtime = Handle::try_current().unwrap_or_else(|_| sync_runtime().clone());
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
        sync_runtime().block_on(future)
    }
}

pub(super) fn run_sync<T: Send + 'static>(
    path: PathBuf,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    if VCS_WORKER.get() {
        return work();
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    sync_runtime().spawn(async move {
        let _ = send.send(run_for(path, work).await);
    });
    match receive
        .recv()
        .unwrap_or_else(|_| panic!("synchronous JJ bridge stopped"))
    {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

#[cfg(all(test, feature = "git-cli"))]
mod tests {
    use std::time::Duration;

    use plakous_host_protocol::topology::WorkspaceMode;

    use crate::occupancy_vcs::{MintRequest, SystemVcs, VcsOps, digest_text};

    #[test]
    fn git_copy_probe_completes_while_jj_admission_is_saturated() {
        let root = crate::vcs_fixtures::git_repo();
        let copy = SystemVcs
            .mint_from(&MintRequest {
                launch: root.path(),
                agent_id: "git-probe",
                parent_cwd: root.path(),
                mode: WorkspaceMode::Fork,
                base: None,
                namespace: &digest_text("git-admission-fixture"),
            })
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let deadline = Duration::from_secs(10);
            let _all_jj_slots = tokio::time::timeout(deadline, async {
                loop {
                    // Don't queue an acquire-many waiter ahead of other JJ tests.
                    if let Ok(permits) =
                        super::ADMISSION.try_acquire_many(u32::try_from(super::WORKERS).unwrap())
                    {
                        return permits;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("acquire all JJ execution slots");
            let vcs: &dyn VcsOps = &SystemVcs;
            assert!(
                !tokio::time::timeout(deadline, vcs.dirty(&copy.path))
                    .await
                    .expect("Git probe must not wait for a JJ execution slot")
            );
        });
    }
}
