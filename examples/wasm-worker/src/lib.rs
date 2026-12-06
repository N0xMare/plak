//! Offline Worker proofs for the facade and coordinator storage.
#[path = "../../../deploy/cloudflare/host/src/database.rs"]
mod database;
mod fetch;
#[cfg(feature = "gateway-binding-proof")]
#[path = "../../../deploy/cloudflare/host/gateway.rs"]
mod gateway;
#[cfg(feature = "gateway-binding-proof")]
mod gateway_proof;
mod line;
#[cfg(feature = "gateway-binding-proof")]
mod provider_proof;
mod runtime;
mod tree;

use std::cell::RefCell;
use std::error::Error;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use plakous::agent::{
    AbandonedTurnClaim, AgentBuilder, AgentErrorKind, AgentEventKind, AgentRequestPolicy, Turn,
    TurnResultOutcome,
};
use plakous::construction::AgentBuilderSessionExt;
use plakous::model::*;
use plakous::openai::*;
use plakous::runtime::Runtime as _;
use plakous::sessions::feed::{
    FeedChange, FeedCursor, FeedFact, FeedOperationKind, FeedOperationState, FeedPage,
    FeedPageRequest, FeedRecord, FeedTerminalOutcome, FeedTerminalRequest,
};
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, CreateSessionOutcome, CreateSessionRequest,
    OpenSessionOutcome, OpenSessionRequest, OpenedSession, PortableSessionHistory,
    SESSION_HISTORY_VISIBILITY_REVISION, SessionBackend, SessionHistoryDirection,
    SessionHistoryPageOutcome, SessionHistoryPageRequest, SessionHistoryVisibility, SessionLocator,
    SessionOperationId, SessionRuntimeBinding, SessionStoreBound, SessionStorePressure,
};
use plakous::tools::{ToolRegistryBuilder, WorkspacePolicy};
use wasm_bindgen::prelude::*;

use fetch::FetchTransport;
use runtime::{UtcClock, WorkerRuntime};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn report_panic(message: &str);
}

/// Runs the transport proof over a fresh Durable Object session store behind
/// `host`, the object's SQL function.
#[wasm_bindgen]
pub async fn run_proof(host: js_sys::Function) -> std::result::Result<JsValue, JsValue> {
    std::panic::set_hook(Box::new(|error| report_panic(&error.to_string())));
    let runtime = Arc::new(WorkerRuntime::new());
    let utc: Arc<dyn Clock> = Arc::new(UtcClock);
    plakous::runtime::scope(runtime.clone(), utc.clone(), proof(runtime, utc, host))
        .await
        .map(|json| JsValue::from_str(&json.to_string()))
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

async fn proof(
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    host: js_sys::Function,
) -> Result<serde_json::Value> {
    let start = runtime.now();
    runtime::sleep(Duration::from_millis(12)).await;
    require(
        runtime.now() > start,
        "host monotonic clock did not advance through a timer",
    )?;

    require(
        fetch::verify_no_dispatch().await,
        "Fetch did not refuse a foreign route before dispatch",
    )?;
    let builder = configured_builder(
        runtime.clone(),
        utc.clone(),
        LocalDurabilityDisposition::DurableRequired,
    )
    .await?;
    let sessions = AgentSessions::new(SessionBackend::open_wasm_sql(runtime, host)?)?;
    let CreateSessionOutcome::Created { session, .. } = builder
        .create_session(&sessions, SessionOperationId::new("worker-create")?)
        .await?
    else {
        return Err("initial create did not attach a new session".into());
    };
    let agent = session.agent();

    let first = agent.prompt("first question").await?.result().await?;
    completed(&first)?;
    let readback = first_history(&sessions, session.locator()).await?;

    // The fixture returns a terminal only if the next request includes the
    // first answer as an assistant item and both user questions in order.
    let second = agent.prompt("follow-up question").await?.result().await?;
    completed(&second)?;

    let turn = agent.prompt("cancel this stream").await?;
    wait_for_dispatch(&turn, b"waiting").await?;
    turn.control().cancel().await?;
    let cancelled = turn.result().await?;
    require(
        matches!(cancelled.outcome(), TurnResultOutcome::Cancelled(_)),
        "cancellation did not reach the exact turn's terminal",
    )?;
    session.release().await?;
    Ok(
        serde_json::json!({"created": true, "completed": 2, "readback": readback,
        "usage_reports": 2, "cancelled": 1, "observed_stream_before_cancel": true}),
    )
}

async fn configured_builder(
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    local_durability: LocalDurabilityDisposition,
) -> Result<AgentBuilder> {
    configured_builder_with_journal(runtime, utc, local_durability, false, None).await
}

async fn configured_builder_with_journal(
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    local_durability: LocalDurabilityDisposition,
    journal: bool,
    attach_interrupt: Option<CancellationToken>,
) -> Result<AgentBuilder> {
    let credential = CredentialReference::application("offline-worker-fixture")?;
    let source: Arc<OpenAiKeySource> = Arc::new(static_openai_api_key_source(
        ApiKey::new("offline-fixture-only")?,
        credential.clone(),
        CredentialAuthorityId::new("offline-worker-fixture")?,
    ));
    #[cfg(feature = "gateway-binding-proof")]
    let custody = if journal {
        Some(gateway_proof::custody_with_attach_interrupt(
            "offline-gateway-fixture".to_owned(),
            attach_interrupt,
        )?)
    } else {
        None
    };
    #[cfg(feature = "gateway-binding-proof")]
    let source: Arc<OpenAiKeySource> = if let Some(custody) = &custody {
        Arc::new(custody.key_source(
            "openai",
            plakous::api_key::CredentialProviderTag::OpenAiPlatform,
            "https://api.openai.com/",
            Some("offline-worker-fixture".to_owned()),
            CredentialAuthorityId::new("offline-worker-fixture")?,
        )?)
    } else {
        source
    };
    #[cfg(not(feature = "gateway-binding-proof"))]
    let _ = attach_interrupt;
    #[cfg(not(feature = "gateway-binding-proof"))]
    if journal {
        return Err("gateway binding proof is not enabled".into());
    }
    if journal {
        source.prepare().await?;
    }
    let (authority, selected) =
        platform_configuration(credential, source, utc.clone(), local_durability)?;
    #[cfg(feature = "gateway-binding-proof")]
    let model = if let Some(custody) = custody {
        OpenAiPlatformModel::with_http_gateway(
            authority,
            selected,
            &custody.transport(),
            *b"plakous-worker-relay-behavior-v1",
        )?
    } else {
        OpenAiPlatformModel::with_http_transport(
            authority,
            selected,
            Arc::new(FetchTransport),
            *b"plakous-worker-fetch-behavior-v1",
        )?
    };
    #[cfg(not(feature = "gateway-binding-proof"))]
    let model = OpenAiPlatformModel::with_http_transport(
        authority,
        selected,
        Arc::new(FetchTransport),
        *b"plakous-worker-fetch-behavior-v1",
    )?;
    let configured = Arc::new(model).configured().await?;
    request_builder(configured, runtime, utc)
}

fn platform_configuration(
    credential: CredentialReference,
    source: Arc<OpenAiKeySource>,
    utc: Arc<dyn Clock>,
    local_durability: LocalDurabilityDisposition,
) -> Result<(
    OpenAiPlatformConfigurationAuthority,
    SelectedProviderConfiguration,
)> {
    let authority = OpenAiPlatformModelBuilder::new(
        credential,
        source,
        OpenAiPlatformModelFacts::Gpt56Luna,
        PlatformStoragePolicy::Stateless,
        PlatformProjectPolicy::DefaultProject,
    )
    .clock(utc)
    .context_envelope(NonZeroU64::new(65536).ok_or("zero context bound")?)
    .seal()?;
    let behavior = ProviderBehaviorConfiguration {
        processing_tier: ProcessingTierDisposition::Standard,
        tool_mode: ToolPresentationMode::Direct,
        reasoning_effort: ReasoningEffortDisposition::Enabled(ReasoningEffort::Low),
        reasoning_summary: ReasoningSummaryDisposition::Auto,
        reasoning_include: ReasoningIncludeDisposition::EncryptedContent,
        replay: ReplayDisposition::StrictEncrypted,
        cache: CachePolicy::Disabled,
        tools: Vec::new(),
        hosted_tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        parallel_tools: ParallelToolDisposition::Disabled,
        output: OutputPolicy::default(),
        output_bound: OutputBoundDisposition::Enforced(
            NonZeroU32::new(128).ok_or("zero output bound")?,
        ),
        storage: ProviderStorageDisposition::DisabledOnWire,
        retention: RetentionDisposition::RouteContract {
            profile: authority.descriptor().profile().clone(),
            revision: ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)?,
        },
        response_state: ResponseStateDisposition::Stateless,
        context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
        local_durability,
    };
    let selected = authority.selected_configuration(behavior)?;
    Ok((authority, selected))
}

fn request_builder(
    configured: ConfiguredLanguageModel,
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
) -> Result<AgentBuilder> {
    let effective = configured.configuration().effective().behavior();
    let request_policy = AgentRequestPolicy::new(
        GenerationLimits::new(effective.output_bound.bound(), Vec::new())?,
        ReasoningPolicy::Enabled {
            effort: Some(ReasoningEffort::Low),
            requirement: CapabilityRequirement::Required,
        },
    )
    .with_context_admission_requirement(effective.context_evidence_requirement);
    Ok(AgentBuilder::new(
        configured,
        ToolRegistryBuilder::default().freeze(),
        Arc::new(WorkspacePolicy::without_workspace()),
    )
    .request_policy(request_policy)
    .runtime(runtime)
    .clock(utc))
}

async fn first_history(sessions: &AgentSessions, locator: SessionLocator) -> Result<Vec<String>> {
    let SessionHistoryPageOutcome::Page {
        items, next: None, ..
    } = sessions
        .history_page(SessionHistoryPageRequest::new(
            locator,
            locator.checkpoint_id(),
            SessionHistoryVisibility::Content,
            SESSION_HISTORY_VISIBILITY_REVISION,
            SessionHistoryDirection::Forward,
            8,
            4096,
            None,
        ))
        .await?
    else {
        return Err("first checkpoint could not be read back".into());
    };
    let readback: Vec<String> = items
        .iter()
        .filter_map(|item| item.display_text().map(str::to_owned))
        .collect();
    require(
        readback == ["first question", "first café"],
        "committed first-turn history did not match",
    )?;

    Ok(readback)
}

#[wasm_bindgen]
pub struct DurableProof {
    runtime: Arc<WorkerRuntime>,
    host: js_sys::Function,
    sessions: AgentSessions,
    interrupted: RefCell<Option<OpenedSession>>,
}

#[wasm_bindgen]
impl DurableProof {
    #[wasm_bindgen(constructor)]
    pub fn new(
        host: js_sys::Function,
        seed: Option<String>,
    ) -> std::result::Result<DurableProof, JsValue> {
        std::panic::set_hook(Box::new(|error| report_panic(&error.to_string())));
        let runtime = Arc::new(WorkerRuntime::new());
        let backend = match seed {
            Some(seed) => {
                SessionBackend::open_seeded_wasm_sql(runtime.clone(), host.clone(), &seed)
            }
            None => SessionBackend::open_wasm_sql(runtime.clone(), host.clone()),
        };
        let sessions = backend
            .and_then(AgentSessions::new)
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        Ok(Self {
            runtime,
            host,
            sessions,
            interrupted: RefCell::new(None),
        })
    }

    pub async fn run_line(
        &self,
        stage: String,
        input: String,
    ) -> std::result::Result<String, JsValue> {
        let utc: Arc<dyn Clock> = Arc::new(UtcClock);
        plakous::runtime::scope(
            self.runtime.clone(),
            utc.clone(),
            line::run(&self.sessions, self.runtime.clone(), utc, &stage, &input),
        )
        .await
        .map(|report| report.to_string())
        .map_err(|error| JsValue::from_str(&error.to_string()))
    }

    pub async fn run(
        &self,
        stage: String,
        locator: Option<String>,
    ) -> std::result::Result<JsValue, JsValue> {
        let utc: Arc<dyn Clock> = Arc::new(UtcClock);
        plakous::runtime::scope(
            self.runtime.clone(),
            utc.clone(),
            durable(
                &self.sessions,
                self.runtime.clone(),
                utc,
                self.host.clone(),
                &stage,
                locator,
                &self.interrupted,
            ),
        )
        .await
        .map(|report| JsValue::from_str(&report.to_string()))
        .map_err(|error| JsValue::from_str(&error.to_string()))
    }

    #[cfg(feature = "gateway-binding-proof")]
    pub async fn run_gateway(&self, caller_key: String) -> std::result::Result<JsValue, JsValue> {
        let utc: Arc<dyn Clock> = Arc::new(UtcClock);
        plakous::runtime::scope(
            self.runtime.clone(),
            utc.clone(),
            durable_gateway_turn(&self.sessions, self.runtime.clone(), utc, caller_key),
        )
        .await
        .map(|report| JsValue::from_str(&report.to_string()))
        .map_err(|error| JsValue::from_str(&error.to_string()))
    }
}

#[cfg(feature = "gateway-binding-proof")]
async fn durable_gateway_turn(
    sessions: &AgentSessions,
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    caller_key: String,
) -> Result<serde_json::Value> {
    let gateway = gateway_proof::custody(caller_key)?;
    let credential = CredentialReference::application("offline-worker-fixture")?;
    let source = Arc::new(gateway.key_source(
        "openai-api",
        plakous::api_key::CredentialProviderTag::OpenAiPlatform,
        OPENAI_PLATFORM_ORIGIN,
        Some(credential.as_str().to_owned()),
        CredentialAuthorityId::new("offline-worker-fixture")?,
    )?);
    let (authority, selected) = platform_configuration(
        credential,
        source,
        utc.clone(),
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let configured =
        plakous::openai::configured_with_gateway(&gateway, utc.clone(), authority, selected)
            .await?;
    let builder = request_builder(configured, runtime, utc)?;
    let CreateSessionOutcome::Created { session, .. } = builder
        .create_session(sessions, SessionOperationId::new("worker-gateway-create")?)
        .await?
    else {
        return Err("gateway session did not attach a driver".into());
    };
    completed(
        &session
            .agent()
            .prompt("first question")
            .await?
            .result()
            .await?,
    )?;
    let locator = session.release().await?;
    let readback = first_history(sessions, locator).await?;
    let feed = released_feed(sessions, locator).await?;
    Ok(serde_json::json!({"readback": readback, "feed": feed}))
}

async fn durable(
    sessions: &AgentSessions,
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    host: js_sys::Function,
    stage: &str,
    locator: Option<String>,
    interrupted: &RefCell<Option<OpenedSession>>,
) -> Result<serde_json::Value> {
    if stage == "limits" {
        let bytes = sessions
            .store_usage()
            .await?
            .into_iter()
            .find(|usage| usage.bound() == SessionStoreBound::ObjectBytes)
            .ok_or("missing byte bound")?;
        return Ok(serde_json::json!({"ordinary": bytes.ordinary_threshold()}));
    }
    if stage == "chunk-read" {
        let locator = locator.ok_or("missing locator")?.parse()?;
        return match sessions.head_is_quiescent(locator).await {
            Ok(true) => Ok(serde_json::json!({"quiescent": true})),
            Err(error) if error.kind() == AgentSessionsErrorKind::Integrity => {
                Ok(serde_json::json!({"quiescent": false}))
            }
            Err(error) => Err(error.into()),
            Ok(false) => Err("chunked checkpoint was not quiescent".into()),
        };
    }
    if stage == "chunk-reclaim" {
        let reclaimed = sessions.reclaim().await?;
        return Ok(
            serde_json::json!({"objects": reclaimed.objects(), "bytes": reclaimed.object_bytes()}),
        );
    }
    let journal = matches!(stage, "journal-takeover" | "journal-cancel");
    let builder = configured_builder_with_journal(
        runtime.clone(),
        utc.clone(),
        LocalDurabilityDisposition::DurableRequired,
        journal,
        None,
    )
    .await?;
    if stage == "recover" {
        return recover_interrupted(
            sessions,
            builder,
            locator.ok_or("missing locator")?.parse()?,
        )
        .await;
    }
    if stage == "chunk-seed" {
        let history = PortableSessionHistory::new(
            vec![HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![ConversationItem::new(
                    "00000000-0000-4000-8000-000000000001".parse()?,
                    Actor::User,
                    vec![ContentBlock::Text(TextBlock::new(
                        format!("starté{}終", "x".repeat(9 * 1024 * 1024)),
                        None,
                    )?)],
                    Provenance::UserInput,
                )?],
            )?],
            String::new(),
            ModelId::new("gpt-5.6-luna")?,
        );
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(
                CreateSessionRequest::new(
                    SessionOperationId::new("chunk-seed")?,
                    SessionRuntimeBinding::new(builder),
                )
                .with_history(history),
            )
            .await?
        else {
            return Err("chunked genesis did not attach".into());
        };
        return Ok(serde_json::json!({"locator": session.release().await?.to_string()}));
    }
    if stage == "reopen" {
        let locator: SessionLocator = locator.ok_or("missing locator")?.parse()?;
        let readback = first_history(sessions, locator).await?;
        let count = released_feed(sessions, locator).await?;
        let OpenSessionOutcome::Opened { session, .. } = sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new("worker-reopen")?,
                locator,
                SessionRuntimeBinding::new(builder),
            ))
            .await?
        else {
            return Err("durable reopen did not attach a new driver".into());
        };
        completed(
            &session
                .agent()
                .prompt("follow-up question")
                .await?
                .result()
                .await?,
        )?;
        let released = session.release().await?;
        return Ok(
            serde_json::json!({"readback": readback, "before": count, "after": released_feed(sessions, released).await?}),
        );
    }
    let created = builder
        .create_session(sessions, SessionOperationId::new("worker-create")?)
        .await;
    if stage == "rollback" {
        require(
            created.is_err(),
            "injected write was unexpectedly acknowledged",
        )?;
        return Ok(serde_json::json!({"refused": true}));
    }
    let CreateSessionOutcome::Created { session, .. } = created? else {
        return Err("durable genesis did not attach a driver".into());
    };
    if matches!(
        stage,
        "interrupt" | "takeover" | "journal-takeover" | "journal-cancel"
    ) {
        let turn = session.agent().prompt("first question").await?;
        wait_for_dispatch(
            &turn,
            if journal {
                "first café".as_bytes()
            } else {
                b"waiting"
            },
        )
        .await?;
        let turn_id = turn.id();
        let cut = session.locator();
        require(
            sessions.head_running_turn(cut).await? == Some(turn_id),
            "dispatch cut did not retain the original running turn",
        )?;
        require(
            sessions
                .export_history(cut)
                .await
                .is_err_and(|error| error.kind() == AgentSessionsErrorKind::InvalidInput),
            "working head exported portable history",
        )?;
        if stage == "interrupt" {
            // Keep ownership alive until the harness stops workerd. Dropping
            // the final agent handle would ask the live driver to shut down.
            *interrupted.borrow_mut() = Some(session);
            return Ok(serde_json::json!({"locator": cut.to_string()}));
        }
        let replacement =
            AgentSessions::new(SessionBackend::open_wasm_sql(runtime.clone(), host)?)?;
        // In the journal case, let the replacement supersede the old reader;
        // a deliberate operator cancel would stop the producer, not reset it.
        if !journal {
            let _ = turn.control().cancel().await;
            let stale = turn.result().await?;
            require(
                matches!(stale.outcome(), TurnResultOutcome::RecoveryRequired(error)
                    if error.kind() == AgentErrorKind::OutcomeUnknown),
                "stale driver did not fail its required commit",
            )?;
        }
        require(
            replacement.head_running_turn(cut).await? == Some(turn_id),
            "stale driver changed the head",
        )?;
        if journal {
            let interrupt = CancellationToken::new();
            let cancel_attach = stage == "journal-cancel";
            let OpenSessionOutcome::Opened { session, .. } = replacement
                .open(
                    OpenSessionRequest::new(
                        SessionOperationId::new("worker-reattach")?,
                        cut,
                        SessionRuntimeBinding::new(
                            configured_builder_with_journal(
                                runtime,
                                utc,
                                LocalDurabilityDisposition::DurableRequired,
                                true,
                                cancel_attach.then(|| interrupt.clone()),
                            )
                            .await?,
                        ),
                    )
                    .with_recovery_interrupt(interrupt),
                )
                .await?
            else {
                return Err("journal recovery did not open the reset line".into());
            };
            let head = session.locator();
            if cancel_attach {
                let report = session
                    .agent()
                    .abandoned_turn()
                    .ok_or("cancelled attach did not close the round")?;
                require(
                    report.claim() == AbandonedTurnClaim::ModelRequest,
                    "cancelled attachment was not unknown",
                )?;
                session.release().await?;
                return Ok(serde_json::json!({"terminal": "cancelled", "claim": "model_request"}));
            }
            require(
                session.agent().abandoned_turn().is_none(),
                "journal was abandoned",
            )?;
            let readback = first_history(&replacement, head).await?;
            let FeedTerminalOutcome::Terminal(terminal) = replacement
                .feed_terminal(FeedTerminalRequest {
                    session: head.session_id(),
                    branch: head.branch_id(),
                    checkpoint: head.checkpoint_id(),
                    turn_id,
                })
                .await?
            else {
                return Err("journal recovery omitted the original terminal".into());
            };
            completed(terminal.result())?;
            session.release().await?;
            return Ok(serde_json::json!({"terminal": "completed", "readback": readback}));
        }
        let mut recovered = recover_interrupted(
            &replacement,
            configured_builder(runtime, utc, LocalDurabilityDisposition::DurableRequired).await?,
            cut,
        )
        .await?;
        recovered["stale_commit"] = serde_json::json!(true);
        return Ok(recovered);
    }
    if stage == "stale" {
        let locator = session.release().await?;
        let hold = sessions
            .hold_branch(&SessionOperationId::new("worker-hold")?, locator)
            .await?;
        let _replacement = SessionBackend::open_wasm_sql(runtime, host)?;
        let Err(error) = hold.release().await else {
            return Err("stale instance unexpectedly released a lease".into());
        };
        return Ok(serde_json::json!({"stale_release": format!("{:?}", error.kind())}));
    }
    completed(
        &session
            .agent()
            .prompt("first question")
            .await?
            .result()
            .await?,
    )?;
    if stage == "settlement" {
        let error = session
            .agent()
            .prompt("must not dispatch")
            .await
            .err()
            .ok_or("ordinary work was admitted beyond its threshold")?;
        require(
            SessionStorePressure::from_agent_error(&error)
                .is_some_and(|pressure| pressure.bound() == SessionStoreBound::ObjectBytes),
            "ordinary work was not refused for the saturated byte bound",
        )?;
    }
    let locator = session.release().await?;
    let count = released_feed(sessions, locator).await?;
    Ok(serde_json::json!({"locator": locator.to_string(), "feed": count}))
}

async fn wait_for_dispatch(turn: &Turn, text: &[u8]) -> Result<()> {
    let mut events = turn.subscribe()?;
    loop {
        let event = events.recv().await?;
        if let AgentEventKind::Model {
            event: Some(event), ..
        } = event.kind()
            && let ModelEvent::TextDelta(delta) = event.as_ref()
            && delta.bytes() == text
        {
            return Ok(());
        }
    }
}

async fn recover_interrupted(
    sessions: &AgentSessions,
    builder: AgentBuilder,
    cut: SessionLocator,
) -> Result<serde_json::Value> {
    let turn_id = sessions
        .head_running_turn(cut)
        .await?
        .ok_or("missing running turn")?;
    let before = retained_feed(sessions, cut).await?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("worker-recover")?,
            cut,
            SessionRuntimeBinding::new(builder),
        ))
        .await?
    else {
        return Err("replacement did not acquire and recover the head".into());
    };
    let head = session.locator();
    require(
        head != cut && sessions.head_is_quiescent(head).await?,
        "recovery did not advance to a quiescent head",
    )?;
    let report = session
        .agent()
        .abandoned_turn()
        .cloned()
        .ok_or("missing recovery report")?;
    require(
        report.claim() == AbandonedTurnClaim::ModelRequest,
        "recovery did not close the unobserved model request",
    )?;
    let FeedTerminalOutcome::Terminal(terminal) = sessions
        .feed_terminal(FeedTerminalRequest {
            session: head.session_id(),
            branch: head.branch_id(),
            checkpoint: head.checkpoint_id(),
            turn_id,
        })
        .await?
    else {
        return Err("recovery did not retain the original turn terminal".into());
    };
    require(
        terminal.abandoned_turn() == Some(&report)
            && matches!(terminal.result().outcome(), TurnResultOutcome::Cancelled(_)),
        "wrong terminal for an interrupted request under §5.5",
    )?;
    session.release().await?;
    let records = retained_feed(sessions, head).await?;
    let suffix = records
        .strip_prefix(before.as_slice())
        .ok_or("recovery rewrote retained feed")?;
    require(
        matches!(suffix, [advance, release]
            if matches!(advance.header().change, FeedChange::Advanced { parent, checkpoint, .. }
                if parent == cut.checkpoint_id() && checkpoint == head.checkpoint_id())
            && matches!(release.header().change, FeedChange::LeaseReleased { head: released, .. }
                if released == head.checkpoint_id())),
        "recovery did not append exactly one advance and one release",
    )?;
    require(
        suffix.iter().flat_map(|record| record.facts()).any(|fact| {
            matches!(
                fact,
                FeedFact::OperationAdvanced {
                    kind: FeedOperationKind::ProviderAttempt { .. },
                    state: FeedOperationState::OutcomeUnknown,
                    ..
                }
            )
        }),
        "recovery feed omitted the unknown paid outcome",
    )?;
    let terminals = records
        .iter()
        .flat_map(|r| r.facts())
        .filter(|fact| {
            matches!(
                fact, FeedFact::TurnTerminal { turn_id: id, .. } if *id == turn_id
            )
        })
        .count();
    require(
        terminals == 1,
        "recovery duplicated or omitted the turn terminal",
    )?;
    let feed = records.len();
    Ok(serde_json::json!({"feed": feed, "terminal": "cancelled", "claim": report.claim().as_str()}))
}

async fn released_feed(sessions: &AgentSessions, locator: SessionLocator) -> Result<usize> {
    let records = retained_feed(sessions, locator).await?;
    require(
        matches!(
            records.last().map(|record| record.header().change),
            Some(FeedChange::LeaseReleased { .. })
        ),
        "durable feed did not end at lease release",
    )?;
    Ok(records.len())
}

async fn retained_feed(
    sessions: &AgentSessions,
    locator: SessionLocator,
) -> Result<Vec<FeedRecord>> {
    let page = sessions
        .feed_page(FeedPageRequest::after(FeedCursor::start(
            locator.session_id(),
        )))
        .await?;
    let FeedPage::Records { records, .. } = page else {
        return Err("fixture feed was trimmed".into());
    };
    require(
        matches!(
            records.first().map(|record| record.header().change),
            Some(FeedChange::Created { .. })
        ),
        "durable feed did not start at genesis",
    )?;
    Ok(records)
}

fn completed(result: &plakous::agent::TurnResult) -> Result<()> {
    match result.outcome() {
        TurnResultOutcome::Completed(_) => {}
        TurnResultOutcome::Failed(error)
        | TurnResultOutcome::Cancelled(error)
        | TurnResultOutcome::RecoveryRequired(error) => return Err(error.clone().into()),
    }
    let usage = result.usage();
    require(
        usage.model_operations() == 1
            && usage.model_operations_reporting_usage() == 1
            && usage.model().input_tokens() == 8
            && usage.model().output_tokens() == 4,
        "expected exactly one provider usage report with the fixture's token counts",
    )
}

fn require(value: bool, message: &'static str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
