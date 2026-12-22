//! Sharded `LocalSet` actor supervisor and typed in-process [`ActorBus`].
//!
//! Architecture:
//! - **1 dedicated OS thread + `tokio::task::LocalSet`** exclusively owning
//!   `HomeActor<NativeHomePlatform>` so browser WebSocket fan-out and HTTP API
//!   calls are never starved by busy Lines.
//! - **`config.worker_shards` OS threads + `LocalSet`s** deterministically
//!   owning `TreeActor` and `LineActor` instances pinned by SHA-256 hash of
//!   actor ID.
//! - **Typed in-process [`ActorBus`]** dispatching `Send` `mpsc` + `oneshot`
//!   RPCs across `Home <-> Tree <-> Line`, spawning each handler onto the
//!   target `LocalSet` so re-entrant cycles (`Home -> Tree -> Home` or
//!   `Tree -> Line -> Tree` on the same shard) never deadlock.
//! - **LRU idle eviction & warm-line retention** honoring `config.line_warm_ms`
//!   and `config.max_open_actors`.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures_util::lock::Mutex as AsyncMutex;
use plakd_core::home::socket::{HomeHost, Opened, Upgrade, principal_tag};
use plakd_core::home::{
    DirectoryProjection, HistoryBatch, HistoryToolCall, HistoryToolReply, HomeActor, HomePlatform,
    HomeResponse, IngressIdentity, McpListingEntry, McpListingReport, ProcessTarget,
    ProjectionResult, RunnerLoad, RunnerRelayStatus, StopAnswer, StoredImage, UsageEvent,
};
use plakd_core::line::actor::{HostError, LineActor, LineHost as _, LocalFuture};
use plakd_core::line::codemode;
use plakd_core::line::history;
use plakd_core::line::ops::{self, QueueTracker};
use plakd_core::line::tools::LineTools;
use plakd_core::line::topology;
use plakd_core::line::{self, QueueEdit};
use plakd_core::runner::RunnerRoute;
use plakd_core::runner::channel::{RelayLegOpener, RunnerConfig};
use plakd_core::sql::{Database as _, Error as SqlError};
use plakd_core::tree::{
    DeliverOutcome, ForgetReply, TreeActor, TreePlatform, TreeStoreError, VcsHost,
};
use plakd_core::{Delivery, Envelope, Error, Result as CoreResult, Stream};
use plakd_wire_types::HostedSettings;
use plakous::model::SystemClock;
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::{HttpTransport, TokioRuntime};
use plakous::sessions::AgentSessions;
use plakous::subscriptions::SystemSubscriptionGateClock;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::LocalSet;
use url::Url;
use zeroize::Zeroizing;

use crate::alarms::{ActorTarget, AlarmWheel, DEFAULT_ALARM_RETRY_MS, now_unix_ms};
use crate::config::{HostConfig, RunnerEntry};
use crate::http_client::NativeHttpPorts;
use crate::line_host::{
    LineRuntimeContext, NativeLineHost, SharedDatabase, push_queue_snapshot, spawn_history_server,
};
use crate::runner_link::RunnerLink;
use crate::storage::{ActorStoreManager, StorageError};

/// Canonical owner principal admitted by [`HomeActor`] on native hosts.
pub const NATIVE_OWNER_PRINCIPAL: &str = crate::auth::UNIX_ADMIN_PRINCIPAL;

const MAILBOX_CAPACITY: usize = 1024;
const WS_OUTBOUND_CAPACITY: usize = 1024;
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// Error starting or shutting down the actor supervisor.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    /// Home store admission failed.
    #[error("home admission failed: {0}")]
    HomeAdmission(String),
    /// Home store is at a newer revision than this build can read.
    #[error("home store revision {stored} is newer than supported revision {readable}")]
    NewerHomeRevision {
        /// Stored revision on disk.
        stored: u64,
        /// Highest revision this build reads.
        readable: u64,
    },
    /// Underlying storage error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Could not spawn a supervisor thread or Tokio runtime.
    #[error("supervisor runtime failure: {0}")]
    Runtime(String),
}

/// Outbound frames + close channel returned to the WebSocket pump task for an
/// accepted `/wire` client connection.
pub struct NativeSocketStreams {
    /// Accepted socket handle used for subsequent `HomeActor::message`/`closed` calls.
    pub socket: NativeSocket,
    /// Ordered outbound text frames produced by `HomeSockets`.
    pub frames_rx: mpsc::Receiver<String>,
    /// Dedicated close signal `(code, reason)` that bypasses data backpressure.
    pub close_rx: oneshot::Receiver<(u16, String)>,
}

struct NativeSocketInner {
    id: u64,
    tag: String,
    open: AtomicBool,
    buffered_bytes: AtomicU64,
    attachment: Mutex<Option<String>>,
    frames_tx: mpsc::Sender<String>,
    close_tx: Mutex<Option<oneshot::Sender<(u16, String)>>>,
}

/// Typed in-process WebSocket handle backing `HomeHost::Socket`.
#[derive(Clone)]
pub struct NativeSocket(Arc<NativeSocketInner>);

impl NativeSocket {
    fn new(id: u64, tag: String) -> (Self, NativeSocketStreams) {
        let (frames_tx, frames_rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (close_tx, close_rx) = oneshot::channel();
        let socket = Self(Arc::new(NativeSocketInner {
            id,
            tag,
            open: AtomicBool::new(true),
            buffered_bytes: AtomicU64::new(0),
            attachment: Mutex::new(None),
            frames_tx,
            close_tx: Mutex::new(Some(close_tx)),
        }));
        let streams = NativeSocketStreams {
            socket: socket.clone(),
            frames_rx,
            close_rx,
        };
        (socket, streams)
    }

    /// Stable socket identifier within this host activation.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// True while the socket has not been closed.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.0.open.load(Ordering::Acquire)
    }

    /// Queued outbound bytes not yet written to the WebSocket sink.
    #[must_use]
    pub fn buffered_bytes(&self) -> u64 {
        self.0.buffered_bytes.load(Ordering::Acquire)
    }

    /// Called by the WebSocket writer task once a frame of `len` bytes has been
    /// written to the underlying sink.
    pub fn release_buffered(&self, len: usize) {
        let delta = u64::try_from(len).unwrap_or(u64::MAX);
        let _ = self
            .0
            .buffered_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(delta))
            });
    }

    /// Marks the socket closed and delivers `(code, reason)` to the writer task.
    pub fn close_with(&self, code: u16, reason: &str) {
        if self.0.open.swap(false, Ordering::AcqRel)
            && let Some(tx) = self
                .0
                .close_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            let _ = tx.send((code, reason.to_owned()));
        }
    }

    /// Marks the socket closed without sending another close frame (e.g. peer closed).
    pub fn mark_closed(&self) {
        self.0.open.store(false, Ordering::Release);
    }

    fn tag(&self) -> &str {
        &self.0.tag
    }

    fn attachment(&self) -> Option<String> {
        self.0
            .attachment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_attachment(&self, value: String) {
        *self
            .0
            .attachment
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(value);
    }

    fn enqueue_frames(&self, frames: &[String]) -> CoreResult<()> {
        if !self.is_open() {
            return Ok(());
        }
        for frame in frames {
            let bytes = u64::try_from(frame.len()).unwrap_or(u64::MAX);
            self.0.buffered_bytes.fetch_add(bytes, Ordering::AcqRel);
            if self.0.frames_tx.try_send(frame.clone()).is_err() {
                self.release_buffered(frame.len());
                self.close_with(1011, "socket output full");
                return Err(Error::Protocol("socket send failed"));
            }
        }
        Ok(())
    }
}

/// Shared lock-free observability counters exposed to `/_host/status` and LRU eviction.
#[derive(Default)]
pub struct SupervisorCounters {
    open_trees: AtomicUsize,
    open_lines: AtomicUsize,
    active_ws_sockets: AtomicUsize,
}

impl SupervisorCounters {
    /// Currently open Tree actor count across all shards.
    #[must_use]
    pub fn open_trees(&self) -> usize {
        self.open_trees.load(Ordering::Acquire)
    }

    /// Currently open Line actor count across all shards.
    #[must_use]
    pub fn open_lines(&self) -> usize {
        self.open_lines.load(Ordering::Acquire)
    }

    /// Currently open `/wire` WebSocket connections.
    #[must_use]
    pub fn active_ws_sockets(&self) -> usize {
        self.active_ws_sockets.load(Ordering::Acquire)
    }

    fn total_open_actors(&self) -> usize {
        self.open_trees() + self.open_lines()
    }
}

/// Typed `Send` RPC handle connecting HTTP/WS servers, `Home`, `Tree`, and `Line` actors.
#[derive(Clone)]
pub struct ActorBus {
    home_tx: mpsc::Sender<HomeMsg>,
    shards: Arc<[mpsc::Sender<ShardMsg>]>,
    counters: Arc<SupervisorCounters>,
}

impl ActorBus {
    /// Shared observability counters.
    #[must_use]
    pub fn counters(&self) -> &Arc<SupervisorCounters> {
        &self.counters
    }

    fn shard_for(&self, id: &str) -> &mpsc::Sender<ShardMsg> {
        let index = shard_for_id(id, self.shards.len());
        &self.shards[index]
    }

    pub(crate) fn fire_alarm(&self, target: ActorTarget) -> bool {
        match target {
            ActorTarget::Home => !matches!(
                self.home_tx.try_send(HomeMsg::Alarm),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            ActorTarget::Tree(tree_id) => !matches!(
                self.shard_for(&tree_id)
                    .try_send(ShardMsg::TreeAlarm { tree_id }),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            ActorTarget::Line(line_id) => !matches!(
                self.shard_for(&line_id)
                    .try_send(ShardMsg::LineAlarm { line_id }),
                Err(mpsc::error::TrySendError::Full(_))
            ),
        }
    }

    // ---- Home RPCs ----

    /// Checks whether `identity` is authorized for admin (`admin = true`) or browser calls.
    pub async fn home_authorizes(
        &self,
        identity: IngressIdentity,
        admin: bool,
    ) -> CoreResult<bool> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::Authorizes {
                identity,
                admin,
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("home actor is unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("home actor dropped reply"))?
    }

    /// Dispatches an owner `/admin/*` HTTP operation on `HomeActor`.
    pub async fn home_admin(
        &self,
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
    ) -> CoreResult<HomeResponse> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::Admin {
                identity,
                operation,
                body,
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("home actor is unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("home actor dropped reply"))?
    }

    /// Dispatches a browser `/api/*` HTTP operation on `HomeActor`.
    pub async fn home_browser(
        &self,
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
    ) -> CoreResult<HomeResponse> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::Browser {
                identity,
                operation,
                body,
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("home actor is unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("home actor dropped reply"))?
    }

    /// Reads the stored raw settings JSON (for atomic backup export), if any.
    pub async fn home_stored_settings_json(&self) -> Option<String> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::StoredSettings { reply })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    /// Issues a one-use `/wire` upgrade ticket for `identity`.
    pub async fn home_open_wire(&self, identity: &IngressIdentity) -> CoreResult<Opened> {
        let encoded = serde_json::to_string(identity)?;
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::OpenWire {
                identity_json: encoded,
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("home actor is unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("home actor dropped reply"))?
    }

    /// Redeems a `/wire/<ticket>` upgrade on `HomeActor` and returns the
    /// accepted [`NativeSocketStreams`] when `Upgrade::Accepted`.
    pub async fn home_upgrade_wire(
        &self,
        ticket: String,
    ) -> CoreResult<Result<NativeSocketStreams, Upgrade>> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::UpgradeWire { ticket, reply })
            .await
            .map_err(|_| Error::Protocol("home actor is unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("home actor dropped reply"))?
    }

    /// Delivers one inbound WebSocket frame (`Some(text)` for text, `None` for binary).
    pub async fn home_wire_message(&self, socket: NativeSocket, text: Option<String>) {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::WireMessage {
                socket,
                text,
                reply,
            })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Notifies `HomeActor` that a `/wire` socket closed.
    pub async fn home_wire_closed(&self, socket: NativeSocket) {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::WireClosed { socket, reply })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Closes all active `/wire` client sockets with `(code, reason)` (e.g. `1012` on drain).
    pub async fn home_close_all_sockets(&self, code: u16, reason: &str) -> usize {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::CloseAllSockets {
                code,
                reason: reason.to_owned(),
                reply,
            })
            .await
            .is_err()
        {
            return 0;
        }
        rx.await.unwrap_or(0)
    }

    /// Closes all active `/wire` sockets belonging to `principal`.
    pub async fn home_close_principal_sockets(&self, principal: &str) {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::ClosePrincipalSockets {
                principal: principal.to_owned(),
                reply,
            })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    pub(crate) async fn home_paired_runners(&self) -> Option<BTreeMap<String, String>> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::PairedRunners { reply })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    pub(crate) async fn home_project_directory(
        &self,
        projection: DirectoryProjection,
        closed_lines: Vec<String>,
    ) -> Result<bool, HostError> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::ProjectDirectory {
                projection,
                closed_lines,
                reply,
            })
            .await
            .map_err(|_| HostError::from("home actor is unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("home actor dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) fn home_project_deltas(&self, frame: Value) {
        let _ = self.home_tx.try_send(HomeMsg::ProjectDeltas { frame });
    }

    pub(crate) async fn home_project_queue(&self, frame: Value) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::ProjectQueue { frame, reply })
            .await
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    pub(crate) async fn home_settings_at(
        &self,
        revision: u64,
    ) -> Result<Option<HostedSettings>, String> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::SettingsAt { revision, reply })
            .await
            .map_err(|_| "home actor is unavailable".to_owned())?;
        rx.await
            .map_err(|_| "home actor dropped reply".to_owned())?
    }

    pub(crate) async fn home_staged_export(
        &self,
        line: &str,
        head: &str,
        digest: &str,
    ) -> Result<Option<String>, String> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::StagedExport {
                line: line.to_owned(),
                head: head.to_owned(),
                digest: digest.to_owned(),
                reply,
            })
            .await
            .map_err(|_| "home actor is unavailable".to_owned())?;
        rx.await
            .map_err(|_| "home actor dropped reply".to_owned())?
    }

    pub(crate) async fn home_command_images(
        &self,
        command_id: &str,
    ) -> Result<Vec<StoredImage>, HostError> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::CommandImages {
                command_id: command_id.to_owned(),
                reply,
            })
            .await
            .map_err(|_| HostError::from("home actor is unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("home actor dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) async fn home_delete_command_images(
        &self,
        command_id: &str,
    ) -> Result<(), HostError> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::DeleteCommandImages {
                command_id: command_id.to_owned(),
                reply,
            })
            .await
            .map_err(|_| HostError::from("home actor is unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("home actor dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) fn home_record_usage(&self, event: UsageEvent) {
        let _ = self.home_tx.try_send(HomeMsg::RecordUsage { event });
    }

    pub(crate) fn home_index_history(&self, batch: HistoryBatch) {
        let _ = self.home_tx.try_send(HomeMsg::IndexHistory { batch });
    }

    pub(crate) async fn home_history_tool(
        &self,
        call: HistoryToolCall,
    ) -> Result<HistoryToolReply, String> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::HistoryTool { call, reply })
            .await
            .map_err(|_| "home actor is unavailable".to_owned())?;
        rx.await
            .map_err(|_| "home actor dropped reply".to_owned())?
    }

    pub(crate) async fn home_catalog(&self, kind: &'static str, key: &str) -> Option<String> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::CatalogGet {
                kind,
                key: key.to_owned(),
                reply,
            })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    pub(crate) fn home_share_catalog(&self, kind: &'static str, key: String, snapshot: String) {
        let _ = self.home_tx.try_send(HomeMsg::CatalogPut {
            kind,
            key,
            snapshot,
        });
    }

    pub(crate) async fn home_mcp_listing(&self, key: &str) -> Option<McpListingEntry> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(HomeMsg::McpListingGet {
                key: key.to_owned(),
                reply,
            })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    pub(crate) fn home_record_mcp_listing(&self, key: &str, report: McpListingReport) {
        let _ = self.home_tx.try_send(HomeMsg::McpListingRecord {
            key: key.to_owned(),
            report,
        });
    }

    // ---- Tree RPCs ----

    pub(crate) async fn tree_deliver_batch(
        &self,
        tree_key: &str,
        stream: Stream,
        batch: Vec<Envelope>,
        ack: i64,
    ) -> Result<Vec<Delivery>, HostError> {
        let tree_id = strip_actor_prefix(tree_key, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeDeliver {
                tree_id,
                stream,
                batch,
                ack,
                reply,
            })
            .await
            .map_err(|_| HostError::from("tree shard unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("tree shard dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) async fn tree_has_line(&self, tree_key: &str, line_key: &str) -> bool {
        let tree_id = strip_actor_prefix(tree_key, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        if self
            .shard_for(&tree_id)
            .send(ShardMsg::TreeHasLine {
                tree_id,
                line_key: line_key.to_owned(),
                reply,
            })
            .await
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    pub(crate) async fn tree_process_targets(
        &self,
        tree_id: &str,
        node: Option<&str>,
    ) -> CoreResult<Vec<ProcessTarget>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeProcessTargets {
                tree_id,
                node: node.map(str::to_owned),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_root_turn(&self, tree_id: &str) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeRootTurn { tree_id, reply })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_topology(&self, tree_id: &str) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeTopology { tree_id, reply })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_wire_attach(
        &self,
        tree_id: &str,
        agent: &str,
        read_json: &str,
    ) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeWireAttach {
                tree_id,
                agent: agent.to_owned(),
                read_json: read_json.to_owned(),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_call_target(
        &self,
        tree_id: &str,
        agent: Option<&str>,
        call: &str,
    ) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeCallTarget {
                tree_id,
                agent: agent.map(str::to_owned),
                call: call.to_owned(),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_wire_agent(
        &self,
        tree_id: &str,
        agent: &str,
        read_json: &str,
    ) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeWireAgent {
                tree_id,
                agent: agent.to_owned(),
                read_json: read_json.to_owned(),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_fork_source(&self, tree_id: &str) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeForkSource { tree_id, reply })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_close_for_delete(&self, tree_id: &str) -> CoreResult<bool> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeCloseForDelete { tree_id, reply })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_root_line(&self, tree_id: &str) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeRootLine { tree_id, reply })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    pub(crate) async fn tree_forget(&self, tree_id: &str) -> CoreResult<Option<String>> {
        let tree_id = strip_actor_prefix(tree_id, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::TreeForget { tree_id, reply })
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    // ---- Line RPCs ----

    pub(crate) async fn line_deliver(
        &self,
        line_key: &str,
        stream: Stream,
        batch: Vec<Envelope>,
        ack: i64,
    ) -> Result<Option<Delivery>, HostError> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineDeliver {
                line_id,
                stream,
                batch,
                ack,
                reply,
            })
            .await
            .map_err(|_| HostError::from("line shard unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("line shard dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) async fn line_closable_for_delete(
        &self,
        line_key: &str,
    ) -> Result<Option<Vec<String>>, HostError> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineClosableForDelete { line_id, reply })
            .await
            .map_err(|_| HostError::from("line shard unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("line shard dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) async fn line_forget(&self, line_key: &str) -> Result<bool, HostError> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineForget { line_id, reply })
            .await
            .map_err(|_| HostError::from("line shard unavailable"))?;
        rx.await
            .map_err(|_| HostError::from("line shard dropped reply"))?
            .map_err(HostError::from)
    }

    pub(crate) async fn line_edit_queue(
        &self,
        line_key: &str,
        edit: QueueEdit,
    ) -> CoreResult<Option<bool>> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineEditQueue {
                line_id,
                edit,
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(crate) async fn line_queue(&self, line_key: &str) -> CoreResult<Option<String>> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineQueue { line_id, reply })
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(crate) async fn line_call_detail(
        &self,
        line_key: &str,
        call: &str,
    ) -> CoreResult<Option<String>> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineCallDetail {
                line_id,
                call: call.to_owned(),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(crate) async fn line_export_history(
        &self,
        line_key: &str,
        head: &str,
    ) -> CoreResult<String> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineExportHistory {
                line_id,
                head: head.to_owned(),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(crate) async fn line_compact(
        &self,
        line_key: &str,
        operation: &str,
    ) -> CoreResult<Option<String>> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineCompact {
                line_id,
                operation: operation.to_owned(),
                reply,
            })
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(crate) async fn line_deliver_now(&self, line_key: &str) -> CoreResult<bool> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::LineDeliverNow { line_id, reply })
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(crate) async fn line_stop_processes(
        &self,
        line_key: &str,
        id: Option<&str>,
        interrupt: bool,
    ) -> StopAnswer {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        if self
            .shard_for(&line_id)
            .send(ShardMsg::LineStopProcesses {
                line_id,
                id: id.map(str::to_owned),
                interrupt,
                reply,
            })
            .await
            .is_err()
        {
            return StopAnswer::Unknown;
        }
        rx.await.unwrap_or(StopAnswer::Unknown)
    }

    /// Returns `true` when all open Line/Tree shards have no active turns or
    /// in-flight background work.
    pub async fn all_shards_quiescent(&self) -> bool {
        for tx in self.shards.iter() {
            let (reply, rx) = oneshot::channel();
            if tx.send(ShardMsg::IsQuiescent { reply }).await.is_err() {
                continue;
            }
            if !rx.await.unwrap_or(true) {
                return false;
            }
        }
        true
    }
}

/// Owned supervisor managing the Home OS thread, `worker_shards` OS threads,
/// and the durable [`AlarmWheel`].
pub struct ActorSupervisor {
    home_id: String,
    bus: ActorBus,
    alarms: Arc<AlarmWheel>,
    alarm_shutdown: Option<watch::Sender<bool>>,
    alarm_task: Option<tokio::task::JoinHandle<()>>,
    home_thread: Option<JoinHandle<()>>,
    shard_threads: Vec<JoinHandle<()>>,
}

/// Startup parameters for [`ActorSupervisor::start`].
pub struct SupervisorParams {
    /// Validated host configuration.
    pub config: HostConfig,
    /// Actor SQLite store manager.
    pub stores: Arc<ActorStoreManager>,
    /// Outbound HTTP ports (`web`, `gateway`, `mcp`).
    pub http_ports: NativeHttpPorts,
    /// Optional gateway caller key (empty string when gateway is unconfigured).
    pub gateway_key: Zeroizing<String>,
    /// Optional host Ed25519 runner edge private key (base64url PKCS#8).
    pub runner_edge_key: Option<Zeroizing<String>>,
    /// Optional in-process runner-link relay.
    pub runner_link: Option<Arc<RunnerLink>>,
    /// Resolved deployment-level `LineTools`.
    pub line_tools: Arc<LineTools>,
    /// Runner protocol version triple advertised during carrier pairing.
    pub runner_version: VersionTriple,
    /// Build identifier reported in diagnostics and `/wire` handshake.
    pub binary_id: String,
    /// Whether preview-only test hooks (`PUT /admin/test/runner-pins/*`) are enabled.
    pub test_hooks: bool,
}

impl ActorSupervisor {
    /// Starts the dedicated Home thread, `config.worker_shards` worker threads,
    /// admits `HomeActor`, scans persisted alarms, and spawns the alarm wheel.
    pub async fn start(params: SupervisorParams) -> Result<Self, SupervisorError> {
        let shard_count = params.config.worker_shards.max(1);
        let alarms = Arc::new(AlarmWheel::new());
        let counters = Arc::new(SupervisorCounters::default());

        let (home_tx, home_rx) = mpsc::channel::<HomeMsg>(MAILBOX_CAPACITY);
        let mut shard_senders = Vec::with_capacity(shard_count);
        let mut shard_receivers = Vec::with_capacity(shard_count);
        for _ in 0..shard_count {
            let (tx, rx) = mpsc::channel::<ShardMsg>(MAILBOX_CAPACITY);
            shard_senders.push(tx);
            shard_receivers.push(rx);
        }

        let bus = ActorBus {
            home_tx,
            shards: Arc::from(shard_senders),
            counters: Arc::clone(&counters),
        };

        let runners_json = params
            .config
            .runners_json()
            .map_err(|error| SupervisorError::Runtime(error.to_string()))?;
        let runner_version = params.runner_version;
        let gateway_key = Arc::new(params.gateway_key);
        let runner_edge_key = params.runner_edge_key.map(Arc::new);

        // Start Home thread and await HomeActor::admit so we know `home_id`.
        let (ready_tx, ready_rx) = oneshot::channel::<Result<String, SupervisorError>>();
        let home_thread = {
            let stores = Arc::clone(&params.stores);
            let bus = bus.clone();
            let alarms = Arc::clone(&alarms);
            let counters = Arc::clone(&counters);
            let http_ports = params.http_ports.clone();
            let gateway_key = Arc::clone(&gateway_key);
            let runner_edge_key = runner_edge_key.clone();
            let runner_link = params.runner_link.clone();
            let runner_version = runner_version.clone();
            let runners = params.config.runners.clone();
            let runners_json = runners_json.clone();
            let binary_id = params.binary_id.clone();
            let test_hooks = params.test_hooks;

            thread::Builder::new()
                .name("plak-home".to_owned())
                .spawn(move || {
                    run_home_thread(
                        home_rx,
                        ready_tx,
                        stores,
                        bus,
                        alarms,
                        counters,
                        http_ports,
                        gateway_key,
                        runner_edge_key,
                        runner_link,
                        runner_version,
                        runners,
                        runners_json,
                        binary_id,
                        test_hooks,
                    );
                })
                .map_err(|error| SupervisorError::Runtime(format!("spawn plak-home: {error}")))?
        };

        let home_id = match ready_rx.await {
            Ok(Ok(id)) => id,
            Ok(Err(error)) => {
                let _ = home_thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = home_thread.join();
                return Err(SupervisorError::HomeAdmission(
                    "home thread exited before admission".to_owned(),
                ));
            }
        };

        let runner_config = Arc::new(RunnerConfig::parse(
            &home_id,
            runner_edge_key.as_deref().map_or("", |k| k.as_str()),
            &runners_json,
        ));
        let line_ctx = LineRuntimeContext {
            stores: Arc::clone(&params.stores),
            bus: bus.clone(),
            alarms: Arc::clone(&alarms),
            http_ports: params.http_ports,
            gateway_key,
            runner_config: Arc::clone(&runner_config),
            runner_link: params.runner_link.clone(),
            runner_version: runner_version.clone(),
            line_tools: params.line_tools,
            runtime: Arc::new(TokioRuntime::new()),
            gate_clock: Arc::new(SystemSubscriptionGateClock::default()),
            utc: Arc::new(SystemClock),
        };

        // Start deterministic worker shards.
        let mut shard_threads = Vec::with_capacity(shard_count);
        for (index, rx) in shard_receivers.into_iter().enumerate() {
            let line_ctx = line_ctx.clone();
            let counters = Arc::clone(&counters);
            let line_warm_ms = params.config.line_warm_ms;
            let max_open_actors = params.config.max_open_actors;
            let handle = thread::Builder::new()
                .name(format!("plak-shard-{index}"))
                .spawn(move || {
                    run_worker_shard(rx, line_ctx, counters, line_warm_ms, max_open_actors);
                })
                .map_err(|error| {
                    SupervisorError::Runtime(format!("spawn plak-shard-{index}: {error}"))
                })?;
            shard_threads.push(handle);
        }

        // Scan persisted Tree/Line SQLite stores read-only to arm boot alarms.
        alarms.scan_persisted(&params.stores, now_unix_ms())?;

        // Launch the AlarmWheel driver on the caller's Tokio runtime.
        let (alarm_shutdown_tx, alarm_shutdown_rx) = watch::channel(false);
        let wheel_bus = bus.clone();
        let alarm_task = tokio::spawn(Arc::clone(&alarms).run(
            move |target| wheel_bus.fire_alarm(target),
            alarm_shutdown_rx,
        ));

        Ok(Self {
            home_id,
            bus,
            alarms,
            alarm_shutdown: Some(alarm_shutdown_tx),
            alarm_task: Some(alarm_task),
            home_thread: Some(home_thread),
            shard_threads,
        })
    }

    /// Admitted stable Home UUID.
    #[must_use]
    pub fn home_id(&self) -> &str {
        &self.home_id
    }

    /// Typed RPC bus into Home and all worker shards.
    #[must_use]
    pub fn bus(&self) -> ActorBus {
        self.bus.clone()
    }

    /// Shared alarm wheel handle.
    #[must_use]
    pub fn alarms(&self) -> &Arc<AlarmWheel> {
        &self.alarms
    }

    /// Stops the alarm wheel, shuts down every worker shard and the Home thread,
    /// and joins all OS threads so every SQLite handle is dropped cleanly before
    /// final `wal_checkpoint(TRUNCATE)`.
    pub async fn shutdown(&mut self) {
        if let Some(tx) = self.alarm_shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.alarm_task.take() {
            let _ = task.await;
        }
        for tx in self.bus.shards.iter() {
            let _ = tx.send(ShardMsg::Shutdown).await;
        }
        let shard_threads = std::mem::take(&mut self.shard_threads);
        let _ = tokio::task::spawn_blocking(move || {
            for handle in shard_threads {
                let _ = handle.join();
            }
        })
        .await;

        let _ = self.bus.home_tx.send(HomeMsg::Shutdown).await;
        if let Some(handle) = self.home_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for ActorSupervisor {
    fn drop(&mut self) {
        if let Some(tx) = self.alarm_shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.alarm_task.take() {
            task.abort();
        }
        for tx in self.bus.shards.iter() {
            let _ = tx.try_send(ShardMsg::Shutdown);
        }
        for handle in self.shard_threads.drain(..) {
            let _ = handle.join();
        }
        let _ = self.bus.home_tx.try_send(HomeMsg::Shutdown);
        if let Some(handle) = self.home_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Deterministic shard assignment by SHA-256 of actor ID.
#[must_use]
pub fn shard_for_id(id: &str, shard_count: usize) -> usize {
    if shard_count <= 1 {
        return 0;
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    let hash = u64::from_be_bytes(head);
    usize::try_from(hash % u64::try_from(shard_count).unwrap_or(1)).unwrap_or(0)
}

fn strip_actor_prefix<'a>(key: &'a str, prefix: &str) -> &'a str {
    key.strip_prefix(prefix).unwrap_or(key)
}

fn random_u64() -> u64 {
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        u64::from_le_bytes(bytes)
    } else {
        0
    }
}

// ============================================================================
// Home Thread & NativeHomePlatform
// ============================================================================

enum HomeMsg {
    Authorizes {
        identity: IngressIdentity,
        admin: bool,
        reply: oneshot::Sender<CoreResult<bool>>,
    },
    Admin {
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
        reply: oneshot::Sender<CoreResult<HomeResponse>>,
    },
    Browser {
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
        reply: oneshot::Sender<CoreResult<HomeResponse>>,
    },
    StoredSettings {
        reply: oneshot::Sender<Option<String>>,
    },
    OpenWire {
        identity_json: String,
        reply: oneshot::Sender<CoreResult<Opened>>,
    },
    UpgradeWire {
        ticket: String,
        reply: oneshot::Sender<CoreResult<Result<NativeSocketStreams, Upgrade>>>,
    },
    WireMessage {
        socket: NativeSocket,
        text: Option<String>,
        reply: oneshot::Sender<()>,
    },
    WireClosed {
        socket: NativeSocket,
        reply: oneshot::Sender<()>,
    },
    CloseAllSockets {
        code: u16,
        reason: String,
        reply: oneshot::Sender<usize>,
    },
    ClosePrincipalSockets {
        principal: String,
        reply: oneshot::Sender<()>,
    },
    PairedRunners {
        reply: oneshot::Sender<Option<BTreeMap<String, String>>>,
    },
    ProjectDirectory {
        projection: DirectoryProjection,
        closed_lines: Vec<String>,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    ProjectDeltas {
        frame: Value,
    },
    ProjectQueue {
        frame: Value,
        reply: oneshot::Sender<bool>,
    },
    SettingsAt {
        revision: u64,
        reply: oneshot::Sender<Result<Option<HostedSettings>, String>>,
    },
    StagedExport {
        line: String,
        head: String,
        digest: String,
        reply: oneshot::Sender<Result<Option<String>, String>>,
    },
    CommandImages {
        command_id: String,
        reply: oneshot::Sender<Result<Vec<StoredImage>, String>>,
    },
    DeleteCommandImages {
        command_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RecordUsage {
        event: UsageEvent,
    },
    IndexHistory {
        batch: HistoryBatch,
    },
    HistoryTool {
        call: HistoryToolCall,
        reply: oneshot::Sender<Result<HistoryToolReply, String>>,
    },
    CatalogGet {
        kind: &'static str,
        key: String,
        reply: oneshot::Sender<Option<String>>,
    },
    CatalogPut {
        kind: &'static str,
        key: String,
        snapshot: String,
    },
    McpListingGet {
        key: String,
        reply: oneshot::Sender<Option<McpListingEntry>>,
    },
    McpListingRecord {
        key: String,
        report: McpListingReport,
    },
    Alarm,
    Shutdown,
}

struct NativeHomePlatform {
    db: SharedDatabase,
    bus: ActorBus,
    alarms: Arc<AlarmWheel>,
    counters: Arc<SupervisorCounters>,
    binary_id: String,
    test_hooks: bool,
    gateway_transport: Arc<dyn HttpTransport + Send + Sync>,
    gateway_key: Arc<Zeroizing<String>>,
    runner_edge_key: Option<Arc<Zeroizing<String>>>,
    runner_link: Option<Arc<RunnerLink>>,
    runner_version: VersionTriple,
    runners: BTreeMap<String, RunnerEntry>,
    runners_json: String,
    home_id: OnceCell<String>,
    runner_config: OnceCell<RunnerConfig>,
    next_socket_id: Cell<u64>,
    sockets: RefCell<BTreeMap<u64, NativeSocket>>,
    pending_accept: RefCell<Option<NativeSocketStreams>>,
}

impl NativeHomePlatform {
    fn set_home_id(&self, home_id: String) {
        let edge = self.runner_edge_key.as_deref().map_or("", |k| k.as_str());
        let config = RunnerConfig::parse(&home_id, edge, &self.runners_json);
        let _ = self.home_id.set(home_id);
        let _ = self.runner_config.set(config);
    }

    fn take_pending_accept(&self) -> Option<NativeSocketStreams> {
        self.pending_accept.borrow_mut().take()
    }

    fn unregister_socket(&self, socket: &NativeSocket) {
        if self.sockets.borrow_mut().remove(&socket.id()).is_some() {
            self.counters
                .active_ws_sockets
                .fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn close_all_sockets(&self, code: u16, reason: &str) -> usize {
        let sockets: Vec<NativeSocket> = self.sockets.borrow().values().cloned().collect();
        let count = sockets.len();
        for socket in sockets {
            socket.close_with(code, reason);
        }
        count
    }
}

impl HomeHost for NativeHomePlatform {
    type Database = SharedDatabase;
    type Socket = NativeSocket;

    fn database(&self) -> &Self::Database {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }

    fn attachment(&self, socket: &Self::Socket) -> CoreResult<Option<String>> {
        Ok(socket.attachment())
    }

    fn save(&self, socket: &Self::Socket, connection: &str) -> CoreResult<()> {
        socket.set_attachment(connection.to_owned());
        Ok(())
    }

    fn buffered(&self, socket: &Self::Socket) -> CoreResult<Option<u64>> {
        Ok(socket.is_open().then(|| socket.buffered_bytes()))
    }

    fn send(&self, socket: &Self::Socket, frames: &[String]) -> CoreResult<()> {
        socket.enqueue_frames(frames)
    }

    fn close(&self, socket: &Self::Socket, code: u16, reason: &str) -> CoreResult<()> {
        socket.close_with(code, reason);
        Ok(())
    }

    fn accept(&self, tag: &str) -> CoreResult<Self::Socket> {
        let id = self.next_socket_id.get().wrapping_add(1);
        self.next_socket_id.set(id);
        let (socket, streams) = NativeSocket::new(id, tag.to_owned());
        self.sockets.borrow_mut().insert(id, socket.clone());
        self.counters
            .active_ws_sockets
            .fetch_add(1, Ordering::AcqRel);
        *self.pending_accept.borrow_mut() = Some(streams);
        Ok(socket)
    }

    fn random_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(task);
    }

    fn root_turn<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_root_turn(tree))
    }

    fn edit_queue<'a>(
        &'a self,
        line: &'a str,
        edit: &'a QueueEdit,
    ) -> LocalFuture<'a, CoreResult<Option<bool>>> {
        let edit = edit.clone();
        Box::pin(self.bus.line_edit_queue(line, edit))
    }

    fn sleep(&self, ms: u32) -> LocalFuture<'_, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(u64::from(ms))))
    }

    fn topology<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_topology(tree))
    }

    fn wire_attach<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_wire_attach(tree, agent, read))
    }

    fn call_target<'a>(
        &'a self,
        tree: &'a str,
        agent: Option<&'a str>,
        call: &'a str,
    ) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_call_target(tree, agent, call))
    }

    fn wire_agent<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_wire_agent(tree, agent, read))
    }

    fn queue<'a>(&'a self, line: &'a str) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.line_queue(line))
    }

    fn sockets(&self) -> CoreResult<Vec<Self::Socket>> {
        Ok(self.sockets.borrow().values().cloned().collect())
    }

    fn arm(&self, at_ms: i64) -> LocalFuture<'_, CoreResult<()>> {
        self.alarms.arm_earliest(ActorTarget::Home, at_ms);
        Box::pin(async { Ok(()) })
    }

    fn call_detail<'a>(
        &'a self,
        line: &'a str,
        call: &'a str,
    ) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.line_call_detail(line, call))
    }

    fn fork_source<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_fork_source(tree))
    }

    fn export_history<'a>(
        &'a self,
        line: &'a str,
        head: &'a str,
    ) -> LocalFuture<'a, CoreResult<String>> {
        Box::pin(self.bus.line_export_history(line, head))
    }

    fn compact<'a>(
        &'a self,
        line: &'a str,
        operation: &'a str,
    ) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.line_compact(line, operation))
    }

    fn close_for_delete<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, CoreResult<bool>> {
        Box::pin(self.bus.tree_close_for_delete(tree))
    }

    fn root_line<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_root_line(tree))
    }

    fn deliver_now<'a>(&'a self, line: &'a str) -> LocalFuture<'a, CoreResult<bool>> {
        Box::pin(self.bus.line_deliver_now(line))
    }

    fn forget<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, CoreResult<Option<String>>> {
        Box::pin(self.bus.tree_forget(tree))
    }
}

impl HomePlatform for NativeHomePlatform {
    fn owner_principal(&self) -> &str {
        NATIVE_OWNER_PRINCIPAL
    }

    fn binary_id(&self) -> &str {
        &self.binary_id
    }

    fn test_hooks_enabled(&self) -> bool {
        self.test_hooks
    }

    fn jitter_ms(&self, base_ms: u32) -> u32 {
        if base_ms == 0 {
            return 0;
        }
        u32::try_from(random_u64() % u64::from(base_ms)).unwrap_or(0)
    }

    fn write_alarm(&self, at: Option<i64>) -> LocalFuture<'_, CoreResult<()>> {
        self.alarms.set_alarm(ActorTarget::Home, at);
        Box::pin(async { Ok(()) })
    }

    fn close_principal_sockets(&self, principal: &str) {
        let target_tag = principal_tag(principal);
        let matches: Vec<NativeSocket> = self
            .sockets
            .borrow()
            .values()
            .filter(|socket| socket.tag() == target_tag)
            .cloned()
            .collect();
        for socket in matches {
            socket.close_with(1008, "access revoked");
        }
    }

    fn gateway_transport(&self) -> Option<(&dyn HttpTransport, &str)> {
        (!self.gateway_key.is_empty())
            .then_some((self.gateway_transport.as_ref(), self.gateway_key.as_str()))
    }

    fn runner_config(&self) -> Option<&RunnerConfig> {
        self.runner_config.get()
    }

    fn runner_opener(&self) -> Option<Rc<dyn RelayLegOpener>> {
        self.runner_link
            .as_ref()
            .map(|link| link.opener() as Rc<dyn RelayLegOpener>)
    }

    fn runner_version(&self) -> VersionTriple {
        self.runner_version.clone()
    }

    fn pairing_endpoint(&self) -> Option<(&str, &str)> {
        let home = self.home_id.get()?;
        let edge = self.runner_edge_key.as_deref()?;
        (!home.is_empty() && !edge.is_empty()).then_some((home.as_str(), edge.as_str()))
    }

    fn runner_presence_query<'a>(
        &'a self,
        name: &'a str,
        machine: &'a str,
    ) -> LocalFuture<'a, Option<RunnerRelayStatus>> {
        let result = (|| -> Option<RunnerRelayStatus> {
            let link = self.runner_link.as_ref()?;
            let home_id = self.home_id.get()?;
            let entry = self.runners.get(name)?;
            let (deployment, machine_hash, routed_home) =
                parse_runner_relay_route(&entry.relay, home_id, machine)?;
            let info = link.runner_presence(&deployment, &machine_hash, &routed_home);
            Some(RunnerRelayStatus {
                online: info.online,
                channels: u64::try_from(info.channels).unwrap_or(u64::MAX),
                channel_cap: info.cap.map(|c| u64::try_from(c).unwrap_or(u64::MAX)),
                load: info.load.map(|l| RunnerLoad {
                    jobs: l.jobs,
                    load1: l.load1,
                    mem_used: l.mem_used,
                    mem_total: l.mem_total,
                    sampled_at: l.sampled_at_ms,
                }),
            })
        })();
        Box::pin(async move { result })
    }

    fn deliver_to_tree<'a>(
        &'a self,
        frame: &'a Envelope,
        ack: i64,
    ) -> LocalFuture<'a, CoreResult<Delivery>> {
        Box::pin(async move {
            let replies = self
                .bus
                .tree_deliver_batch(
                    &frame.stream.dst,
                    frame.stream.clone(),
                    vec![frame.clone()],
                    ack,
                )
                .await
                .map_err(|error| Error::Operation(error.to_string().into()))?;
            replies
                .into_iter()
                .next()
                .ok_or(Error::Protocol("tree delivery returned no reply"))
        })
    }

    fn tree_has_line(&self, tree: &str, line: &str) -> LocalFuture<'static, bool> {
        let bus = self.bus.clone();
        let tree = tree.to_owned();
        let line = line.to_owned();
        Box::pin(async move { bus.tree_has_line(&tree, &line).await })
    }

    fn tree_process_targets<'a>(
        &'a self,
        tree: &'a str,
        node: Option<&'a str>,
    ) -> LocalFuture<'a, CoreResult<Vec<ProcessTarget>>> {
        Box::pin(self.bus.tree_process_targets(tree, node))
    }

    fn line_stop_processes<'a>(
        &'a self,
        line: &'a str,
        id: Option<&'a str>,
        interrupt: bool,
    ) -> LocalFuture<'a, StopAnswer> {
        Box::pin(self.bus.line_stop_processes(line, id, interrupt))
    }
}

fn parse_runner_relay_route(
    relay_url: &str,
    expected_home: &str,
    machine_id: &str,
) -> Option<(String, String, String)> {
    let url = Url::parse(relay_url).ok()?;
    let path = url.path();
    let mut parts = path.split('/');
    let (Some(""), Some("v1"), Some(deployment), Some(machine_hash), Some(home), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    let expected_hash = sha256_hex(machine_id.as_bytes());
    if home != expected_home || machine_hash != expected_hash {
        return None;
    }
    Some((
        deployment.to_owned(),
        machine_hash.to_owned(),
        home.to_owned(),
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn run_home_thread(
    mut rx: mpsc::Receiver<HomeMsg>,
    ready_tx: oneshot::Sender<Result<String, SupervisorError>>,
    stores: Arc<ActorStoreManager>,
    bus: ActorBus,
    alarms: Arc<AlarmWheel>,
    counters: Arc<SupervisorCounters>,
    http_ports: NativeHttpPorts,
    gateway_key: Arc<Zeroizing<String>>,
    runner_edge_key: Option<Arc<Zeroizing<String>>>,
    runner_link: Option<Arc<RunnerLink>>,
    runner_version: VersionTriple,
    runners: BTreeMap<String, RunnerEntry>,
    runners_json: String,
    binary_id: String,
    test_hooks: bool,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            let _ = ready_tx.send(Err(SupervisorError::Runtime(error.to_string())));
            return;
        }
    };

    let local = LocalSet::new();
    local.block_on(&rt, async move {
        let db = match stores.open_home() {
            Ok(db) => SharedDatabase(db),
            Err(error) => {
                let _ = ready_tx.send(Err(SupervisorError::Storage(error)));
                return;
            }
        };
        let platform = NativeHomePlatform {
            db,
            bus,
            alarms,
            counters,
            binary_id,
            test_hooks,
            gateway_transport: http_ports.gateway_read(),
            gateway_key,
            runner_edge_key,
            runner_link,
            runner_version,
            runners,
            runners_json,
            home_id: OnceCell::new(),
            runner_config: OnceCell::new(),
            next_socket_id: Cell::new(0),
            sockets: RefCell::new(BTreeMap::new()),
            pending_accept: RefCell::new(None),
        };
        let actor = match HomeActor::admit(platform) {
            Ok(actor) => actor,
            Err(Error::Sql(SqlError::NewerRevision { stored, readable })) => {
                let _ = ready_tx.send(Err(SupervisorError::NewerHomeRevision { stored, readable }));
                return;
            }
            Err(error) => {
                let _ = ready_tx.send(Err(SupervisorError::HomeAdmission(error.to_string())));
                return;
            }
        };
        let home_id = actor.admitted().id().to_owned();
        actor.host().set_home_id(home_id.clone());
        let _ = actor.recheck_sockets();
        let _ = actor.publish_alarm().await;
        let _ = ready_tx.send(Ok(home_id));

        let upgrade_gate = Rc::new(AsyncMutex::new(()));
        let alarm_gate = Rc::new(AsyncMutex::new(()));

        while let Some(msg) = rx.recv().await {
            if matches!(msg, HomeMsg::Shutdown) {
                break;
            }
            let actor = Rc::clone(&actor);
            let upgrade_gate = Rc::clone(&upgrade_gate);
            let alarm_gate = Rc::clone(&alarm_gate);
            tokio::task::spawn_local(async move {
                handle_home_msg(&actor, &upgrade_gate, &alarm_gate, msg).await;
            });
        }
        // Drop HomeActor before exiting so its SharedDatabase clone is released.
        drop(actor);
    });
}

async fn handle_home_msg(
    actor: &Rc<HomeActor<NativeHomePlatform>>,
    upgrade_gate: &Rc<AsyncMutex<()>>,
    alarm_gate: &Rc<AsyncMutex<()>>,
    msg: HomeMsg,
) {
    match msg {
        HomeMsg::Authorizes {
            identity,
            admin,
            reply,
        } => {
            let _ = reply.send(actor.authorizes(&identity, admin));
        }
        HomeMsg::Admin {
            identity,
            operation,
            body,
            reply,
        } => {
            let _ = reply.send(actor.admin(&identity, &operation, body).await);
        }
        HomeMsg::Browser {
            identity,
            operation,
            body,
            reply,
        } => {
            let _ = reply.send(actor.browser(&identity, &operation, body.as_deref()).await);
        }
        HomeMsg::StoredSettings { reply } => {
            let res = actor
                .host()
                .database()
                .transaction(|tx| actor.admitted().bind(tx)?.stored_settings())
                .ok()
                .and_then(|(_, text)| text);
            let _ = reply.send(res);
        }
        HomeMsg::OpenWire {
            identity_json,
            reply,
        } => {
            let _ = reply.send(actor.open(&identity_json));
        }
        HomeMsg::UpgradeWire { ticket, reply } => {
            let _guard = upgrade_gate.lock().await;
            let path = format!("/wire/{ticket}");
            let outcome = match actor.upgrade(&path, "GET", Some("websocket")).await {
                Ok(Upgrade::Accepted) => {
                    let _ = actor.publish_alarm().await;
                    match actor.host().take_pending_accept() {
                        Some(streams) => Ok(Ok(streams)),
                        None => Ok(Err(Upgrade::Unavailable)),
                    }
                }
                Ok(other) => Ok(Err(other)),
                Err(error) => Err(error),
            };
            let _ = reply.send(outcome);
        }
        HomeMsg::WireMessage {
            socket,
            text,
            reply,
        } => {
            actor.message(&socket, text).await;
            let _ = reply.send(());
        }
        HomeMsg::WireClosed { socket, reply } => {
            socket.mark_closed();
            actor.host().unregister_socket(&socket);
            let _ = actor.closed(&socket);
            let _ = actor.publish_alarm().await;
            let _ = reply.send(());
        }
        HomeMsg::CloseAllSockets {
            code,
            reason,
            reply,
        } => {
            let count = actor.host().close_all_sockets(code, &reason);
            let _ = reply.send(count);
        }
        HomeMsg::ClosePrincipalSockets { principal, reply } => {
            actor.host().close_principal_sockets(&principal);
            let _ = reply.send(());
        }
        HomeMsg::PairedRunners { reply } => {
            let _ = reply.send(actor.paired_runners().ok());
        }
        HomeMsg::ProjectDirectory {
            projection,
            closed_lines,
            reply,
        } => {
            let outcome = actor
                .project_directory(&projection, &closed_lines)
                .map(|result| {
                    matches!(
                        result,
                        ProjectionResult::Applied | ProjectionResult::Unchanged
                    )
                })
                .map_err(|error| error.to_string());
            let _ = reply.send(outcome);
        }
        HomeMsg::ProjectDeltas { frame } => {
            let _ = actor.project_deltas(&frame).await;
        }
        HomeMsg::ProjectQueue { frame, reply } => {
            let ok = actor
                .project_queue(&frame)
                .is_ok_and(|res| matches!(res, "applied" | "unchanged"));
            let _ = reply.send(ok);
        }
        HomeMsg::SettingsAt { revision, reply } => {
            let res = actor
                .settings_at(revision)
                .map_err(|error| error.to_string())
                .and_then(|json| {
                    serde_json::from_str::<Option<HostedSettings>>(&json)
                        .map_err(|error| error.to_string())
                });
            let _ = reply.send(res);
        }
        HomeMsg::StagedExport {
            line,
            head,
            digest,
            reply,
        } => {
            let res = actor
                .staged_export(&line, &head, &digest)
                .map_err(|error| error.to_string());
            let _ = reply.send(res);
        }
        HomeMsg::CommandImages { command_id, reply } => {
            let res = actor
                .command_images(&command_id)
                .map_err(|error| error.to_string())
                .and_then(|json| {
                    serde_json::from_str::<Vec<StoredImage>>(&json)
                        .map_err(|error| error.to_string())
                });
            let _ = reply.send(res);
        }
        HomeMsg::DeleteCommandImages { command_id, reply } => {
            let res = actor
                .delete_command_images(&command_id)
                .map_err(|error| error.to_string());
            let _ = reply.send(res);
        }
        HomeMsg::RecordUsage { event } => {
            if let Ok(encoded) = serde_json::to_string(&event) {
                let _ = actor.record_usage(&encoded);
            }
        }
        HomeMsg::IndexHistory { batch } => {
            if let Ok(encoded) = serde_json::to_string(&batch) {
                let _ = actor.index_history(&encoded);
            }
        }
        HomeMsg::HistoryTool { call, reply } => {
            let res = serde_json::to_string(&call)
                .map_err(|error| error.to_string())
                .and_then(|encoded| {
                    actor
                        .history_tool(&encoded)
                        .map_err(|error| error.to_string())
                })
                .and_then(|json| {
                    serde_json::from_str::<HistoryToolReply>(&json)
                        .map_err(|error| error.to_string())
                });
            let _ = reply.send(res);
        }
        HomeMsg::CatalogGet { kind, key, reply } => {
            let _ = reply.send(actor.catalog(kind, &key));
        }
        HomeMsg::CatalogPut {
            kind,
            key,
            snapshot,
        } => {
            actor.share_catalog(kind, &key, &snapshot);
        }
        HomeMsg::McpListingGet { key, reply } => {
            let entry = actor
                .mcp_listing(&key)
                .ok()
                .and_then(|json| serde_json::from_str::<Option<McpListingEntry>>(&json).ok())
                .flatten();
            let _ = reply.send(entry);
        }
        HomeMsg::McpListingRecord { key, report } => {
            if let Ok(encoded) = serde_json::to_string(&report) {
                let _ = actor.record_mcp_listing(&key, &encoded);
            }
        }
        HomeMsg::Alarm => {
            let _guard = alarm_gate.lock().await;
            if let Err(error) = actor.alarm().await {
                tracing::warn!(target: "plakd_native::home", "home alarm failed: {error}");
                actor.host().alarms.arm_earliest(
                    ActorTarget::Home,
                    now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                );
            }
        }
        HomeMsg::Shutdown => {}
    }
}

// ============================================================================
// Worker Shards (TreeActor + LineActor)
// ============================================================================

enum ShardMsg {
    TreeDeliver {
        tree_id: String,
        stream: Stream,
        batch: Vec<Envelope>,
        ack: i64,
        reply: oneshot::Sender<Result<Vec<Delivery>, String>>,
    },
    TreeHasLine {
        tree_id: String,
        line_key: String,
        reply: oneshot::Sender<bool>,
    },
    TreeProcessTargets {
        tree_id: String,
        node: Option<String>,
        reply: oneshot::Sender<CoreResult<Vec<ProcessTarget>>>,
    },
    TreeRootTurn {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeTopology {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeWireAttach {
        tree_id: String,
        agent: String,
        read_json: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeCallTarget {
        tree_id: String,
        agent: Option<String>,
        call: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeWireAgent {
        tree_id: String,
        agent: String,
        read_json: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeForkSource {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeCloseForDelete {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<bool>>,
    },
    TreeRootLine {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeForget {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    TreeAlarm {
        tree_id: String,
    },
    LineDeliver {
        line_id: String,
        stream: Stream,
        batch: Vec<Envelope>,
        ack: i64,
        reply: oneshot::Sender<Result<Option<Delivery>, String>>,
    },
    LineClosableForDelete {
        line_id: String,
        reply: oneshot::Sender<Result<Option<Vec<String>>, String>>,
    },
    LineForget {
        line_id: String,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    LineEditQueue {
        line_id: String,
        edit: QueueEdit,
        reply: oneshot::Sender<CoreResult<Option<bool>>>,
    },
    LineQueue {
        line_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    LineCallDetail {
        line_id: String,
        call: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    LineExportHistory {
        line_id: String,
        head: String,
        reply: oneshot::Sender<CoreResult<String>>,
    },
    LineCompact {
        line_id: String,
        operation: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    LineDeliverNow {
        line_id: String,
        reply: oneshot::Sender<CoreResult<bool>>,
    },
    LineStopProcesses {
        line_id: String,
        id: Option<String>,
        interrupt: bool,
        reply: oneshot::Sender<StopAnswer>,
    },
    LineAlarm {
        line_id: String,
    },
    IsQuiescent {
        reply: oneshot::Sender<bool>,
    },
    Shutdown,
}

struct NativeTreePlatform {
    tree_id: String,
    bus: ActorBus,
    alarms: Arc<AlarmWheel>,
    stores: Arc<ActorStoreManager>,
    runner_config: Arc<RunnerConfig>,
    runner_link: Option<Arc<RunnerLink>>,
    runner_version: VersionTriple,
}

impl TreePlatform<SharedDatabase> for NativeTreePlatform {
    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }

    fn jitter_ms(&self, base_ms: u64) -> u64 {
        if base_ms == 0 {
            return 0;
        }
        random_u64() % base_ms
    }

    fn paired_runners(&self) -> LocalFuture<'_, Option<BTreeMap<String, String>>> {
        Box::pin(self.bus.home_paired_runners())
    }

    fn deliver_to_line<'a>(
        &'a self,
        line: &'a str,
        stream: &'a Stream,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, Result<Option<Delivery>, HostError>> {
        Box::pin(
            self.bus
                .line_deliver(line, stream.clone(), batch.to_vec(), ack),
        )
    }

    fn project_directory<'a>(
        &'a self,
        projection: &'a DirectoryProjection,
        closed_lines: &'a [String],
    ) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(
            self.bus
                .home_project_directory(projection.clone(), closed_lines.to_vec()),
        )
    }

    fn closable_for_delete<'a>(
        &'a self,
        line: &'a str,
    ) -> LocalFuture<'a, Result<Option<Vec<String>>, HostError>> {
        Box::pin(self.bus.line_closable_for_delete(line))
    }

    fn forget_line<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(self.bus.line_forget(line))
    }

    fn get_alarm(&self) -> LocalFuture<'_, Result<Option<i64>, HostError>> {
        let alarm = self
            .alarms
            .get_alarm(&ActorTarget::Tree(self.tree_id.clone()));
        Box::pin(async move { Ok(alarm) })
    }

    fn set_alarm(&self, at_ms: Option<i64>) -> LocalFuture<'_, Result<(), HostError>> {
        self.alarms
            .set_alarm(ActorTarget::Tree(self.tree_id.clone()), at_ms);
        Box::pin(async { Ok(()) })
    }

    fn erase_storage(&self) -> LocalFuture<'_, Result<(), HostError>> {
        let result = self
            .stores
            .forget_tree(&self.tree_id)
            .map_err(|error| -> HostError { Box::new(error) });
        if result.is_ok() {
            self.alarms
                .set_alarm(ActorTarget::Tree(self.tree_id.clone()), None);
        }
        Box::pin(async move { result })
    }

    fn run_vcs<'a>(
        &'a self,
        coordinator: &'a plakd_core::tree::TreeCoordinator<SharedDatabase>,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let host = NativeVcsHost {
                runners: Arc::clone(&self.runner_config),
                runner_link: self.runner_link.clone(),
                version: self.runner_version.clone(),
                instance: format!(
                    "tree:{}:{}",
                    coordinator.tree_id(),
                    coordinator.generation()
                ),
            };
            coordinator
                .run_vcs(&host)
                .await
                .map_err(|error| -> HostError { Box::new(error) })
        })
    }

    fn spawn(&self, work: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(work);
    }

    fn report(&self, message: &str) {
        tracing::warn!(target: "plakd_native::tree", tree = %self.tree_id, "{message}");
    }
}

struct NativeVcsHost {
    runners: Arc<RunnerConfig>,
    runner_link: Option<Arc<RunnerLink>>,
    version: VersionTriple,
    instance: String,
}

impl VcsHost for NativeVcsHost {
    fn route(&self, name: &str) -> Option<RunnerRoute> {
        let opener: Rc<dyn RelayLegOpener> = self.runner_link.as_ref()?.opener();
        self.runners.route(opener, self.version.clone(), name)
    }

    fn instance(&self) -> String {
        self.instance.clone()
    }

    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }
}

struct TreeSlot {
    actor: Rc<TreeActor<SharedDatabase, NativeTreePlatform>>,
    init_gate: Rc<AsyncMutex<()>>,
    inited: Cell<bool>,
    deliver_gate: Rc<AsyncMutex<()>>,
    alarm_gate: Rc<AsyncMutex<()>>,
    last_used_ms: Cell<i64>,
    active_calls: Cell<usize>,
}

enum LineSlotState {
    Admitted(Rc<LineActor<NativeLineHost>>),
    RetryLater,
    Refused,
}

struct LineSlot {
    state: LineSlotState,
    queue_tracker: Rc<RefCell<QueueTracker>>,
    warm_deadline_ms: Cell<Option<i64>>,
    last_used_ms: Cell<i64>,
    active_calls: Cell<usize>,
}

struct ShardState {
    trees: RefCell<HashMap<String, Rc<TreeSlot>>>,
    lines: RefCell<HashMap<String, Rc<LineSlot>>>,
    ctx: LineRuntimeContext,
    counters: Arc<SupervisorCounters>,
    line_warm_ms: u64,
    max_open_actors: usize,
}

struct ActiveTreeCall(Rc<TreeSlot>);
impl Drop for ActiveTreeCall {
    fn drop(&mut self) {
        self.0
            .active_calls
            .set(self.0.active_calls.get().saturating_sub(1));
        self.0.last_used_ms.set(now_unix_ms());
    }
}

struct ActiveLineCall(Rc<LineSlot>);
impl Drop for ActiveLineCall {
    fn drop(&mut self) {
        self.0
            .active_calls
            .set(self.0.active_calls.get().saturating_sub(1));
        self.0.last_used_ms.set(now_unix_ms());
    }
}

impl ShardState {
    fn get_or_open_tree(self: &Rc<Self>, tree_id: &str) -> Result<Rc<TreeSlot>, TreeStoreError> {
        if let Some(existing) = self.trees.borrow().get(tree_id) {
            existing.last_used_ms.set(now_unix_ms());
            return Ok(Rc::clone(existing));
        }
        self.evict_if_over_cap(true);
        let platform = NativeTreePlatform {
            tree_id: tree_id.to_owned(),
            bus: self.ctx.bus.clone(),
            alarms: Arc::clone(&self.ctx.alarms),
            stores: Arc::clone(&self.ctx.stores),
            runner_config: Arc::clone(&self.ctx.runner_config),
            runner_link: self.ctx.runner_link.clone(),
            runner_version: self.ctx.runner_version.clone(),
        };
        let stores = Arc::clone(&self.ctx.stores);
        let id_owned = tree_id.to_owned();
        let actor = TreeActor::open(
            id_owned.clone(),
            move || {
                stores
                    .open_tree(&id_owned)
                    .map(SharedDatabase)
                    .map_err(|error| TreeStoreError::unavailable(error.to_string()))
            },
            platform,
        )?;
        let slot = Rc::new(TreeSlot {
            actor: Rc::new(actor),
            init_gate: Rc::new(AsyncMutex::new(())),
            inited: Cell::new(false),
            deliver_gate: Rc::new(AsyncMutex::new(())),
            alarm_gate: Rc::new(AsyncMutex::new(())),
            last_used_ms: Cell::new(now_unix_ms()),
            active_calls: Cell::new(0),
        });
        self.trees
            .borrow_mut()
            .insert(tree_id.to_owned(), Rc::clone(&slot));
        self.counters.open_trees.fetch_add(1, Ordering::AcqRel);
        Ok(slot)
    }

    async fn ensure_tree(self: &Rc<Self>, tree_id: &str) -> Result<Rc<TreeSlot>, TreeStoreError> {
        let slot = self.get_or_open_tree(tree_id)?;
        if !slot.inited.get() {
            slot.active_calls.set(slot.active_calls.get() + 1);
            let _guard = ActiveTreeCall(Rc::clone(&slot));
            let _init_lock = slot.init_gate.lock().await;
            if !slot.inited.get() {
                slot.actor.init().await;
                slot.inited.set(true);
            }
        }
        Ok(slot)
    }

    fn ensure_line(self: &Rc<Self>, line_id: &str) -> Result<Rc<LineSlot>, HostError> {
        if let Some(existing) = self.lines.borrow().get(line_id) {
            existing.last_used_ms.set(now_unix_ms());
            existing.warm_deadline_ms.set(None);
            return Ok(Rc::clone(existing));
        }
        self.evict_if_over_cap(true);
        let db_arc = self
            .ctx
            .stores
            .open_line_state(line_id)
            .map_err(|error| -> HostError { Box::new(error) })?;
        let db = SharedDatabase(db_arc);
        let line_key = format!("line:{line_id}");
        let now = now_unix_ms();
        let state = match db.transaction(|tx| line::admit(tx, line_key.clone(), now)) {
            Ok(object) => {
                codemode::sweep(&db).map_err(|error| -> HostError { Box::new(error) })?;
                let session_backend = self
                    .ctx
                    .stores
                    .open_line_session(line_id)
                    .map_err(|error| -> HostError { Box::new(error) })?;
                let sessions = AgentSessions::new(session_backend)
                    .map_err(|error| -> HostError { Box::new(error) })?;
                let (topology_port, topology_rx) = topology::topology_port();
                let (history_port, history_rx) = history::history_port();
                let shard_weak = Rc::downgrade(self);
                let line_id_owned = line_id.to_owned();
                let on_quiet: Rc<dyn Fn()> = Rc::new(move || {
                    if let Some(shard) = shard_weak.upgrade() {
                        shard.handle_line_quiet(&line_id_owned);
                    }
                });
                let host = NativeLineHost::new(
                    line_id.to_owned(),
                    db.clone(),
                    self.ctx.clone(),
                    topology_port,
                    history_port,
                    on_quiet,
                );
                let actor = Rc::new(LineActor::new(host, object, sessions));
                actor.host().bind_actor(Rc::downgrade(&actor));
                spawn_history_server(self.ctx.bus.clone(), Rc::downgrade(&actor), history_rx);
                if let Ok(alarm) = db.transaction(|tx| actor.object().bind(tx)?.next_alarm()) {
                    actor.host().alarm(alarm);
                }
                actor.attach_topology(topology_rx);
                LineSlotState::Admitted(actor)
            }
            Err(Error::Sql(SqlError::NewerRevision { .. })) => LineSlotState::RetryLater,
            Err(error) => {
                if line::refusal(&error).is_some() {
                    LineSlotState::Refused
                } else {
                    drop(db);
                    let _ = self.ctx.stores.close_line(line_id);
                    return Err(Box::new(error));
                }
            }
        };
        let slot = Rc::new(LineSlot {
            state,
            queue_tracker: Rc::new(RefCell::new(QueueTracker::new())),
            warm_deadline_ms: Cell::new(None),
            last_used_ms: Cell::new(now_unix_ms()),
            active_calls: Cell::new(0),
        });
        self.lines
            .borrow_mut()
            .insert(line_id.to_owned(), Rc::clone(&slot));
        self.counters.open_lines.fetch_add(1, Ordering::AcqRel);
        Ok(slot)
    }

    fn handle_line_quiet(&self, line_id: &str) {
        let should_release = {
            let lines = self.lines.borrow();
            let Some(slot) = lines.get(line_id) else {
                return;
            };
            if slot.active_calls.get() > 0 {
                return;
            }
            match &slot.state {
                LineSlotState::Admitted(actor) if ops::is_idle(actor) => {
                    if self.line_warm_ms == 0 || !actor.warm() {
                        true
                    } else {
                        let deadline = now_unix_ms()
                            .saturating_add(i64::try_from(self.line_warm_ms).unwrap_or(i64::MAX));
                        slot.warm_deadline_ms.set(Some(deadline));
                        false
                    }
                }
                _ => false,
            }
        };
        if should_release {
            self.evict_line(line_id);
        }
    }

    fn sweep(&self) {
        let now = now_unix_ms();
        let expired_lines: Vec<String> = self
            .lines
            .borrow()
            .iter()
            .filter_map(|(id, slot)| {
                if slot.active_calls.get() > 0 {
                    return None;
                }
                match &slot.state {
                    LineSlotState::Admitted(actor) => {
                        if !ops::is_idle(actor) {
                            return None;
                        }
                        if self.line_warm_ms == 0 || !actor.warm() {
                            return Some(id.clone());
                        }
                        match slot.warm_deadline_ms.get() {
                            Some(deadline) if now >= deadline => Some(id.clone()),
                            Some(_) => None,
                            None => {
                                let deadline = now.saturating_add(
                                    i64::try_from(self.line_warm_ms).unwrap_or(i64::MAX),
                                );
                                slot.warm_deadline_ms.set(Some(deadline));
                                None
                            }
                        }
                    }
                    LineSlotState::RetryLater | LineSlotState::Refused => None,
                }
            })
            .collect();

        for line_id in expired_lines {
            self.evict_line(&line_id);
        }

        // Remove trees whose storage was forgotten.
        let forgotten_trees: Vec<String> = self
            .trees
            .borrow()
            .iter()
            .filter(|(_, slot)| {
                slot.active_calls.get() == 0
                    && Rc::strong_count(&slot.actor) == 1
                    && slot.actor.admission() == plakd_core::tree::TreeAdmission::Forgotten
            })
            .map(|(id, _)| id.clone())
            .collect();
        for tree_id in forgotten_trees {
            self.remove_tree_slot(&tree_id, false);
        }

        self.evict_if_over_cap(false);
    }

    fn evict_if_over_cap(&self, for_new: bool) {
        let limit = if for_new {
            self.max_open_actors.saturating_sub(1)
        } else {
            self.max_open_actors
        };
        while self.counters.total_open_actors() > limit {
            let mut candidate: Option<(bool, String, i64)> = None;
            for (id, slot) in self.trees.borrow().iter() {
                if slot.active_calls.get() == 0 && Rc::strong_count(&slot.actor) == 1 {
                    let ts = slot.last_used_ms.get();
                    if candidate.as_ref().is_none_or(|(_, _, best)| ts < *best) {
                        candidate = Some((true, id.clone(), ts));
                    }
                }
            }
            for (id, slot) in self.lines.borrow().iter() {
                if slot.active_calls.get() == 0 && line_slot_evictable(slot) {
                    let ts = slot.last_used_ms.get();
                    if candidate.as_ref().is_none_or(|(_, _, best)| ts < *best) {
                        candidate = Some((false, id.clone(), ts));
                    }
                }
            }
            let Some((is_tree, id, _)) = candidate else {
                break;
            };
            if is_tree {
                self.remove_tree_slot(&id, true);
            } else {
                self.evict_line(&id);
            }
        }
    }

    fn remove_tree_slot(&self, tree_id: &str, close_store: bool) {
        let removed = self.trees.borrow_mut().remove(tree_id);
        if let Some(slot) = removed {
            self.counters.open_trees.fetch_sub(1, Ordering::AcqRel);
            drop(slot);
            if close_store {
                let _ = self.ctx.stores.close_tree(tree_id);
            }
        }
    }

    fn evict_line(&self, line_id: &str) {
        let removed = self.lines.borrow_mut().remove(line_id);
        if let Some(slot) = removed {
            self.counters.open_lines.fetch_sub(1, Ordering::AcqRel);
            drop(slot);
            let _ = self.ctx.stores.close_line(line_id);
        }
    }

    fn is_quiescent(&self) -> bool {
        for slot in self.lines.borrow().values() {
            if slot.active_calls.get() > 0 {
                return false;
            }
            if let LineSlotState::Admitted(actor) = &slot.state {
                if Rc::strong_count(actor) > 1 {
                    return false;
                }
                if actor
                    .state()
                    .ok()
                    .flatten()
                    .is_some_and(|state| state.unsettled())
                {
                    return false;
                }
            }
        }
        for slot in self.trees.borrow().values() {
            if slot.active_calls.get() > 0 || Rc::strong_count(&slot.actor) > 1 {
                return false;
            }
        }
        true
    }
}

fn line_slot_evictable(slot: &LineSlot) -> bool {
    match &slot.state {
        LineSlotState::Admitted(actor) => {
            Rc::strong_count(actor) == 1 && actor.runner_owner().is_none()
        }
        LineSlotState::RetryLater | LineSlotState::Refused => true,
    }
}

fn run_worker_shard(
    mut rx: mpsc::Receiver<ShardMsg>,
    ctx: LineRuntimeContext,
    counters: Arc<SupervisorCounters>,
    line_warm_ms: u64,
    max_open_actors: usize,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };

    let local = LocalSet::new();
    local.block_on(&rt, async move {
        let shard = Rc::new(ShardState {
            trees: RefCell::new(HashMap::new()),
            lines: RefCell::new(HashMap::new()),
            ctx,
            counters,
            line_warm_ms,
            max_open_actors,
        });

        let mut sweep_interval = tokio::time::interval(SWEEP_INTERVAL);
        sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = sweep_interval.tick() => {
                    shard.sweep();
                }
                msg = rx.recv() => {
                    let Some(msg) = msg else { break };
                    if matches!(msg, ShardMsg::Shutdown) {
                        break;
                    }
                    let shard = Rc::clone(&shard);
                    tokio::task::spawn_local(async move {
                        handle_shard_msg(&shard, msg).await;
                    });
                }
            }
        }

        // Release all cached actor slots before exiting the LocalSet.
        let tree_count = shard.trees.borrow().len();
        shard.trees.borrow_mut().clear();
        shard
            .counters
            .open_trees
            .fetch_sub(tree_count, Ordering::AcqRel);
        let line_count = shard.lines.borrow().len();
        shard.lines.borrow_mut().clear();
        shard
            .counters
            .open_lines
            .fetch_sub(line_count, Ordering::AcqRel);
    });
}

fn wake_line(actor: &Rc<LineActor<NativeLineHost>>) -> CoreResult<()> {
    if let Some(control) = actor.interrupt_target()? {
        tokio::task::spawn_local(async move {
            let _ = control.cancel().await;
        });
    }
    let work = Rc::clone(actor);
    NativeLineHost::spawn_background(Rc::clone(actor), async move {
        work.drive().await;
    });
    Ok(())
}

async fn handle_shard_msg(shard: &Rc<ShardState>, msg: ShardMsg) {
    match msg {
        ShardMsg::TreeDeliver {
            tree_id,
            stream,
            batch,
            ack,
            reply,
        } => {
            let outcome = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| error.to_string())?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                slot.actor.prepare_deliver().await;
                let _lock = slot.deliver_gate.lock().await;
                match slot
                    .actor
                    .deliver_serialized(&stream, &batch, ack)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    DeliverOutcome::Replies(replies) => Ok(replies),
                    DeliverOutcome::RetryLater => Err("tree retry_later".to_owned()),
                }
            }
            .await;
            let _ = reply.send(outcome);
        }
        ShardMsg::TreeHasLine {
            tree_id,
            line_key,
            reply,
        } => {
            let ok = shard
                .ensure_tree(&tree_id)
                .await
                .ok()
                .and_then(|slot| slot.actor.has_line(&line_key).ok())
                .unwrap_or(false);
            let _ = reply.send(ok);
        }
        ShardMsg::TreeProcessTargets {
            tree_id,
            node,
            reply,
        } => {
            let res = shard
                .ensure_tree(&tree_id)
                .await
                .and_then(|slot| slot.actor.process_targets(node.as_deref()))
                .map(|targets| {
                    targets
                        .into_iter()
                        .map(|t| ProcessTarget {
                            line_id: t.line_id,
                            agent_id: t.agent_id,
                            parent_agent_id: t.parent_agent_id,
                            runner_id: t.runner_id,
                        })
                        .collect()
                })
                .map_err(|error| Error::Operation(error.to_string().into()));
            let _ = reply.send(res);
        }
        ShardMsg::TreeRootTurn { tree_id, reply } => {
            let res = shard
                .ensure_tree(&tree_id)
                .await
                .and_then(|slot| slot.actor.root_turn())
                .map_err(|error| Error::Operation(error.to_string().into()));
            let _ = reply.send(res);
        }
        ShardMsg::TreeTopology { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                let view = slot
                    .actor
                    .topology()
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                view.map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeWireAttach {
            tree_id,
            agent,
            read_json,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let read = serde_json::from_str(&read_json)?;
                let view = slot
                    .actor
                    .wire_attach(&agent, &read)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                view.map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeCallTarget {
            tree_id,
            agent,
            call,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let target = slot
                    .actor
                    .call_target(agent.as_deref(), &call)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                target
                    .map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeWireAgent {
            tree_id,
            agent,
            read_json,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let read = serde_json::from_str(&read_json)?;
                let view = slot
                    .actor
                    .wire_agent(&agent, &read)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                view.map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeForkSource { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let source = slot
                    .actor
                    .fork_source()
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                source
                    .map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeCloseForDelete { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                slot.actor
                    .close_for_delete()
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeRootLine { tree_id, reply } => {
            let res = shard
                .ensure_tree(&tree_id)
                .await
                .and_then(|slot| slot.actor.root_line())
                .map_err(|error| Error::Operation(error.to_string().into()));
            let _ = reply.send(res);
        }
        ShardMsg::TreeForget { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                let ans = slot
                    .actor
                    .forget()
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let json = match ans {
                    ForgetReply::Forgetting => json!({"kind": "forgetting"}),
                    ForgetReply::Forgotten => json!({"kind": "forgotten"}),
                    ForgetReply::RetryLater {
                        revision,
                        supported_revision,
                    } => json!({
                        "kind": "retry_later",
                        "revision": revision,
                        "supportedRevision": supported_revision,
                    }),
                };
                Ok(Some(json.to_string()))
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::TreeAlarm { tree_id } => match shard.ensure_tree(&tree_id).await {
            Ok(slot) => {
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                let _alarm_lock = slot.alarm_gate.lock().await;
                if let Err(error) = slot.actor.alarm().await {
                    tracing::warn!(target: "plakd_native::tree", tree = %tree_id, "tree alarm failed: {error}");
                    shard.ctx.alarms.arm_earliest(
                        ActorTarget::Tree(tree_id),
                        now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                    );
                }
            }
            Err(error) => {
                tracing::warn!(target: "plakd_native::tree", tree = %tree_id, "tree alarm open failed: {error}");
                shard.ctx.alarms.arm_earliest(
                    ActorTarget::Tree(tree_id),
                    now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                );
            }
        },
        ShardMsg::LineDeliver {
            line_id,
            stream,
            batch,
            ack,
            reply,
        } => {
            let res = (|| -> Result<Option<Delivery>, String> {
                let line_key = format!("line:{line_id}");
                ops::validate_delivery(&line_key, &stream, &batch, ack).map_err(str::to_owned)?;
                let slot = shard.ensure_line(&line_id).map_err(|e| e.to_string())?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                match &slot.state {
                    LineSlotState::Refused => Ok(batch.first().map(line::refused_delivery)),
                    LineSlotState::RetryLater => Ok(None),
                    LineSlotState::Admitted(actor) => {
                        let mut first = None;
                        for envelope in &batch {
                            let delivery = actor
                                .receive(envelope, ack)
                                .map_err(|error| error.to_string())?;
                            if first.is_none() {
                                first = Some(delivery);
                            }
                        }
                        if let Err(error) = wake_line(actor) {
                            tracing::warn!(target: "plakd_native::line", line = %line_id, "wake failed: {error}");
                        }
                        push_queue_snapshot(&shard.ctx.bus, actor, &slot.queue_tracker);
                        Ok(first)
                    }
                }
            })();
            let _ = reply.send(res);
        }
        ShardMsg::LineClosableForDelete { line_id, reply } => {
            let res = (|| -> Result<Option<Vec<String>>, String> {
                let slot = shard.ensure_line(&line_id).map_err(|e| e.to_string())?;
                match &slot.state {
                    LineSlotState::Admitted(actor) => actor
                        .closable_for_delete()
                        .map(Some)
                        .map_err(|error| error.to_string()),
                    LineSlotState::RetryLater | LineSlotState::Refused => Ok(None),
                }
            })();
            let _ = reply.send(res);
        }
        ShardMsg::LineForget { line_id, reply } => {
            let res = (|| -> Result<bool, String> {
                let can_forget = {
                    let slot = shard.ensure_line(&line_id).map_err(|e| e.to_string())?;
                    if slot.active_calls.get() > 0 {
                        false
                    } else {
                        match &slot.state {
                            LineSlotState::Admitted(actor) => {
                                ops::is_ended(actor).map_err(|error| error.to_string())?
                            }
                            LineSlotState::Refused => true,
                            LineSlotState::RetryLater => false,
                        }
                    }
                };
                if !can_forget {
                    return Ok(false);
                }
                shard
                    .ctx
                    .alarms
                    .set_alarm(ActorTarget::Line(line_id.clone()), None);
                if let Some(slot) = shard.lines.borrow_mut().remove(&line_id) {
                    shard.counters.open_lines.fetch_sub(1, Ordering::AcqRel);
                    drop(slot);
                }
                match shard.ctx.stores.forget_line(&line_id) {
                    Ok(()) => Ok(true),
                    Err(StorageError::Busy(_)) => Ok(false),
                    Err(error) => Err(error.to_string()),
                }
            })();
            let _ = reply.send(res);
        }
        ShardMsg::LineEditQueue {
            line_id,
            edit,
            reply,
        } => {
            let res = (|| -> CoreResult<Option<bool>> {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let applied = actor.edit_queue(&edit)?;
                if applied {
                    push_queue_snapshot(&shard.ctx.bus, actor, &slot.queue_tracker);
                }
                Ok(Some(applied))
            })();
            let _ = reply.send(res);
        }
        ShardMsg::LineQueue { line_id, reply } => {
            let res = (|| -> CoreResult<Option<String>> {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let view = actor.queue()?;
                let mark = slot
                    .queue_tracker
                    .borrow_mut()
                    .next_mark(actor.object().generation());
                let payload = json!({
                    "items": view.items,
                    "paused": view.paused,
                    "mark": mark,
                });
                Ok(Some(payload.to_string()))
            })();
            let _ = reply.send(res);
        }
        ShardMsg::LineCallDetail {
            line_id,
            call,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let read = ops::read_call_detail(actor, &call).await?;
                Ok(Some(serde_json::to_string(&read)?))
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::LineExportHistory {
            line_id,
            head,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Err(Error::Protocol("line is not admitted"));
                };
                ops::export_history(actor, &head)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::LineCompact {
            line_id,
            operation,
            reply,
        } => {
            let res = (|| -> CoreResult<Option<String>> {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let admission = actor.request_compaction(&operation)?;
                if admission == line::CompactAdmission::Accepted {
                    wake_line(actor)?;
                }
                Ok(Some(json!({ "kind": admission }).to_string()))
            })();
            let _ = reply.send(res);
        }
        ShardMsg::LineDeliverNow { line_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(false);
                };
                let idle = actor.deliver_now().await?;
                push_queue_snapshot(&shard.ctx.bus, actor, &slot.queue_tracker);
                Ok(idle)
            }
            .await;
            let _ = reply.send(res);
        }
        ShardMsg::LineStopProcesses {
            line_id,
            id,
            interrupt,
            reply,
        } => {
            let answer = async {
                let Ok(slot) = shard.ensure_line(&line_id) else {
                    return StopAnswer::Unknown;
                };
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return StopAnswer::Unknown;
                };
                match actor.stop_processes(id.as_deref(), interrupt).await {
                    Ok(stopped) => serde_json::from_value::<StopAnswer>(
                        line::jobs::stopped_reply(stopped)["kind"].clone(),
                    )
                    .unwrap_or(StopAnswer::Unknown),
                    Err(_) => StopAnswer::Unknown,
                }
            }
            .await;
            let _ = reply.send(answer);
        }
        ShardMsg::LineAlarm { line_id } => match shard.ensure_line(&line_id) {
            Ok(slot) => match &slot.state {
                LineSlotState::Admitted(actor) => match actor.take_alarm() {
                    Ok(mut work) => {
                        let release = std::mem::take(&mut work.release_images);
                        if !release.is_empty() {
                            let release_actor = Rc::clone(actor);
                            NativeLineHost::spawn_background(Rc::clone(actor), async move {
                                release_actor.release_images(release).await;
                            });
                        }
                        let run_actor = Rc::clone(actor);
                        let tracker = Rc::clone(&slot.queue_tracker);
                        let bus = shard.ctx.bus.clone();
                        NativeLineHost::spawn_background(Rc::clone(actor), async move {
                            ops::run_alarm_work(&run_actor, work).await;
                            push_queue_snapshot(&bus, &run_actor, &tracker);
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "plakd_native::line", line = %line_id, "line take_alarm failed: {error}");
                        shard.ctx.alarms.arm_earliest(
                            ActorTarget::Line(line_id),
                            now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                        );
                    }
                },
                LineSlotState::RetryLater | LineSlotState::Refused => {}
            },
            Err(error) => {
                tracing::warn!(target: "plakd_native::line", line = %line_id, "line alarm open failed: {error}");
                shard.ctx.alarms.arm_earliest(
                    ActorTarget::Line(line_id),
                    now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                );
            }
        },
        ShardMsg::IsQuiescent { reply } => {
            let _ = reply.send(shard.is_quiescent());
        }
        ShardMsg::Shutdown => {}
    }
}
