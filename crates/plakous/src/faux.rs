//! A scriptable offline model for tests, examples and embedder demos.
//!
//! [`FauxModel`] is a complete Custom [`LanguageModel`] that answers each
//! dispatched model call with the next scripted [`FauxReply`]. Replies stream
//! through the same structural events a provider emits: text, visible
//! reasoning and tool calls, optionally in small chunks, with optional usage.
//! A reply can also fail with a chosen [`ModelErrorKind`] or park until the
//! turn is cancelled. Every dispatched [`ModelRequest`] is captured for
//! inspection. It needs no credential, network or provider feature.
//!
//! ```no_run
//! # async fn demo(root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use plakous::faux::{self, FauxModel};
//! use plakous::tools::{ToolRegistryBuilder, WorkspacePolicy};
//!
//! let model = FauxModel::new([faux::text("hello from faux")])?;
//! let workspace = Arc::new(WorkspacePolicy::host(root, ".")?);
//! let agent = model
//!     .agent_builder(ToolRegistryBuilder::default().freeze(), workspace)?
//!     .build()?;
//! let result = agent.prompt("hi").await?.result().await?;
//! assert_eq!(result.text().as_deref(), Some("hello from faux"));
//! assert_eq!(model.requests().len(), 1);
//! # Ok(())
//! # }
//! ```
//!
//! A reply whose error kind the runtime retries consumes the next reply on
//! retry, exactly as a provider retry would issue a second request.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use futures_core::Stream;
use plakous_agent::AgentBuilder;
use plakous_model::{
    Actor, BlockCompleted, BlockStart, BlockStarted, CachePolicy, CallId, CancellationFuture,
    Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate, CapacityRule,
    ConfiguredLanguageModel, ConfiguredTool, ContentBlock, ContextAdmissionRequirement,
    ContextContract, ContextEvidenceSource, ConversationItem, CountCertificateKind,
    CountObservation, CredentialSelectionId, Digest, DigestDomain, EntryId, EvidenceFreshness,
    FactProvenance, FactSource, FeatureSupport, FinishDetails, FinishReason, IdGenerator,
    LanguageModel, LocalDurabilityDisposition, MeasurementCertificate, ModelAdapterProfileId,
    ModelError, ModelErrorKind, ModelEvent, ModelFamilyId, ModelId, ModelImplementationIdentity,
    ModelPreparationContext, ModelPreparationError, ModelRequest, ModelResponse, ModelStream,
    NamespaceId, OutputBoundDisposition, OutputLocation, OutputPolicy, ParallelToolDisposition,
    PreparedCacheUse, PreparedCallError, PreparedCallRecord, PreparedModelCall,
    PreparedModelProjection, PreparedTokenProjection, ProcessingTierDisposition, ProtocolId,
    Provenance, ProviderAuthorityClassId, ProviderBehaviorConfiguration, ProviderProfileRevisionId,
    ProviderSemanticEvidence, ProviderStorageDisposition, ReasoningBlock, ReasoningDelta,
    ReasoningEffortDisposition, ReasoningIncludeDisposition, ReasoningSummaryDisposition,
    ReasoningVisibility, ReplayDisposition, ResolvedModelDescriptor, ResponseStarted,
    ResponseStateDisposition, RetentionDisposition, RouteId, RuntimeModelAuthority,
    RuntimeModelAuthorityError, RuntimeModelAuthorityOperation, Support, SystemIdGenerator,
    TextBlock, TextDelta, Timestamp, ToolCallBlock, ToolCallState, ToolCallerDisposition,
    ToolChoice, ToolCorrelation, ToolDefinition, ToolExecutionDisposition, ToolExecutionOwner,
    ToolInputDelta, ToolName, ToolPresentationMode, Usage, UsageUpdate, ValidatedRequestPlan,
};
use plakous_tools::{FrozenToolRegistry, WorkspacePolicy};

use crate::construction::{CustomProviderConfigurationRequest, bind_custom_model_authority};

const PROTOCOL: &str = "faux-protocol";

/// One content block of a scripted reply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FauxBlock(Block);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Block {
    Text(String),
    Thinking(String),
    ToolCall { name: String, arguments: String },
}

/// An assistant text block.
#[must_use]
pub fn text(text: impl Into<String>) -> FauxBlock {
    FauxBlock(Block::Text(text.into()))
}

/// A visible reasoning block.
#[must_use]
pub fn thinking(text: impl Into<String>) -> FauxBlock {
    FauxBlock(Block::Thinking(text.into()))
}

/// A local tool call of the model-visible tool `name` with JSON arguments.
#[must_use]
pub fn tool_call(name: impl Into<String>, arguments: &serde_json::Value) -> FauxBlock {
    tool_call_raw(name, arguments.to_string())
}

/// A local tool call with exactly these raw argument bytes, which need not
/// be valid JSON or satisfy the tool's schema.
#[must_use]
pub fn tool_call_raw(name: impl Into<String>, arguments: impl Into<String>) -> FauxBlock {
    FauxBlock(Block::ToolCall {
        name: name.into(),
        arguments: arguments.into(),
    })
}

/// What one dispatched model call answers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FauxReply(Reply);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Reply {
    Respond {
        blocks: Vec<FauxBlock>,
        usage: Option<Usage>,
        chunk: Option<NonZeroUsize>,
    },
    Fail {
        kind: ModelErrorKind,
        message: String,
    },
    AwaitCancellation,
}

impl FauxReply {
    /// A response of these blocks, in order. It finishes for tool calls when
    /// any block is a tool call, and stops naturally otherwise.
    #[must_use]
    pub fn new(blocks: impl IntoIterator<Item = FauxBlock>) -> Self {
        Self(Reply::Respond {
            blocks: blocks.into_iter().collect(),
            usage: None,
            chunk: None,
        })
    }

    /// A call that fails before any output with this error.
    #[must_use]
    pub fn error(kind: ModelErrorKind, message: impl Into<String>) -> Self {
        Self(Reply::Fail {
            kind,
            message: message.into(),
        })
    }

    /// A call that streams nothing until its turn is cancelled, then fails
    /// as cancelled. [`FauxModel::parked`] resolves once it starts.
    #[must_use]
    pub fn await_cancellation() -> Self {
        Self(Reply::AwaitCancellation)
    }

    /// Reports this cumulative usage before the response completes. Ignored
    /// by error and parked replies.
    #[must_use]
    pub fn usage(mut self, reported: Usage) -> Self {
        if let Reply::Respond { usage, .. } = &mut self.0 {
            *usage = Some(reported);
        }
        self
    }

    /// Streams every block in deltas of at most `bytes` bytes, which may
    /// split a UTF-8 sequence as provider deltas do. Each block otherwise
    /// streams as one delta. Ignored by error and parked replies.
    #[must_use]
    pub fn chunked(mut self, bytes: NonZeroUsize) -> Self {
        if let Reply::Respond { chunk, .. } = &mut self.0 {
            *chunk = Some(bytes);
        }
        self
    }
}

impl From<FauxBlock> for FauxReply {
    fn from(block: FauxBlock) -> Self {
        Self::new([block])
    }
}

/// Why a faux model or its configuration could not be built.
#[derive(Debug)]
pub struct FauxError(Box<dyn std::error::Error + Send + Sync>);

impl fmt::Display for FauxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "faux model construction failed: {}", self.0)
    }
}

impl std::error::Error for FauxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn fail(error: impl std::error::Error + Send + Sync + 'static) -> FauxError {
    FauxError(Box::new(error))
}

impl From<RuntimeModelAuthorityError> for FauxError {
    fn from(error: RuntimeModelAuthorityError) -> Self {
        fail(error)
    }
}

/// A scripted Custom model. Clones share one script and one capture.
#[derive(Clone)]
pub struct FauxModel {
    inner: Arc<Inner>,
    durability: LocalDurabilityDisposition,
}

struct Inner {
    descriptor: ResolvedModelDescriptor,
    authority: RuntimeModelAuthority,
    replies: Mutex<VecDeque<FauxReply>>,
    requests: Mutex<Vec<ModelRequest>>,
    parked: Mutex<Parked>,
}

#[derive(Default)]
struct Parked {
    unclaimed: usize,
    waiters: Vec<Waker>,
}

impl FauxModel {
    /// Builds a model that answers successive calls with `replies`, then
    /// fails each later call as [`ModelErrorKind::ScriptExhausted`].
    ///
    /// The model is ephemeral; see [`FauxModel::durable`] for sessions.
    ///
    /// # Errors
    ///
    /// Returns an error only if the fixed faux descriptor or authority fails
    /// to construct.
    pub fn new<R: Into<FauxReply>>(
        replies: impl IntoIterator<Item = R>,
    ) -> Result<Self, FauxError> {
        let time = Timestamp::new(1, 0).map_err(fail)?;
        let features = [
            Capability::Tools,
            Capability::Continuation,
            Capability::Streaming,
        ]
        .into_iter()
        .map(|capability| {
            (
                capability,
                FeatureSupport::new(
                    Support::Native,
                    CapabilityConstraints::default(),
                    FactProvenance::new(FactSource::TestFixture, time, None),
                ),
            )
        })
        .collect();
        let descriptor = ResolvedModelDescriptor::new_custom(
            ProtocolId::new(PROTOCOL).map_err(fail)?,
            RouteId::new("faux-route").map_err(fail)?,
            ModelId::new("faux-model").map_err(fail)?,
            None,
            Some(ModelFamilyId::new("faux-family").map_err(fail)?),
            ModelAdapterProfileId::new("faux-profile").map_err(fail)?,
            CapabilitySet::new(features, BTreeMap::new()),
        );
        let binding =
            Digest::sha256(DigestDomain::ModelBinding, 1, &[b"plakous-faux"]).map_err(fail)?;
        let (descriptor, authority) =
            bind_custom_model_authority(descriptor, binding, binding, 1, time, None, |class| {
                context_contract(class, binding, time)
            })?;
        Ok(Self {
            inner: Arc::new(Inner {
                descriptor,
                authority,
                replies: Mutex::new(replies.into_iter().map(Into::into).collect()),
                requests: Mutex::new(Vec::new()),
                parked: Mutex::new(Parked::default()),
            }),
            durability: LocalDurabilityDisposition::Ephemeral,
        })
    }

    /// Requires durable checkpoints, as a session-backed agent does.
    #[must_use]
    pub fn durable(mut self) -> Self {
        self.durability = LocalDurabilityDisposition::DurableRequired;
        self
    }

    /// Appends one reply after those already scripted.
    pub fn push(&self, reply: impl Into<FauxReply>) {
        lock(&self.inner.replies).push_back(reply.into());
    }

    /// Returns every dispatched request so far, in dispatch order.
    #[must_use]
    pub fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.inner.requests).clone()
    }

    /// Resolves once a parked reply has started, once per parked call.
    pub async fn parked(&self) {
        poll_fn(|context| {
            let mut parked = lock(&self.inner.parked);
            if parked.unclaimed > 0 {
                parked.unclaimed -= 1;
                return Poll::Ready(());
            }
            parked.waiters.push(context.waker().clone());
            Poll::Pending
        })
        .await;
    }

    /// Returns the resolved descriptor this model is bound to.
    #[must_use]
    pub fn descriptor(&self) -> &ResolvedModelDescriptor {
        &self.inner.descriptor
    }

    /// Compiles this model with exactly `tools` as directly presented local
    /// tools.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration does not compile, such as for
    /// a tool definition the model cannot present.
    pub fn configured(
        &self,
        tools: &[ToolDefinition],
    ) -> Result<ConfiguredLanguageModel, FauxError> {
        let inner = &self.inner;
        let behavior = ProviderBehaviorConfiguration {
            processing_tier: ProcessingTierDisposition::Standard,
            tool_mode: ToolPresentationMode::Direct,
            reasoning_effort: ReasoningEffortDisposition::Disabled,
            reasoning_summary: ReasoningSummaryDisposition::Omit,
            reasoning_include: ReasoningIncludeDisposition::Omit,
            replay: ReplayDisposition::Disabled,
            cache: CachePolicy::Disabled,
            tools: tools
                .iter()
                .cloned()
                .map(|definition| {
                    ConfiguredTool::new(
                        definition,
                        ToolExecutionDisposition::Local,
                        ToolCallerDisposition::DirectOnly,
                    )
                })
                .collect(),
            hosted_tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tools: ParallelToolDisposition::Disabled,
            output: OutputPolicy::default(),
            output_bound: OutputBoundDisposition::NoRequestBound,
            storage: ProviderStorageDisposition::OmittedRouteContract,
            retention: RetentionDisposition::RouteContract {
                profile: inner.descriptor.profile().clone(),
                revision: ProviderProfileRevisionId::new("faux-retention-v1").map_err(fail)?,
            },
            response_state: ResponseStateDisposition::Stateless,
            context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
            local_durability: self.durability,
        };
        let configuration = CustomProviderConfigurationRequest {
            descriptor: &inner.descriptor,
            authority: &inner.authority,
            behavior,
            integration_revision: ProviderProfileRevisionId::new("faux-route-v1").map_err(fail)?,
            auth_profile: ModelAdapterProfileId::new("faux.auth").map_err(fail)?,
            auth_revision: ProviderProfileRevisionId::new("faux-auth-v1").map_err(fail)?,
            authority_class: ProviderAuthorityClassId::new("faux-scripted").map_err(fail)?,
            credential_selection: CredentialSelectionId::new("faux-credential").map_err(fail)?,
            implementation: ModelImplementationIdentity::custom(
                NamespaceId::new("plakous.faux").map_err(fail)?,
                1,
                NamespaceId::new("plakous.faux.embedder").map_err(fail)?,
            )
            .map_err(fail)?,
            semantic_evidence: ProviderSemanticEvidence::new(1, b"faux-semantics-v1".to_vec())
                .map_err(fail)?,
            family_policy_schema_revision: 1,
            family_policy_compiler_revision: 1,
            family_policy_dialect_revision: 1,
            family_policy_bytes: b"faux-family-policy-v1".to_vec(),
        }
        .compile()
        .map_err(fail)?;
        ConfiguredLanguageModel::custom(
            Arc::clone(inner) as Arc<dyn LanguageModel>,
            configuration,
            inner.authority.clone(),
        )
        .map_err(fail)
    }

    /// Starts an agent over this model, presenting every tool in `registry`.
    ///
    /// # Errors
    ///
    /// Returns an error when [`FauxModel::configured`] does.
    pub fn agent_builder(
        &self,
        registry: FrozenToolRegistry,
        workspace: Arc<WorkspacePolicy>,
    ) -> Result<AgentBuilder, FauxError> {
        let configured = self.configured(registry.definitions())?;
        Ok(AgentBuilder::new(configured, registry, workspace))
    }
}

impl fmt::Debug for FauxModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FauxModel")
            .field("remaining_replies", &lock(&self.inner.replies).len())
            .field("requests", &lock(&self.inner.requests).len())
            .field("durability", &self.durability)
            .finish_non_exhaustive()
    }
}

fn context_contract(
    class: Digest,
    binding: Digest,
    time: Timestamp,
) -> Result<ContextContract, FauxError> {
    let freshness = EvidenceFreshness::new(time, None).map_err(fail)?;
    ContextContract::new(
        ProtocolId::new(PROTOCOL).map_err(fail)?,
        "faux-accounting-v1",
        "faux-projection-v1",
        "faux-reservation-v1",
        CapacityCertificate::custom_envelope(
            "faux-capacity",
            "v1",
            CapacityRule::ProviderReservedInput {
                reported_context_window: None,
                maximum_projected_input: 1_000_000,
                auto_compact_input: None,
            },
            class,
            freshness,
            binding,
            "v1",
        )
        .map_err(fail)?,
        vec![
            MeasurementCertificate::new(
                "faux-counter",
                "v1",
                "wire-bytes",
                "v1",
                ContextEvidenceSource::CallerDeclaration,
                CountCertificateKind::CustomEnvelopeUpperBound {
                    declaration: binding,
                },
                Some(class),
                freshness,
            )
            .map_err(fail)?,
        ],
    )
    .map_err(fail)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn signal_parked(&self) {
        let waiters = {
            let mut parked = lock(&self.parked);
            parked.unclaimed += 1;
            std::mem::take(&mut parked.waiters)
        };
        for waiter in waiters {
            waiter.wake();
        }
    }
}

impl LanguageModel for Inner {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move {
            self.authority.validate(&self.descriptor, checked_at)?;
            Ok(self.authority.clone())
        })
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        self.descriptor.validate_plan_binding(&plan)?;
        context
            .authority()
            .validate(&self.descriptor, context.prepared_at())?;
        if !self.authority.same_selected_authority(context.authority()) {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        let wire = plan.request().canonical_bytes();
        let size = wire.len() as u64;
        let digest =
            Digest::sha256(DigestDomain::Blob, 1, &[wire]).map_err(PreparedCallError::from)?;
        let observation = CountObservation::new("faux-counter", "v1", size)
            .map_err(|_| PreparedCallError::InvalidLabel)?;
        let projection = PreparedModelProjection::new(
            &self.descriptor,
            &plan,
            &context,
            self.descriptor.protocol().clone(),
            "faux-lowering-v1",
            "faux-projection-v1",
            "faux-accounting-v1",
            digest,
            size,
            PreparedTokenProjection::new(digest, size, Some(observation))?,
            PreparedCacheUse::None,
            None,
        )?;
        let record =
            PreparedCallRecord::for_prepared(&self.descriptor, &plan, projection, &context)?;
        let now = context.prepared_at();
        Ok(PreparedModelCall::new(record, move |call_context| {
            Box::pin(async move {
                lock(&self.requests).push(plan.request().clone());
                let reply = lock(&self.replies).pop_front();
                match reply.map(|reply| reply.0) {
                    None => Err(ModelError::new(
                        ModelErrorKind::ScriptExhausted,
                        "faux model has no scripted reply left",
                    )),
                    Some(Reply::Fail { kind, message }) => Err(ModelError::new(kind, message)),
                    Some(Reply::AwaitCancellation) => {
                        self.signal_parked();
                        Ok(Box::pin(FauxStream {
                            events: VecDeque::new(),
                            park: Some(call_context.cancellation().cancelled()),
                        }) as ModelStream)
                    }
                    Some(Reply::Respond {
                        blocks,
                        usage,
                        chunk,
                    }) => Ok(Box::pin(FauxStream {
                        events: respond(&blocks, usage, chunk, plan.digest(), now)?,
                        park: None,
                    }) as ModelStream),
                }
            })
        }))
    }
}

fn invalid_event(error: impl fmt::Display) -> ModelError {
    ModelError::new(ModelErrorKind::InvalidEvent, error.to_string())
}

/// The complete event sequence of one scripted response.
fn respond(
    blocks: &[FauxBlock],
    usage: Option<Usage>,
    chunk: Option<NonZeroUsize>,
    plan: Digest,
    now: Timestamp,
) -> Result<VecDeque<Result<ModelEvent, ModelError>>, ModelError> {
    let item_id = EntryId::try_from(SystemIdGenerator.next_uuid(now).map_err(invalid_event)?)
        .map_err(invalid_event)?;
    let mut events = vec![ModelEvent::ResponseStarted(ResponseStarted::new(
        None, plan,
    ))];
    let mut content = Vec::with_capacity(blocks.len());
    let mut finish = FinishReason::Stop;
    for (index, FauxBlock(block)) in blocks.iter().enumerate() {
        let location = OutputLocation::new(0, u32::try_from(index).map_err(invalid_event)?);
        let (start, bytes, complete) = match block {
            Block::Text(text) => (
                BlockStart::Text { phase: None },
                text.as_bytes(),
                ContentBlock::Text(TextBlock::new(text.as_str(), None).map_err(invalid_event)?),
            ),
            Block::Thinking(text) => (
                BlockStart::Reasoning {
                    visibility: ReasoningVisibility::Visible,
                    replay: None,
                },
                text.as_bytes(),
                ContentBlock::Reasoning(
                    ReasoningBlock::new(ReasoningVisibility::Visible, Some(text.clone()), None)
                        .map_err(invalid_event)?,
                ),
            ),
            Block::ToolCall { name, arguments } => {
                finish = FinishReason::ToolCalls;
                let call_id =
                    CallId::try_from(SystemIdGenerator.next_uuid(now).map_err(invalid_event)?)
                        .map_err(invalid_event)?;
                let tool = ToolName::new(name.as_str()).map_err(invalid_event)?;
                (
                    BlockStart::ToolCall {
                        call_id,
                        tool: tool.clone(),
                        owner: ToolExecutionOwner::Local,
                        state: ToolCallState::Requested,
                        correlation: ToolCorrelation::default(),
                    },
                    arguments.as_bytes(),
                    ContentBlock::ToolCall(
                        ToolCallBlock::new(
                            call_id,
                            tool,
                            ToolExecutionOwner::Local,
                            ToolCallState::Requested,
                            ToolCorrelation::default(),
                            arguments.as_str(),
                        )
                        .map_err(invalid_event)?,
                    ),
                )
            }
        };
        events.push(ModelEvent::BlockStarted(BlockStarted::new(
            item_id, location, start,
        )));
        let size = chunk.map_or(bytes.len().max(1), NonZeroUsize::get);
        for delta in bytes.chunks(size) {
            events.push(match block {
                Block::Text(_) => ModelEvent::TextDelta(TextDelta::new(location, delta)),
                Block::Thinking(_) => {
                    ModelEvent::ReasoningDelta(ReasoningDelta::new(location, delta))
                }
                Block::ToolCall { .. } => {
                    ModelEvent::ToolInputDelta(ToolInputDelta::new(location, delta))
                }
            });
        }
        events.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
        content.push(complete);
    }
    if let Some(usage) = usage {
        events.push(ModelEvent::Usage(UsageUpdate::new(usage)));
    }
    let output = if content.is_empty() {
        Vec::new()
    } else {
        vec![
            ConversationItem::new(item_id, Actor::Assistant, content, Provenance::ModelOutput)
                .map_err(invalid_event)?,
        ]
    };
    events.push(ModelEvent::ResponseCompleted(ModelResponse::new(
        output,
        FinishDetails::new(finish, None),
        usage,
        None,
        plan,
    )));
    Ok(events.into_iter().map(Ok).collect())
}

/// Replays scripted events, or parks until cancellation.
struct FauxStream {
    events: VecDeque<Result<ModelEvent, ModelError>>,
    park: Option<CancellationFuture>,
}

impl Stream for FauxStream {
    type Item = Result<ModelEvent, ModelError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(park) = self.park.as_mut() {
            if Pin::new(park).poll(context).is_pending() {
                return Poll::Pending;
            }
            self.park = None;
            return Poll::Ready(Some(Err(ModelError::cancelled())));
        }
        Poll::Ready(self.events.pop_front())
    }
}

#[cfg(test)]
#[path = "faux/tests.rs"]
mod tests;
