//! Native `HomeHost` and `HomePlatform` implementation for `HomeActor`.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use plakd_core::home::socket::{HomeHost, principal_tag};
use plakd_core::home::{HomePlatform, ProcessTarget, RunnerLoad, RunnerRelayStatus, StopAnswer};
use plakd_core::line::QueueEdit;
use plakd_core::line::actor::LocalFuture;
use plakd_core::runner::channel::{RelayLegOpener, RunnerConfig};
use plakd_core::{Delivery, Envelope, Error, Result as CoreResult};
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::HttpTransport;
use sha2::{Digest as _, Sha256};
use url::Url;
use zeroize::Zeroizing;

use crate::alarms::{ActorTarget, AlarmWheel, now_unix_ms};
use crate::config::RunnerEntry;
use crate::line_host::SharedDatabase;
use crate::runner_link::RunnerLink;

use super::bus::ActorBus;
use super::socket::{NativeSocket, NativeSocketStreams};
use super::{NATIVE_OWNER_PRINCIPAL, SupervisorCounters, random_u64};

pub(super) struct NativeHomePlatform {
    pub(super) db: SharedDatabase,
    pub(super) bus: ActorBus,
    pub(super) alarms: Arc<AlarmWheel>,
    pub(super) counters: Arc<SupervisorCounters>,
    pub(super) binary_id: String,
    pub(super) test_hooks: bool,
    pub(super) gateway_transport: Arc<dyn HttpTransport + Send + Sync>,
    pub(super) gateway_key: Arc<Zeroizing<String>>,
    pub(super) runner_edge_key: Option<Arc<Zeroizing<String>>>,
    pub(super) runner_link: Option<Arc<RunnerLink>>,
    pub(super) runner_version: VersionTriple,
    pub(super) runners: BTreeMap<String, RunnerEntry>,
    pub(super) runners_json: String,
    pub(super) home_id: OnceCell<String>,
    pub(super) runner_config: OnceCell<RunnerConfig>,
    pub(super) next_socket_id: Cell<u64>,
    pub(super) sockets: RefCell<BTreeMap<u64, NativeSocket>>,
    pub(super) pending_accept: RefCell<Option<NativeSocketStreams>>,
}

impl NativeHomePlatform {
    pub(super) fn set_home_id(&self, home_id: String) {
        let edge = self.runner_edge_key.as_deref().map_or("", |k| k.as_str());
        let config = RunnerConfig::parse(&home_id, edge, &self.runners_json);
        let _ = self.home_id.set(home_id);
        let _ = self.runner_config.set(config);
    }

    pub(super) fn take_pending_accept(&self) -> Option<NativeSocketStreams> {
        self.pending_accept.borrow_mut().take()
    }

    pub(super) fn unregister_socket(&self, socket: &NativeSocket) {
        if self.sockets.borrow_mut().remove(&socket.id()).is_some() {
            self.counters
                .active_ws_sockets
                .fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(super) fn close_all_sockets(&self, code: u16, reason: &str) -> usize {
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
