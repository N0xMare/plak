//! Host-owned quit disposition, available before bounded release finishes.

use crate::{CliFailure, CliResult};
use std::future::Future;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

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
    Task(std::sync::mpsc::Receiver<CliResult<()>>),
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

    pub(super) fn spawn_task<F: Future<Output = CliResult<()>> + 'static>(
        workers: &SharedSessionWorkers,
        work: impl FnOnce(QuitReceipt) -> F + Send + 'static,
    ) -> CliResult<Self> {
        let receipt = QuitReceipt::default();
        let owned = receipt.clone();
        let completion = Arc::new(WorkerCompletion::default());
        let finishing = FinishWork(Arc::clone(&completion));
        let (send, result) = std::sync::mpsc::sync_channel(1);
        workers.start(Box::new(move || {
            tokio::task::spawn_local(async move {
                let _finishing = finishing;
                let _ = send.send(work(owned).await);
            });
        }))?;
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
    /// The outer result retains a standalone thread panic payload; a shared worker failure
    /// and a host cleanup/release failure are returned in the inner result.
    pub fn join(self) -> thread::Result<CliResult<HostQuitOutcome>> {
        let result = match self.work {
            Worker::Thread(thread) => thread.join()?,
            Worker::Task(result) => result.recv().unwrap_or_else(|_| Err(worker_failed())),
        };
        Ok(result.map(|()| self.receipt.outcome()))
    }
}

fn worker_failed() -> CliFailure {
    CliFailure::new("the session's host worker failed")
}

type Start = Box<dyn FnOnce() + Send>;

/// A host's bounded set of local-task lanes on its Tokio blocking pool.
///
/// Root actors are thread-bound and call synchronous product stores. A lane
/// drives several such actors without polling them on async runtime workers.
pub struct SharedSessionWorkers {
    runtime: Handle,
    lanes: Mutex<Vec<Option<mpsc::Sender<Start>>>>,
    next: AtomicUsize,
}

impl SharedSessionWorkers {
    /// Uses at most one blocking lane per async runtime worker, lazily started.
    pub fn new(runtime: Handle) -> Self {
        let width = runtime.metrics().num_workers();
        Self {
            runtime,
            lanes: Mutex::new(vec![None; width]),
            next: AtomicUsize::new(0),
        }
    }

    /// Closes admission and stops the lanes. The host first hands off and
    /// joins its session workers, then closes the lanes before runtime shutdown.
    pub fn close(&self) {
        self.lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Whether this call already runs on a shared session blocking lane.
    pub fn is_running_session() -> bool {
        SESSION_BLOCKING_LANE.try_with(|()| ()).is_ok()
    }

    fn start(&self, start: Start) -> CliResult<()> {
        let mut lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        if lanes.is_empty() {
            return Err(worker_failed());
        }
        let index = self.next.fetch_add(1, Ordering::Relaxed) % lanes.len();
        let lane = lanes[index].get_or_insert_with(|| {
            let (send, mut receive) = mpsc::channel::<Start>(64);
            let runtime = self.runtime.clone();
            self.runtime.spawn_blocking(move || {
                let local = LocalSet::new();
                runtime.block_on(local.run_until(async {
                    while let Some(start) = receive.recv().await {
                        start();
                    }
                }));
            });
            send
        });
        lane.try_send(start).map_err(|_| worker_failed())
    }
}

tokio::task_local! {
    static SESSION_BLOCKING_LANE: ();
}

pub(super) async fn run_session_task(
    future: impl Future<Output = CliResult<()>> + 'static,
) -> CliResult<()> {
    tokio::task::spawn_local(SESSION_BLOCKING_LANE.scope((), future))
        .await
        .unwrap_or_else(|_| Err(worker_failed()))
}

#[cfg(test)]
mod tests;
