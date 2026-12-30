//! The Home control plane. One activation owns both the hibernating socket
//! dispatcher and the HTTP/RPC handlers. Neither calls back through ingress.

mod cache;
mod control;
mod machines;
mod operator;
mod processes;
mod projects;
mod runners;
mod sign_in;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::Waker;

use futures_util::future::join_all;
use futures_util::lock::Mutex;
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::HttpTransport;
use serde_json::{Value, json};

use super::super::line::actor::LocalFuture;
use super::super::runner::channel::{RelayLegOpener, RunnerConfig};
use super::super::sql::Database;
use super::super::{Acknowledgement, Delivery, DueTimer, Envelope, Result};
use super::history::{HistoryToolCall, HistoryToolReply};
use super::socket::{HomeHost, SocketState};
use super::{Home, HomeTransaction, IngressIdentity};
use crate::orchestration::tree::tool_surface::MACHINES_TOOL;

pub use cache::{LineOwnerCache, SharedCatalogs, publication};
pub use operator::{HomeResponse, body_limit};
pub use processes::{ProcessGroup, ProcessTarget, StopAnswer, process_groups, stop_each_line};
pub use runners::{RunnerLoad, RunnerRelayStatus};

const RETRY_MS: i64 = 2_000;

/// Object services beyond the socket, clock, database and peer primitives
/// of [`HomeHost`]. All futures run on the owning actor's local executor.
pub trait HomePlatform: HomeHost {
    /// Deployment principal authorized for administrative operations.
    fn owner_principal(&self) -> &str;
    /// Build identity reported by diagnostics and the handshake.
    fn binary_id(&self) -> &str;
    /// Whether this deployment permits unproved preview pins.
    fn test_hooks_enabled(&self) -> bool;
    /// Random delay in the half-open interval from zero to `base_ms`.
    fn jitter_ms(&self, base_ms: u32) -> u32;
    /// Unlike `HomeHost::arm`, replace the deadline even if later, or clear it on `None`.
    fn write_alarm(&self, at: Option<i64>) -> LocalFuture<'_, Result<()>>;
    /// Revoke every connection carrying this principal's tag.
    fn close_principal_sockets(&self, principal: &str);
    /// Deployment-bound private transport and key, never stored by Home.
    fn gateway_transport(&self) -> Option<(&dyn HttpTransport, &str)>;
    /// Routes configured by the deployment, independent of durable pins.
    fn runner_config(&self) -> Option<Arc<RunnerConfig>>;
    /// Opens relay legs for this activation.
    fn runner_opener(&self) -> Option<Rc<dyn RelayLegOpener>>;
    /// Build and protocol evidence for runner binds.
    fn runner_version(&self) -> VersionTriple;
    /// Deployment Home id and edge key for live pairing only.
    fn pairing_endpoint(&self) -> Option<(&str, &str)>;
    /// Probe the relay for this pin; no answer means unknown.
    fn runner_presence_query<'a>(
        &'a self,
        name: &'a str,
        machine: &'a str,
    ) -> LocalFuture<'a, Option<RunnerRelayStatus>>;
    /// Send the outbox head and watermark. The frame carries its stream.
    fn deliver_to_tree<'a>(
        &'a self,
        frame: &'a Envelope,
        ack: i64,
    ) -> LocalFuture<'a, Result<Delivery>>;
    /// Check ownership using full object names. Failure is not a positive binding.
    fn tree_has_line(&self, tree: &str, line: &str) -> LocalFuture<'static, bool>;
    /// Read every matching node, including nodes without a line yet.
    fn tree_process_targets<'a>(
        &'a self,
        tree: &'a str,
        node: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<ProcessTarget>>>;
    /// Ask one Line to stop the named process or all its processes.
    fn line_stop_processes<'a>(
        &'a self,
        line: &'a str,
        id: Option<&'a str>,
        interrupt: bool,
    ) -> LocalFuture<'a, StopAnswer>;
}

/// One Home activation, shared by HTTP, peer RPC and protocol 14 connections.
/// The socket dispatcher calls the actor directly through `HomeBinding`.
pub struct HomeActor<P> {
    pub(super) home: Rc<Home>,
    pub(super) host: P,
    pub(super) binary: String,
    pub(super) this: Weak<Self>,
    pub(super) wire: SocketState,
    machines: machines::Watches,
    /// Held while the devices are told of ended logins.
    sign_ins: Mutex<()>,
    owners: LineOwnerCache,
    catalogs: RefCell<SharedCatalogs>,
    /// Keep publication out of the arm-to-reserve interval. While holding this
    /// lock, await only local storage, never a peer call.
    alarm_writer: Mutex<()>,
    /// Creations that wait for their session's directory row, by its Tree and
    /// an id of the wait.
    unlisted: RefCell<BTreeMap<(String, String), Waker>>,
}

impl<H: HomeHost> HomeActor<H> {
    pub(super) fn new(home: Rc<Home>, host: H, binary: String) -> Rc<Self> {
        Rc::new_cyclic(|this| Self {
            home,
            host,
            binary,
            this: this.clone(),
            wire: SocketState::default(),
            machines: machines::Watches::default(),
            sign_ins: Mutex::new(()),
            owners: LineOwnerCache::default(),
            catalogs: RefCell::default(),
            alarm_writer: Mutex::new(()),
            unlisted: RefCell::default(),
        })
    }

    /// Platform services bound to this activation.
    pub const fn host(&self) -> &H {
        &self.host
    }

    pub(super) async fn arm(&self, at: i64) -> Result<()> {
        let _guard = self.alarm_writer.lock().await;
        self.host.arm(at).await
    }

    pub(super) fn run<T>(
        &self,
        operation: impl FnOnce(HomeTransaction<'_, <H::Database as Database>::Tx<'_>>) -> Result<T>,
    ) -> Result<T> {
        self.host
            .database()
            .transaction(|tx| operation(self.home.bind(tx)?))
    }
}

impl<P: HomePlatform> HomeActor<P> {
    /// Open the durable store once and bind the platform to this activation.
    pub fn admit(platform: P) -> Result<Rc<Self>> {
        let home = Home::open(
            platform.database(),
            &platform.random_id(),
            platform.now_ms(),
        )?;
        let binary = platform.binary_id().to_owned();
        Ok(Self::new(Rc::new(home), platform, binary))
    }

    /// Identity and generation of the admitted store.
    pub fn admitted(&self) -> &Home {
        &self.home
    }

    fn now(&self) -> i64 {
        self.host().now_ms()
    }

    /// Whether the current allowlist admits this unexpired browser identity.
    pub fn allowed(&self, identity: &IngressIdentity) -> Result<bool> {
        self.run(|tx| tx.allows(identity, self.now()))
    }

    fn owner(&self, identity: &IngressIdentity) -> bool {
        identity.is_owner(self.host().owner_principal(), self.now())
    }

    /// Reconcile hibernating connections with the persisted allowlist.
    pub fn recheck_sockets(&self) -> Result<()> {
        let sockets = self.host().sockets()?;
        if sockets.is_empty() {
            return Ok(());
        }
        let principals = self
            .run(|tx| tx.settings())?
            .document
            .map(|d| d.principals)
            .unwrap_or_default();
        for socket in sockets {
            if self.host().buffered(&socket)?.is_none() {
                continue;
            }
            let allowed = self
                .host()
                .attachment(&socket)?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| principals.iter().any(|p| v["principal"] == *p));
            if !allowed {
                self.host().close(&socket, 1008, "access revoked")?;
            }
        }
        Ok(())
    }

    /// Publish the earliest durable or socket deadline.
    pub async fn publish_alarm(&self) -> Result<()> {
        let _guard = self.alarm_writer.lock().await;
        self.host().write_alarm(self.socket_alarm()?).await
    }

    async fn deliver(&self, dst: &str) -> Result<()> {
        let (batch, ack) = self.run(|tx| {
            let protocol = tx.protocol();
            Ok((protocol.pending(dst, 1)?, protocol.ack_watermark(dst)?))
        })?;
        let Some(frame) = batch.first() else {
            return Ok(());
        };
        if let Ok(Delivery::Receipt(receipt)) = self.host().deliver_to_tree(frame, ack).await
            && receipt.stream == frame.stream
            && receipt.seq == frame.seq
            && let Ok((Acknowledgement::Settled, _)) =
                self.run(|tx| tx.settle_delivery(&receipt, self.now()))
        {
            return Ok(());
        }
        self.run(|tx| {
            // A concurrent delivery may already have settled this head.
            if tx.protocol().ack_watermark(dst)? >= frame.seq {
                return Ok(());
            }
            let failures = tx.delivery_failed(dst)?;
            let base = RETRY_MS << failures.saturating_sub(1).min(16);
            let jitter = i64::from(self.host().jitter_ms(2_000));
            tx.protocol()
                .retry_at(dst, frame.seq, self.now() + (base + jitter).min(300_000))?;
            Ok(())
        })
    }

    /// Sweep local state, redeliver due outbox heads and retry wire work.
    pub async fn alarm(&self) -> Result<()> {
        self.recheck_sockets()?;
        self.sweep()?;
        // Retention can wait; a failed sweep must not starve redelivery.
        let _ = self.run(|tx| tx.sweep(self.now()));
        let due = self.run(|tx| tx.protocol().due_timers(self.now(), 32))?;
        self.watch_sign_ins(&due)?;
        let destinations: Vec<_> = due
            .into_iter()
            .filter_map(|timer| match timer.effect {
                DueTimer::Redelivery { dst, .. } => Some(dst),
                DueTimer::Local { .. } => None,
            })
            .collect();
        if !destinations.is_empty() {
            self.arm(self.now() + RETRY_MS).await?;
            for result in join_all(destinations.iter().map(|dst| self.deliver(dst))).await {
                result?;
            }
        }
        self.retry().await?;
        self.publish_alarm().await
    }

    /// Record one settled turn, returning whether it was new.
    pub fn record_usage(&self, event: &str) -> Result<bool> {
        let event = serde_json::from_str(event)?;
        self.run(|tx| tx.record_usage(&event, self.now()))
    }

    /// Index committed root prose and return the number of new entries.
    pub fn index_history(&self, batch: &str) -> Result<usize> {
        let batch = serde_json::from_str(batch)?;
        self.run(|tx| tx.index_history(&batch))
    }

    /// Answer one of a line's read-only Home calls as JSON: the machines, or
    /// a history call in a rolled-back transaction.
    pub async fn line_tool(&self, call: &str) -> Result<String> {
        let call: HistoryToolCall = serde_json::from_str(call)?;
        let reply = if call.tool == MACHINES_TOOL {
            HistoryToolReply::Ok(self.machines_tool().await?)
        } else {
            self.home.history_tool(self.host().database(), &call)?
        };
        Ok(serde_json::to_string(&reply)?)
    }

    /// Read a cached listing and its current health as JSON.
    pub fn mcp_listing(&self, key: &str) -> Result<String> {
        Ok(serde_json::to_string(
            &self.run(|tx| tx.mcp_listing(key, self.now()))?,
        )?)
    }

    /// Record one Line's listing or failed listing report.
    pub fn record_mcp_listing(&self, key: &str, report: &str) -> Result<bool> {
        let report = serde_json::from_str(report)?;
        self.run(|tx| tx.record_mcp_listing(key, &report, self.now()))
    }

    /// Read the attachment blobs staged for a command as JSON.
    pub fn command_images(&self, id: &str) -> Result<String> {
        Ok(serde_json::to_string(
            &self.run(|tx| tx.read_command_images(id))?,
        )?)
    }

    /// Reclaim a settled command's staged attachments.
    pub fn delete_command_images(&self, id: &str) -> Result<()> {
        self.run(|tx| tx.delete_command_images(id))
    }

    /// Read a pinned settings snapshot as JSON.
    pub fn settings_at(&self, revision: u64) -> Result<String> {
        Ok(serde_json::to_string(
            &self.run(|tx| tx.settings_at(revision))?,
        )?)
    }

    /// Read the latest session rows for an admitted browser identity.
    pub fn directory(&self, identity: &IngressIdentity) -> Result<Value> {
        if !self.allowed(identity)? {
            return Ok(json!({"kind":"refused"}));
        }
        Ok(json!({"kind":"directory", "rows": self.run(|tx| tx.directory())?}))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
