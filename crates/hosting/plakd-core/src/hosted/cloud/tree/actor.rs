//! Portable Tree actor orchestration shared by Cloudflare Durable Objects and
//! native hosted runtimes.
//!
//! Owns the Tree control-plane loops: paired-machine refresh with TTL cache,
//! stream delivery with directory publication debt and settlement tracking,
//! parallel per-destination line redelivery with durable exponential backoff,
//! background VCS stage execution, delete quiescence (`close_for_delete`),
//! post-delete line/tree teardown (`forget` / `erase` / `erase_refused`), and
//! serialized alarm scheduling.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::task::{Poll, Waker};

use futures_util::future::{join, join_all};
use futures_util::lock::Mutex;
use plakd_wire_types::views::TreeView;

use crate::hosted::cloud::call_detail::CallTarget;
use crate::hosted::cloud::home::DirectoryProjection;
use crate::hosted::cloud::home::wire::{AgentRead, AgentView, AttachmentRead, AttachmentView};
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};
use crate::hosted::cloud::redelivery;
use crate::hosted::cloud::sql::Database;
use crate::hosted::cloud::{Acknowledgement, Delivery, Envelope, Stream};
use crate::orchestration::tree::{TreeStoreError, TreeStoreErrorKind};

use super::coordinator::{
    DirectoryUpdate, ForkSource, ProcessTarget, TreeCoordinator, refused_delivery,
    refused_forgetting,
};
use super::{TreeDelivery, TreeFrame};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

/// Redelivery-failure key of a deleted tree waiting for its lines to forget.
const FORGET_DST: &str = "forget";
/// Base retry delay when a line is not yet ready to forget, in milliseconds.
const FORGET_RETRY_MS: u64 = 2_000;
/// Redelivery-failure key of directory publications to Home.
const PUBLICATION_DST: &str = "home";
/// Base retry delay for line deliveries and directory publications.
const DELIVERY_RETRY_BASE_MS: u64 = 1_000;
/// Delay before an alarm retries a newly owed directory publication.
const PUBLICATION_OWE_DELAY_MS: i64 = 1_000;
/// Fallback alarm horizon armed before committing work.
const FALLBACK_ALARM_MS: i64 = 1_000;
/// Minimum alarm delay while a VCS run is in flight so a step it has not yet
/// re-armed does not wake the alarm immediately.
const VCS_BUSY_MS: i64 = 1_000;
/// How long the Tree trusts its last read of Home's proven runner pairings.
const PAIRED_TTL_MS: i64 = 10_000;

/// Platform primitives needed by [`TreeActor`] for cross-object RPCs, time,
/// alarms, storage erasure, VCS execution, and detached background tasks.
pub trait TreePlatform<D: Database + Send + Sync> {
    /// Wall time in Unix milliseconds.
    fn now_ms(&self) -> i64;

    /// Jitter in `[0, base_ms)` milliseconds added to redelivery backoff.
    fn jitter_ms(&self, base_ms: u64) -> u64;

    /// Reads the paired runners Home holds proven pins for (`{name: runner_id}`),
    /// or `None` when Home is absent or unreachable.
    fn paired_runners(&self) -> LocalFuture<'_, Option<BTreeMap<String, String>>>;

    /// Delivers `batch` on `stream` to `line` with watermark `ack`, returning
    /// the first delivery reply when the peer answered with a list of replies.
    fn deliver_to_line<'a>(
        &'a self,
        line: &'a str,
        stream: &'a Stream,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, Result<Option<Delivery>, HostError>>;

    /// Publishes the latest directory snapshot and closed lines to Home; returns
    /// `true` when Home answered `applied` or `unchanged`.
    fn project_directory<'a>(
        &'a self,
        projection: &'a DirectoryProjection,
        closed_lines: &'a [String],
    ) -> LocalFuture<'a, Result<bool, HostError>>;

    /// Queries the root `line` for unsettled root commands that may be closed on
    /// session deletion; returns `Ok(None)` when the line is not admitted.
    fn closable_for_delete<'a>(
        &'a self,
        line: &'a str,
    ) -> LocalFuture<'a, Result<Option<Vec<String>>, HostError>>;

    /// Asks `line` to erase its storage after close; returns `true` when the
    /// line answered `forgotten`.
    fn forget_line<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool, HostError>>;

    /// Reads the currently programmed platform alarm timestamp, if any.
    fn get_alarm(&self) -> LocalFuture<'_, Result<Option<i64>, HostError>>;

    /// Sets (`Some(at_ms)`) or clears (`None`) the platform alarm.
    fn set_alarm(&self, at_ms: Option<i64>) -> LocalFuture<'_, Result<(), HostError>>;

    /// Clears the alarm and erases all durable storage owned by this Tree.
    fn erase_storage(&self) -> LocalFuture<'_, Result<(), HostError>>;

    /// Runs due VCS stages on this tree's paired runner.
    fn run_vcs<'a>(
        &'a self,
        coordinator: &'a TreeCoordinator<D>,
    ) -> LocalFuture<'a, Result<(), HostError>>;

    /// Spawns a detached local background task (e.g. `ctx.waitUntil` on
    /// Cloudflare or `tokio::task::spawn_local` on native).
    fn spawn(&self, work: LocalFuture<'static, ()>);

    /// Reports a redacted operational failure.
    fn report(&self, message: &str);
}

/// Admission status of a [`TreeActor`] activation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TreeAdmission {
    /// Store opened at `revision` under `generation`.
    Admitted {
        /// Admitted Tree storage schema revision.
        revision: u64,
        /// Monotone activation custody generation.
        generation: u64,
    },
    /// Store is at a newer revision than this build can read.
    RetryLater {
        /// Stored schema revision.
        revision: u64,
        /// Highest schema revision this build can read.
        supported_revision: u64,
    },
    /// Store is older than this build's read cut and cannot be opened.
    Refused {
        /// Stored schema revision.
        revision: u64,
        /// Human-readable refusal reason.
        reason: String,
    },
    /// Tree storage has been erased.
    Forgotten,
}

/// Result of a Tree delivery call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeliverOutcome {
    /// One delivery reply per accepted envelope (or fenced receipts when refused).
    Replies(Vec<Delivery>),
    /// Tree is at a newer revision or already forgotten; caller should retry later.
    RetryLater,
}

/// Result of an `attach` read on a Tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttachOutcome {
    /// Tree is not admitted; caller should retry later.
    RetryLater,
    /// Committed frame, or `None` when the caller's cursor is already current.
    Frame(Option<TreeFrame>),
}

/// Result of a `forget` request on a Tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ForgetReply {
    /// Tree recorded deletion and armed its alarm to erase lines and itself.
    Forgetting,
    /// Tree storage is already erased.
    Forgotten,
    /// Tree is at a newer revision; caller should retry later.
    RetryLater {
        /// Stored schema revision.
        revision: u64,
        /// Highest schema revision this build can read.
        supported_revision: u64,
    },
}

enum TreeState<D> {
    Admitted(Rc<TreeCoordinator<D>>),
    RetryLater {
        revision: u64,
        supported_revision: u64,
    },
    Refused {
        revision: u64,
        reason: String,
        forgetting: bool,
    },
    /// Coordinator handle has been dropped and storage erasure is in progress
    /// (or retrying after a failed `erase_storage()`).
    Erasing {
        revision: u64,
    },
    Forgotten,
}

/// Portable actor controller for one hosted Tree object activation.
pub struct TreeActor<D: Database + Send + Sync, P: TreePlatform<D>> {
    state: RefCell<TreeState<D>>,
    platform: P,
    /// Serializes platform alarm reads/writes and storage erasure.
    alarm_gate: Mutex<()>,
    /// Coalesces concurrent paired-runner reads from Home.
    pairing_gate: Mutex<()>,
    /// Wall time when paired runners were last read, if ever.
    paired_at: Cell<Option<i64>>,
    /// Highest directory revision Home acknowledged in this activation.
    acknowledged: Cell<Option<u64>>,
    /// When this activation's wait for a line to forget runs out.
    forget_due: Cell<i64>,
    /// Whether a background VCS run is currently in flight.
    vcs_running: Cell<bool>,
    /// Tasks waiting for the current VCS run to finish (e.g. `erase`).
    vcs_waiters: RefCell<Vec<Waker>>,
}

struct VcsGuard<D: Database + Send + Sync, P: TreePlatform<D>>(Rc<TreeActor<D, P>>);

impl<D: Database + Send + Sync, P: TreePlatform<D>> Drop for VcsGuard<D, P> {
    fn drop(&mut self) {
        self.0.vcs_running.set(false);
        let waiters = std::mem::take(&mut *self.0.vcs_waiters.borrow_mut());
        for waker in waiters {
            waker.wake();
        }
    }
}

impl<D: Database + Send + Sync, P: TreePlatform<D>> TreeActor<D, P> {
    /// Opens a Tree store via `open_db`, handling `Admitted`, `NewerRevision`
    /// (`RetryLater`), and `OlderRevision` (`Refused` with a read-only
    /// `refused_forgetting` probe).
    ///
    /// # Errors
    /// Returns an error if opening the database or coordinator fails for a
    /// reason other than `NewerRevision` or `OlderRevision`.
    pub fn open<F>(tree_id: String, open_db: F, platform: P) -> Result<Self, TreeStoreError>
    where
        F: Fn() -> Result<D, TreeStoreError>,
    {
        let database = open_db()?;
        let now = platform.now_ms();
        match TreeCoordinator::open(tree_id, database, now) {
            Ok(coordinator) => Ok(Self::new(coordinator, platform)),
            Err(error) => match error.kind {
                TreeStoreErrorKind::NewerRevision { stored, readable } => {
                    Ok(Self::retry_later(stored, readable, platform))
                }
                TreeStoreErrorKind::OlderRevision { stored, .. } => {
                    let probe = open_db()?;
                    let forgetting = if let Ok(forgetting) = refused_forgetting(&probe) {
                        forgetting
                    } else {
                        platform.report("tree.refused_forgetting.probe_failed");
                        false
                    };
                    Ok(Self::refused(stored, error.detail, forgetting, platform))
                }
                _ => Err(error),
            },
        }
    }

    /// Wraps an already-admitted [`TreeCoordinator`] with `platform`.
    #[must_use]
    pub fn new(coordinator: TreeCoordinator<D>, platform: P) -> Self {
        Self::with_state(TreeState::Admitted(Rc::new(coordinator)), platform)
    }

    /// Constructs a `RetryLater` actor for a store at a newer revision.
    #[must_use]
    pub fn retry_later(revision: u64, supported_revision: u64, platform: P) -> Self {
        Self::with_state(
            TreeState::RetryLater {
                revision,
                supported_revision,
            },
            platform,
        )
    }

    /// Constructs a `Refused` actor for an older-revision store.
    #[must_use]
    pub fn refused(revision: u64, reason: String, forgetting: bool, platform: P) -> Self {
        Self::with_state(
            TreeState::Refused {
                revision,
                reason,
                forgetting,
            },
            platform,
        )
    }

    fn with_state(state: TreeState<D>, platform: P) -> Self {
        Self {
            state: RefCell::new(state),
            platform,
            alarm_gate: Mutex::new(()),
            pairing_gate: Mutex::new(()),
            paired_at: Cell::new(None),
            acknowledged: Cell::new(None),
            forget_due: Cell::new(0),
            vcs_running: Cell::new(false),
            vcs_waiters: RefCell::new(Vec::new()),
        }
    }

    /// The platform implementation backing this actor.
    #[must_use]
    pub const fn platform(&self) -> &P {
        &self.platform
    }

    /// Current admission status of this activation.
    #[must_use]
    pub fn admission(&self) -> TreeAdmission {
        match &*self.state.borrow() {
            TreeState::Admitted(coordinator) => TreeAdmission::Admitted {
                revision: coordinator.schema_revision(),
                generation: coordinator.generation(),
            },
            TreeState::RetryLater {
                revision,
                supported_revision,
            } => TreeAdmission::RetryLater {
                revision: *revision,
                supported_revision: *supported_revision,
            },
            TreeState::Refused {
                revision, reason, ..
            } => TreeAdmission::Refused {
                revision: *revision,
                reason: reason.clone(),
            },
            TreeState::Erasing { revision } => TreeAdmission::RetryLater {
                revision: *revision,
                supported_revision: *revision,
            },
            TreeState::Forgotten => TreeAdmission::Forgotten,
        }
    }

    /// Initializes the alarm for an admitted activation after construction.
    pub async fn init(&self) {
        if self.coordinator().is_some() {
            self.schedule(None).await;
        }
    }

    /// Refreshes paired runners from Home before entering a serialized delivery
    /// barrier, when this activation is admitted and the cached read is stale.
    pub async fn prepare_deliver(&self) {
        if self.coordinator().is_some() {
            self.pair_machines().await;
        }
    }

    /// Delivers `batch` on `stream` with watermark `ack`, refreshing paired
    /// runners first. Use [`Self::prepare_deliver`] + [`Self::deliver_serialized`]
    /// when the platform wraps only the commit phase in a concurrency barrier.
    ///
    /// # Errors
    /// Returns an error if `ack < 0` or if committing the delivery fails.
    pub async fn deliver(
        self: &Rc<Self>,
        stream: &Stream,
        batch: &[Envelope],
        ack: i64,
    ) -> Result<DeliverOutcome, TreeStoreError>
    where
        D: 'static,
        P: 'static,
    {
        if let Some(early) = self.precheck_deliver(batch, ack)? {
            return Ok(early);
        }
        self.pair_machines().await;
        self.deliver_serialized(stream, batch, ack).await
    }

    /// Runs the serialized commit, directory-publication owe/spawn, and alarm
    /// scheduling phase of a delivery. Earlier messages in `batch` that
    /// committed before a later error are still published to Home and scheduled.
    ///
    /// On Cloudflare Durable Objects, callers wrap this inside
    /// `blockConcurrencyWhile` (catching errors inside the closure so a
    /// rejected delivery never breaks the input gate). Spawning
    /// `project_directory` before the barrier exits ensures Home learns what
    /// committed at one hop deeper than this delivery and no more.
    ///
    /// # Errors
    /// Returns an error if `ack < 0` or if committing the delivery fails.
    pub async fn deliver_serialized(
        self: &Rc<Self>,
        stream: &Stream,
        batch: &[Envelope],
        ack: i64,
    ) -> Result<DeliverOutcome, TreeStoreError>
    where
        D: 'static,
        P: 'static,
    {
        if let Some(early) = self.precheck_deliver(batch, ack)? {
            return Ok(early);
        }
        self.arm_fallback().await;
        // Re-check after awaiting `arm_fallback` so we never write into storage
        // that was erased concurrently on a native host.
        let Some(coordinator) = self.coordinator() else {
            return Ok(DeliverOutcome::RetryLater);
        };
        let outcome = coordinator.deliver(stream, batch, ack, self.platform.now_ms());
        let update = match coordinator.directory() {
            Ok(update) => update,
            Err(error) => {
                self.platform
                    .report(&format!("tree deliver directory: {error}"));
                None
            }
        };
        drop(coordinator);
        if let Some(update) = update {
            let due_at = self
                .platform
                .now_ms()
                .saturating_add(PUBLICATION_OWE_DELAY_MS);
            self.owe(update.projection.revision, due_at, false).await;
            let actor = Rc::clone(self);
            self.platform.spawn(Box::pin(async move {
                actor.project_directory(Some(update)).await;
            }));
        }
        self.schedule(None).await;
        outcome.map(DeliverOutcome::Replies)
    }

    /// Fenced delivery replies for a refused older-revision store without
    /// writing anything.
    #[must_use]
    pub fn refused_deliveries(batch: &[Envelope]) -> Vec<Delivery> {
        batch.iter().map(refused_delivery).collect()
    }

    /// Checks quiescence and enqueues `LineControl::Close` for every open node
    /// line so Home can delete the session. Refused stores return `true` at once.
    ///
    /// # Errors
    /// Returns an error if this tree is not admitted (other than `Refused`), if
    /// reading the root line's closable commands fails, or if storage fails.
    pub async fn close_for_delete(&self) -> Result<bool, TreeStoreError> {
        if matches!(&*self.state.borrow(), TreeState::Refused { .. }) {
            return Ok(true);
        }
        let (mut closed, root_line) = {
            let coordinator = self.admitted()?;
            let closed = coordinator.close_for_delete(self.platform.now_ms(), &[])?;
            let line = if closed {
                None
            } else {
                coordinator.root_line()?
            };
            (closed, line)
        };
        if !closed && let Some(line) = root_line {
            let closable = self
                .platform
                .closable_for_delete(&line)
                .await
                .map_err(|error| TreeStoreError::unavailable(error.to_string()))?;
            if let Some(closable) = closable
                && !closable.is_empty()
            {
                let coordinator = self.admitted()?;
                closed = coordinator.close_for_delete(self.platform.now_ms(), &closable)?;
            }
        }
        if closed {
            self.arm_fallback().await;
        }
        Ok(closed)
    }

    /// Handles Home's deletion of this tree's session: refused stores erase
    /// immediately; admitted stores mark deletion and arm the alarm to erase
    /// every line and then this object.
    ///
    /// # Errors
    /// Returns an error if marking deletion or erasing refused storage fails.
    pub async fn forget(&self) -> Result<ForgetReply, TreeStoreError> {
        enum Action<D> {
            FinishErase,
            Forgotten,
            RetryLater {
                revision: u64,
                supported_revision: u64,
            },
            Admitted(Rc<TreeCoordinator<D>>),
        }
        let action = match &*self.state.borrow() {
            TreeState::Refused { .. } | TreeState::Erasing { .. } => Action::FinishErase,
            TreeState::Forgotten => Action::Forgotten,
            TreeState::RetryLater {
                revision,
                supported_revision,
            } => Action::RetryLater {
                revision: *revision,
                supported_revision: *supported_revision,
            },
            TreeState::Admitted(coordinator) => Action::Admitted(Rc::clone(coordinator)),
        };
        match action {
            Action::FinishErase => {
                self.finish_erase().await?;
                Ok(ForgetReply::Forgotten)
            }
            Action::Forgotten => Ok(ForgetReply::Forgotten),
            Action::RetryLater {
                revision,
                supported_revision,
            } => Ok(ForgetReply::RetryLater {
                revision,
                supported_revision,
            }),
            Action::Admitted(coordinator) => {
                coordinator.mark_forgetting()?;
                drop(coordinator);
                self.arm_fallback().await;
                Ok(ForgetReply::Forgetting)
            }
        }
    }

    /// Erases a refused older-revision store without reading its lines.
    /// Transitions to [`TreeAdmission::Forgotten`] only once storage erasure
    /// succeeds so a failed delete can be retried by Home or the alarm.
    ///
    /// # Errors
    /// Returns an error if clearing the alarm or deleting storage fails.
    pub async fn erase_refused(&self) -> Result<(), TreeStoreError> {
        self.finish_erase().await
    }

    async fn finish_erase(&self) -> Result<(), TreeStoreError> {
        let _guard = self.alarm_gate.lock().await;
        self.platform
            .erase_storage()
            .await
            .map_err(|error| TreeStoreError::unavailable(error.to_string()))?;
        *self.state.borrow_mut() = TreeState::Forgotten;
        Ok(())
    }

    /// Runs the Tree's alarm cycle: due line deliveries (parallel across
    /// destination streams, ordered within each stream), directory publication,
    /// background VCS execution, owed-publication scheduling, erase progress
    /// when forgetting, and background paired-runner refresh.
    ///
    /// Callers must not overlap concurrent `alarm()` invocations (Cloudflare
    /// Durable Objects guarantee single-alarm execution; native supervisors
    /// serialize alarms on the actor's mailbox).
    ///
    /// An alarm starts a new call chain at depth 1 on Cloudflare, where a
    /// subrequest's depth is counted from the newest request the object
    /// received. Joining `project_directory` and the per-stream `deliver_to_line`
    /// futures starts all outbound RPCs on the first poll before awaiting any
    /// reply, keeping each fan-out leg one hop deep while preserving per-stream
    /// delivery order.
    ///
    /// # Errors
    /// Returns an error if erasing durable storage fails so the platform
    /// retries the alarm rather than stranding storage.
    pub async fn alarm(self: &Rc<Self>) -> Result<(), TreeStoreError>
    where
        D: 'static,
        P: 'static,
    {
        enum Action {
            FinishErase,
            Skip,
            Run,
        }
        let action = match &*self.state.borrow() {
            TreeState::Refused {
                forgetting: true, ..
            }
            | TreeState::Erasing { .. } => Action::FinishErase,
            TreeState::Admitted(_) => Action::Run,
            _ => Action::Skip,
        };
        match action {
            Action::FinishErase => return self.finish_erase().await,
            Action::Skip => return Ok(()),
            Action::Run => {}
        }

        self.arm_fallback().await;

        let (pending, update) = {
            let Some(coordinator) = self.coordinator() else {
                return Ok(());
            };
            let pending = match coordinator.alarm(self.platform.now_ms()) {
                Ok(pending) => pending,
                Err(error) => {
                    self.platform.report(&format!("tree alarm: {error}"));
                    Vec::new()
                }
            };
            let update = match coordinator.directory() {
                Ok(update) => update,
                Err(error) => {
                    self.platform
                        .report(&format!("tree alarm directory: {error}"));
                    None
                }
            };
            (pending, update)
        };

        // Group pending deliveries by destination so distinct lines deliver in
        // parallel while a single line's stream stays strictly ordered.
        let mut streams: BTreeMap<String, Vec<TreeDelivery>> = BTreeMap::new();
        for delivery in pending {
            streams
                .entry(delivery.envelope.stream.dst.clone())
                .or_default()
                .push(delivery);
        }

        let publish_fut = self.project_directory(update);
        let deliver_fut = async {
            let per_stream = streams.into_values().map(|deliveries| async move {
                for delivery in deliveries {
                    self.deliver_to_line(&delivery).await;
                }
            });
            join_all(per_stream).await;
        };
        let (_, ()) = join(publish_fut, deliver_fut).await;

        // A runner step may take minutes; deliveries do not wait on it.
        self.start_vcs();

        self.publish_later().await;
        self.schedule(None).await;

        let forgetting = self
            .coordinator()
            .is_some_and(|coordinator| coordinator.forgetting().unwrap_or(false));
        if forgetting && self.erase().await? {
            return Ok(());
        }
        let actor = Rc::clone(self);
        self.platform.spawn(Box::pin(async move {
            actor.pair_machines().await;
        }));
        Ok(())
    }

    /// Re-reads Home's proven paired runners once the cached read is stale.
    /// Concurrent callers coalesce onto the in-flight read.
    pub async fn pair_machines(&self) {
        if self.coordinator().is_none() || self.paired_fresh(self.platform.now_ms()) {
            return;
        }
        let _guard = self.pairing_gate.lock().await;
        if self.coordinator().is_none() || self.paired_fresh(self.platform.now_ms()) {
            return;
        }
        let paired = self.platform.paired_runners().await;
        if let Some(coordinator) = self.coordinator() {
            coordinator.pair_machines(paired);
            self.paired_at.set(Some(self.platform.now_ms()));
        }
    }

    // ---- Read pass-throughs ----

    /// Latest committed attachment baseline for `node` past `cursor`.
    ///
    /// # Errors
    /// Returns an error if the node is unknown or storage fails.
    pub fn attach(&self, node: &str, cursor: Option<u64>) -> Result<AttachOutcome, TreeStoreError> {
        let Some(coordinator) = self.coordinator() else {
            return Ok(AttachOutcome::RetryLater);
        };
        coordinator.attach(node, cursor).map(AttachOutcome::Frame)
    }

    /// Latest directory projection for Home, or `None` when not admitted or
    /// genesis is not yet published.
    ///
    /// # Errors
    /// Returns an error if reading the projection fails.
    pub fn directory(&self) -> Result<Option<DirectoryProjection>, TreeStoreError> {
        let Some(coordinator) = self.coordinator() else {
            return Ok(None);
        };
        Ok(coordinator.directory()?.map(|update| update.projection))
    }

    /// Latest wire attachment viewport for `node`.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn wire_attach(
        &self,
        node: &str,
        read: &AttachmentRead,
    ) -> Result<Option<AttachmentView>, TreeStoreError> {
        self.admitted()?.wire_attach(node, read)
    }

    /// Where a call-detail request reads `call_id`.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn call_target(
        &self,
        agent: Option<&str>,
        call_id: &str,
    ) -> Result<Option<CallTarget>, TreeStoreError> {
        self.admitted()?.call_target(agent, call_id)
    }

    /// Committed snapshot of node process/workspace targets.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn process_targets(
        &self,
        node: Option<&str>,
    ) -> Result<Vec<ProcessTarget>, TreeStoreError> {
        self.admitted()?.process_targets(node)
    }

    /// One child's transcript view for a root attachment.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn wire_agent(
        &self,
        agent: &str,
        read: &AgentRead,
    ) -> Result<Option<AgentView>, TreeStoreError> {
        self.admitted()?.wire_agent(agent, read)
    }

    /// The committed tree as the navigator's `TreeView`, refreshing paired
    /// runners first when stale.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub async fn topology(&self) -> Result<Option<TreeView>, TreeStoreError> {
        let _ = self.admitted()?;
        self.pair_machines().await;
        self.admitted()?.topology_view()
    }

    /// Active root turn id, if any.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn root_turn(&self) -> Result<Option<String>, TreeStoreError> {
        self.admitted()?.root_turn()
    }

    /// Root fork source, or `None` while busy.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn fork_source(&self) -> Result<Option<ForkSource>, TreeStoreError> {
        self.admitted()?.fork_source()
    }

    /// Root line object key, or `None` before the root has one.
    ///
    /// # Errors
    /// Returns an error if the tree is not admitted or reading fails.
    pub fn root_line(&self) -> Result<Option<String>, TreeStoreError> {
        self.admitted()?.root_line()
    }

    /// Whether `line` is a bound, open line of this tree. Returns `false` when
    /// not admitted.
    ///
    /// # Errors
    /// Returns an error if reading storage fails.
    pub fn has_line(&self, line: &str) -> Result<bool, TreeStoreError> {
        let Some(coordinator) = self.coordinator() else {
            return Ok(false);
        };
        coordinator.has_line(line)
    }

    // ---- Internal orchestration helpers ----

    fn coordinator(&self) -> Option<Rc<TreeCoordinator<D>>> {
        match &*self.state.borrow() {
            TreeState::Admitted(coordinator) => Some(Rc::clone(coordinator)),
            _ => None,
        }
    }

    fn admitted(&self) -> Result<Rc<TreeCoordinator<D>>, TreeStoreError> {
        match &*self.state.borrow() {
            TreeState::Admitted(coordinator) => Ok(Rc::clone(coordinator)),
            TreeState::Refused { reason, .. } => Err(TreeStoreError::unavailable(reason.clone())),
            TreeState::RetryLater { .. } | TreeState::Erasing { .. } | TreeState::Forgotten => {
                Err(TreeStoreError::unavailable("Tree not admitted"))
            }
        }
    }

    fn precheck_deliver(
        &self,
        batch: &[Envelope],
        ack: i64,
    ) -> Result<Option<DeliverOutcome>, TreeStoreError> {
        match &*self.state.borrow() {
            TreeState::Refused { .. } => {
                return Ok(Some(DeliverOutcome::Replies(Self::refused_deliveries(
                    batch,
                ))));
            }
            TreeState::RetryLater { .. } | TreeState::Erasing { .. } | TreeState::Forgotten => {
                return Ok(Some(DeliverOutcome::RetryLater));
            }
            TreeState::Admitted(_) => {}
        }
        if ack < 0 {
            return Err(TreeStoreError::corrupt("invalid tree delivery sequence"));
        }
        if batch.is_empty() {
            return Ok(Some(DeliverOutcome::Replies(Vec::new())));
        }
        Ok(None)
    }

    fn paired_fresh(&self, now: i64) -> bool {
        self.paired_at
            .get()
            .is_some_and(|at| now.saturating_sub(at) < PAIRED_TTL_MS)
    }

    fn is_acknowledged(&self, revision: u64) -> bool {
        self.acknowledged.get().is_some_and(|ack| revision <= ack)
    }

    fn record_acknowledged(&self, revision: u64) {
        let next = self
            .acknowledged
            .get()
            .map_or(revision, |ack| ack.max(revision));
        self.acknowledged.set(Some(next));
    }

    async fn deliver_to_line(&self, delivery: &TreeDelivery) {
        if self.coordinator().is_none() {
            return;
        }
        let stream = &delivery.envelope.stream;
        let seq = delivery.envelope.seq;
        let batch = std::slice::from_ref(&delivery.envelope);
        let reply = self
            .platform
            .deliver_to_line(&stream.dst, stream, batch, delivery.ack)
            .await;
        // Re-fetch after the await so a concurrent erase never sees stale writes.
        let Some(coordinator) = self.coordinator() else {
            return;
        };
        if let Ok(Some(Delivery::Receipt(receipt))) = reply
            && matches!(
                coordinator.acknowledge(&receipt, self.platform.now_ms()),
                Ok(Acknowledgement::Settled)
            )
        {
            return;
        }
        let failures = match coordinator.delivery_failed(&stream.dst) {
            Ok(failures) => failures,
            Err(error) => {
                self.platform
                    .report(&format!("tree delivery failure record: {error}"));
                return;
            }
        };
        let delay = redelivery::delay_ms(
            DELIVERY_RETRY_BASE_MS,
            failures,
            self.platform.jitter_ms(DELIVERY_RETRY_BASE_MS),
        );
        let deadline = self
            .platform
            .now_ms()
            .saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
        if let Err(error) = coordinator.retry_at(&stream.dst, seq, deadline) {
            self.platform
                .report(&format!("tree delivery retry schedule: {error}"));
        }
    }

    fn start_vcs(self: &Rc<Self>)
    where
        D: 'static,
        P: 'static,
    {
        if self.vcs_running.replace(true) {
            return;
        }
        // Construct the owned guard before `spawn` so dropping an unpolled
        // future still clears `vcs_running` and wakes any `erase()` waiters.
        let guard = VcsGuard(Rc::clone(self));
        self.platform.spawn(Box::pin(async move {
            guard.0.run_vcs_task().await;
            drop(guard);
        }));
    }

    async fn run_vcs_task(&self) {
        if let Some(coordinator) = self.coordinator()
            && let Err(error) = self.platform.run_vcs(&coordinator).await
        {
            self.platform.report(&format!("tree vcs stages: {error}"));
        }
        // What the run settled may owe deliveries or publication now.
        self.publish_later().await;
        self.schedule(Some(false)).await;
    }

    async fn wait_vcs(&self) {
        std::future::poll_fn(|cx| {
            if !self.vcs_running.get() {
                return Poll::Ready(());
            }
            self.vcs_waiters.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    async fn erase(&self) -> Result<bool, TreeStoreError> {
        // A deleted session has no turn left to hold up, so its erase waits
        // for any VCS run in flight, which may still settle a removal stage.
        self.wait_vcs().await;
        let lines = {
            let Some(coordinator) = self.coordinator() else {
                return Ok(true);
            };
            match coordinator.lines_after_close(self.platform.now_ms()) {
                Ok(lines) => lines,
                Err(error) => {
                    self.platform
                        .report(&format!("tree lines_after_close: {error}"));
                    return Ok(false);
                }
            }
        };
        // An undelivered close keeps its own redelivery alarm, and each removal
        // stage its own step timer.
        let Some(lines) = lines else {
            self.schedule(None).await;
            return Ok(false);
        };
        for line in lines {
            let forgotten = matches!(self.platform.forget_line(&line).await, Ok(true));
            if !forgotten {
                // A line that has not ended yet retries with shared redelivery
                // backoff, up to five minutes apart.
                let Some(coordinator) = self.coordinator() else {
                    return Ok(true);
                };
                let now = self.platform.now_ms();
                // The closing line's own messages wake this alarm early, often
                // several at once. Only a wait that ran out lengthens the next.
                if now >= self.forget_due.get() {
                    let failures = match coordinator.delivery_failed(FORGET_DST) {
                        Ok(failures) => failures,
                        Err(error) => {
                            self.platform
                                .report(&format!("tree forget failure record: {error}"));
                            1
                        }
                    };
                    let delay = redelivery::delay_ms(
                        FORGET_RETRY_MS,
                        failures,
                        self.platform.jitter_ms(FORGET_RETRY_MS),
                    );
                    self.forget_due
                        .set(now.saturating_add(i64::try_from(delay).unwrap_or(i64::MAX)));
                }
                drop(coordinator);
                let at = self.forget_due.get();
                let _guard = self.alarm_gate.lock().await;
                if let Err(error) = self.platform.set_alarm(Some(at)).await {
                    self.platform.report(&format!("tree forget alarm: {error}"));
                }
                return Ok(false);
            }
        }
        let _guard = self.alarm_gate.lock().await;
        // Release the coordinator handle before `erase_storage()` so native
        // SQLite closes before unlink, while staying in `Erasing` (never
        // `Forgotten`) until `erase_storage()` succeeds so retried alarms and
        // `forget()` calls finish erasing storage cleanly.
        let revision = match &*self.state.borrow() {
            TreeState::Admitted(coordinator) => coordinator.schema_revision(),
            TreeState::Erasing { revision } => *revision,
            _ => return Ok(true),
        };
        *self.state.borrow_mut() = TreeState::Erasing { revision };
        self.platform
            .erase_storage()
            .await
            .map_err(|error| TreeStoreError::unavailable(error.to_string()))?;
        *self.state.borrow_mut() = TreeState::Forgotten;
        Ok(true)
    }

    async fn project_directory(&self, update: Option<DirectoryUpdate>) -> Option<u64> {
        enum Next {
            None,
            Owe(i64),
            Schedule,
        }
        let update = update?;
        let revision = update.projection.revision;
        let failure = match self
            .platform
            .project_directory(&update.projection, &update.closed_lines)
            .await
        {
            Ok(true) => None,
            Ok(false) => Some("home did not acknowledge".to_owned()),
            Err(error) => Some(error.to_string()),
        };
        let next = {
            let Some(coordinator) = self.coordinator() else {
                return Some(revision);
            };
            if let Some(failure) = failure {
                self.platform.report(&format!(
                    "tree publication failed: {} revision {revision}: {failure}",
                    update.projection.stream.src
                ));
                if self.is_acknowledged(revision) {
                    Next::None
                } else {
                    match coordinator.delivery_failed(PUBLICATION_DST) {
                        Ok(failures) => {
                            let delay = redelivery::delay_ms(
                                DELIVERY_RETRY_BASE_MS,
                                failures,
                                self.platform.jitter_ms(DELIVERY_RETRY_BASE_MS),
                            );
                            let due_at = self
                                .platform
                                .now_ms()
                                .saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
                            Next::Owe(due_at)
                        }
                        Err(error) => {
                            self.platform
                                .report(&format!("tree publication: record: {error}"));
                            Next::None
                        }
                    }
                }
            } else {
                self.record_acknowledged(revision);
                match coordinator.paid_publication(revision) {
                    Ok(true) => Next::Schedule,
                    Ok(false) => Next::None,
                    Err(error) => {
                        self.platform
                            .report(&format!("tree publication: record: {error}"));
                        Next::None
                    }
                }
            }
        };
        match next {
            Next::None => {}
            Next::Owe(due_at) => self.owe(revision, due_at, true).await,
            Next::Schedule => self.schedule(None).await,
        }
        Some(revision)
    }

    async fn publish_later(&self) {
        let revision = {
            let Some(coordinator) = self.coordinator() else {
                return;
            };
            match coordinator.directory() {
                Ok(Some(update)) => update.projection.revision,
                Ok(None) => return,
                Err(error) => {
                    self.platform
                        .report(&format!("tree publish_later: {error}"));
                    return;
                }
            }
        };
        if !self.is_acknowledged(revision) {
            self.owe(revision, self.platform.now_ms(), false).await;
        }
    }

    async fn owe(&self, revision: u64, due_at: i64, failed: bool) {
        if self.is_acknowledged(revision) {
            return;
        }
        let changed = {
            let Some(coordinator) = self.coordinator() else {
                return;
            };
            match coordinator.owe_publication(revision, due_at, failed) {
                Ok(changed) => changed,
                Err(error) => {
                    self.platform
                        .report(&format!("tree publication: owe: {error}"));
                    false
                }
            }
        };
        if changed {
            self.schedule(None).await;
        }
    }

    async fn arm_fallback(&self) {
        let _guard = self.alarm_gate.lock().await;
        if self.coordinator().is_none() {
            return;
        }
        let now = self.platform.now_ms();
        let fallback = now.saturating_add(FALLBACK_ALARM_MS);
        let previous = match self.platform.get_alarm().await {
            Ok(previous) => previous,
            Err(error) => {
                self.platform
                    .report(&format!("tree fallback get_alarm: {error}"));
                return;
            }
        };
        if previous.is_none_or(|prev| prev <= now || prev > fallback)
            && let Err(error) = self.platform.set_alarm(Some(fallback)).await
        {
            self.platform
                .report(&format!("tree fallback set_alarm: {error}"));
        }
    }

    async fn schedule(&self, busy_override: Option<bool>) {
        let _guard = self.alarm_gate.lock().await;
        let at = {
            let Some(coordinator) = self.coordinator() else {
                return;
            };
            let busy = busy_override.unwrap_or_else(|| self.vcs_running.get());
            let deadline = match coordinator.next_alarm() {
                Ok(deadline) => deadline,
                Err(error) => {
                    self.platform.report(&format!("tree next_alarm: {error}"));
                    return;
                }
            };
            let now = self.platform.now_ms();
            let earliest = if busy {
                now.saturating_add(VCS_BUSY_MS)
            } else {
                now
            };
            let mut at = deadline.map(|deadline| deadline.max(earliest));
            if busy && let Ok(Some(owed)) = coordinator.owed_publication() {
                at = Some(at.map_or(owed.due_at, |current| current.min(owed.due_at)));
            }
            // A deleted tree keeps a bounded retry alarm until it has erased
            // itself, even if a distant timer remains in storage.
            if coordinator.forgetting().unwrap_or(false) {
                let retry = now.saturating_add(i64::try_from(FORGET_RETRY_MS).unwrap_or(i64::MAX));
                at = Some(at.map_or(retry, |deadline| deadline.min(retry)));
            }
            at
        };
        match self.platform.get_alarm().await {
            Ok(current) if current == at => return,
            Ok(_) => {}
            Err(error) => {
                self.platform.report(&format!("tree get_alarm: {error}"));
                return;
            }
        }
        // Re-check after awaiting `get_alarm` in case the tree was forgotten.
        if self.coordinator().is_none() {
            return;
        }
        if let Err(error) = self.platform.set_alarm(at).await {
            self.platform.report(&format!("tree set_alarm: {error}"));
        }
    }
}
