//! The offline Worker proof uses only the facade.
mod fetch;
mod runtime;

use std::error::Error;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use plakous::agent::{AgentBuilder, AgentEventKind, AgentRequestPolicy, TurnResultOutcome};
use plakous::construction::AgentBuilderSessionExt;
use plakous::model::*;
use plakous::openai::*;
use plakous::runtime::Runtime as _;
use plakous::sessions::feed::{FeedChange, FeedCursor, FeedPage, FeedPageRequest};
use plakous::sessions::{
    AgentSessions, CreateSessionOutcome, OpenSessionOutcome, OpenSessionRequest,
    SESSION_HISTORY_VISIBILITY_REVISION, SessionBackend, SessionHistoryDirection,
    SessionHistoryPageOutcome, SessionHistoryPageRequest, SessionHistoryVisibility, SessionLocator,
    SessionOperationId, SessionRuntimeBinding,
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

#[wasm_bindgen]
pub async fn run_proof() -> std::result::Result<JsValue, JsValue> {
    std::panic::set_hook(Box::new(|error| report_panic(&error.to_string())));
    let runtime = Arc::new(WorkerRuntime::new());
    let utc: Arc<dyn Clock> = Arc::new(UtcClock);
    plakous::runtime::scope(runtime.clone(), utc.clone(), proof(runtime, utc))
        .await
        .map(|json| JsValue::from_str(&json.to_string()))
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

async fn proof(runtime: Arc<WorkerRuntime>, utc: Arc<dyn Clock>) -> Result<serde_json::Value> {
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
        LocalDurabilityDisposition::Ephemeral,
    )
    .await?;
    let sessions = AgentSessions::new(SessionBackend::memory_with_clocks(runtime, utc)?)?;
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
    let mut events = turn.subscribe()?;
    loop {
        let event = events.recv().await?;
        if let AgentEventKind::Model {
            event: Some(event), ..
        } = event.kind()
            && let ModelEvent::TextDelta(delta) = event.as_ref()
            && delta.bytes() == b"waiting"
        {
            break;
        }
    }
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
    let credential = CredentialReference::application("offline-worker-fixture")?;
    let source = Arc::new(static_openai_api_key_source(
        ApiKey::new("offline-fixture-only")?,
        credential.clone(),
        CredentialAuthorityId::new("offline-worker-fixture")?,
    ));
    let authority = OpenAiPlatformModelBuilder::new(
        credential,
        source,
        OpenAiPlatformModelFacts::Gpt56Luna,
        PlatformStoragePolicy::Stateless,
        PlatformProjectPolicy::DefaultProject,
    )
    .clock(utc.clone())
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
    let configured = Arc::new(OpenAiPlatformModel::with_http_transport(
        authority,
        selected,
        Arc::new(FetchTransport),
        *b"plakous-worker-fetch-behavior-v1",
    )?)
    .configured()
    .await?;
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
pub async fn run_durable(
    host: js_sys::Function,
    stage: String,
    locator: Option<String>,
) -> std::result::Result<JsValue, JsValue> {
    std::panic::set_hook(Box::new(|error| report_panic(&error.to_string())));
    let runtime = Arc::new(WorkerRuntime::new());
    let utc: Arc<dyn Clock> = Arc::new(UtcClock);
    plakous::runtime::scope(
        runtime.clone(),
        utc.clone(),
        durable(runtime, utc, host, &stage, locator),
    )
    .await
    .map(|report| JsValue::from_str(&report.to_string()))
    .map_err(|error| JsValue::from_str(&error.to_string()))
}

async fn durable(
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    host: js_sys::Function,
    stage: &str,
    locator: Option<String>,
) -> Result<serde_json::Value> {
    let sessions = AgentSessions::new(SessionBackend::open_wasm_sql_fixture(
        runtime.clone(),
        host.clone(),
    )?)?;
    let builder = configured_builder(
        runtime.clone(),
        utc,
        LocalDurabilityDisposition::DurableRequired,
    )
    .await?;
    if stage == "reopen" {
        let locator: SessionLocator = locator.ok_or("missing locator")?.parse()?;
        let readback = first_history(&sessions, locator).await?;
        let count = released_feed(&sessions, locator).await?;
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
            serde_json::json!({"readback": readback, "before": count, "after": released_feed(&sessions, released).await?}),
        );
    }
    let created = builder
        .create_session(&sessions, SessionOperationId::new("worker-create")?)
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
    if stage == "stale" {
        let locator = session.release().await?;
        let hold = sessions
            .hold_branch(&SessionOperationId::new("worker-hold")?, locator)
            .await?;
        let _replacement = SessionBackend::open_wasm_sql_fixture(runtime, host)?;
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
    let locator = session.release().await?;
    let count = released_feed(&sessions, locator).await?;
    Ok(serde_json::json!({"locator": locator.to_string(), "feed": count}))
}

async fn released_feed(sessions: &AgentSessions, locator: SessionLocator) -> Result<usize> {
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
        ) && matches!(
            records.last().map(|record| record.header().change),
            Some(FeedChange::LeaseReleased { .. })
        ),
        "durable feed did not span genesis through release",
    )?;
    Ok(records.len())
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
