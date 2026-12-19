//! A hosted Codex-shaped route past its catalog window: the line's agent
//! resolves it again through its re-resolver before its next request, its
//! side-request ports follow the model the runtime accepted, and a changed
//! or refused resolution ends the turn before anything is sent.
//!
//! The gateway read itself is wasm32-only; a scripted resolution stands in
//! for it, answering what `GatewayCodexCatalog::configure` would. Its ports
//! refuse past their own window as a resolution's real ports do (the Codex
//! provider tests show that on the real search port).

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use plakous_agent::{
    Agent, AgentBuilder, AgentErrorKind, AgentRequestPolicy, ModelReresolutionRefusal,
};
use plakous_model::*;
use plakous_test_support::{
    ExpectedRequest, ModelScenario, ScenarioStart, ScenarioStep, ScriptedModel,
};
use plakous_tools::{
    OperationContext, RegisteredToolId, RetrievalError, RetrievalErrorKind, RetrievalFuture,
    RetrievalKind, RetrievalOutcome, RetrievalPort, RetrievalRequest, ToolContext, ToolExecutor,
    ToolExecutorId, ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRegistryBuilder,
    WorkspacePolicy,
};

use super::{
    FreshRoute, Resolve, RouteBinding, RouteFailure, RoutePorts, WindowedRoute, reresolution,
};
use crate::packs::web::{ImageGenFuture, ImageGenPort, ImageGenRequest};
use crate::subscriptions::{NativeProvider, NativeToolMode};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// The catalog window of the route the line was configured on.
const WINDOW_END: u64 = 20;
/// Inside that window.
const INSIDE: u64 = 10;
/// Past it.
const PAST: u64 = 30;
/// The window of the fresh resolution.
const FRESH_END: u64 = 100;
const ACCOUNT: &[u8] = b"fixture-codex-account";

struct SettableClock(Mutex<Timestamp>);

impl SettableClock {
    fn at(seconds: u64) -> TestResult<Arc<Self>> {
        Ok(Arc::new(Self(Mutex::new(Timestamp::new(seconds, 0)?))))
    }

    fn now_guard(&self) -> MutexGuard<'_, Timestamp> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Moves the clock to `seconds`, a valid test time.
    fn set(&self, seconds: u64) {
        if let Ok(at) = Timestamp::new(seconds, 0) {
            *self.now_guard() = at;
        }
    }
}

impl Clock for SettableClock {
    fn now(&self) -> Timestamp {
        *self.now_guard()
    }
}

fn descriptor(observed: u64) -> TestResult<ResolvedModelDescriptor> {
    let observed = Timestamp::new(observed, 0)?;
    let native = || {
        FeatureSupport::new(
            Support::Native,
            CapabilityConstraints::default(),
            FactProvenance::new(FactSource::TestFixture, observed, None),
        )
    };
    let features = BTreeMap::from([
        (Capability::Streaming, native()),
        (Capability::Tools, native()),
    ]);
    Ok(crate::test_model::with_context_contract(
        ResolvedModelDescriptor::new(
            &StandardIntegrationAuthority::release_owned(),
            ProtocolId::new("test.protocol")?,
            RouteId::new("test.route")?,
            ModelId::new("test.model")?,
            None,
            Some(ModelFamilyId::new("test.family")?),
            ModelAdapterProfileId::new("test.profile")?,
            CapabilitySet::new(features, BTreeMap::new()),
        ),
        observed,
    )?)
}

fn response(block: ContentBlock, finish: FinishReason, entry: u128) -> TestResult<ModelScenario> {
    let digest = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"scripted-response"])?;
    let item = ConversationItem::new(
        EntryId::try_from(uuid::Uuid::from_u128(entry))?,
        Actor::Assistant,
        vec![block],
        Provenance::ModelOutput,
    )?;
    Ok(ModelScenario::new(
        ExpectedRequest::Any,
        ScenarioStart::Immediate,
        vec![
            ScenarioStep::Emit(ModelEvent::ResponseStarted(ResponseStarted::new(
                None, digest,
            ))),
            ScenarioStep::Emit(ModelEvent::ResponseCompleted(ModelResponse::new(
                vec![item],
                FinishDetails::new(finish, None),
                None,
                None,
                digest,
            ))),
        ],
    ))
}

fn answer(entry: u128) -> TestResult<ModelScenario> {
    response(
        ContentBlock::Text(TextBlock::new("done", None)?),
        FinishReason::Stop,
        entry,
    )
}

fn tool_call(entry: u128) -> TestResult<ModelScenario> {
    response(
        ContentBlock::ToolCall(ToolCallBlock::new(
            CallId::try_from(uuid::Uuid::from_u128(entry + 1))?,
            ToolName::new("wait")?,
            ToolExecutionOwner::Local,
            ToolCallState::Requested,
            ToolCorrelation::default(),
            "{}",
        )?),
        FinishReason::ToolCalls,
        entry,
    )
}

/// A model admitted from `observed` until `until` on `account`.
fn windowed(
    observed: u64,
    until: u64,
    account: &[u8],
    scenarios: Vec<ModelScenario>,
) -> TestResult<(
    Arc<ScriptedModel>,
    ResolvedModelDescriptor,
    RuntimeModelAuthority,
)> {
    let account = Digest::sha256(DigestDomain::ModelBinding, 1, &[account])?;
    let credential = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"fixture-gateway-custody"])?;
    let descriptor =
        crate::test_model::bind_scripted_contract(descriptor(observed)?, account, credential)?;
    let authority = RuntimeModelAuthority::new(
        &descriptor,
        account,
        credential,
        observed,
        Timestamp::new(observed, 0)?,
        Some(Timestamp::new(until, 0)?),
    )?;
    let model = ScriptedModel::new(descriptor.clone(), scenarios)
        .with_runtime_authority(authority.clone())
        .with_context_observation(crate::test_model::context_observation()?);
    Ok((Arc::new(model), descriptor, authority))
}

/// The tool a long turn waits on: the window closes while it runs.
struct Wait(Arc<SettableClock>);

impl ToolExecutor for Wait {
    fn execute(self: Arc<Self>, _: ToolInvocation, _: ToolContext) -> ToolFuture {
        self.0.set(PAST);
        Box::pin(async { ToolOutcome::success_text("waited") })
    }
}

fn registry(clock: &Arc<SettableClock>) -> TestResult<plakous_tools::FrozenToolRegistry> {
    let definition = ToolDefinition::new(
        ToolName::new("wait")?,
        "1.0.0",
        "Wait for a subagent.",
        ToolInputContract::structured(serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        }))?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        ToolEffect::ReadOnly,
    )?;
    let mut registry = ToolRegistryBuilder::default();
    registry.register(ToolRegistration::new(
        RegisteredToolId::new("wait.registration")?,
        ToolExecutorId::new("wait.executor")?,
        plakous_tools::ToolExecutorBindingIdentity::new(1, &[b"wait.executor"])?,
        definition,
        Arc::new(Wait(Arc::clone(clock))),
    ))?;
    Ok(registry.freeze())
}

/// One resolution's retrieval and image port: it answers with its label
/// inside its window and refuses past it, as a real resolution's ports do.
struct Port {
    label: &'static str,
    until: u64,
    clock: Arc<SettableClock>,
}

impl Port {
    fn answer(&self) -> Result<String, RetrievalError> {
        if self.clock.now().seconds() >= self.until {
            return Err(RetrievalError::new(
                RetrievalErrorKind::Unauthorized,
                format!("side request authority is not current ({})", self.label),
            ));
        }
        Ok(self.label.to_owned())
    }
}

impl RetrievalPort for Port {
    fn kinds(&self) -> &[RetrievalKind] {
        &[RetrievalKind::WebSearch]
    }

    fn retrieve(&self, _: RetrievalRequest, _: OperationContext) -> RetrievalFuture {
        let answer = self.answer().map(|text| RetrievalOutcome {
            text,
            ..RetrievalOutcome::default()
        });
        Box::pin(async move { answer })
    }
}

impl ImageGenPort for Port {
    fn max_edit_images(&self) -> usize {
        0
    }

    fn takes_size(&self) -> bool {
        false
    }

    fn generate(&self, _: ImageGenRequest, _: OperationContext) -> ImageGenFuture {
        let answer = self.answer().map(String::into_bytes);
        Box::pin(async move { answer })
    }
}

/// The ports the line holds.
struct LinePorts {
    retrieval: Arc<dyn RetrievalPort>,
    image_gen: Arc<dyn ImageGenPort>,
}

impl LinePorts {
    /// Which resolution served a search and an image now, or the refusal.
    async fn served(&self) -> (String, String) {
        let control = || OperationContext::new(CancellationToken::new());
        let search = self
            .retrieval
            .retrieve(
                RetrievalRequest::WebSearch {
                    query: "rust".to_owned(),
                    allowed_domains: Vec::new(),
                    blocked_domains: Vec::new(),
                    max_uses: 1,
                },
                control(),
            )
            .await
            .map_or_else(|error| error.message().to_owned(), |outcome| outcome.text);
        let image = self
            .image_gen
            .generate(
                ImageGenRequest {
                    prompt: "a line".to_owned(),
                    size: None,
                    edit_from: Vec::new(),
                },
                control(),
            )
            .await
            .map_or_else(
                |error| error.message().to_owned(),
                |bytes| String::from_utf8_lossy(&bytes).into_owned(),
            );
        (search, image)
    }
}

fn served_by(label: &str) -> (String, String) {
    (label.to_owned(), label.to_owned())
}

/// One resolution of the route: the model configured with the line's tools,
/// its window, its catalog binding and its ports, labelled `label`.
fn route(
    (model, descriptor, authority): (
        Arc<ScriptedModel>,
        ResolvedModelDescriptor,
        RuntimeModelAuthority,
    ),
    (label, until): (&'static str, u64),
    binding: RouteBinding,
    tools: &plakous_tools::FrozenToolRegistry,
    clock: &Arc<SettableClock>,
) -> TestResult<WindowedRoute> {
    let port = Arc::new(Port {
        label,
        until,
        clock: Arc::clone(clock),
    });
    let configured = crate::test_model::configured_model(
        model,
        descriptor,
        authority,
        tools.definitions().iter().cloned(),
        LocalDurabilityDisposition::Ephemeral,
        OutputBoundDisposition::Enforced(NonZeroU32::new(128).ok_or("output bound")?),
    )
    .map_err(|error| error.to_string())?;
    Ok(WindowedRoute {
        configured,
        admitted_until: Timestamp::new(until, 0)?,
        binding,
        ports: RoutePorts {
            retrieval: port.clone(),
            image_gen: Some(port),
        },
    })
}

fn binding(selection: &str) -> RouteBinding {
    RouteBinding {
        selection: selection.to_owned(),
        route: "fixture-codex-row".to_owned(),
        tool_mode: Some(NativeToolMode::Direct),
        guidance: None,
    }
}

/// Answers each gateway re-read from a script, counting reads.
struct Gateway {
    answers: Mutex<VecDeque<Result<WindowedRoute, RouteFailure>>>,
    reads: AtomicUsize,
}

impl Gateway {
    fn new(answers: impl IntoIterator<Item = Result<WindowedRoute, RouteFailure>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            reads: AtomicUsize::new(0),
        })
    }

    fn resolve(self: &Arc<Self>) -> Resolve {
        let gateway = Arc::clone(self);
        Box::new(move || -> FreshRoute {
            gateway.reads.fetch_add(1, Ordering::AcqRel);
            let answer = gateway
                .answers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .unwrap_or_else(|| Err(RouteFailure::Resolution("unscripted read".to_owned())));
            Box::pin(async move { answer })
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::Acquire)
    }
}

/// A hosted Codex line's agent on `route`, built as the line builds it: the
/// route's re-resolution installed with its window's end, and the ports
/// the line's tools call.
fn line(
    route: WindowedRoute,
    gateway: &Arc<Gateway>,
    tools: plakous_tools::FrozenToolRegistry,
    clock: Arc<SettableClock>,
    workspace: &tempfile::TempDir,
) -> TestResult<(Agent, LinePorts)> {
    let route = reresolution(NativeProvider::Codex, "codex", route, gateway.resolve());
    let ports = LinePorts {
        retrieval: route.retrieval,
        image_gen: route.image_gen.ok_or("the route has an image port")?,
    };
    let (reresolver, admitted_until) = route.hook;
    let builder = AgentBuilder::new(
        route.configured,
        tools,
        Arc::new(WorkspacePolicy::host(workspace.path(), ".")?),
    )
    .request_policy(AgentRequestPolicy::new(
        GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
        ReasoningPolicy::Disabled,
    ))
    .identity_sources(clock, Arc::new(SystemIdGenerator))
    .model_reresolver(reresolver, admitted_until);
    Ok((builder.build()?, ports))
}

fn clock(at: u64) -> TestResult<Arc<SettableClock>> {
    SettableClock::at(at)
}

/// Back-to-back turns on one line: the first inside the catalog window, the
/// next past it. The next turn reads the catalog again before its first
/// request and runs on the fresh model; the expired one sends nothing more,
/// and the line's search and image ports serve from the fresh resolution
/// once the runtime accepted it.
#[tokio::test]
async fn a_line_past_its_window_resolves_again_before_its_next_turn() -> TestResult {
    let clock = clock(INSIDE)?;
    let tools = registry(&clock)?;
    let current = windowed(1, WINDOW_END, ACCOUNT, vec![answer(1)?])?;
    let fresh = windowed(25, FRESH_END, ACCOUNT, vec![answer(2)?])?;
    let (current_model, fresh_model) = (Arc::clone(&current.0), Arc::clone(&fresh.0));
    let fresh = route(
        fresh,
        ("fresh", FRESH_END),
        binding("login"),
        &tools,
        &clock,
    )?;
    let gateway = Gateway::new([Ok(fresh)]);
    let workspace = tempfile::tempdir()?;
    let first = route(
        current,
        ("first", WINDOW_END),
        binding("login"),
        &tools,
        &clock,
    )?;
    let (agent, ports) = line(first, &gateway, tools, Arc::clone(&clock), &workspace)?;

    let first = agent.prompt("inside the window").await?.result().await?;
    assert!(first.response().is_some(), "{:?}", first.error());
    assert_eq!(gateway.reads(), 0, "inside the window nothing is read");
    assert_eq!(ports.served().await, served_by("first"));

    clock.set(PAST);
    // Until a turn resolves the route again, the ports are the expired
    // resolution's, and refuse.
    let refused = ports.served().await;
    assert!(refused.0.contains("not current (first)"), "{refused:?}");
    let next = agent.prompt("past the window").await?.result().await?;
    assert!(
        next.response().is_some(),
        "the turn past the window failed: {:?}",
        next.error()
    );
    assert_eq!(gateway.reads(), 1);
    assert_eq!(current_model.captured_plans().len(), 1);
    assert_eq!(fresh_model.captured_plans().len(), 1);
    assert_eq!(ports.served().await, served_by("fresh"));
    agent.shutdown().await?;
    Ok(())
}

/// A long turn whose catalog window closes while it waits on a tool: its
/// next round resolves the route again and runs on the fresh model, and the
/// ports follow.
#[tokio::test]
async fn a_running_turn_continues_on_the_fresh_model_when_its_window_closes() -> TestResult {
    let clock = clock(INSIDE)?;
    let tools = registry(&clock)?;
    let current = windowed(1, WINDOW_END, ACCOUNT, vec![tool_call(10)?])?;
    let fresh = windowed(25, FRESH_END, ACCOUNT, vec![answer(20)?])?;
    let (current_model, fresh_model) = (Arc::clone(&current.0), Arc::clone(&fresh.0));
    let fresh = route(
        fresh,
        ("fresh", FRESH_END),
        binding("login"),
        &tools,
        &clock,
    )?;
    let gateway = Gateway::new([Ok(fresh)]);
    let workspace = tempfile::tempdir()?;
    let first = route(
        current,
        ("first", WINDOW_END),
        binding("login"),
        &tools,
        &clock,
    )?;
    let (agent, ports) = line(first, &gateway, tools, Arc::clone(&clock), &workspace)?;

    let result = agent
        .prompt("wait for the subagent")
        .await?
        .result()
        .await?;
    assert!(result.response().is_some(), "{:?}", result.error());
    assert_eq!(gateway.reads(), 1);
    assert_eq!(current_model.captured_plans().len(), 1);
    assert_eq!(fresh_model.captured_plans().len(), 1);
    assert_eq!(ports.served().await, served_by("fresh"));
    agent.shutdown().await?;
    Ok(())
}

/// A fresh resolution on another account or another login, one the runtime
/// refuses, a gateway that reports the login changed, unusable or
/// unreachable: each ends the turn as an unavailable binding with its cause
/// and its remedy, before the expired or the fresh model sends anything,
/// and leaves the line's ports on the expired resolution.
#[tokio::test]
async fn a_changed_or_refused_resolution_ends_the_turn_before_any_request() -> TestResult {
    enum Fresh {
        Account,
        Login,
        /// Its window closed before the runtime checks it.
        Expired,
        Failure(RouteFailure),
    }
    let changed = Some(ModelReresolutionRefusal::BindingChanged);
    let cases = [
        (
            "another account",
            Fresh::Account,
            "fork the session",
            changed.clone(),
        ),
        (
            "another login",
            Fresh::Login,
            "fork the session",
            changed.clone(),
        ),
        (
            "refused by the runtime",
            Fresh::Expired,
            "already outside its admitted window",
            None,
        ),
        (
            "login changed",
            Fresh::Failure(RouteFailure::Changed),
            "fork the session",
            changed,
        ),
        (
            "login unusable",
            Fresh::Failure(RouteFailure::Login("credential is not ready".to_owned())),
            "run `plak-gateway login codex`",
            Some(ModelReresolutionRefusal::CredentialUnavailable {
                account: "codex".to_owned(),
            }),
        ),
        (
            "gateway unreachable",
            Fresh::Failure(RouteFailure::Resolution("relay failed".to_owned())),
            "retry the prompt",
            Some(ModelReresolutionRefusal::ResolutionFailed {
                account: "codex".to_owned(),
            }),
        ),
    ];
    for (case, fresh, remedy, expected) in cases {
        let clock = clock(INSIDE)?;
        let tools = registry(&clock)?;
        let current = windowed(1, WINDOW_END, ACCOUNT, vec![answer(30)?])?;
        let account: &[u8] = match fresh {
            Fresh::Account => b"fixture-other-account",
            _ => ACCOUNT,
        };
        let until = match fresh {
            Fresh::Expired => PAST - 1,
            _ => FRESH_END,
        };
        let other = windowed(25, until, account, vec![answer(31)?])?;
        let (current_model, other_model) = (Arc::clone(&current.0), Arc::clone(&other.0));
        let selection = match fresh {
            Fresh::Login => "new login",
            _ => "login",
        };
        let answer = match fresh {
            Fresh::Failure(failure) => Err(failure),
            _ => Ok(route(
                other,
                ("fresh", until),
                binding(selection),
                &tools,
                &clock,
            )?),
        };
        let gateway = Gateway::new([answer]);
        let workspace = tempfile::tempdir()?;
        let first = route(
            current,
            ("first", WINDOW_END),
            binding("login"),
            &tools,
            &clock,
        )?;
        let (agent, ports) = line(first, &gateway, tools, Arc::clone(&clock), &workspace)?;

        clock.set(PAST);
        let result = agent.prompt("past the window").await?.result().await?;
        let error = result
            .error()
            .ok_or_else(|| format!("{case}: the turn completed"))?;
        assert_eq!(
            error.kind(),
            AgentErrorKind::ExternalBindingUnavailable,
            "{case}"
        );
        assert!(
            error.message().contains(remedy),
            "{case}: {}",
            error.message()
        );
        let refusal = error
            .reresolution_error()
            .and_then(|error| error.refusal())
            .cloned();
        assert_eq!(refusal, expected, "{case}");
        assert_eq!(gateway.reads(), 1, "{case}");
        assert!(current_model.captured_plans().is_empty(), "{case}");
        assert!(other_model.captured_plans().is_empty(), "{case}");
        let served = ports.served().await;
        assert!(
            served.0.contains("not current (first)") && served.1.contains("not current (first)"),
            "{case}: {served:?}"
        );
        agent.shutdown().await?;
    }
    Ok(())
}
