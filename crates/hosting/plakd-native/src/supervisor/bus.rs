//! Typed `Send` RPC bus connecting HTTP/WS servers, `Home`, `Tree`, and `Line` actors.

use std::collections::BTreeMap;
use std::sync::Arc;

use plakd_core::home::socket::{Opened, Upgrade};
use plakd_core::home::{
    DirectoryProjection, HistoryBatch, HistoryToolCall, HistoryToolReply, HomeResponse,
    IngressIdentity, McpListingEntry, McpListingReport, ProcessTarget, StopAnswer, StoredImage,
    UsageEvent,
};
use plakd_core::line::QueueEdit;
use plakd_core::line::actor::HostError;
use plakd_core::{Delivery, Envelope, Error, Result as CoreResult, Stream};
use plakd_wire_types::HostedSettings;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::alarms::ActorTarget;

use super::home::HomeMsg;
use super::line::LineMsg;
use super::shard::ShardMsg;
use super::socket::{NativeSocket, NativeSocketStreams};
use super::tree::TreeMsg;
use super::{SupervisorCounters, shard_for_id, strip_actor_prefix};

/// Typed `Send` RPC handle connecting HTTP/WS servers, `Home`, `Tree`, and `Line` actors.
#[derive(Clone)]
pub struct ActorBus {
    home_tx: mpsc::Sender<HomeMsg>,
    shards: Arc<[mpsc::Sender<ShardMsg>]>,
    counters: Arc<SupervisorCounters>,
}

impl ActorBus {
    pub(super) fn new(
        home_tx: mpsc::Sender<HomeMsg>,
        shards: Arc<[mpsc::Sender<ShardMsg>]>,
        counters: Arc<SupervisorCounters>,
    ) -> Self {
        Self {
            home_tx,
            shards,
            counters,
        }
    }

    /// Shared observability counters.
    #[must_use]
    pub fn counters(&self) -> &Arc<SupervisorCounters> {
        &self.counters
    }

    fn shard_for(&self, id: &str) -> &mpsc::Sender<ShardMsg> {
        let index = shard_for_id(id, self.shards.len());
        &self.shards[index]
    }

    async fn home_call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<CoreResult<T>>) -> HomeMsg,
    ) -> CoreResult<T> {
        let (reply, rx) = oneshot::channel();
        self.home_tx
            .send(build(reply))
            .await
            .map_err(|_| Error::Protocol("home actor is unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("home actor dropped reply"))?
    }

    async fn tree_call<T>(
        &self,
        tree_key: &str,
        build: impl FnOnce(String, oneshot::Sender<CoreResult<T>>) -> TreeMsg,
    ) -> CoreResult<T> {
        let tree_id = strip_actor_prefix(tree_key, "tree:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&tree_id)
            .send(ShardMsg::Tree(build(tree_id, reply)))
            .await
            .map_err(|_| Error::Protocol("tree shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("tree shard dropped reply"))?
    }

    async fn line_call<T>(
        &self,
        line_key: &str,
        build: impl FnOnce(String, oneshot::Sender<CoreResult<T>>) -> LineMsg,
    ) -> CoreResult<T> {
        let line_id = strip_actor_prefix(line_key, "line:").to_owned();
        let (reply, rx) = oneshot::channel();
        self.shard_for(&line_id)
            .send(ShardMsg::Line(build(line_id, reply)))
            .await
            .map_err(|_| Error::Protocol("line shard unavailable"))?;
        rx.await
            .map_err(|_| Error::Protocol("line shard dropped reply"))?
    }

    pub(super) async fn shutdown_shards(&self) {
        for tx in self.shards.iter() {
            let _ = tx.send(ShardMsg::Shutdown).await;
        }
    }

    pub(super) fn try_shutdown_shards(&self) {
        for tx in self.shards.iter() {
            let _ = tx.try_send(ShardMsg::Shutdown);
        }
    }

    pub(super) async fn shutdown_home(&self) {
        let _ = self.home_tx.send(HomeMsg::Shutdown).await;
    }

    pub(super) fn try_shutdown_home(&self) {
        let _ = self.home_tx.try_send(HomeMsg::Shutdown);
    }

    pub(crate) fn fire_alarm(&self, target: ActorTarget) -> bool {
        match target {
            ActorTarget::Home => !matches!(
                self.home_tx.try_send(HomeMsg::Alarm),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            ActorTarget::Tree(tree_id) => !matches!(
                self.shard_for(&tree_id)
                    .try_send(ShardMsg::Tree(TreeMsg::Alarm { tree_id })),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            ActorTarget::Line(line_id) => !matches!(
                self.shard_for(&line_id)
                    .try_send(ShardMsg::Line(LineMsg::Alarm { line_id })),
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
        self.home_call(|reply| HomeMsg::Authorizes {
            identity,
            admin,
            reply,
        })
        .await
    }

    /// Dispatches an owner `/admin/*` HTTP operation on `HomeActor`.
    pub async fn home_admin(
        &self,
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
    ) -> CoreResult<HomeResponse> {
        self.home_call(|reply| HomeMsg::Admin {
            identity,
            operation,
            body,
            reply,
        })
        .await
    }

    /// Dispatches a browser `/api/*` HTTP operation on `HomeActor`.
    pub async fn home_browser(
        &self,
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
    ) -> CoreResult<HomeResponse> {
        self.home_call(|reply| HomeMsg::Browser {
            identity,
            operation,
            body,
            reply,
        })
        .await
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
        let identity_json = serde_json::to_string(identity)?;
        self.home_call(|reply| HomeMsg::OpenWire {
            identity_json,
            reply,
        })
        .await
    }

    /// Redeems a `/wire/<ticket>` upgrade on `HomeActor` and returns the
    /// accepted [`NativeSocketStreams`] when `Upgrade::Accepted`.
    pub async fn home_upgrade_wire(
        &self,
        ticket: String,
    ) -> CoreResult<Result<NativeSocketStreams, Upgrade>> {
        self.home_call(|reply| HomeMsg::UpgradeWire { ticket, reply })
            .await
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

    /// Hot-reloads the `RunnerConfig` held by `HomeActor`'s platform from
    /// `LiveRunners` on the serialized Home thread with zero restart.
    pub async fn home_reload_runners(&self) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::ReloadRunners { reply })
            .await
            .is_err()
        {
            return false;
        }
        rx.await.is_ok()
    }

    /// Reads the current persisted runner pin map (`alias -> machine_id`) from Home SQLite.
    pub async fn home_runner_pins(&self) -> BTreeMap<String, String> {
        let (reply, rx) = oneshot::channel();
        if self
            .home_tx
            .send(HomeMsg::RunnerPins { reply })
            .await
            .is_err()
        {
            return BTreeMap::new();
        }
        rx.await.unwrap_or_default()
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
            .send(ShardMsg::Tree(TreeMsg::Deliver {
                tree_id,
                stream,
                batch,
                ack,
                reply,
            }))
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
            .send(ShardMsg::Tree(TreeMsg::HasLine {
                tree_id,
                line_key: line_key.to_owned(),
                reply,
            }))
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
        let node = node.map(str::to_owned);
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::ProcessTargets {
            tree_id,
            node,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_root_turn(&self, tree_id: &str) -> CoreResult<Option<String>> {
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::RootTurn {
            tree_id,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_topology(&self, tree_id: &str) -> CoreResult<Option<String>> {
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::Topology {
            tree_id,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_wire_attach(
        &self,
        tree_id: &str,
        agent: &str,
        read_json: &str,
    ) -> CoreResult<Option<String>> {
        let agent = agent.to_owned();
        let read_json = read_json.to_owned();
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::WireAttach {
            tree_id,
            agent,
            read_json,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_call_target(
        &self,
        tree_id: &str,
        agent: Option<&str>,
        call: &str,
    ) -> CoreResult<Option<String>> {
        let agent = agent.map(str::to_owned);
        let call = call.to_owned();
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::CallTarget {
            tree_id,
            agent,
            call,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_wire_agent(
        &self,
        tree_id: &str,
        agent: &str,
        read_json: &str,
    ) -> CoreResult<Option<String>> {
        let agent = agent.to_owned();
        let read_json = read_json.to_owned();
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::WireAgent {
            tree_id,
            agent,
            read_json,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_fork_source(&self, tree_id: &str) -> CoreResult<Option<String>> {
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::ForkSource {
            tree_id,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_close_for_delete(&self, tree_id: &str) -> CoreResult<bool> {
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::CloseForDelete {
            tree_id,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_root_line(&self, tree_id: &str) -> CoreResult<Option<String>> {
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::RootLine {
            tree_id,
            reply,
        })
        .await
    }

    pub(crate) async fn tree_forget(&self, tree_id: &str) -> CoreResult<Option<String>> {
        self.tree_call(tree_id, |tree_id, reply| TreeMsg::Forget { tree_id, reply })
            .await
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
            .send(ShardMsg::Line(LineMsg::Deliver {
                line_id,
                stream,
                batch,
                ack,
                reply,
            }))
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
            .send(ShardMsg::Line(LineMsg::ClosableForDelete {
                line_id,
                reply,
            }))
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
            .send(ShardMsg::Line(LineMsg::Forget { line_id, reply }))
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
        self.line_call(line_key, |line_id, reply| LineMsg::EditQueue {
            line_id,
            edit,
            reply,
        })
        .await
    }

    /// Reads a Line actor's queue snapshot without waking its owning Tree actor.
    pub async fn line_queue(&self, line_key: &str) -> CoreResult<Option<String>> {
        self.line_call(line_key, |line_id, reply| LineMsg::Queue { line_id, reply })
            .await
    }

    pub(crate) async fn line_call_detail(
        &self,
        line_key: &str,
        call: &str,
    ) -> CoreResult<Option<String>> {
        let call = call.to_owned();
        self.line_call(line_key, |line_id, reply| LineMsg::CallDetail {
            line_id,
            call,
            reply,
        })
        .await
    }

    pub(crate) async fn line_export_history(
        &self,
        line_key: &str,
        head: &str,
    ) -> CoreResult<String> {
        let head = head.to_owned();
        self.line_call(line_key, |line_id, reply| LineMsg::ExportHistory {
            line_id,
            head,
            reply,
        })
        .await
    }

    pub(crate) async fn line_compact(
        &self,
        line_key: &str,
        operation: &str,
    ) -> CoreResult<Option<String>> {
        let operation = operation.to_owned();
        self.line_call(line_key, |line_id, reply| LineMsg::Compact {
            line_id,
            operation,
            reply,
        })
        .await
    }

    pub(crate) async fn line_deliver_now(&self, line_key: &str) -> CoreResult<bool> {
        self.line_call(line_key, |line_id, reply| LineMsg::DeliverNow {
            line_id,
            reply,
        })
        .await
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
            .send(ShardMsg::Line(LineMsg::StopProcesses {
                line_id,
                id: id.map(str::to_owned),
                interrupt,
                reply,
            }))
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
