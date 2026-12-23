//! Native [`LineHost`], [`SetupHost`], [`CatalogShare`], and [`ListingHome`]
//! adapters driving `plakd_core::line::actor::LineActor` over
//! [`NativeDatabase`], [`NativeHttpPorts`], [`RunnerLink`], native `plakous`
//! runtime/clocks, and [`ActorBus`].

use std::cell::OnceCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use plakd_core::home::{
    HistoryBatch, HistoryToolCall, HistoryToolReply, McpListingEntry, McpListingReport,
    StoredImage, UsageEvent,
};
use plakd_core::line::actor::{
    ConfigureFailure, HostError, LineActor, LineCut, LineHost, LocalFuture, SeedFailure, SetupTimes,
};
use plakd_core::line::codemode::CellJournal;
use plakd_core::line::history::{self, HistoryPort, HistoryRequest};
use plakd_core::line::link::RunnerTools;
use plakd_core::line::ops::{self, QueueTracker, SeededLineStore};
use plakd_core::line::setup::{self, SetupHost, host_error, refused, transient};
use plakd_core::line::tools::{LineTools, ListingHome, Transport};
use plakd_core::line::topology::TopologyPort;
use plakd_core::line::{DeliveryRetry, LineBinding};
use plakd_core::runner::RunnerRoute;
use plakd_core::runner::channel::RelayLegOpener;
use plakd_core::sql::{Database, Error as SqlError, NativeDatabase};
use plakd_core::tree::{HistorySeed, LineDeltas};
use plakd_core::{Delivery, Envelope};
use plakous::agent::AgentBuilder;
use plakous::codemode::CellStore;
use plakous::gateway::SensitiveBytes;
use plakous::model::{Clock, SystemClock};
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::{Runtime, TokioRuntime};
use plakous::sessions::{
    AgentSessions, AgentSessionsError, OpenedSession, SessionBackend, SessionOperationId,
};
use plakous::subscriptions::{
    CatalogKey, CatalogShare, CodexCatalogSnapshot, ShareFuture, SubscriptionGateClock,
    SystemSubscriptionGateClock, XaiCatalogSnapshot,
};
use zeroize::Zeroizing;

use crate::alarms::{ActorTarget, AlarmWheel, now_unix_ms};
use crate::http_client::NativeHttpPorts;
use crate::runner_link::RunnerLink;
use crate::runners::LiveRunners;
use crate::storage::{ActorStoreManager, StorageError};
use crate::supervisor::ActorBus;

/// Cloneable, `Send + Sync` wrapper over `Arc<NativeDatabase>` implementing
/// `plakd_core::sql::Database` so `HomeActor`, `TreeActor`, `LineActor`, and
/// `CellJournal` can all share one managed SQLite store handle.
#[derive(Clone)]
pub struct SharedDatabase(pub Arc<NativeDatabase>);

impl Database for SharedDatabase {
    type Tx<'a> = <NativeDatabase as Database>::Tx<'a>;

    fn transaction<T, E: From<SqlError>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.0.transaction(operation)
    }
}

/// Shared native runtime/tool dependencies cloned into each admitted Line.
#[derive(Clone)]
pub(crate) struct LineRuntimeContext {
    pub(crate) stores: Arc<ActorStoreManager>,
    pub(crate) bus: ActorBus,
    pub(crate) alarms: Arc<AlarmWheel>,
    pub(crate) http_ports: NativeHttpPorts,
    pub(crate) gateway_key: Arc<Zeroizing<String>>,
    pub(crate) live_runners: Arc<LiveRunners>,
    pub(crate) runner_link: Option<Arc<RunnerLink>>,
    pub(crate) runner_version: VersionTriple,
    pub(crate) line_tools: Arc<LineTools>,
    pub(crate) runtime: Arc<TokioRuntime>,
    pub(crate) gate_clock: Arc<SystemSubscriptionGateClock>,
    pub(crate) utc: Arc<SystemClock>,
}

/// Native platform services for one admitted [`LineActor`] on a worker shard.
pub struct NativeLineHost {
    line_id: String,
    db: SharedDatabase,
    ctx: LineRuntimeContext,
    topology: TopologyPort,
    history: HistoryPort,
    actor: OnceCell<Weak<LineActor<Self>>>,
    deliveries: DeliveryRetry,
    on_quiet: Rc<dyn Fn()>,
}

impl NativeLineHost {
    pub(crate) fn new(
        line_id: String,
        db: SharedDatabase,
        ctx: LineRuntimeContext,
        topology: TopologyPort,
        history: HistoryPort,
        on_quiet: Rc<dyn Fn()>,
    ) -> Self {
        Self {
            line_id,
            db,
            ctx,
            topology,
            history,
            actor: OnceCell::new(),
            deliveries: DeliveryRetry::default(),
            on_quiet,
        }
    }

    pub(crate) fn bind_actor(&self, actor: Weak<LineActor<Self>>) {
        let _ = self.actor.set(actor);
    }

    /// Spawns `work` on the current `LocalSet` while retaining `actor`, then
    /// notifies the shard when no other background task or RPC holds `actor`.
    pub(crate) fn spawn_background(
        actor: Rc<LineActor<Self>>,
        work: impl Future<Output = ()> + 'static,
    ) {
        tokio::task::spawn_local(async move {
            work.await;
            let on_quiet = Rc::clone(&actor.host().on_quiet);
            let last_background = Rc::strong_count(&actor) == 2;
            drop(actor);
            if last_background {
                on_quiet();
            }
        });
    }
}

/// Native `ListingHome` backed by [`ActorBus`] RPCs to `HomeActor`.
struct NativeListingHome {
    bus: ActorBus,
}

impl ListingHome for NativeListingHome {
    fn read<'a>(&'a self, key: &'a str) -> LocalBoxFuture<'a, Option<McpListingEntry>> {
        Box::pin(async move { self.bus.home_mcp_listing(key).await })
    }

    fn record(&self, key: &str, report: &McpListingReport) {
        self.bus.home_record_mcp_listing(key, report.clone());
    }

    fn degraded(&self, message: &str) {
        tracing::warn!(target: "plakd_native::line", "{message}");
    }
}

/// Native [`SeededLineStore`] backed by [`ActorStoreManager::open_seeded_line_session`].
struct NativeSeedStore {
    stores: Arc<ActorStoreManager>,
    line_id: String,
    storage_error: std::cell::RefCell<Option<StorageError>>,
}

impl SeededLineStore for NativeSeedStore {
    fn open_seeded(&self, recorded_digest: &str) -> Result<AgentSessions, AgentSessionsError> {
        match self
            .stores
            .open_seeded_line_session(&self.line_id, recorded_digest)
        {
            Ok(backend) => AgentSessions::new(backend),
            Err(StorageError::Session(error)) => Err(error),
            Err(error) => {
                *self.storage_error.borrow_mut() = Some(error);
                // `SessionOperationId::new("")` always returns `Err(AgentSessionsError)`;
                // the caller inspects `self.storage_error` for the exact `StorageError`.
                SessionOperationId::new("")
                    .and_then(|_| SessionBackend::memory().and_then(AgentSessions::new))
            }
        }
    }
}

impl CatalogShare<CodexCatalogSnapshot> for NativeLineHost {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<CodexCatalogSnapshot>> {
        Box::pin(async move {
            let encoded = serde_json::to_string(key).ok()?;
            let snapshot = self.ctx.bus.home_catalog("codex", &encoded).await?;
            serde_json::from_str(&snapshot).ok()
        })
    }

    fn put<'a>(
        &'a self,
        key: &'a CatalogKey,
        snapshot: &'a CodexCatalogSnapshot,
    ) -> ShareFuture<'a, ()> {
        if let (Ok(encoded), Ok(body)) =
            (serde_json::to_string(key), serde_json::to_string(snapshot))
        {
            self.ctx.bus.home_share_catalog("codex", encoded, body);
        }
        Box::pin(async {})
    }
}

impl CatalogShare<XaiCatalogSnapshot> for NativeLineHost {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<XaiCatalogSnapshot>> {
        Box::pin(async move {
            let encoded = serde_json::to_string(key).ok()?;
            let snapshot = self.ctx.bus.home_catalog("grok", &encoded).await?;
            serde_json::from_str(&snapshot).ok()
        })
    }

    fn put<'a>(
        &'a self,
        key: &'a CatalogKey,
        snapshot: &'a XaiCatalogSnapshot,
    ) -> ShareFuture<'a, ()> {
        if let (Ok(encoded), Ok(body)) =
            (serde_json::to_string(key), serde_json::to_string(snapshot))
        {
            self.ctx.bus.home_share_catalog("grok", encoded, body);
        }
        Box::pin(async {})
    }
}

impl SetupHost for NativeLineHost {
    fn gateway(&self, label: &str) -> Transport {
        self.ctx.http_ports.gateway(label)
    }

    fn gateway_key(&self) -> SensitiveBytes {
        SensitiveBytes::new(self.ctx.gateway_key.as_bytes().to_vec())
    }

    fn mcp(&self, binding: &str) -> Transport {
        self.ctx.http_ports.mcp_for_binding(binding)
    }

    fn web(&self) -> Transport {
        self.ctx.http_ports.web()
    }

    fn spawn(&self, work: LocalBoxFuture<'static, ()>) {
        tokio::task::spawn_local(work);
    }

    fn runtime(&self) -> Arc<dyn Runtime + Send + Sync> {
        Arc::clone(&self.ctx.runtime) as Arc<dyn Runtime + Send + Sync>
    }

    fn gate_clock(&self) -> Arc<dyn SubscriptionGateClock> {
        Arc::clone(&self.ctx.gate_clock) as Arc<dyn SubscriptionGateClock>
    }

    fn utc(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.ctx.utc) as Arc<dyn Clock>
    }

    fn secret(&self, _name: &str) -> Option<String> {
        None
    }

    fn cell_store(&self) -> Result<Arc<dyn CellStore>, HostError> {
        Ok(Arc::new(CellJournal::new(self.db.clone())))
    }

    fn listings(&self) -> Rc<dyn ListingHome> {
        Rc::new(NativeListingHome {
            bus: self.ctx.bus.clone(),
        })
    }
}

impl LineHost for NativeLineHost {
    type Database = SharedDatabase;

    fn database(&self) -> &Self::Database {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }

    fn configure<'a>(
        &'a self,
        binding: &'a LineBinding,
        runner: RunnerTools,
        existing_line: bool,
        setup: &'a SetupTimes,
    ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
        Box::pin(async move {
            if self.ctx.gateway_key.is_empty() {
                return Err(transient("credential gateway is not configured"));
            }
            let since = self.now_ms();
            let settings = self
                .ctx
                .bus
                .home_settings_at(binding.settings_revision)
                .await
                .map_err(transient)?;
            setup.add("settings", since, self.now_ms());
            let settings = settings
                .ok_or_else(|| refused("the line's settings revision is no longer kept by Home"))?;
            let os = runner
                .placement()
                .and_then(|placement| self.ctx.live_runners.runner_config().os(&placement.runner));
            setup::configure(
                self,
                binding,
                &settings,
                &self.topology,
                &self.history,
                runner,
                os,
                &self.ctx.line_tools,
                existing_line,
                setup,
            )
            .await
        })
    }

    fn runner(&self, runner: &str) -> Option<RunnerRoute> {
        let opener: Rc<dyn RelayLegOpener> = self.ctx.runner_link.as_ref()?.opener();
        self.ctx
            .live_runners
            .runner_config()
            .route(opener, self.ctx.runner_version.clone(), runner)
    }

    fn seed<'a>(
        &'a self,
        seed: &'a HistorySeed,
        operation: &'a str,
        builder: AgentBuilder,
    ) -> LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>> {
        Box::pin(async move {
            let reply = match self
                .ctx
                .bus
                .home_staged_export(
                    seed.source_line.as_str(),
                    &seed.source_head,
                    &seed.history_digest,
                )
                .await
            {
                Ok(Some(staged)) => staged,
                Ok(None) => self
                    .ctx
                    .bus
                    .line_export_history(&format!("line:{}", seed.source_line), &seed.source_head)
                    .await
                    .map_err(|error| SeedFailure::Transient(host_error(error.to_string())))?,
                Err(error) => {
                    return Err(SeedFailure::Transient(host_error(error)));
                }
            };
            // Validate the export reply before releasing our session store lock.
            let _ = ops::admit_export_reply(&reply, seed)?;

            // Release the LineActor's exclusive flock on `session.sqlite3.lock`
            // by temporarily swapping in a private `:memory:` backend while
            // `open_seeded_hosted_sqlite` opens and seeds `session.sqlite3`.
            let actor = self.actor.get().and_then(Weak::upgrade);
            if let Some(actor) = &actor {
                let placeholder = SessionBackend::memory()
                    .and_then(AgentSessions::new)
                    .map_err(|error| SeedFailure::Transient(host_error(error.to_string())))?;
                actor.replace_sessions(placeholder);
            }

            let store = NativeSeedStore {
                stores: Arc::clone(&self.ctx.stores),
                line_id: self.line_id.clone(),
                storage_error: std::cell::RefCell::new(None),
            };
            let outcome = ops::seed_line(&reply, seed, operation, builder, &store).await;
            let captured_storage_error = store.storage_error.borrow_mut().take();
            match outcome {
                Ok(seeded) => Ok(seeded),
                Err(failure) => {
                    // Restore the line's durable session store handle before
                    // returning so subsequent retries/reads do not observe the
                    // temporary `:memory:` placeholder.
                    if let Some(actor) = &actor
                        && let Ok(backend) = self.ctx.stores.open_line_session(&self.line_id)
                        && let Ok(restored) = AgentSessions::new(backend)
                    {
                        actor.replace_sessions(restored);
                    }
                    if let Some(error) = captured_storage_error {
                        return Err(SeedFailure::Transient(host_error(error.to_string())));
                    }
                    Err(failure)
                }
            }
        })
    }

    fn deliver<'a>(
        &'a self,
        dst: &'a str,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, Result<Vec<Delivery>, HostError>> {
        Box::pin(async move {
            let Some(first) = batch.first() else {
                return Ok(Vec::new());
            };
            self.ctx
                .bus
                .tree_deliver_batch(dst, first.stream.clone(), batch.to_vec(), ack)
                .await
        })
    }

    fn live(&self, deltas: &LineDeltas) {
        if let Some(frame) = live_deltas_frame(&self.line_id, deltas) {
            self.ctx.bus.home_project_deltas(frame);
        }
    }

    fn alarm(&self, at: Option<i64>) {
        self.ctx
            .alarms
            .set_alarm(ActorTarget::Line(self.line_id.clone()), at);
    }

    fn report(&self, message: &str) {
        tracing::warn!(target: "plakd_native::line", line = %self.line_id, "{message}");
    }

    fn cut(&self, _cut: LineCut) -> LocalFuture<'_, ()> {
        Box::pin(async {})
    }

    fn wake_flush(&self) {
        if let Some(actor) = self.actor.get().and_then(Weak::upgrade) {
            let work = Rc::clone(&actor);
            Self::spawn_background(actor, async move {
                work.flush().await;
            });
        }
    }

    fn delivery_failed(&self) -> u32 {
        self.deliveries.failed(&self.db)
    }

    fn delivery_settled(&self) {
        self.deliveries.settled(&self.db);
    }

    fn command_images<'a>(
        &'a self,
        command_id: &'a str,
    ) -> LocalFuture<'a, Result<Vec<StoredImage>, HostError>> {
        Box::pin(async move { self.ctx.bus.home_command_images(command_id).await })
    }

    fn delete_command_images<'a>(
        &'a self,
        command_id: &'a str,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move { self.ctx.bus.home_delete_command_images(command_id).await })
    }

    fn record_usage(&self, event: &UsageEvent) {
        self.ctx.bus.home_record_usage(event.clone());
    }

    fn index_history(&self, batch: &HistoryBatch) {
        self.ctx.bus.home_index_history(batch.clone());
    }
}

/// Wraps a Line's [`LineDeltas`] batch into the `HomeActor::project_deltas`
/// wire frame (`proto`, `stream: { src, dst: "home" }`, `revision`,
/// `body: { tree, deltas }`), returning `None` if the stream is misrouted.
pub(crate) fn live_deltas_frame(line_id: &str, deltas: &LineDeltas) -> Option<serde_json::Value> {
    let expected_src = format!("line:{line_id}");
    let tree = &deltas.stream.dst;
    if !tree.starts_with("tree:") || deltas.stream.src != expected_src {
        return None;
    }
    Some(serde_json::json!({
        "proto": deltas.proto,
        "stream": { "src": expected_src, "dst": "home" },
        "revision": deltas.revision,
        "body": { "tree": tree, "deltas": deltas.body },
    }))
}

/// Spawns the `plakd_core::line::history::serve_history` loop on the current
/// `LocalSet`, forwarding `sessions_*` queries to `HomeActor` via [`ActorBus`].
pub(crate) fn spawn_history_server(
    bus: ActorBus,
    actor: Weak<LineActor<NativeLineHost>>,
    requests: impl futures_util::Stream<Item = HistoryRequest> + Unpin + 'static,
) {
    tokio::task::spawn_local(history::serve_history(
        actor,
        requests,
        move |call: HistoryToolCall| {
            let bus = bus.clone();
            async move {
                let reply: HistoryToolReply = bus.home_history_tool(call).await?;
                Ok(reply)
            }
        },
    ));
}

/// Deduplicates and pushes the line's current queue snapshot to `HomeActor`
/// when it changed since the last push.
pub(crate) fn push_queue_snapshot(
    bus: &ActorBus,
    actor: &LineActor<NativeLineHost>,
    tracker: &Rc<std::cell::RefCell<QueueTracker>>,
) {
    let Ok(Some(state)) = actor.state() else {
        return;
    };
    let Ok(queue) = actor.queue() else {
        return;
    };
    let push = {
        let mut guard = tracker.borrow_mut();
        guard.prepare_push(actor.object().generation(), queue)
    };
    let Some(push) = push else {
        return;
    };
    let tree = state.tree;
    let line = actor.object().id().to_owned();
    let bus = bus.clone();
    let tracker = Rc::clone(tracker);
    tokio::task::spawn_local(async move {
        let frame = serde_json::json!({
            "tree": tree,
            "line": line,
            "mark": push.mark,
            "queue": push.queue,
        });
        if !bus.home_project_queue(frame).await {
            tracker.borrow_mut().send_failed(&push.serialized);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;
    use std::sync::Arc;

    use plakd_core::line::{self, ExportReply, LineExport, LineHistory, seed_fixture};
    use plakd_core::tree::HistorySeed;
    use plakous::sessions::{AgentSessions, SessionBackend};

    use super::*;

    struct MinimalLineHost {
        db: SharedDatabase,
    }

    impl LineHost for MinimalLineHost {
        type Database = SharedDatabase;

        fn database(&self) -> &Self::Database {
            &self.db
        }

        fn now_ms(&self) -> i64 {
            1_000
        }

        fn configure<'a>(
            &'a self,
            _: &'a LineBinding,
            _: RunnerTools,
            _: bool,
            _: &'a SetupTimes,
        ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
            Box::pin(async { Err(ConfigureFailure::Refused("unused".to_owned())) })
        }

        fn runner(&self, _: &str) -> Option<RunnerRoute> {
            None
        }

        fn seed<'a>(
            &'a self,
            _: &'a HistorySeed,
            _: &'a str,
            _: AgentBuilder,
        ) -> LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>> {
            Box::pin(async { Err(SeedFailure::Refused("unused".to_owned())) })
        }

        fn deliver<'a>(
            &'a self,
            _: &'a str,
            _: &'a [Envelope],
            _: i64,
        ) -> LocalFuture<'a, Result<Vec<Delivery>, HostError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn live(&self, _: &LineDeltas) {}
        fn alarm(&self, _: Option<i64>) {}
        fn report(&self, _: &str) {}
        fn cut(&self, _: LineCut) -> LocalFuture<'static, ()> {
            Box::pin(async {})
        }
        fn wake_flush(&self) {}
        fn delivery_failed(&self) -> u32 {
            0
        }
        fn delivery_settled(&self) {}
    }

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, canonical)
    }

    #[tokio::test]
    async fn seeded_line_releases_initial_flock_and_opens_seeded_sqlite_store() {
        let (_dir, root) = private_tempdir();
        let stores = Arc::new(ActorStoreManager::new(root.join("state")).unwrap());

        // 1. Build a valid portable history seed fixture + ExportReply JSON.
        let (portable, src_line_id, src_head) = seed_fixture().unwrap();
        let digest = portable.line_seed_digest(src_line_id, src_head).unwrap();
        let seed: HistorySeed = serde_json::from_value(serde_json::json!({
            "source_line": src_line_id.to_string(),
            "source_head": src_head.to_string(),
            "history_digest": digest,
        }))
        .unwrap();
        let export = LineExport {
            line: seed.source_line.clone(),
            head: src_head.to_string(),
            history: LineHistory::from_portable(&portable).unwrap(),
            history_digest: seed.history_digest.clone(),
        };
        let reply_json = serde_json::to_string(&ExportReply::Export(Box::new(export))).unwrap();
        let admitted = ops::admit_export_reply(&reply_json, &seed).unwrap();
        assert_eq!(admitted.source, src_head);

        // 2. Construct a real LineActor holding the destination line's initial session.sqlite3
        //    (exclusive flock on session.sqlite3.lock), just as ShardState::ensure_line does.
        let dst_id = "line-dst";
        let dst_db = SharedDatabase(stores.open_line_state(dst_id).unwrap());
        let object = dst_db
            .transaction(|tx| line::admit(tx, format!("line:{dst_id}"), 1_000))
            .unwrap();
        let initial_sessions =
            AgentSessions::new(stores.open_line_session(dst_id).unwrap()).unwrap();
        let actor = LineActor::new(MinimalLineHost { db: dst_db }, object, initial_sessions);

        // Opening a second handle while LineActor holds initial_sessions must fail (StoreOwned).
        assert!(
            stores
                .open_seeded_line_session(dst_id, &seed.history_digest)
                .is_err()
        );

        // 3. Swap in SessionBackend::memory() via LineActor::replace_sessions (exact mechanism
        //    NativeLineHost::seed uses) and open the seeded store through NativeSeedStore!
        actor.replace_sessions(AgentSessions::new(SessionBackend::memory().unwrap()).unwrap());
        let seed_store = NativeSeedStore {
            stores: Arc::clone(&stores),
            line_id: dst_id.to_owned(),
            storage_error: std::cell::RefCell::new(None),
        };
        let seeded_sessions = seed_store
            .open_seeded(&seed.history_digest)
            .expect("open_seeded_hosted_sqlite must succeed once initial flock is released");
        assert!(seed_store.storage_error.borrow().is_none());

        // Install seeded_sessions on LineActor; the durable flock is held again.
        actor.replace_sessions(seeded_sessions);
        assert!(stores.open_line_session(dst_id).is_err());

        // Releasing and re-opening with a conflicting digest must fail, and restoring the
        // durable session store via open_line_session must succeed.
        actor.replace_sessions(AgentSessions::new(SessionBackend::memory().unwrap()).unwrap());
        let conflict_store = NativeSeedStore {
            stores: Arc::clone(&stores),
            line_id: dst_id.to_owned(),
            storage_error: std::cell::RefCell::new(None),
        };
        assert!(
            conflict_store
                .open_seeded("sha256:0000000000000000")
                .is_err()
        );
        let restored = AgentSessions::new(stores.open_line_session(dst_id).unwrap()).unwrap();
        actor.replace_sessions(restored);
        assert!(stores.open_line_session(dst_id).is_err());

        // 4. Verify NativeSeedStore strictly refuses invalid line_id and symlinked line dir.
        let bad_id_store = NativeSeedStore {
            stores: Arc::clone(&stores),
            line_id: "../escape".to_owned(),
            storage_error: std::cell::RefCell::new(None),
        };
        assert!(bad_id_store.open_seeded(&seed.history_digest).is_err());
        assert!(matches!(
            bad_id_store.storage_error.borrow().as_ref(),
            Some(StorageError::InvalidActorId(_))
        ));

        let outside = root.join("outside-line");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("state").join("lines").join("line-sym")).unwrap();
        let sym_store = NativeSeedStore {
            stores: Arc::clone(&stores),
            line_id: "line-sym".to_owned(),
            storage_error: std::cell::RefCell::new(None),
        };
        assert!(sym_store.open_seeded(&seed.history_digest).is_err());
        assert!(matches!(
            sym_store.storage_error.borrow().as_ref(),
            Some(StorageError::Io(_))
        ));
    }

    #[test]
    fn live_deltas_frame_wraps_for_home_and_rejects_misrouted_streams() {
        let valid: LineDeltas = serde_json::from_value(serde_json::json!({
            "proto": 1,
            "stream": { "src": "line:abc", "dst": "tree:xyz" },
            "revision": 7,
            "body": [{ "turn": "t1", "text": "hello" }],
        }))
        .unwrap();
        let frame = live_deltas_frame("abc", &valid).expect("valid stream must wrap");
        assert_eq!(frame["proto"], 1);
        assert_eq!(frame["stream"]["src"], "line:abc");
        assert_eq!(frame["stream"]["dst"], "home");
        assert_eq!(frame["revision"], 7);
        assert_eq!(frame["body"]["tree"], "tree:xyz");
        assert_eq!(frame["body"]["deltas"][0]["text"], "hello");

        assert!(live_deltas_frame("wrong-line", &valid).is_none());

        let bad_dst: LineDeltas = serde_json::from_value(serde_json::json!({
            "proto": 1,
            "stream": { "src": "line:abc", "dst": "home" },
            "revision": 7,
            "body": [],
        }))
        .unwrap();
        assert!(live_deltas_frame("abc", &bad_dst).is_none());
    }
}
