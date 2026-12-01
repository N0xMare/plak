//! Host-owned quit disposition, available before bounded release finishes.

use crate::hosted::{CliFailure, CliResult};
use std::future::Future;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, TryAcquireError};
use tokio::task::{JoinError, LocalSet};

/// The shutdown path the single host owner actually selected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostQuitOutcome {
    /// No quit abandoned an unjoined turn by lease only.
    Clean,
    /// Quit exhausted its terminal join and selected lease-only abandonment.
    Escalated,
}

#[derive(Clone, Debug, Default)]
pub(super) struct QuitReceipt(Arc<AtomicBool>);

impl QuitReceipt {
    pub(super) fn escalate(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn outcome(&self) -> HostQuitOutcome {
        if self.0.load(Ordering::Acquire) {
            HostQuitOutcome::Escalated
        } else {
            HostQuitOutcome::Clean
        }
    }
}

/// A host worker and its authoritative, process-local quit receipt.
/// A cooked client can read the disposition without waiting past its release bound.
#[derive(Debug)]
pub struct HostWorkerHandle {
    work: Worker,
    receipt: QuitReceipt,
    completion: Arc<WorkerCompletion>,
    pub(crate) root_transcript: Option<super::RootTranscript>,
}

#[derive(Debug)]
enum Worker {
    Thread(thread::JoinHandle<CliResult<()>>),
    Task(std::sync::mpsc::Receiver<thread::Result<CliResult<()>>>),
}

#[derive(Debug, Default)]
struct WorkerCompletion {
    done: AtomicBool,
    directory: Mutex<Option<tokio::sync::watch::Sender<u64>>>,
}

struct FinishWork(Arc<WorkerCompletion>);

impl Drop for FinishWork {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Release);
        let directory = self
            .0
            .directory
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(notify) = &*directory {
            notify.send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }
}

impl HostWorkerHandle {
    /// Spawns a host whose ordinary completion does not escalate a quit.
    pub fn spawn(work: impl FnOnce() -> CliResult<()> + Send + 'static) -> Self {
        Self::spawn_with_receipt(move |_| work())
    }

    pub(super) fn spawn_with_receipt(
        work: impl FnOnce(QuitReceipt) -> CliResult<()> + Send + 'static,
    ) -> Self {
        let receipt = QuitReceipt::default();
        let owned = receipt.clone();
        let completion = Arc::new(WorkerCompletion::default());
        let finishing = FinishWork(Arc::clone(&completion));
        Self {
            work: Worker::Thread(thread::spawn(move || {
                let _finishing = finishing;
                work(owned)
            })),
            receipt,
            completion,
            root_transcript: None,
        }
    }

    pub(super) fn spawn_task<F: Future<Output = thread::Result<CliResult<()>>> + 'static>(
        workers: &SharedSessionWorkers,
        work: impl FnOnce(QuitReceipt) -> F + Send + 'static,
    ) -> CliResult<Self> {
        let receipt = QuitReceipt::default();
        let owned = receipt.clone();
        let completion = Arc::new(WorkerCompletion::default());
        let finishing = FinishWork(Arc::clone(&completion));
        let (send, result) = std::sync::mpsc::sync_channel(1);
        workers.start(move |runtime| {
            let _finishing = finishing;
            let result = runtime.block_on(LocalSet::new().run_until(async { work(owned).await }));
            let _ = send.send(result);
        })?;
        Ok(Self {
            work: Worker::Task(result),
            receipt,
            completion,
            root_transcript: None,
        })
    }

    pub(crate) fn watch_directory(&self, notify: tokio::sync::watch::Sender<u64>) {
        *self
            .completion
            .directory
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(notify);
    }

    pub(crate) fn finished_work(&self) -> bool {
        self.completion.done.load(Ordering::Acquire)
    }

    /// Whether the host worker has completed, including release.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        match &self.work {
            Worker::Thread(thread) => thread.is_finished(),
            Worker::Task(_) => self.finished_work(),
        }
    }

    /// The quit disposition selected so far, independent of presentation.
    /// Only the host can record escalation; an elapsed frontend deadline cannot.
    #[must_use]
    pub fn quit_outcome(&self) -> HostQuitOutcome {
        self.receipt.outcome()
    }

    /// Joins cleanup and returns its typed quit disposition.
    ///
    /// # Errors
    /// The outer result retains a worker panic payload; a host cleanup or release
    /// failure is returned in the inner result.
    pub fn join(self) -> thread::Result<CliResult<HostQuitOutcome>> {
        let result = match self.work {
            Worker::Thread(thread) => thread.join()?,
            Worker::Task(result) => result.recv().unwrap_or_else(|_| Ok(Err(worker_failed())))?,
        };
        Ok(result.map(|()| self.receipt.outcome()))
    }
}

pub(super) fn worker_failed() -> CliFailure {
    CliFailure::new("the session's host worker failed")
}

/// Admits resident root drivers on the host's shared blocking pool.
pub struct SharedSessionWorkers {
    runtime: Handle,
    resident: Arc<Semaphore>,
}

impl SharedSessionWorkers {
    /// Host blocking-pool size, including capacity reserved for non-driver work.
    pub const BLOCKING_THREADS: usize = 512;

    /// The supplied runtime uses [`Self::BLOCKING_THREADS`] blocking threads.
    /// At most half may be occupied by resident drivers: the roots can await
    /// short-lived work on the same pool while holding their threads.
    pub fn new(runtime: Handle) -> Self {
        Self {
            runtime,
            resident: Arc::new(Semaphore::new(Self::BLOCKING_THREADS / 2)),
        }
    }

    /// Closes admission without interrupting resident drivers.
    pub fn close(&self) {
        self.resident.close();
    }

    /// Whether the host has closed admission to resident drivers.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_closed(&self) -> bool {
        self.resident.is_closed()
    }

    /// Whether this call already runs on a resident root's blocking thread.
    pub fn is_running_session() -> bool {
        SESSION_BLOCKING_DRIVER.try_with(|()| ()).is_ok()
    }

    fn start(&self, work: impl FnOnce(Handle) + Send + 'static) -> CliResult<()> {
        let permit =
            Arc::clone(&self.resident)
                .try_acquire_owned()
                .map_err(|error| match error {
                    TryAcquireError::Closed => {
                        CliFailure::new("the host is no longer opening sessions")
                    }
                    TryAcquireError::NoPermits => {
                        let detail = "the host has reached its resident session capacity; \
                                      retry after a session becomes dormant";
                        CliFailure::new(detail).with_wire_refusal(
                            plakous_host_protocol::wire::RequestRefusal::SessionUnavailable {
                                detail: detail.to_owned(),
                            },
                        )
                    }
                })?;
        let runtime = self.runtime.clone();
        self.runtime.spawn_blocking(move || {
            let _permit = permit;
            work(runtime);
        });
        Ok(())
    }
}

tokio::task_local! {
    static SESSION_BLOCKING_DRIVER: ();
}

pub(super) async fn run_session_task(
    future: impl Future<Output = CliResult<()>> + 'static,
) -> Result<CliResult<()>, JoinError> {
    tokio::task::spawn_local(SESSION_BLOCKING_DRIVER.scope((), future)).await
}

#[cfg(test)]
mod tests;
