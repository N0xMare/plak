//! The Line Durable Object binding: maps platform events to the core line
//! actor. JavaScript supplies the SQL callback, the gateway binding and the
//! tree RPC; this module holds no authority of its own.

use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Function, Promise};
use std::num::{NonZeroU32, NonZeroU64};

use plakd_core::hosted::account::{AccountRef, Vertical, VerticalRoute as _};
use plakd_core::hosted::binding::{CompositionSelection, ResolvedProtocol};
use plakd_core::hosted::cloud::call_detail::{self, CanonicalRead};
use plakd_core::hosted::cloud::home::{HistoryBatch, HistoryToolReply};
use plakd_core::hosted::cloud::line::actor::{ConfigureFailure, SeedFailure, SetupTimes};
use plakd_core::hosted::cloud::line::actor::{
    HostError, LineActor, LineCut, LineHost, LocalFuture,
};
use plakd_core::hosted::cloud::line::cell_heap::{self, CellHeap};
use plakd_core::hosted::cloud::line::codemode::{self, CellJournal, NestedTool};
use plakd_core::hosted::cloud::line::history::{self, HistoryPort, HistoryRequest};
use plakd_core::hosted::cloud::line::jobs::{self, Watched};
use plakd_core::hosted::cloud::line::link::RunnerTools;
use plakd_core::hosted::cloud::line::policy::{self, LineProjectionAdmission};
use plakd_core::hosted::cloud::line::tools::{ListingHome, Transport, Unresolved};
use plakd_core::hosted::cloud::line::topology::{self, TopologyPort};
use plakd_core::hosted::cloud::line::{
    self, DeliveryRetry, ExportReply, LineBinding, LineExport, LineHistory, composition, construct,
};
use plakd_core::hosted::cloud::runner::RunnerRoute;
use plakd_core::hosted::cloud::sql::{Database as _, Error as SqlError};
use plakd_core::hosted::cloud::tree::{HistorySeed, LineDeltas};
use plakd_core::hosted::cloud::{Delivery, Envelope, Error as ObjectError};
use plakd_core::hosted::line_settings::{Followed, OpenAiCompatRoute, api_row_mode};
use plakd_core::hosted::tool_plan::{OptionalTool, image_gen_takes_size};
use plakd_wire_types::HostedSettings;
use plakous::agent::{AgentBuilder, AgentRequestPolicy, ModelReresolver};
use plakous::anthropic::{ANTHROPIC_PLATFORM_ORIGIN, AnthropicApiModel, AnthropicKeySource};
use plakous::api_key::CredentialProviderTag;
use plakous::codemode::{CodeMode, CodeModeTools};
use plakous::external_agents::{AmpExternalAgent, ExternalAgentsPack};
use plakous::gateway::{GatewayCustody, SensitiveBytes};
use plakous::mcp::{McpError, McpErrorKind};
use plakous::model::LineId;
use plakous::model::{
    CachePolicy, CapabilityRequirement, Clock, ConfiguredLanguageModel, ConfiguredTool,
    GenerationLimits, LocalDurabilityDisposition, ModelAdapterProfileId, OutputBoundDisposition,
    ParallelToolDisposition, ProcessingTierDisposition, ProviderBehaviorConfiguration,
    ProviderProfileRevisionId, ProviderStorageDisposition, ReasoningEffort,
    ReasoningEffortDisposition, ReasoningIncludeDisposition, ReasoningPolicy,
    ReasoningSummaryDisposition, RetentionDisposition, SelectedProviderConfiguration,
    SessionLineage, Timestamp, ToolCallerDisposition, ToolExecutionDisposition,
};
use plakous::openai::{
    CredentialAuthorityId, CredentialReference, OPENAI_PLATFORM_ORIGIN,
    OPENAI_RESPONSES_ADAPTER_REVISION, OpenAiPlatformModelBuilder, OpenAiPlatformModelFacts,
    PlatformProjectPolicy, PlatformStoragePolicy,
};
use plakous::openrouter::{
    OpenRouterChatClient, OpenRouterCredentialBinding, OpenRouterRetentionPolicy,
};
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, CreateSessionOutcome, CreateSessionRequest,
    OpenedSession, SessionBackend, SessionLocator, SessionOperationId, SessionRuntimeBinding,
};
use plakous::subscriptions::{
    CatalogKey, CatalogShare, CodexCatalogSnapshot, GatewayCodexCatalog, GatewaySubscriptionError,
    GatewaySubscriptionRoute, NativeProvider, NativeToolMode, ShareFuture,
    TurnScopedSubscriptionRequestGate, XaiCatalogSnapshot, gateway_route_selection,
};
use plakous::tools::web::{
    FetchUrlLimits, FetchUrlPack, ImageGenFuture, ImageGenPack, ImageGenPort, ImageGenRequest,
    RetrievalKind, RetrievalOptions, RetrievalPort, WebTool, WebToolPack,
};
use plakous::tools::{
    ExecutionBackendDescriptor, FilesToolPack, JobConfig, LocalJobHost, ProbeError, ToolPack as _,
    ToolRegistryBuilder, WorkspacePolicy, WorkspaceProbe,
};
use plakous::xai::{
    XaiApiModel, XaiApiModelStatus, XaiPlatformApiKeyAuthority, XaiPlatformKeySource,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::database::DoDatabase;
use crate::gateway::{GatewayBindingTransport, McpFetchTransport, PublicFetchTransport};
use crate::runner::RunnerConfig;
use plakd_core::hosted::cloud::home::{McpListingEntry, McpListingReport};
use plakous::runtime::{WasmRuntime, WasmUtcClock};
use plakous::tools::{DeferredCatalog, DeferredTool, deferred_for_role, partition_by_exposure};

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
    #[wasm_bindgen(method, js_name = deleteCommandImages)]
    fn delete_command_images(this: &LinePlatform, command_id: &str);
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

/// What decoding one tool-result image may cost in the isolate: 60 MiB of
/// decoded pixels, which takes a 5120 x 2880 RGBA screenshot, and the
/// library's edge bound. A decode holds the source (at most the 16 MiB
/// workspace file bound), the pixels and a 2048-pixel downscale at once:
/// measured in workerd, a 16 MiB source at the cap peaks at 94 MiB of wasm
/// memory, which leaves the 128 MiB isolate room for the JavaScript heap.
const TOOL_IMAGE_DECODE: plakous::tools::DecodeLimits =
    plakous::tools::DecodeLimits::new(60 * 1024 * 1024, 16_384);

/// A configuration no retry can change.
fn refused(reason: impl std::fmt::Display) -> ConfigureFailure {
    ConfigureFailure::Refused(reason.to_string())
}

/// A configuration step that may succeed later.
fn transient(error: impl std::fmt::Display) -> ConfigureFailure {
    ConfigureFailure::Transient(host_error(error.to_string()))
}

fn host_error(message: impl Into<String>) -> HostError {
    message.into().into()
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

/// The Codex and `SuperGrok` catalogs Home shares among its lines (spec 02
/// §4.7). A failed read or offer only means a live catalog read.
struct HomeCatalogShare<'a>(&'a LinePlatform);

/// A platform read of Home's shared catalog under a key.
type ShareRead = fn(&LinePlatform, &str) -> Result<Promise, JsValue>;
/// A platform offer of a catalog to Home under a key.
type ShareOffer = fn(&LinePlatform, &str, &str);

impl HomeCatalogShare<'_> {
    fn read<'a, S: serde::de::DeserializeOwned>(
        &'a self,
        key: &'a CatalogKey,
        read: ShareRead,
    ) -> ShareFuture<'a, Option<S>> {
        Box::pin(async move {
            let key = serde_json::to_string(key).ok()?;
            let reply = JsFuture::from(read(self.0, &key).ok()?).await.ok()?;
            serde_json::from_str(&reply.as_string()?).ok()
        })
    }

    fn offer<S: serde::Serialize>(
        &self,
        key: &CatalogKey,
        snapshot: &S,
        offer: ShareOffer,
    ) -> ShareFuture<'static, ()> {
        if let (Ok(key), Ok(snapshot)) =
            (serde_json::to_string(key), serde_json::to_string(snapshot))
        {
            offer(self.0, &key, &snapshot);
        }
        Box::pin(async {})
    }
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

impl CatalogShare<CodexCatalogSnapshot> for HomeCatalogShare<'_> {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<CodexCatalogSnapshot>> {
        self.read(key, LinePlatform::codex_catalog)
    }

    fn put<'a>(
        &'a self,
        key: &'a CatalogKey,
        snapshot: &'a CodexCatalogSnapshot,
    ) -> ShareFuture<'a, ()> {
        self.offer(key, snapshot, LinePlatform::share_codex_catalog)
    }
}

impl CatalogShare<XaiCatalogSnapshot> for HomeCatalogShare<'_> {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<XaiCatalogSnapshot>> {
        self.read(key, LinePlatform::grok_catalog)
    }

    fn put<'a>(
        &'a self,
        key: &'a CatalogKey,
        snapshot: &'a XaiCatalogSnapshot,
    ) -> ShareFuture<'a, ()> {
        self.offer(key, snapshot, LinePlatform::share_grok_catalog)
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
            configure(
                &self.gateway_key,
                self.runtime.clone(),
                binding,
                &settings,
                &self.topology,
                &self.history,
                runner,
                os,
                &self.tools,
                &self.sql,
                &self.database,
                &HomeCatalogShare(&self.platform),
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
            let sessions = SessionBackend::open_seeded_wasm_sql(
                self.runtime.clone(),
                self.sql.clone(),
                &seed.history_digest,
            )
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
    ) -> LocalFuture<'a, Result<Vec<plakd_core::hosted::cloud::home::StoredImage>, HostError>> {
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

    fn delete_command_images(&self, command_id: &str) {
        self.platform.delete_command_images(command_id);
    }

    fn record_usage(&self, event: &plakd_core::hosted::cloud::home::UsageEvent) {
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

/// Builds the line's agent over the account's route, custodied by the
/// gateway through the installed private binding. Gateway v3 is required by
/// the custody client; nothing falls back to direct Fetch. The settings
/// template supplies effort, the prompt and the turn bounds; the route
/// supplies the output bound; the tree supplies the granted tools.
#[allow(
    clippy::too_many_arguments,
    reason = "the line's host inputs are distinct and each is used once"
)]
async fn configure(
    gateway_key: &str,
    runtime: Arc<WasmRuntime>,
    binding: &LineBinding,
    settings: &HostedSettings,
    topology: &TopologyPort,
    history: &HistoryPort,
    runner: RunnerTools,
    os: Option<String>,
    line_tools: &LineTools,
    sql: &Function,
    database: &DoDatabase,
    catalog_share: &HomeCatalogShare<'_>,
    existing_line: bool,
    setup: &SetupTimes,
) -> Result<AgentBuilder, ConfigureFailure> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a millisecond timestamp fits i64"
    )]
    let now = || js_sys::Date::now() as i64;
    let account: AccountRef = binding
        .account
        .parse()
        .map_err(|_| refused("invalid line account"))?;
    // A route that requires an effort names its model's published efforts.
    let efforts = match account.vertical() {
        Vertical::OpenAi if OpenAiPlatformModelFacts::from_model_id(&binding.model).is_none() => {
            return Err(refused("model is not a reviewed OpenAI Platform model"));
        }
        Vertical::Anthropic => Some(
            AnthropicApiModel::bundled(&binding.model)
                .map_err(|_| refused("model is not a reviewed Anthropic API model"))?
                .efforts()
                .to_vec(),
        ),
        Vertical::XaiApi => Some(
            xai_model(&binding.model)
                .ok_or_else(|| refused("model is not a reviewed xAI API model"))?
                .efforts()
                .to_vec(),
        ),
        Vertical::Claude if plakous::anthropic::claude_enrollment(&binding.model).is_none() => {
            return Err(refused(
                "model is not an enrolled Claude subscription model",
            ));
        }
        Vertical::Grok if plakous::xai::grok_max_output_tokens(&binding.model).is_none() => {
            return Err(refused("model is not an enrolled Grok subscription model"));
        }
        // OpenAI Platform and OpenRouter name no efforts here; the
        // subscription catalog, read through the gateway, admits the model and
        // its efforts when the route configures.
        // A compatible Chat endpoint binds a model literal without an
        // effort or a catalog; the settings' `openai_compat` table admits it.
        Vertical::OpenAi
        | Vertical::OpenRouter
        | Vertical::Claude
        | Vertical::Codex
        | Vertical::Grok
        | Vertical::OpenAiCompat => None,
    };
    let gateway = GatewayCustody::with_http_transport(
        Arc::new(GatewayBindingTransport {
            label: binding.label.clone(),
        }),
        SensitiveBytes::new(gateway_key.as_bytes().to_vec()),
        credential_headers,
    )
    .map_err(transient)?;
    // The settings' tools replace the deployment's `LINE_TOOLS`. A definition
    // no retry can fix refuses the line; a secret the deployment has yet to
    // configure may appear later.
    let settings_tools = line_tools
        .tools
        .for_settings(settings.line_tools.as_ref(), &|name| {
            line_tools.secret(name)
        })
        .map_err(|reason| match reason {
            Unresolved::Invalid(reason) => refused(reason),
            Unresolved::MissingSecret(reason) => transient(reason),
        })?;
    let line_tools = settings_tools.as_ref().unwrap_or(&line_tools.tools);
    let utc: Arc<dyn Clock> = Arc::new(WasmUtcClock);
    let template = binding.template.as_deref();
    let external_agents = !binding.spawned_child && line_tools.external_agents(template);
    // Each construction has its own subscription gate, as each native
    // session resolution did: auth and catalog reads draw on it, and each
    // root turn and compaction claims its own inference allowance from it.
    let subscription_gate = Arc::new(TurnScopedSubscriptionRequestGate::new(
        construct::subscription_request_limits().map_err(refused)?,
        runtime.clone(),
    ));
    // A line keeps the composition it first resolved. Until it records one,
    // `plakous-default` follows the model row's tool mode, which a Codex
    // row reads from the account's catalog.
    let follows_row = template
        .and_then(|name| settings.templates.get(name))
        .is_some_and(|template| {
            matches!(
                template.composition.into(),
                CompositionSelection::FollowCatalog
            )
        });
    // The Codex route configures from the catalog read for the row, so one
    // configure reads it once.
    let mut codex_catalog = None;
    let followed = match composition::pinned(database).map_err(transient)? {
        Some(pinned) => Followed::Pinned(pinned),
        None if follows_row && account.vertical() == Vertical::Codex => {
            let since = now();
            let catalog = GatewayCodexCatalog::read_shared(
                &gateway,
                utc.clone(),
                account.as_str(),
                subscription_gate.clone(),
                catalog_share,
            )
            .await;
            setup.add("catalog", since, now());
            let catalog = catalog.map_err(subscription_failure)?;
            let mode = catalog
                .tool_mode(&binding.model)
                .map_err(subscription_failure)?
                .unwrap_or(NativeToolMode::Direct);
            codex_catalog = Some(catalog);
            Followed::Row(mode)
        }
        None => Followed::Row(api_row_mode(account.vertical(), &binding.model)),
    };
    let line = construct::resolve(settings, binding, account.clone(), followed).map_err(refused)?;
    // Pin composition and discovery in one transaction so a new line defers
    // its optional tools for life while an older line keeps presenting them.
    let (_, deferring) = composition::pin_with_discovery(
        database,
        line.composition,
        matches!(followed, Followed::Row(_)),
    )
    .map_err(transient)?;
    if let Some(efforts) = efforts
        && !line.effort.is_some_and(|effort| efforts.contains(&effort))
    {
        return Err(refused(
            "this route requires a template effort the model publishes",
        ));
    }
    // A `code-mode-js` or `code-mode-py` line presents only its cells'
    // `exec` and `wait`; every tool its cells call registers apart, in
    // `cell_tools`.
    let mode = match line.composition {
        CompositionSelection::CodeModeJs => Some(CodeMode::Js),
        CompositionSelection::CodeModePy => Some(CodeMode::Py),
        CompositionSelection::Direct | CompositionSelection::FollowCatalog => None,
    };
    let ptc = mode.map(|mode| CodeModeTools {
        mode,
        custom: policy::custom_exec(account.vertical()),
    });
    let mut tools = ToolRegistryBuilder::default();
    let mut cell_tools = ToolRegistryBuilder::default();
    let mut nested = Vec::new();
    // The external agent tools a PTC line's cells call by their own names.
    let mut agents = Vec::new();
    // The names a cell's call of which the line answers again from its
    // record after a reset: the topology and runner coding tools.
    let mut replay_safe = std::collections::BTreeSet::new();
    let mut coding = std::collections::BTreeSet::new();
    let line_registry = if ptc.is_some() {
        &mut cell_tools
    } else {
        &mut tools
    };
    for registration in
        topology::topology_registrations(&binding.tools, topology).map_err(refused)?
    {
        nested.push(codemode::topology_tool(registration.definition(), topology));
        replay_safe.insert(registration.name().as_str().to_owned());
        line_registry.register(registration).map_err(refused)?;
    }
    // The optional packs' and MCP servers' tools, each under its deferred
    // namespace; the line's exposure decides which it presents.
    let mut candidates = Vec::new();
    // The external agent tools' names.
    let mut amp_names = std::collections::BTreeSet::new();
    // Root lines may read the home's session history; spawned children stay
    // scoped to their delegated task without cross-session history exposure.
    if !binding.spawned_child {
        for registration in history::history_registrations(history).map_err(refused)? {
            candidates.push(DeferredTool::new("sessions", registration).returning_json());
        }
    }
    // A root line whose template opts in may hand work to Amp with the
    // gateway's `amp` token; the line holds no token. Registration sends
    // nothing: each call reads the account's facts, so a gateway without a
    // ready token answers that call alone and the line starts as before.
    if external_agents {
        let amp = AmpExternalAgent::through_gateway(&gateway).map_err(refused)?;
        let mut pack = ExternalAgentsPack::new(vec![Arc::new(amp)]).map_err(refused)?;
        if let Some(mode) = line_tools.external_agent_default_mode() {
            pack = pack.with_default_agent_mode(mode);
        }
        for registration in pack.registrations().map_err(refused)? {
            // The line's menu presents nested-eligible tools.
            let registration = registration.nested_eligible();
            amp_names.insert(registration.name().as_str().to_owned());
            candidates.push(DeferredTool::new("amp", registration).returning_json());
        }
    }
    // A line on its runner gets the coding tools, which run there.
    let on_runner = runner.runner.is_some();
    if on_runner {
        // A cell calls them too; the line's runner journal answers a call id
        // it already ran with that run's answer.
        for registration in
            construct::register_coding(FilesToolPack::default(), line_registry).map_err(refused)?
        {
            replay_safe.insert(registration.name().as_str().to_owned());
            coding.insert(registration.name().as_str().to_owned());
            nested.push(codemode::runner_tool(&registration).map_err(refused)?);
        }
    }
    let ports = register_optional_tools(
        &line.optional_tools,
        account.vertical(),
        settings,
        &mut candidates,
    )?;
    // The tree enforces each topology call's grant; a fenced child's tier
    // keeps it from writing files.
    // A cell's nested calls are admitted under the same policy.
    let tool_policy = if binding.spawned_child {
        policy::tier_policy(binding.tier)
    } else {
        Arc::new(plakous::tools::AlwaysAllowPolicy)
    };
    // Each nested call a cell makes shows as its own row in the tree.
    let cell_rows = codemode::cell_rows(topology, &utc);
    // A server Home keeps a listing for builds its tools at once; any other
    // is listed live, all at once. A server that cannot be listed is left
    // out degraded; a definition no request can fix refuses the line.
    let since = now();
    let listings: Rc<dyn ListingHome> = Rc::new(HomeListings(JsCast::unchecked_into(
        JsValue::clone(catalog_share.0),
    )));
    let refresh_runtime = runtime.clone();
    let pinned_mcp = if existing_line {
        composition::pinned_mcp(database).map_err(transient)?
    } else {
        None
    };
    let (mcp, bound_mcp) = line_tools
        .mcp_tools(
            template,
            existing_line,
            pinned_mcp.as_ref(),
            &gateway,
            &|binding| -> Transport {
                Arc::new(McpFetchTransport {
                    binding: binding.to_owned(),
                })
            },
            &listings,
            &move |work| {
                wasm_bindgen_futures::spawn_local(plakous::runtime::scope(
                    refresh_runtime.clone(),
                    Arc::new(WasmUtcClock),
                    work,
                ));
            },
        )
        .await
        .map_err(|error| match error.downcast_ref::<McpError>() {
            Some(mcp) if mcp.kind() == McpErrorKind::Definition => refused(&error),
            _ => transient(&error),
        })?;
    if !existing_line {
        composition::set_mcp(database, &bound_mcp).map_err(transient)?;
    }
    if !mcp.is_empty() {
        setup.add("mcp", since, now());
    }
    let mut mcp_nested = std::collections::BTreeMap::new();
    for candidate in mcp {
        mcp_nested.insert(
            candidate.tool.registration().name().as_str().to_owned(),
            candidate.nested,
        );
        candidates.push(candidate.tool);
    }
    // A line that defers splits its candidates by the template's exposure;
    // an older line presents them all, as it always did.
    let (eager, deferred) = if deferring {
        partition_by_exposure(candidates, &line_tools.exposure(template))
    } else {
        let all = candidates
            .into_iter()
            .map(|tool| tool.registration().clone());
        (all.collect(), Vec::new())
    };
    for registration in eager {
        let name = registration.name().as_str().to_owned();
        if let Some(tool) = mcp_nested.remove(&name) {
            nested.push(tool);
        } else if ptc.is_some() && amp_names.contains(&name) {
            // A PTC line's cells call the external agent tools by their own
            // names, `spawn` and `send` included.
            agents.push(codemode::external_agent_tool(&registration).map_err(refused)?);
        }
        line_registry.register(registration).map_err(refused)?;
    }
    // A fenced child's catalog keeps only its read-only tools, so neither a
    // search nor a call ever names a mutating one.
    let role = if binding.spawned_child {
        policy::coding_role(binding.tier)
    } else {
        plakous::tools::CodingRole::Mutate
    };
    let deferred = Arc::new(
        deferred_for_role(
            DeferredCatalog::new(deferred, tool_policy.clone()).map_err(refused)?,
            role,
        )
        .map_err(refused)?,
    );
    let deferred_cells = if ptc.is_some() {
        NestedTool::deferred(&deferred).map_err(refused)?
    } else {
        if !deferred.is_empty() {
            for registration in deferred.registrations().map_err(refused)? {
                tools.register(registration).map_err(refused)?;
            }
        }
        Vec::new()
    };
    // The cells bind once their tools' surface compiles with the route.
    let cells = if let Some(ptc) = ptc {
        // A cell calls the topology, MCP and external agent tools by their
        // own names and gets their results as values; it calls the coding
        // tools under the route's names.
        let direct = nested
            .into_iter()
            .filter(|tool| !coding.contains(tool.name()))
            .chain(agents)
            .collect();
        let cells = codemode::CodeModeLine::new(
            ptc,
            Arc::new(CellJournal::new(
                DoDatabase::new(sql.clone()).map_err(transient)?,
            )),
            &utc,
            &tool_policy,
            &cell_rows,
            line_tools.cell_heap(),
            replay_safe,
            direct,
        )
        .with_deferred(deferred_cells, &deferred)
        .map_err(refused)?;
        let cell_registry = cell_tools.freeze();
        for registration in cells.registrations(&cell_registry).map_err(refused)? {
            tools.register(registration).map_err(refused)?;
        }
        Some((cells, cell_registry))
    } else {
        None
    };
    let registry = tools.freeze();
    // Every registered tool is presented directly and executed locally, in
    // the canonical-name order of the agent's exposure map.
    let mut presented: Vec<ConfiguredTool> = registry
        .definitions()
        .iter()
        .map(|definition| {
            ConfiguredTool::new(
                definition.clone(),
                ToolExecutionDisposition::Local,
                ToolCallerDisposition::DirectOnly,
            )
        })
        .collect();
    presented.sort_by(|left, right| left.definition().name().cmp(right.definition().name()));
    let route = Route {
        gateway: &gateway,
        utc: utc.clone(),
        account: &account,
        model: &binding.model,
        effort: line.effort,
        processing_tier: line.processing_tier().map_err(refused)?,
        protocol: line.protocol,
        tools: presented,
        subscription_gate,
        codex_catalog,
        catalog_share,
        full_window: line.full_window,
        retrieval: ports.retrieval.is_some(),
        lineage: if binding.spawned_child {
            SessionLineage::SpawnedChild
        } else {
            SessionLineage::Root
        },
    };
    // Each route refuses what the settings fix and defers what the gateway,
    // its custody or discovery may recover.
    let since = now();
    let configured = match account.vertical() {
        Vertical::OpenAi => openai(route).await,
        Vertical::Anthropic => anthropic(route).await,
        Vertical::XaiApi => xai(route).await,
        Vertical::Claude => claude(route).await,
        Vertical::Codex => codex(route).await,
        Vertical::Grok => grok(route).await,
        Vertical::OpenRouter => openrouter(route).await,
        Vertical::OpenAiCompat => openai_compat(route, line.openai_compat.as_ref())
            .await
            .map(|model| (model, RoutePorts::default())),
    };
    setup.add("route", since, now());
    let (configured, mut route_ports) = configured?;
    let reresolution = route_ports.reresolution.take();
    ports.connect(route_ports)?;
    let (workspace, backend) = match &runner.runner {
        Some(runner) => (
            Arc::new(
                WorkspacePolicy::on_runner(
                    std::path::Path::new(&runner.placement.root),
                    std::path::Path::new(&runner.placement.cwd),
                    &RunnerValidated,
                )
                .map_err(refused)?,
            ),
            serde_json::from_value::<ExecutionBackendDescriptor>(runner.descriptor.clone())
                .map_err(refused)?,
        ),
        None => (
            Arc::new(WorkspacePolicy::without_workspace()),
            ExecutionBackendDescriptor::without_tools(),
        ),
    };
    let sources = match &runner.runner {
        Some(runner) => runner.sources.registered().map_err(refused)?,
        None => Vec::new(),
    };
    let job_config = JobConfig::default();
    let bind_cells = cells
        .as_ref()
        .map(|(cells, _)| |surface: &plakous::tools::CompiledSurface| cells.bind(surface));
    let line_plan = construct::harness_plan(
        &line,
        settings.subagents,
        &configured,
        &registry,
        &workspace,
        &backend,
        runner.placement(),
        os.as_deref(),
        !binding.spawned_child,
        on_runner.then(|| construct::Coding {
            role: if binding.spawned_child {
                policy::coding_role(binding.tier)
            } else {
                plakous::tools::CodingRole::Mutate
            },
            sources: &sources,
            job_config,
        }),
        cells
            .as_ref()
            .zip(bind_cells.as_ref())
            .map(|((_, registry), bind)| construct::Cells { registry, bind }),
        &deferred,
    )
    .map_err(refused)?;
    let effective = configured.configuration().effective();
    // Native subscription sessions capped each turn's observation budget
    // from the route's admitted input ceiling.
    let subscription_input_ceiling = account.vertical().capability().native_provider().map(|_| {
        effective
            .descriptor()
            .context_contract()
            .map_or(0, |contract| contract.capacity().rule().input_ceiling())
    });
    let config = construct::agent_config(settings, subscription_input_ceiling);
    let effective = effective.behavior();
    let reasoning = match effective.reasoning_effort {
        ReasoningEffortDisposition::Disabled => ReasoningPolicy::Disabled,
        ReasoningEffortDisposition::Enabled(effort) => ReasoningPolicy::Enabled {
            effort: Some(effort),
            requirement: CapabilityRequirement::Required,
        },
    };
    let policy = AgentRequestPolicy::new(
        GenerationLimits::new(effective.output_bound.bound(), Vec::new()).map_err(refused)?,
        reasoning,
    )
    .with_context_admission_requirement(effective.context_evidence_requirement);
    // The settings revision is pinned, so the trigger is fixed for the line.
    let trigger = line.compaction_trigger_percent;
    let mut builder = AgentBuilder::new(configured, registry, workspace)
        .tool_policy(tool_policy)
        .harness_plan(line_plan.plan)
        .config(config)
        .compaction_trigger_percent(Some(Arc::new(move || trigger)))
        .request_policy(policy)
        .runtime(runtime)
        .clock(utc)
        .image_normalizer(Arc::new(plakous::tools::ToolImageDecoder::new(
            TOOL_IMAGE_DECODE,
        )))
        .job_config(job_config);
    // Past its catalog window a Codex or Grok line resolves its model again
    // through the gateway, on this construction's subscription gate.
    if let Some((reresolver, admitted_until)) = reresolution {
        builder = builder.model_reresolver(reresolver, admitted_until);
    }
    if let Some(projection) = line_plan.projection {
        builder = builder
            .projection_admission(Arc::new(LineProjectionAdmission::new(projection.clone())))
            .tool_projection(projection);
    }
    if let Some(runner) = runner.runner {
        let backend = plakous::tools::runner::RunnerBackend::new(runner.descriptor, runner.link)
            .map_err(refused)?;
        // A job host lets a released session hand its promoted jobs to the
        // runner instead of stopping them.
        builder = plakous::agent::select_runner_backend(builder, Arc::new(backend))
            .job_host(Arc::new(LocalJobHost::new()));
    }
    Ok(builder)
}

/// The runner already validated the line's root and cwd when the line was
/// placed: each is canonical there, and is taken as is. A runner path is a
/// Unix path, absolute when rooted; `std` calls no path absolute on wasm32.
struct RunnerValidated;

impl WorkspaceProbe for RunnerValidated {
    fn canonicalize(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<std::path::PathBuf>, ProbeError> {
        Ok(path.has_root().then(|| path.to_path_buf()))
    }

    fn is_file(&self, _path: &std::path::Path) -> Result<bool, ProbeError> {
        Err(ProbeError::Unavailable)
    }

    fn tree_bytes(&self, _path: &std::path::Path) -> Result<Option<u64>, ProbeError> {
        Err(ProbeError::Unavailable)
    }
}

/// Registers the line's planned optional tools as native `plakd` bound them:
/// the hosted-retrieval wrappers in the route's vocabulary under the home's
/// `[tools.web_search]` and `[tools.x_search]` options, then `fetch_url`
/// over the isolate's public Fetch, then `image_gen`. The route's retrieval
/// and image ports exist only once the route is configured over the frozen
/// registry, so the wrappers and `image_gen` call through deferred ports the
/// route connects.
fn register_optional_tools(
    optional: &[OptionalTool],
    vertical: Vertical,
    settings: &HostedSettings,
    tools: &mut Vec<DeferredTool>,
) -> Result<DeferredPorts, ConfigureFailure> {
    let mut wrappers = Vec::new();
    let mut fetch_url = false;
    let mut image_gen = false;
    for tool in optional {
        match tool {
            OptionalTool::WebSearch => wrappers.push(WebTool::WebSearch),
            OptionalTool::WebFetch => wrappers.push(WebTool::WebFetch),
            OptionalTool::XSearch => wrappers.push(WebTool::XSearch),
            OptionalTool::FetchUrl => fetch_url = true,
            OptionalTool::ImageGen => image_gen = true,
        }
    }
    let mut ports = DeferredPorts::default();
    if !wrappers.is_empty() {
        let port = Arc::new(DeferredRetrieval {
            kinds: wrappers.iter().map(|tool| tool.kind()).collect(),
            port: std::sync::OnceLock::new(),
        });
        let options = RetrievalOptions {
            web_search_max_uses: settings.tools.web_search_max_uses,
            allowed_domains: settings.tools.web_search_allowed_domains.clone(),
            blocked_domains: settings.tools.web_search_blocked_domains.clone(),
            allowed_x_handles: settings.tools.x_search_allowed_handles.clone(),
        };
        let pack = WebToolPack::new(wrappers, port.clone())
            .map_err(refused)?
            .with_options(options);
        for registration in pack.registrations().map_err(refused)? {
            tools.push(DeferredTool::new("web", registration));
        }
        ports.retrieval = Some(port);
    }
    if fetch_url {
        let pack = FetchUrlPack::over_fetch(
            FetchUrlLimits::default(),
            &format!("plak/{}", plakous::VERSION),
            Arc::new(PublicFetchTransport),
        )
        .map_err(refused)?;
        for registration in pack.registrations().map_err(refused)? {
            tools.push(DeferredTool::new("web", registration));
        }
    }
    if image_gen {
        let port = Arc::new(DeferredImage {
            takes_size: image_gen_takes_size(vertical),
            port: std::sync::OnceLock::new(),
        });
        for registration in ImageGenPack::new(port.clone())
            .registrations()
            .map_err(refused)?
        {
            tools.push(DeferredTool::new("image", registration));
        }
        ports.image_gen = Some(port);
    }
    Ok(ports)
}

/// The deferred ports a line's optional tools call through.
#[derive(Default)]
struct DeferredPorts {
    retrieval: Option<Arc<DeferredRetrieval>>,
    image_gen: Option<Arc<DeferredImage>>,
}

impl DeferredPorts {
    /// Connects the configured route's ports. A planned tool the route has
    /// no port for refuses the line rather than leaving the tool dead.
    fn connect(&self, route: RoutePorts) -> Result<(), ConfigureFailure> {
        if let Some(deferred) = &self.retrieval {
            let port = route
                .retrieval
                .filter(|port| {
                    deferred
                        .kinds
                        .iter()
                        .all(|kind| port.kinds().contains(kind))
                })
                .ok_or_else(|| {
                    refused("this route has no hosted retrieval for the line's tools")
                })?;
            let _ = deferred.port.set(port);
        }
        if let Some(deferred) = &self.image_gen {
            let port = route
                .image_gen
                .ok_or_else(|| refused("this route has no image generation"))?;
            // `image_gen`'s schema was shaped before the port existed.
            if port.takes_size() != deferred.takes_size {
                return Err(refused(
                    "this route's image generation does not match the tool it presents",
                ));
            }
            let _ = deferred.port.set(port);
        }
        Ok(())
    }
}

/// The route's retrieval port, set once the route is configured; the web
/// tools registered before it call through it.
struct DeferredRetrieval {
    /// The retrievals the line's wrappers ask for.
    kinds: Vec<RetrievalKind>,
    port: std::sync::OnceLock<Arc<dyn RetrievalPort>>,
}

impl RetrievalPort for DeferredRetrieval {
    fn kinds(&self) -> &[RetrievalKind] {
        &self.kinds
    }

    fn retrieve(
        &self,
        request: plakous::tools::web::RetrievalRequest,
        control: plakous::tools::OperationContext,
    ) -> plakous::tools::web::RetrievalFuture {
        match self.port.get() {
            Some(port) => port.retrieve(request, control),
            None => Box::pin(std::future::ready(Err(
                plakous::tools::web::RetrievalError::new(
                    plakous::tools::web::RetrievalErrorKind::Unavailable,
                    "the route's hosted retrieval is not configured",
                ),
            ))),
        }
    }
}

/// The route's image port, set once the route is configured; `image_gen`,
/// registered before it, reads its limits and calls through it. Whether it
/// takes a size is the route's, known before the port.
struct DeferredImage {
    takes_size: bool,
    port: std::sync::OnceLock<Arc<dyn ImageGenPort>>,
}

impl ImageGenPort for DeferredImage {
    fn max_edit_images(&self) -> usize {
        self.port.get().map_or(0, |port| port.max_edit_images())
    }

    fn takes_size(&self) -> bool {
        self.takes_size
    }

    fn generate(
        &self,
        request: ImageGenRequest,
        control: plakous::tools::OperationContext,
    ) -> ImageGenFuture {
        match self.port.get() {
            Some(port) => port.generate(request, control),
            None => Box::pin(std::future::ready(Err(
                plakous::tools::web::RetrievalError::new(
                    plakous::tools::web::RetrievalErrorKind::Unavailable,
                    "the route's image generation is not configured",
                ),
            ))),
        }
    }
}

/// The ports a configured route serves the line's optional tools with.
#[derive(Default)]
struct RoutePorts {
    retrieval: Option<Arc<dyn RetrievalPort>>,
    image_gen: Option<Arc<dyn ImageGenPort>>,
    /// A Codex or Grok route's hook past its catalog window, with the
    /// window's end; routes without a window have none.
    reresolution: Option<(Arc<dyn ModelReresolver>, Timestamp)>,
}

impl RoutePorts {
    /// An API-key route's hosted retrieval and, where it has one, its image
    /// port. Both are plain handles on the configured route; the line drops
    /// the ones its tools do not use.
    fn hosted(
        retrieval: impl RetrievalPort + 'static,
        image_gen: Option<Arc<dyn ImageGenPort>>,
    ) -> Self {
        Self {
            retrieval: Some(Arc::new(retrieval)),
            image_gen,
            reresolution: None,
        }
    }
}

/// A configured route and its ports.
type Configured = (ConfiguredLanguageModel, RoutePorts);

/// The exact route inputs shared by every hosted provider.
struct Route<'a> {
    gateway: &'a GatewayCustody,
    utc: Arc<dyn Clock>,
    account: &'a AccountRef,
    model: &'a str,
    effort: Option<ReasoningEffort>,
    /// The named Codex tier the template selected, else Standard.
    processing_tier: ProcessingTierDisposition,
    /// The wire the template resolved; `OpenRouter` alone selects among
    /// several.
    protocol: ResolvedProtocol,
    tools: Vec<ConfiguredTool>,
    subscription_gate: Arc<TurnScopedSubscriptionRequestGate>,
    /// A Codex account's catalog, where configure already read it.
    codex_catalog: Option<GatewayCodexCatalog>,
    /// Where a Codex or `SuperGrok` catalog read adopts and offers Home's
    /// shared catalog.
    catalog_share: &'a HomeCatalogShare<'a>,
    lineage: SessionLineage,
    /// `[api] full_window`: a direct API route binds its model's full
    /// input window instead of its working window.
    full_window: bool,
    /// Whether the line uses the route's hosted retrieval, which `OpenRouter`
    /// builds only on request.
    retrieval: bool,
}

fn effort_disposition(effort: Option<ReasoningEffort>) -> ReasoningEffortDisposition {
    effort.map_or(
        ReasoningEffortDisposition::Disabled,
        ReasoningEffortDisposition::Enabled,
    )
}

/// `OpenAI` Platform Responses for a reviewed model, stateless and without
/// provider storage, bounded by the model's own output limit and its working
/// window, or its full input window under `[api] full_window`.
async fn openai(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        tools,
        full_window,
        ..
    } = route;
    let facts = OpenAiPlatformModelFacts::from_model_id(model)
        .ok_or_else(|| refused("model is not a reviewed OpenAI Platform model"))?;
    let window = if full_window {
        let listing = plakous::openai::openai_api_bundled_listing().map_err(refused)?;
        plakous::openai::openai_api_models(&listing)
            .map_err(refused)?
            .into_iter()
            .find(|listed| listed.id() == model)
            .map(|listed| listed.max_input_tokens())
            .ok_or_else(|| refused("model has no reviewed full input window"))?
    } else {
        facts.context_window()
    };
    let reference =
        CredentialReference::application(account.credential_reference()).map_err(refused)?;
    let authority =
        CredentialAuthorityId::new(account.source_authority("plak/openai/environment-or-file"))
            .map_err(refused)?;
    let source = Arc::new(
        gateway
            .key_source(
                account.as_str(),
                CredentialProviderTag::OpenAiPlatform,
                OPENAI_PLATFORM_ORIGIN,
                Some(reference.as_str().to_owned()),
                authority,
            )
            .map_err(refused)?,
    );
    let authority = OpenAiPlatformModelBuilder::new(
        reference,
        source,
        facts,
        PlatformStoragePolicy::Stateless,
        PlatformProjectPolicy::DefaultProject,
    )
    .clock(utc.clone())
    .context_envelope(NonZeroU64::new(window).ok_or_else(|| refused("zero context"))?)
    .seal()
    .map_err(refused)?;
    let output = NonZeroU32::new(facts.max_output_tokens())
        .ok_or_else(|| refused("model has no output limit"))?;
    let behavior = ProviderBehaviorConfiguration {
        reasoning_effort: effort_disposition(effort),
        reasoning_summary: if effort.is_some() {
            ReasoningSummaryDisposition::Auto
        } else {
            ReasoningSummaryDisposition::Omit
        },
        reasoning_include: ReasoningIncludeDisposition::EncryptedContent,
        ..ProviderBehaviorConfiguration::stateless_local_tools(
            tools,
            OutputBoundDisposition::Enforced(output),
            RetentionDisposition::RouteContract {
                profile: authority.descriptor().profile().clone(),
                revision: ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)
                    .map_err(refused)?,
            },
        )
    };
    let selected = authority
        .selected_configuration(behavior)
        .map_err(refused)?;
    let retrieval_effort =
        effort.and_then(|effort| plakous::openai::lowest_responses_effort(&[effort]));
    let (model, retrieval, images) = plakous::openai::configured_with_gateway_and_ports(
        gateway,
        utc,
        authority,
        selected,
        retrieval_effort,
    )
    .await
    .map_err(transient)?;
    Ok((model, RoutePorts::hosted(retrieval, Some(Arc::new(images)))))
}

/// The reviewed xAI API model `id`, when it is usable.
fn xai_model(id: &str) -> Option<XaiApiModel> {
    let listed = plakous::xai::xai_api_bundled_listing().ok()?;
    plakous::xai::xai_api_models(&listed)
        .ok()?
        .into_iter()
        .find(|model| model.id() == id && *model.status() == XaiApiModelStatus::Usable)
}

/// The admitted facts and the input window a line binds, with that window:
/// a changed review or window changes the line's configuration identity.
fn bound_window(facts: &str, window: u64) -> Result<(Vec<u8>, NonZeroU64), ConfigureFailure> {
    let evidence = format!("plak.cloud.model-binding.v1;{facts};window:{window};").into_bytes();
    let window = NonZeroU64::new(window).ok_or_else(|| refused("zero context"))?;
    Ok((evidence, window))
}

/// Behavior shared by the direct API-key routes: the template's effort,
/// local tools only, no provider storage, the model's own output bound and
/// the `kind` route's API-key retention contract.
fn api_key_behavior(
    kind: &str,
    effort: Option<ReasoningEffort>,
    output: u32,
    tools: Vec<ConfiguredTool>,
    reasoning_include: ReasoningIncludeDisposition,
    storage: ProviderStorageDisposition,
) -> Result<ProviderBehaviorConfiguration, ConfigureFailure> {
    let effort = effort.ok_or_else(|| refused("this route requires a reasoning effort"))?;
    Ok(ProviderBehaviorConfiguration {
        reasoning_effort: ReasoningEffortDisposition::Enabled(effort),
        reasoning_include,
        storage,
        ..ProviderBehaviorConfiguration::stateless_local_tools(
            tools,
            OutputBoundDisposition::Enforced(
                NonZeroU32::new(output).ok_or_else(|| refused("model has no output limit"))?,
            ),
            RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(format!("{kind}.platform.api-key"))
                    .map_err(refused)?,
                revision: ProviderProfileRevisionId::new("platform-api-key-retention-v1")
                    .map_err(refused)?,
            },
        )
    })
}

/// Anthropic Messages for a reviewed model with adaptive thinking at the
/// template's effort and required prompt caching, bounded by the model's
/// output limit and its input
/// window below the long-context price threshold, or its full input window
/// under `[api] full_window`.
async fn anthropic(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        tools,
        full_window,
        ..
    } = route;
    let model = AnthropicApiModel::bundled(model).map_err(refused)?;
    let window = if full_window {
        model.max_input_tokens()
    } else {
        model
            .price_threshold_input_tokens()
            .map_or(model.max_input_tokens(), |threshold| {
                threshold.min(model.max_input_tokens())
            })
    };
    let source: Arc<AnthropicKeySource> = Arc::new(
        gateway
            .key_source(
                account.as_str(),
                CredentialProviderTag::AnthropicPlatform,
                ANTHROPIC_PLATFORM_ORIGIN,
                None,
                (),
            )
            .map_err(refused)?,
    );
    // Every bundled model caches natively: the line's stable prefix is
    // cached as a Claude subscription line's is.
    let behavior = ProviderBehaviorConfiguration {
        cache: CachePolicy::Enabled {
            requirement: CapabilityRequirement::Required,
        },
        ..api_key_behavior(
            "anthropic",
            effort,
            model.max_tokens(),
            tools,
            ReasoningIncludeDisposition::Omit,
            ProviderStorageDisposition::OmittedRouteContract,
        )?
    };
    let authority = account.source_authority("plak/anthropic");
    let (evidence, window) = bound_window(&model.facts_digest(), window)?;
    let (model, port) = plakous::anthropic::configured_with_gateway_and_retrieval(
        gateway, utc, source, &authority, &model, &evidence, behavior, window,
    )
    .await
    .map_err(transient)?;
    Ok((model, RoutePorts::hosted(port, None)))
}

/// xAI Platform Responses for a reviewed model, stateless with encrypted
/// reasoning replay, bounded by its reserved output and its input window
/// below the long-context price threshold, or its full input window under
/// `[api] full_window`.
async fn xai(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        tools,
        full_window,
        ..
    } = route;
    let model = xai_model(model).ok_or_else(|| refused("model is not a reviewed xAI model"))?;
    let window = if full_window {
        model.max_input_tokens()
    } else {
        model.working_window()
    };
    let authority = XaiPlatformApiKeyAuthority::new(
        "plak/xai-api",
        &account.source_authority("plak/xai/environment-or-file"),
        1,
    )
    .map_err(refused)?;
    let source: Arc<XaiPlatformKeySource> = Arc::new(
        gateway
            .key_source(
                account.as_str(),
                CredentialProviderTag::XaiPlatform,
                "https://api.x.ai",
                None,
                authority.clone(),
            )
            .map_err(refused)?,
    );
    // The exact route's own integration contract is its retention.
    let provisional = plakous::xai::xai_platform_selection_for(
        model.id(),
        api_key_behavior(
            "xai-api",
            effort,
            model.max_tokens(),
            tools,
            ReasoningIncludeDisposition::EncryptedContent,
            ProviderStorageDisposition::DisabledOnWire,
        )?,
    )
    .map_err(refused)?;
    let mut behavior = provisional.behavior().clone();
    behavior.retention = RetentionDisposition::RouteContract {
        profile: provisional.route().integration_profile().clone(),
        revision: provisional.route().integration_revision().clone(),
    };
    let selected =
        plakous::xai::xai_platform_selection_for(model.id(), behavior).map_err(refused)?;
    let (evidence, window) = bound_window(&model.facts_digest(), window)?;
    let retrieval_effort = plakous::xai::lowest_responses_effort(model.efforts());
    let (configured, retrieval, images) = plakous::xai::configured_with_gateway_and_ports(
        gateway,
        utc,
        authority,
        source,
        window,
        selected,
        &evidence,
        retrieval_effort,
    )
    .await
    .map_err(transient)?;
    Ok((
        configured,
        RoutePorts::hosted(retrieval, Some(Arc::new(images))),
    ))
}

/// The credential header names the gateway injects for each subscription
/// account kind; API-key routes resolve no credential fields here.
fn credential_headers(kind: &str) -> Option<&'static [&'static str]> {
    use plakous::gateway::pins::{anthropic, openai, xai};
    match kind {
        "claude" => Some(anthropic::CLAUDE_CREDENTIAL_HEADERS),
        "codex" => Some(openai::CODEX_CREDENTIAL_HEADERS),
        "grok" => Some(xai::SUPERGROK_CREDENTIAL_HEADERS),
        _ => None,
    }
}

/// The provider behavior shared by the subscription routes: the template's
/// effort, local tools only, no provider storage, the route's own
/// integration contract as retention, and the dialect choices of `shape`.
fn subscription_selection(
    provider: NativeProvider,
    model: &str,
    effort: Option<ReasoningEffort>,
    processing_tier: ProcessingTierDisposition,
    tools: Vec<ConfiguredTool>,
    SubscriptionShape {
        summary,
        include,
        cache,
        output_bound,
        storage,
        parallel,
    }: SubscriptionShape,
) -> Result<SelectedProviderConfiguration, ConfigureFailure> {
    // A request without tools has no parallel calls to allow.
    let parallel_tools = if parallel && !tools.is_empty() {
        ParallelToolDisposition::Enabled
    } else {
        ParallelToolDisposition::Disabled
    };
    let route = gateway_route_selection(provider, model).map_err(refused)?;
    let retention = RetentionDisposition::RouteContract {
        profile: route.integration_profile().clone(),
        revision: route.integration_revision().clone(),
    };
    SelectedProviderConfiguration::new(
        route,
        ProviderBehaviorConfiguration {
            processing_tier,
            reasoning_effort: effort_disposition(effort),
            reasoning_summary: summary,
            reasoning_include: include,
            cache,
            parallel_tools,
            storage,
            ..ProviderBehaviorConfiguration::stateless_local_tools(tools, output_bound, retention)
        },
    )
    .map_err(refused)
}

/// A subscription route's configure failure: a selection the resolved model
/// or this build cannot compile is refused; the gateway's custody, the
/// login, its compatibility acceptance and the live catalog may recover.
fn subscription_failure(error: GatewaySubscriptionError) -> ConfigureFailure {
    match error {
        GatewaySubscriptionError::Account
        | GatewaySubscriptionError::Unavailable
        | GatewaySubscriptionError::ParallelTools { .. }
        | GatewaySubscriptionError::Configuration(_) => refused(error),
        _ => transient(error),
    }
}

/// A configured subscription route and the retrieval and image ports its
/// resolution built over the same login.
fn subscription_ports(route: GatewaySubscriptionRoute) -> Configured {
    (
        route.configured,
        RoutePorts {
            retrieval: Some(route.retrieval),
            image_gen: route.image_gen,
            reresolution: route.reresolution,
        },
    )
}

/// The dialect choices that differ between subscription routes.
struct SubscriptionShape {
    summary: ReasoningSummaryDisposition,
    include: ReasoningIncludeDisposition,
    cache: CachePolicy,
    output_bound: OutputBoundDisposition,
    storage: ProviderStorageDisposition,
    /// The route allows parallel tool calls: Claude always, and Codex where
    /// its catalog's standard (not Responses Lite) rows require it.
    parallel: bool,
}

/// Claude subscription Messages for an enrolled model, with required prompt
/// caching and parallel tool calls, bounded by the model's enrolled output
/// limit.
async fn claude(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        processing_tier,
        tools,
        subscription_gate,
        lineage,
        ..
    } = route;
    let output = NonZeroU32::new(plakous::anthropic::claude_max_output_tokens(model))
        .ok_or_else(|| refused("model has no output limit"))?;
    let selected = subscription_selection(
        NativeProvider::Claude,
        model,
        effort,
        processing_tier,
        tools,
        SubscriptionShape {
            summary: ReasoningSummaryDisposition::Omit,
            include: ReasoningIncludeDisposition::Omit,
            cache: CachePolicy::Enabled {
                requirement: CapabilityRequirement::Required,
            },
            output_bound: OutputBoundDisposition::Enforced(output),
            storage: ProviderStorageDisposition::OmittedRouteContract,
            parallel: true,
        },
    )?;
    plakous::subscriptions::claude_with_gateway(
        gateway,
        utc,
        account.as_str(),
        subscription_gate,
        &selected,
        lineage,
    )
    .await
    .map(subscription_ports)
    .map_err(subscription_failure)
}

/// Codex subscription Responses for a catalog-admitted model, stateless with
/// encrypted reasoning replay; the route carries no output bound.
async fn codex(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        processing_tier,
        tools,
        subscription_gate,
        codex_catalog,
        catalog_share,
        ..
    } = route;
    let build = |parallel: bool, tools: Vec<ConfiguredTool>| {
        subscription_selection(
            NativeProvider::Codex,
            model,
            effort,
            processing_tier.clone(),
            tools,
            SubscriptionShape {
                summary: if effort.is_some() {
                    ReasoningSummaryDisposition::Auto
                } else {
                    ReasoningSummaryDisposition::Omit
                },
                include: ReasoningIncludeDisposition::EncryptedContent,
                cache: CachePolicy::Disabled,
                output_bound: OutputBoundDisposition::NoRequestBound,
                storage: ProviderStorageDisposition::DisabledOnWire,
                parallel,
            },
        )
    };
    // Enrolled Responses-Lite Codex models do not advertise ParallelTools and
    // require parallel: false. Prefer parallel: false so every release-enrolled
    // Lite model configures in one call; configure again with the behavior the
    // catalog row admits only when it rejects that choice.
    let catalog = match codex_catalog {
        Some(catalog) => catalog,
        None => GatewayCodexCatalog::read_shared(
            gateway,
            utc,
            account.as_str(),
            subscription_gate,
            catalog_share,
        )
        .await
        .map_err(subscription_failure)?,
    };
    let selected = build(false, tools.clone())?;
    match catalog.configure(&selected).await {
        Ok(configured) => Ok(subscription_ports(configured)),
        Err(GatewaySubscriptionError::ParallelTools { admitted: true }) => {
            let selected = build(true, tools)?;
            catalog
                .configure(&selected)
                .await
                .map(subscription_ports)
                .map_err(subscription_failure)
        }
        Err(error) => Err(subscription_failure(error)),
    }
}

/// `SuperGrok` subscription Responses for a catalog-admitted model, stateless
/// with encrypted reasoning replay, bounded by its enrolled output limit.
async fn grok(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    /// The product's Responses output ceiling for subscription routes.
    const RESPONSE_OUTPUT_CEILING: u32 = 32_768;
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        processing_tier,
        tools,
        subscription_gate,
        catalog_share,
        ..
    } = route;
    let output = plakous::xai::grok_max_output_tokens(model)
        .map(|ceiling| ceiling.min(RESPONSE_OUTPUT_CEILING))
        .and_then(NonZeroU32::new)
        .ok_or_else(|| refused("model has no enrolled output limit"))?;
    let selected = subscription_selection(
        NativeProvider::Xai,
        model,
        effort,
        processing_tier,
        tools,
        SubscriptionShape {
            summary: ReasoningSummaryDisposition::Concise,
            include: ReasoningIncludeDisposition::EncryptedContent,
            cache: CachePolicy::Disabled,
            output_bound: OutputBoundDisposition::Enforced(output),
            storage: ProviderStorageDisposition::DisabledOnWire,
            parallel: false,
        },
    )?;
    plakous::subscriptions::grok_with_gateway(
        gateway,
        utc,
        account.as_str(),
        subscription_gate,
        &selected,
        catalog_share,
    )
    .await
    .map(subscription_ports)
    .map_err(subscription_failure)
}

/// `OpenRouter` on the template's wire (Chat, Responses or Messages) under
/// `OpenRouter`'s gateway-default retention with Plak's attribution, as native
/// `plakd` ran it, for a discovered model one of whose endpoints admits the
/// complete request and the template's effort, bounded by the route's
/// reported output and input limits for that wire.
async fn openrouter(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    use plakous::openrouter::{
        OPENROUTER_CHAT_PROTOCOL_ID, OPENROUTER_MESSAGES_PROTOCOL_ID,
        OPENROUTER_RESPONSES_PROTOCOL_ID,
    };
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        protocol,
        tools,
        retrieval,
        ..
    } = route;
    let authority = OpenRouterCredentialBinding::platform(
        "plak.openrouter",
        account.source_authority("plak.product-secrets.openrouter.v1"),
    )
    .map_err(refused)?;
    let router = OpenRouterChatClient::connect_gateway(
        gateway,
        utc,
        Arc::new(
            gateway
                .key_source(
                    account.as_str(),
                    CredentialProviderTag::OpenRouterPlatform,
                    "https://openrouter.ai",
                    None,
                    authority,
                )
                .map_err(refused)?,
        ),
        OpenRouterRetentionPolicy::gateway_default(),
    )
    .map_err(refused)?
    .with_plak_attribution()
    .map_err(refused)?;
    // Discovery reads OpenRouter through the gateway, which may recover;
    // what the discovered model admits is the settings' to change.
    let evidence = router.discover_exact(model).await.map_err(transient)?;
    let enumerated = evidence
        .reasoning()
        .and_then(|reasoning| reasoning.supported_efforts());
    let budget = evidence
        .reasoning()
        .is_some_and(plakous::openrouter::OpenRouterReasoningFacts::supports_max_tokens);
    construct::openrouter_effort(effort, enumerated, budget).map_err(refused)?;
    let context = evidence.context_length();
    // Chat sends an explicit reasoning disable to a model that reasons by
    // default, so its bounds are read with reasoning on the wire.
    let disables_reasoning = protocol == ResolvedProtocol::Chat
        && effort.is_none()
        && evidence
            .reasoning()
            .is_some_and(|reasoning| reasoning.default_enabled() && !reasoning.mandatory());
    let reasoning = effort.is_some() || disables_reasoning;
    let protocol_id = match protocol {
        ResolvedProtocol::Chat => OPENROUTER_CHAT_PROTOCOL_ID,
        ResolvedProtocol::Responses => OPENROUTER_RESPONSES_PROTOCOL_ID,
        ResolvedProtocol::Messages => OPENROUTER_MESSAGES_PROTOCOL_ID,
    };
    if !evidence
        .gateway_admits(protocol_id, reasoning)
        .map_err(refused)?
    {
        return Err(refused(format!(
            "no OpenRouter endpoint of `{model}` admits the complete {protocol_id} request \
             the Plak agent sends"
        )));
    }
    let output = evidence
        .gateway_output_bound(protocol_id, reasoning)
        .map_err(refused)?;
    let input = evidence
        .gateway_maximum_projected_input(protocol_id, reasoning, output)
        .map_err(refused)?;
    let wire = construct::openrouter_wire(protocol, effort.is_some());
    let behavior = ProviderBehaviorConfiguration {
        reasoning_effort: effort_disposition(effort),
        replay: wire.replay,
        ..ProviderBehaviorConfiguration::stateless_local_tools(
            tools,
            OutputBoundDisposition::DerivedFromRoute(output),
            RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(wire.profile).map_err(refused)?,
                revision: ProviderProfileRevisionId::new(wire.revision).map_err(refused)?,
            },
        )
    };
    let port: Option<Arc<dyn RetrievalPort>> = if retrieval {
        Some(Arc::new(plakous::openrouter::OpenRouterRetrievalPort::new(
            router.retrieval(evidence.clone()).map_err(refused)?,
        )))
    } else {
        None
    };
    let configured = match protocol {
        ResolvedProtocol::Chat => router
            .configured_gateway_managed_behavior(
                evidence,
                router
                    .custom_context_contract(context, input)
                    .map_err(refused)?,
                behavior,
            )
            .map_err(refused),
        ResolvedProtocol::Responses => router
            .configured_responses_gateway_managed_behavior(
                evidence,
                router
                    .custom_responses_context_contract(context, input)
                    .map_err(refused)?,
                behavior,
            )
            .map_err(refused),
        ResolvedProtocol::Messages => router
            .configured_messages_gateway_managed_behavior(
                evidence,
                router
                    .custom_messages_context_contract(context, input)
                    .map_err(refused)?,
                behavior,
            )
            .map_err(refused),
    }?;
    Ok((
        configured,
        RoutePorts {
            retrieval: port,
            ..RoutePorts::default()
        },
    ))
}

/// Chat Completions on the home's operator-configured compatible server
/// (`llama.cpp`, vLLM, Ollama and the like), which a Worker cannot reach
/// itself: every exchange relays through the gateway. The gateway must pin
/// this exact endpoint, and it alone holds the optional bearer. The model is
/// a literal bounded by the operator's declared window and output.
async fn openai_compat(
    route: Route<'_>,
    compat: Option<&OpenAiCompatRoute>,
) -> Result<ConfiguredLanguageModel, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        tools,
        ..
    } = route;
    let compat = compat.ok_or_else(|| refused("the line has no openai_compat endpoint"))?;
    let client = plakous::openai_compat::connect_gateway(
        gateway,
        utc,
        compat.endpoint.clone(),
        account.as_str(),
    )
    .await
    .map_err(|_| {
        transient(
            "the gateway does not hold this home's openai_compat endpoint; set the same \
             base_url under [openai_compat] in gateway.toml and restart the gateway",
        )
    })?;
    client
        .configure(
            model,
            compat.context_window,
            compat.max_output_tokens,
            compat.profile,
            tools,
            LocalDurabilityDisposition::DurableRequired,
        )
        .map_err(refused)
}

/// One admitted Line object activation.
#[wasm_bindgen]
pub struct LineObject {
    actor: Rc<LineActor<Host>>,
    runtime: Arc<WasmRuntime>,
}

/// Activation reply: an object, or the stored revision this build cannot read.
#[wasm_bindgen]
pub struct LineAdmission {
    object: Option<LineObject>,
    #[wasm_bindgen(readonly)]
    pub revision: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
}

#[wasm_bindgen]
impl LineAdmission {
    /// Takes the admitted object.
    pub fn take(&mut self) -> Option<LineObject> {
        self.object.take()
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
                });
            }
            Err(error) => return Err(js_error(error)),
        };
        codemode::sweep(&database).map_err(js_error)?;
        let runtime = WasmRuntime::new();
        let sessions = SessionBackend::open_wasm_sql(runtime.clone(), sql.clone())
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
            serde_json::to_string(&ExportReply::Export(Box::new(export))).map_err(js_error)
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
            | AgentSessionsErrorKind::NotQuiescent
            | AgentSessionsErrorKind::Pruned
            | AgentSessionsErrorKind::NotLineHead
            | AgentSessionsErrorKind::LineEnded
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
