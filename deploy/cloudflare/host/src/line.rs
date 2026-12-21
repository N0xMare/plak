//! The Line Durable Object binding: maps platform events to the core line
//! actor. JavaScript supplies the SQL callback, the gateway binding and the
//! tree RPC; this module holds no authority of its own.

use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Function, Promise};

use plakd_core::call_detail::{self, CanonicalRead};
use plakd_core::home::{HistoryBatch, HistoryToolReply};
use plakd_core::home::{McpListingEntry, McpListingReport};
use plakd_core::line::actor::{ConfigureFailure, SeedFailure, SetupTimes};
use plakd_core::line::actor::{HostError, LineActor, LineCut, LineHost, LocalFuture};
use plakd_core::line::cell_heap::{self, CellHeap};
use plakd_core::line::codemode::{self, CellJournal};
use plakd_core::line::history::{self, HistoryPort, HistoryRequest};
use plakd_core::line::jobs::{self, Watched};
use plakd_core::line::link::RunnerTools;
use plakd_core::line::setup::{self, SetupHost, host_error, refused, transient};
use plakd_core::line::tools::{ListingHome, Transport};
use plakd_core::line::topology::{self, TopologyPort};
use plakd_core::line::{self, DeliveryRetry, ExportReply, LineBinding, LineExport, LineHistory};
use plakd_core::runner::RunnerRoute;
use plakd_core::sql::{Database as _, Error as SqlError};
use plakd_core::tree::{HistorySeed, LineDeltas};
use plakd_core::{Delivery, Envelope, Error as ObjectError};
use plakd_wire_types::HostedSettings;
use plakous::agent::AgentBuilder;
use plakous::codemode::CellStore;
use plakous::gateway::SensitiveBytes;
use plakous::model::{Clock, LineId};
use plakous::runtime::{Runtime, WasmRuntime, WasmUtcClock};
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, CreateSessionOutcome, CreateSessionRequest,
    OpenedSession, SessionBackend, SessionLocator, SessionOperationId, SessionRuntimeBinding,
};
use plakous::subscriptions::{
    CatalogKey, CatalogShare, CodexCatalogSnapshot, ShareFuture, SubscriptionGateClock,
    XaiCatalogSnapshot,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::database::DoDatabase;
use crate::gateway::{GatewayBindingTransport, McpFetchTransport, PublicFetchTransport};
use crate::runner::RunnerConfig;

#[wasm_bindgen]
extern "C" {
    /// The Line class's platform callbacks.
    pub type LinePlatform;
    #[wasm_bindgen(method, catch)]
    fn deliver(this: &LinePlatform, dst: &str, batch: &str, ack: f64) -> Result<Promise, JsValue>;
    /// The seed's history: Home's staged copy of a restored session's,
    /// else the source line's export of `head`.
    #[wasm_bindgen(method, catch, js_name = exportHistory)]
    fn export_history(
        this: &LinePlatform,
        line: &str,
        head: &str,
        digest: &str,
    ) -> Result<Promise, JsValue>;
    #[wasm_bindgen(method)]
    fn live(this: &LinePlatform, tree: &str, batch: &str);
    #[wasm_bindgen(method)]
    fn alarm(this: &LinePlatform, at: Option<f64>);
    #[wasm_bindgen(method)]
    fn report(this: &LinePlatform, message: &str);
    #[wasm_bindgen(method)]
    fn cut(this: &LinePlatform, cut: &str) -> bool;
    #[wasm_bindgen(method, catch, js_name = settingsAt)]
    fn settings_at(this: &LinePlatform, revision: f64) -> Result<Promise, JsValue>;
    #[wasm_bindgen(method, catch, js_name = commandImages)]
    fn command_images(this: &LinePlatform, command_id: &str) -> Result<Promise, JsValue>;
    #[wasm_bindgen(method, catch, js_name = deleteCommandImages)]
    fn delete_command_images(this: &LinePlatform, command_id: &str) -> Result<Promise, JsValue>;
    #[wasm_bindgen(method, js_name = recordUsage)]
    fn record_usage(this: &LinePlatform, event: &str);
    #[wasm_bindgen(method, js_name = indexHistory)]
    fn index_history(this: &LinePlatform, batch: &str);
    #[wasm_bindgen(method, catch, js_name = historyTool)]
    fn history_tool(this: &LinePlatform, call: &str) -> Result<Promise, JsValue>;
    /// The Codex catalog Home shares under `key`, as JSON text or null.
    #[wasm_bindgen(method, catch, js_name = codexCatalog)]
    fn codex_catalog(this: &LinePlatform, key: &str) -> Result<Promise, JsValue>;
    /// Offers Home a Codex catalog to share under `key`, in the background.
    #[wasm_bindgen(method, js_name = shareCodexCatalog)]
    fn share_codex_catalog(this: &LinePlatform, key: &str, snapshot: &str);
    /// The MCP listing Home keeps under `key`, with its health, as JSON
    /// text or null.
    #[wasm_bindgen(method, catch, js_name = mcpListing)]
    fn mcp_listing(this: &LinePlatform, key: &str) -> Result<Promise, JsValue>;
    /// Reports one server's listing, or why it could not list, to Home in
    /// the background.
    #[wasm_bindgen(method, js_name = recordMcpListing)]
    fn record_mcp_listing(this: &LinePlatform, key: &str, report: &str);
    /// The SuperGrok catalog Home shares under `key`, as JSON text or null.
    #[wasm_bindgen(method, catch, js_name = grokCatalog)]
    fn grok_catalog(this: &LinePlatform, key: &str) -> Result<Promise, JsValue>;
    /// Offers Home a SuperGrok catalog to share under `key`, in the background.
    #[wasm_bindgen(method, js_name = shareGrokCatalog)]
    fn share_grok_catalog(this: &LinePlatform, key: &str, snapshot: &str);
    /// Background work ended and nothing else holds the actor; the object
    /// checks `idle` before it releases this activation.
    #[wasm_bindgen(method)]
    fn quiet(this: &LinePlatform);
}

/// Runs `work` in the background over `actor`, then reports `quiet` when no
/// other task or call holds the actor.
fn background(
    actor: Rc<LineActor<Host>>,
    runtime: Arc<WasmRuntime>,
    work: impl Future<Output = ()> + 'static,
) {
    wasm_bindgen_futures::spawn_local(plakous::runtime::scope(
        runtime,
        Arc::new(WasmUtcClock),
        async move {
            work.await;
            // This task's handle and the object's own.
            if Rc::strong_count(&actor) == 2 {
                actor.host().platform.quiet();
            }
        },
    ));
}

struct Host {
    database: DoDatabase,
    sql: Function,
    runtime: Arc<WasmRuntime>,
    platform: LinePlatform,
    gateway_key: String,
    topology: TopologyPort,
    /// The session history tools' calls, answered by Home.
    history: HistoryPort,
    /// The actor this host serves, for detached outbox flushes.
    actor: std::cell::OnceCell<std::rc::Weak<LineActor<Host>>>,
    runners: RunnerConfig,
    /// The deployment's MCP servers and Code Mode, by template.
    tools: LineTools,
    deliveries: DeliveryRetry,
}

impl Host {
    /// The exact settings revision the line's tree was created under, read
    /// from Home. Home keeps revisions pinned by live trees.
    async fn settings(&self, revision: u64) -> Result<HostedSettings, ConfigureFailure> {
        #[expect(
            clippy::cast_precision_loss,
            reason = "JavaScript numbers carry these integers exactly below 2^53"
        )]
        let promise = self
            .platform
            .settings_at(revision as f64)
            .map_err(|_| transient("settings read refused"))?;
        let reply = JsFuture::from(promise)
            .await
            .map_err(|_| transient("settings read failed"))?
            .as_string()
            .ok_or_else(|| transient("settings read returned no document"))?;
        serde_json::from_str::<Option<HostedSettings>>(&reply)
            .map_err(|_| transient("settings read returned an unreadable document"))?
            .ok_or_else(|| refused("the line's settings revision is no longer kept by Home"))
    }
}

/// A platform read of Home's shared catalog under a key.
type ShareRead = fn(&LinePlatform, &str) -> Result<Promise, JsValue>;
/// A platform offer of a catalog to Home under a key.
type ShareOffer = fn(&LinePlatform, &str, &str);

/// Reads the catalog Home shares under `key`; a failed read only means a
/// live catalog read.
fn share_read<'a, S: serde::de::DeserializeOwned>(
    platform: &'a LinePlatform,
    key: &'a CatalogKey,
    read: ShareRead,
) -> ShareFuture<'a, Option<S>> {
    Box::pin(async move {
        let key = serde_json::to_string(key).ok()?;
        let reply = JsFuture::from(read(platform, &key).ok()?).await.ok()?;
        serde_json::from_str(&reply.as_string()?).ok()
    })
}

/// Offers Home a catalog to share under `key`, in the background.
fn share_offer<S: serde::Serialize>(
    platform: &LinePlatform,
    key: &CatalogKey,
    snapshot: &S,
    offer: ShareOffer,
) -> ShareFuture<'static, ()> {
    if let (Ok(key), Ok(snapshot)) = (serde_json::to_string(key), serde_json::to_string(snapshot)) {
        offer(platform, &key, &snapshot);
    }
    Box::pin(async {})
}

/// Home's MCP listings, read and recorded over the line's platform.
struct HomeListings(LinePlatform);

impl ListingHome for HomeListings {
    fn read<'a>(
        &'a self,
        key: &'a str,
    ) -> futures_util::future::LocalBoxFuture<'a, Option<McpListingEntry>> {
        Box::pin(async move {
            let reply = JsFuture::from(self.0.mcp_listing(key).ok()?).await.ok()?;
            serde_json::from_str::<Option<McpListingEntry>>(&reply.as_string()?).ok()?
        })
    }

    fn record(&self, key: &str, report: &McpListingReport) {
        if let Ok(report) = serde_json::to_string(report) {
            self.0.record_mcp_listing(key, &report);
        }
    }

    fn degraded(&self, message: &str) {
        self.0.report(message);
    }
}

/// The Codex catalog Home shares among its lines (spec 02 §4.7).
impl CatalogShare<CodexCatalogSnapshot> for Host {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<CodexCatalogSnapshot>> {
        share_read(&self.platform, key, LinePlatform::codex_catalog)
    }

    fn put<'a>(
        &'a self,
        key: &'a CatalogKey,
        snapshot: &'a CodexCatalogSnapshot,
    ) -> ShareFuture<'a, ()> {
        share_offer(
            &self.platform,
            key,
            snapshot,
            LinePlatform::share_codex_catalog,
        )
    }
}

/// The `SuperGrok` catalog Home shares among its lines (spec 02 §4.7).
impl CatalogShare<XaiCatalogSnapshot> for Host {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<XaiCatalogSnapshot>> {
        share_read(&self.platform, key, LinePlatform::grok_catalog)
    }

    fn put<'a>(
        &'a self,
        key: &'a CatalogKey,
        snapshot: &'a XaiCatalogSnapshot,
    ) -> ShareFuture<'a, ()> {
        share_offer(
            &self.platform,
            key,
            snapshot,
            LinePlatform::share_grok_catalog,
        )
    }
}

impl SetupHost for Host {
    fn gateway(&self, label: &str) -> Transport {
        Arc::new(GatewayBindingTransport {
            label: label.to_owned(),
        })
    }

    fn gateway_key(&self) -> SensitiveBytes {
        SensitiveBytes::new(self.gateway_key.as_bytes().to_vec())
    }

    fn mcp(&self, binding: &str) -> Transport {
        Arc::new(McpFetchTransport {
            binding: binding.to_owned(),
        })
    }

    fn web(&self) -> Transport {
        Arc::new(PublicFetchTransport)
    }

    fn spawn(&self, work: futures_util::future::LocalBoxFuture<'static, ()>) {
        wasm_bindgen_futures::spawn_local(plakous::runtime::scope(
            self.runtime.clone(),
            Arc::new(WasmUtcClock),
            work,
        ));
    }

    fn runtime(&self) -> Arc<dyn Runtime + Send + Sync> {
        self.runtime.clone()
    }

    fn gate_clock(&self) -> Arc<dyn SubscriptionGateClock> {
        self.runtime.clone()
    }

    fn utc(&self) -> Arc<dyn Clock> {
        Arc::new(WasmUtcClock)
    }

    fn secret(&self, name: &str) -> Option<String> {
        self.tools.secret(name)
    }

    fn cell_store(&self) -> Result<Arc<dyn CellStore>, HostError> {
        Ok(Arc::new(CellJournal::new(DoDatabase::new(
            self.sql.clone(),
        )?)))
    }

    fn listings(&self) -> Rc<dyn ListingHome> {
        Rc::new(HomeListings(JsCast::unchecked_into(JsValue::clone(
            &self.platform,
        ))))
    }
}

impl LineHost for Host {
    type Database = DoDatabase;

    fn database(&self) -> &DoDatabase {
        &self.database
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "a millisecond timestamp fits i64"
    )]
    fn now_ms(&self) -> i64 {
        js_sys::Date::now() as i64
    }

    fn configure<'a>(
        &'a self,
        binding: &'a LineBinding,
        runner: RunnerTools,
        existing_line: bool,
        setup: &'a SetupTimes,
    ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
        Box::pin(async move {
            let since = self.now_ms();
            let settings = self.settings(binding.settings_revision).await;
            setup.add("settings", since, self.now_ms());
            let settings = settings?;
            let os = runner
                .placement()
                .and_then(|placement| self.runners.os(&placement.runner));
            setup::configure(
                self,
                binding,
                &settings,
                &self.topology,
                &self.history,
                runner,
                os,
                &self.tools.tools,
                existing_line,
                setup,
            )
            .await
        })
    }

    fn runner(&self, runner: &str) -> Option<RunnerRoute> {
        self.runners.route(&self.platform, runner)
    }

    fn seed<'a>(
        &'a self,
        seed: &'a HistorySeed,
        operation: &'a str,
        builder: AgentBuilder,
    ) -> LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>> {
        let transient =
            |error: &dyn std::fmt::Display| SeedFailure::Transient(host_error(error.to_string()));
        Box::pin(async move {
            let promise = self
                .platform
                .export_history(
                    seed.source_line.as_str(),
                    &seed.source_head,
                    &seed.history_digest,
                )
                .map_err(|_| SeedFailure::Transient(host_error("source export refused")))?;
            let reply = JsFuture::from(promise)
                .await
                .map_err(|_| SeedFailure::Transient(host_error("source export failed")))?
                .as_string()
                .ok_or_else(|| {
                    SeedFailure::Transient(host_error("source export returned no document"))
                })?;
            let export = match serde_json::from_str::<ExportReply>(&reply)
                .map_err(|error| SeedFailure::Refused(format!("invalid export: {error}")))?
            {
                ExportReply::Export(export) => export,
                ExportReply::Refused { reason, .. } => return Err(SeedFailure::Refused(reason)),
            };
            let source = export
                .admit(seed)
                .map_err(|error| SeedFailure::Refused(error.to_string()))?;
            let source_line: LineId = export
                .line
                .as_str()
                .parse()
                .map_err(|error| SeedFailure::Refused(format!("{error}")))?;
            let history = export
                .history
                .into_portable()
                .map_err(|error| SeedFailure::Refused(error.to_string()))?;
            let operation =
                SessionOperationId::new(operation).map_err(|error| transient(&error))?;
            // The store admits the tree's recorded commitment; the facade then
            // checks the delivered history against it.
            let sessions =
                SessionBackend::open_seeded_wasm_sql(self.sql.clone(), &seed.history_digest)
                    .and_then(AgentSessions::new)
                    .map_err(|error| transient(&error))?;
            let request = CreateSessionRequest::new(operation, SessionRuntimeBinding::new(builder))
                .with_history(history);
            match sessions
                .create_seeded_wasm_line(request, source_line, source)
                .await
            {
                Ok(CreateSessionOutcome::Created { session, .. }) => Ok((sessions, session)),
                Ok(_) => Err(SeedFailure::Transient(host_error(
                    "seeded create did not attach",
                ))),
                Err(error)
                    if matches!(
                        error.kind(),
                        AgentSessionsErrorKind::IdentityConflict
                            | AgentSessionsErrorKind::InvalidInput
                    ) =>
                {
                    Err(SeedFailure::Refused(error.to_string()))
                }
                Err(error) => Err(transient(&error)),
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
            let batch = serde_json::to_string(batch)?;
            #[expect(
                clippy::cast_precision_loss,
                reason = "JavaScript numbers carry these integers exactly below 2^53"
            )]
            let promise = self
                .platform
                .deliver(dst, &batch, ack as f64)
                .map_err(|_| host_error("tree delivery refused"))?;
            let reply = JsFuture::from(promise)
                .await
                .map_err(|_| host_error("tree delivery failed"))?
                .as_string()
                .ok_or_else(|| host_error("tree delivery returned no frame"))?;
            Ok(serde_json::from_str(&reply)?)
        })
    }

    fn live(&self, deltas: &LineDeltas) {
        if let Ok(batch) = serde_json::to_string(deltas) {
            self.platform.live(&deltas.stream.dst, &batch);
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "JavaScript numbers carry these integers exactly below 2^53"
    )]
    fn alarm(&self, at: Option<i64>) {
        self.platform.alarm(at.map(|at| at as f64));
    }

    fn report(&self, message: &str) {
        self.platform.report(message);
    }

    fn wake_flush(&self) {
        if let Some(actor) = self.actor.get().and_then(std::rc::Weak::upgrade) {
            let work = actor.clone();
            background(actor, self.runtime.clone(), async move {
                work.flush().await;
            });
        }
    }

    fn delivery_failed(&self) -> u32 {
        self.deliveries.failed(&self.database)
    }

    fn delivery_settled(&self) {
        self.deliveries.settled(&self.database);
    }

    fn cut(&self, cut: LineCut) -> LocalFuture<'_, ()> {
        let name = match cut {
            LineCut::BeforeStart => "before_start",
            LineCut::Streaming => "streaming",
            LineCut::BeforeSettle => "before_settle",
            LineCut::RunnerSent => "runner_sent",
            LineCut::RunnerAnswered => "runner_answered",
        };
        let armed = self.platform.cut(name);
        Box::pin(async move {
            if armed {
                std::future::pending::<()>().await;
            }
        })
    }

    fn command_images<'a>(
        &'a self,
        command_id: &'a str,
    ) -> LocalFuture<'a, Result<Vec<plakd_core::home::StoredImage>, HostError>> {
        Box::pin(async move {
            let promise = self
                .platform
                .command_images(command_id)
                .map_err(|_| host_error("command images read refused"))?;
            let value = JsFuture::from(promise)
                .await
                .map_err(|_| host_error("command images read failed"))?;
            let Some(json) = value.as_string() else {
                return Ok(Vec::new());
            };
            serde_json::from_str(&json)
                .map_err(|error| host_error(format!("command images decode failed: {error}")))
        })
    }

    fn delete_command_images<'a>(
        &'a self,
        command_id: &'a str,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let promise = self
                .platform
                .delete_command_images(command_id)
                .map_err(|_| host_error("command image release refused"))?;
            JsFuture::from(promise)
                .await
                .map_err(|_| host_error("command image release failed"))?;
            Ok(())
        })
    }

    fn record_usage(&self, event: &plakd_core::home::UsageEvent) {
        if let Ok(json) = serde_json::to_string(event) {
            self.platform.record_usage(&json);
        }
    }

    fn index_history(&self, batch: &HistoryBatch) {
        if let Ok(json) = serde_json::to_string(batch) {
            self.platform.index_history(&json);
        }
    }
}

/// Answers the history tools' calls over Home RPC, one at a time, until
/// every port is dropped with the activation. A `sessions_read` by call id
/// reads this line's own session feed instead.
fn serve_history(
    platform: LinePlatform,
    runtime: Arc<WasmRuntime>,
    actor: std::rc::Weak<LineActor<Host>>,
    mut requests: impl futures_util::Stream<Item = HistoryRequest> + Unpin + 'static,
) {
    use futures_util::StreamExt as _;
    wasm_bindgen_futures::spawn_local(async move {
        while let Some(HistoryRequest { call, reply }) = requests.next().await {
            if let Some(read) = history::CallOutputRead::of(&call) {
                let answer = match actor.upgrade() {
                    None => Err("the line is shutting down".to_owned()),
                    Some(actor) => {
                        plakous::runtime::scope(
                            runtime.clone(),
                            Arc::new(WasmUtcClock),
                            async move {
                                Ok(match actor.state().map_err(|error| error.to_string())? {
                                    None => HistoryToolReply::refused(
                                        "unknown_call",
                                        "this line has no session yet",
                                    ),
                                    Some(state) => {
                                        history::read_call_output(
                                            &actor.sessions(),
                                            state.head,
                                            &read,
                                        )
                                        .await
                                    }
                                })
                            },
                        )
                        .await
                    }
                };
                let _ = reply.send(answer);
                continue;
            }
            let answer = async {
                let call = serde_json::to_string(&call).map_err(|error| error.to_string())?;
                let promise = platform
                    .history_tool(&call)
                    .map_err(|_| "history call refused".to_owned())?;
                let value = JsFuture::from(promise)
                    .await
                    .map_err(|_| "history call failed".to_owned())?;
                let text = value
                    .as_string()
                    .ok_or_else(|| "history reply was not text".to_owned())?;
                serde_json::from_str::<HistoryToolReply>(&text).map_err(|error| error.to_string())
            }
            .await;
            let _ = reply.send(answer);
        }
    });
}

/// One admitted Line object activation.
#[wasm_bindgen]
pub struct LineObject {
    actor: Rc<LineActor<Host>>,
    runtime: Arc<WasmRuntime>,
}

/// Activation reply: an object, the newer stored revision this build cannot
/// read yet, or the refusal of storage this build never reads, which only
/// erasing ends.
#[wasm_bindgen]
pub struct LineAdmission {
    object: Option<LineObject>,
    #[wasm_bindgen(readonly)]
    pub revision: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
    refusal: Option<String>,
}

#[wasm_bindgen]
impl LineAdmission {
    /// Takes the admitted object.
    pub fn take(&mut self) -> Option<LineObject> {
        self.object.take()
    }

    /// Why this build refused the line's storage for good: a session store
    /// from an earlier runtime epoch or line storage below the revision
    /// it reads. The session must be deleted.
    #[wasm_bindgen(getter)]
    pub fn refusal(&self) -> Option<String> {
        self.refusal.clone()
    }
}

fn js_error(error: impl std::fmt::Display) -> JsError {
    JsError::new(&error.to_string())
}

#[wasm_bindgen]
impl LineObject {
    /// Admits the activation (one generation advance and the drive timer),
    /// then takes the session store over. Call once inside
    /// `blockConcurrencyWhile`, before any RPC.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn admit(
        sql: Function,
        platform: LinePlatform,
        id: String,
        gateway_key: String,
        runners: RunnerOptions,
        tools: LineTools,
    ) -> Result<LineAdmission, JsError> {
        crate::install_panic_hook();
        // Fail closed: a line without its gateway caller key cannot run.
        if gateway_key.is_empty() {
            return Err(JsError::new("GATEWAY_KEY is not configured"));
        }
        let database = DoDatabase::new(sql.clone()).map_err(js_error)?;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a millisecond timestamp fits i64"
        )]
        let now = js_sys::Date::now() as i64;
        let admitted = database.transaction(|tx| line::admit(tx, id, now));
        let object = match admitted {
            Ok(object) => object,
            Err(ObjectError::Sql(SqlError::NewerRevision { stored, readable })) => {
                return Ok(LineAdmission {
                    object: None,
                    revision: Some(stored),
                    supported_revision: Some(readable),
                    refusal: None,
                });
            }
            Err(error) => {
                let Some(refusal) = line::refusal(&error) else {
                    return Err(js_error(error));
                };
                return Ok(LineAdmission {
                    object: None,
                    revision: None,
                    supported_revision: None,
                    refusal: Some(refusal),
                });
            }
        };
        codemode::sweep(&database).map_err(js_error)?;
        let runtime = WasmRuntime::new();
        let sessions = SessionBackend::open_wasm_sql(sql.clone())
            .and_then(AgentSessions::new)
            .map_err(js_error)?;
        let (topology, requests) = topology::topology_port();
        let (history, history_requests) = history::history_port();
        let history_platform = JsCast::unchecked_into(JsValue::clone(&platform));
        let host = Host {
            database,
            sql,
            runtime: runtime.clone(),
            platform,
            gateway_key,
            topology,
            history,
            actor: std::cell::OnceCell::new(),
            runners: RunnerConfig::parse(&runners.home, &runners.key, &runners.runners),
            tools,
            deliveries: DeliveryRetry::default(),
        };
        let actor = Rc::new(LineActor::new(host, object, sessions));
        let _ = actor.host().actor.set(Rc::downgrade(&actor));
        serve_history(
            history_platform,
            runtime.clone(),
            Rc::downgrade(&actor),
            history_requests,
        );
        let alarm = actor
            .host()
            .database()
            .transaction(|tx| actor.object().bind(tx)?.next_alarm())
            .map_err(js_error)?;
        actor.host().alarm(alarm);
        actor.attach_topology(requests);
        Ok(LineAdmission {
            object: Some(Self { actor, runtime }),
            revision: None,
            supported_revision: None,
            refusal: None,
        })
    }

    /// The admitted line storage revision.
    #[wasm_bindgen(getter)]
    #[expect(clippy::unused_self, reason = "a wasm_bindgen getter takes self")]
    pub fn revision(&self) -> u64 {
        line::LINE_STORE_REVISION
    }

    /// The runner host instance, `<key>:<generation>`.
    #[wasm_bindgen(getter)]
    pub fn host_instance(&self) -> String {
        line::host_instance(self.actor.object())
    }

    /// This activation's generation.
    #[wasm_bindgen(getter)]
    pub fn generation(&self) -> u64 {
        self.actor.object().generation()
    }

    /// The fenced receipt a line whose storage admission refused answers
    /// `envelope` with.
    pub fn refused_delivery(envelope: &str) -> Result<String, JsError> {
        let envelope: Envelope = serde_json::from_str(envelope).map_err(js_error)?;
        serde_json::to_string(&line::refused_delivery(&envelope)).map_err(js_error)
    }

    /// Applies one envelope and returns the delivery JSON. Committed work
    /// is driven in the background.
    pub fn receive(&self, envelope: &str, ack: f64) -> Result<String, JsError> {
        let envelope: Envelope = serde_json::from_str(envelope).map_err(js_error)?;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "JavaScript numbers carry these integers exactly below 2^53"
        )]
        let delivery = self
            .actor
            .receive(&envelope, ack as i64)
            .map_err(js_error)?;
        serde_json::to_string(&delivery).map_err(js_error)
    }

    /// Prunes receipts at the sender's committed watermark.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "JavaScript numbers carry these integers exactly below 2^53"
    )]
    pub fn prune(&self, src: &str, ack: f64) -> Result<(), JsError> {
        self.actor.prune(src, ack as i64).map_err(js_error)?;
        let actor = self.actor.clone();
        background(self.actor.clone(), self.runtime.clone(), async move {
            actor.reclaim().await;
        });
        Ok(())
    }

    /// Sends any requested cancellation and runs committed work. Returns
    /// once this round of work is idle or waiting.
    pub fn wake(&self) -> Result<(), JsError> {
        if let Some(control) = self.actor.interrupt_target().map_err(js_error)? {
            let runtime = self.runtime.clone();
            wasm_bindgen_futures::spawn_local(plakous::runtime::scope(
                runtime,
                Arc::new(WasmUtcClock),
                async move {
                    let _ = control.cancel().await;
                },
            ));
        }
        let actor = self.actor.clone();
        background(self.actor.clone(), self.runtime.clone(), async move {
            actor.drive().await;
        });
        Ok(())
    }

    /// Claims due timers, then drives and delivers in the background.
    pub fn alarm(&self) -> Result<(), JsError> {
        let work = self.actor.take_alarm().map_err(js_error)?;
        if !work.release_images.is_empty() {
            let actor = self.actor.clone();
            background(self.actor.clone(), self.runtime.clone(), async move {
                actor.release_images(work.release_images).await;
            });
        }
        let actor = self.actor.clone();
        background(self.actor.clone(), self.runtime.clone(), async move {
            if work.renew {
                actor.renew().await;
            }
            // A job that ended while the line was idle admits its wake turn.
            let woke = if work.job_watch {
                match actor.job_watch().await {
                    Ok(watched) => watched == Watched::Woke,
                    Err(error) => {
                        actor.host().report(&format!("line job watch: {error}"));
                        false
                    }
                }
            } else {
                false
            };
            if work.drive || woke {
                actor.drive().await;
            }
            actor.flush().await;
        });
        Ok(())
    }

    /// Stops the user's processes on the line's runner: `id` names one
    /// (`<line>:p<n>`), or null every job of the line; `interrupt` also
    /// cancels the running turn. Answers `{"kind":"accepted"|"refused"}`.
    pub async fn stop_processes(
        &self,
        id: Option<String>,
        interrupt: bool,
    ) -> Result<String, JsError> {
        let actor = self.actor.clone();
        let stopped =
            plakous::runtime::scope(self.runtime.clone(), Arc::new(WasmUtcClock), async move {
                actor.stop_processes(id.as_deref(), interrupt).await
            })
            .await
            .map_err(js_error)?;
        Ok(jobs::stopped_reply(stopped).to_string())
    }

    /// Delivers committed facts to the tree now and answers whether the
    /// line runs no turn.
    pub async fn deliver_now(&self) -> Result<bool, JsError> {
        let actor = self.actor.clone();
        plakous::runtime::scope(self.runtime.clone(), Arc::new(WasmUtcClock), async move {
            actor.deliver_now().await
        })
        .await
        .map_err(js_error)
    }

    /// The queued follow-ups behind the active turn, as JSON.
    pub fn queue(&self) -> Result<String, JsError> {
        serde_json::to_string(&self.actor.queue().map_err(js_error)?).map_err(js_error)
    }

    /// Applies one operator queue change and returns whether it applied.
    pub fn edit_queue(&self, edit: &str) -> Result<bool, JsError> {
        let edit: line::QueueEdit = serde_json::from_str(edit).map_err(js_error)?;
        self.actor.edit_queue(&edit).map_err(js_error)
    }

    /// Records one manual compaction and drives it in the background.
    /// Returns the admission as a JSON string.
    pub fn compact(&self, operation: &str) -> Result<String, JsError> {
        let admission = self.actor.request_compaction(operation).map_err(js_error)?;
        if admission == line::CompactAdmission::Accepted {
            self.wake()?;
        }
        serde_json::to_string(&admission).map_err(js_error)
    }

    /// Recorded manual compactions and their outcomes, for diagnostics and
    /// the test driver.
    pub fn compactions(&self) -> Result<String, JsError> {
        let rows = self.actor.compactions().map_err(js_error)?;
        serde_json::to_string(
            &rows
                .into_iter()
                .map(|(operation, outcome)| serde_json::json!({"operation": operation, "outcome": outcome}))
                .collect::<Vec<_>>(),
        )
        .map_err(js_error)
    }

    /// Whether releasing this activation is due: it holds an open session,
    /// while no background task or call holds the actor and no runner owner
    /// is bound. Releasing drops the session, so none of its tasks outlives
    /// the activation; pending work is on the durable alarm.
    pub fn idle(&self) -> bool {
        Rc::strong_count(&self.actor) == 1
            && self.actor.runner_owner().is_none()
            && self.actor.holds_session()
    }

    /// Whether an idle activation is worth holding for the warm window: a
    /// settled root line with its session open.
    pub fn warm(&self) -> bool {
        self.actor.warm()
    }

    /// Whether a deleted session may erase this line's storage: the line
    /// was never created, or it closed or was refused, and no background
    /// task or call holds the actor. A closing line still releases its
    /// session and runner owner.
    pub fn ended(&self) -> Result<bool, JsError> {
        let ended = self
            .actor
            .state()
            .map_err(js_error)?
            .is_none_or(|state| state.phase != line::Phase::Open && !state.unsettled());
        Ok(ended && Rc::strong_count(&self.actor) == 1)
    }

    /// The runtime timers this activation holds, for the test driver.
    #[cfg(feature = "runner-fixture")]
    #[wasm_bindgen(getter)]
    pub fn timers(&self) -> u32 {
        u32::try_from(self.runtime.pending_timers()).unwrap_or(u32::MAX)
    }

    /// Exports this line's portable history at one exact quiescent head for
    /// a seeded fork or rebind, with its digest.
    pub async fn export_history(&self, head: String) -> Result<String, JsError> {
        let actor = self.actor.clone();
        plakous::runtime::scope(self.runtime.clone(), Arc::new(WasmUtcClock), async move {
            let refused = |reason: String| {
                serde_json::to_string(&ExportReply::Refused {
                    reason,
                    processes: false,
                })
                .map_err(js_error)
            };
            let Some(state) = actor.state().map_err(js_error)? else {
                return refused("line is not created".to_owned());
            };
            let Ok(head) = head.parse::<SessionLocator>() else {
                return refused("invalid head".to_owned());
            };
            let (line, history) = match actor.sessions().export_wasm_line(head).await {
                Ok(exported) => exported,
                // A job a steer or background start left running holds the
                // head until the job watch delivers its end.
                Err(error) if error.kind() == AgentSessionsErrorKind::UnsettledProcesses => {
                    return serde_json::to_string(&ExportReply::Refused {
                        reason: error.to_string(),
                        processes: true,
                    })
                    .map_err(js_error);
                }
                Err(error) if definitive_export_refusal(error.kind()) => {
                    return refused(error.to_string());
                }
                Err(error) => return Err(js_error(error)),
            };
            // The commitment names the facade line; it must be this object's.
            if line.to_string() != state.line.as_str() {
                return refused("exported line is not this line".to_owned());
            }
            let history_digest = history.line_seed_digest(line, head).map_err(js_error)?;
            let export = LineExport {
                line: state.line,
                head: head.to_string(),
                history: LineHistory::from_portable(&history).map_err(js_error)?,
                history_digest,
            };
            let reply =
                serde_json::to_string(&ExportReply::Export(Box::new(export))).map_err(js_error)?;
            if reply.len() > crate::HISTORY_RPC_BYTES {
                return refused("history exceeds the object RPC limit".to_owned());
            }
            Ok(reply)
        })
        .await
    }

    /// Reads one call from this line's committed canonical history, as the
    /// JSON `CanonicalRead` a call-detail answer is built from.
    pub async fn call_detail(&self, call_id: String) -> Result<String, JsError> {
        let actor = self.actor.clone();
        plakous::runtime::scope(self.runtime.clone(), Arc::new(WasmUtcClock), async move {
            let read = match actor.state().map_err(js_error)? {
                None => CanonicalRead::no_session(),
                Some(state) => call_detail::read(&actor.sessions(), state.head, &call_id).await,
            };
            serde_json::to_string(&read).map_err(js_error)
        })
        .await
    }

    /// The runner owner this activation holds and its journaled calls, for
    /// the test driver and diagnostics.
    #[cfg(feature = "runner-fixture")]
    pub fn runner_state(&self) -> Result<String, JsError> {
        let (calls, host) = self
            .actor
            .host()
            .database()
            .transaction(|tx| {
                let protocol = self.actor.object().bind(tx)?;
                Ok::<_, ObjectError>((
                    line::runner::calls(&protocol)?,
                    line::runner::host(&protocol)?,
                ))
            })
            .map_err(js_error)?;
        let sources: Option<serde_json::Value> = host.sources;
        Ok(serde_json::json!({
            "owner": self.actor.runner_owner(),
            "calls": calls.iter().map(|call| serde_json::json!({
                "call": call.call, "attempt": call.attempt, "verb": call.verb, "runner": call.runner,
                "answered": call.answer.is_some(), "acked": call.acked, "consumed": call.consumed,
            })).collect::<Vec<_>>(),
            "descriptor": host.descriptor.is_some(),
            "sources": sources
                .as_ref()
                .and_then(|sources| sources.get("sources"))
                .and_then(serde_json::Value::as_array)
                .map(|sources| sources.iter().map(|source| source["id"].clone()).collect::<Vec<_>>()),
            "watched": host.watched,
            "woken": host.woken,
            "watch_ms": host.watch_ms,
        })
        .to_string())
    }

    /// The committed state, for the test driver and diagnostics.
    pub fn state(&self) -> Result<String, JsError> {
        let state = self.actor.state().map_err(js_error)?;
        Ok(match state {
            None => "null".to_owned(),
            Some(state) => serde_json::json!({
                "phase": format!("{:?}", state.phase),
                "head": state.head.to_string(),
                "feed_seq": state.feed_seq,
                "created": state.created,
                "compaction": state.compaction,
                "turn": state.turn.map(|turn| serde_json::json!({
                    "command": turn.command, "turn": turn.turn, "interrupt": turn.interrupt,
                })),
            })
            .to_string(),
        })
    }
}

/// An export refusal that will not change by retrying the same head.
const fn definitive_export_refusal(kind: AgentSessionsErrorKind) -> bool {
    matches!(
        kind,
        AgentSessionsErrorKind::StaleLocator
            | AgentSessionsErrorKind::NotFound
            | AgentSessionsErrorKind::Pruned
            | AgentSessionsErrorKind::InvalidInput
            | AgentSessionsErrorKind::Integrity
    )
}

/// The seed commitment of the fixed cross-build fixture.
#[wasm_bindgen]
pub fn line_seed_fixture_digest() -> Result<String, JsError> {
    let (history, line, source) = line::seed_fixture().map_err(js_error)?;
    history.line_seed_digest(line, source).map_err(js_error)
}

/// The line identity a tree derives for a facade create identity: the
/// genesis branch of `genesis_locator_for(operation)`.
#[wasm_bindgen]
pub fn line_for_operation(operation: &str) -> Result<String, JsError> {
    let operation = SessionOperationId::new(operation).map_err(js_error)?;
    let genesis = AgentSessions::genesis_locator_for(&operation).map_err(js_error)?;
    Ok(genesis.branch_id().to_string())
}

/// One activation's line tools (`plakd_core`'s), read once from the
/// deployment's `LINE_TOOLS`, and the deployment environment a settings
/// document's secrets resolve from.
#[wasm_bindgen]
pub struct LineTools {
    tools: line::tools::LineTools,
    env: JsValue,
}

#[wasm_bindgen]
impl LineTools {
    /// Reads `document`, resolving each server's bearer secret from `env`.
    /// An empty document enables nothing.
    #[wasm_bindgen(constructor)]
    pub fn new(document: &str, env: &JsValue) -> Result<LineTools, JsError> {
        let invalid = |reason: String| JsError::new(&format!("LINE_TOOLS: {reason}"));
        let document = if document.trim().is_empty() {
            plakd_wire_types::hosted_settings::HostedLineTools::default()
        } else {
            serde_json::from_str(document).map_err(|error| invalid(error.to_string()))?
        };
        let heap = deployment_heap(env).map_err(|reason| JsError::new(&reason))?;
        let secret = |name: &str| secret(env, name);
        let tools = line::tools::LineTools::resolve(document, &secret, heap)
            .map_err(|reason| invalid(reason.to_string()))?;
        Ok(Self {
            tools,
            env: env.clone(),
        })
    }
}

impl LineTools {
    /// The deployment secret `name`.
    fn secret(&self, name: &str) -> Option<String> {
        secret(&self.env, name)
    }
}

/// The text binding `name` of the deployment environment `env`.
fn secret(env: &JsValue, name: &str) -> Option<String> {
    js_sys::Reflect::get(env, &JsValue::from_str(name))
        .ok()
        .and_then(|value| value.as_string())
}

/// The deployment's own `CODE_MODE_HEAP_MIB`, never a settings document's:
/// unset or `null` (as workerd binds an unset `fromEnvironment` variable) is
/// the defaults; any other binding that is not text is refused.
fn deployment_heap(env: &JsValue) -> Result<CellHeap, String> {
    let value = js_sys::Reflect::get(env, &JsValue::from_str(cell_heap::VARIABLE))
        .unwrap_or(JsValue::UNDEFINED);
    if value.is_undefined() || value.is_null() {
        return Ok(CellHeap::default());
    }
    let document = value.as_string().ok_or_else(|| {
        format!(
            "{} must be a text variable holding JSON",
            cell_heap::VARIABLE
        )
    })?;
    CellHeap::parse(&document)
}

/// The home's runner configuration, from deployment variables and secrets.
#[wasm_bindgen]
pub struct RunnerOptions {
    home: String,
    key: String,
    runners: String,
}

#[wasm_bindgen]
impl RunnerOptions {
    /// `home` is the home ID runners consent to, `key` the hosted endpoint's
    /// private key secret and `runners` the JSON map of proven pairings.
    #[wasm_bindgen(constructor)]
    pub fn new(home: String, key: String, runners: String) -> Self {
        Self { home, key, runners }
    }
}
