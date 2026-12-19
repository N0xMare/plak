//! Shared private construction and turn storage for the single-owner runtime.

use crate::input::UserInput;
use crate::runtime::checkpoint::owner::{CheckpointReader, DurableBranchFacts, PreparedCheckpoint};
use crate::runtime::continuation::AwaitEffectDecisionV1;
use crate::runtime::terminal::DurableTerminalResultRecord;
use crate::state::{TurnMachine, TurnTransition};
use crate::tool_runtime::{PendingEffectDecision, ToolRuntime, ToolRuntimeConfig, ToolScheduler};
use crate::{
    ActorCommandEffect, ActorControl, AgentError, AgentErrorKind, CheckpointId, CommandAck,
    CommandId, DriverState, EffectDecisionRef, EventHub, EventPipeline, ResolvedHarnessPlan,
    SubscriptionLimits, TelemetryContext, TelemetryEmitter, TurnControl, TurnEvents, TurnUsage,
};
pub use config::AgentRequestPolicy;
pub use config::RUNTIME_EXECUTOR_STACK_BYTES;
pub use driver::OPERATION_BUDGET_WRAP_UP_NOTE;
pub(crate) use driver::{last_operator_input_unix_ms, paid_fold_failed_since_last_round};
pub(crate) use observation::{
    history_tool_call_observation, history_tool_result_observation_with_subject,
};
use plakous_model::{
    BranchId, CancellationToken, CanonicalHistory, Clock, CompiledProviderConfiguration,
    ContentBlock, ContextCapacityFailure, ConversationView, Digest, DriverInstanceId, IdGenerator,
    InstructionBlock, LanguageModel, ModelErrorTarget, ModelResponse, RunId, RuntimeModelAuthority,
    SessionId, StableRequestPrefix, ToolResultBlock, TurnId,
};
use plakous_tools::{
    FrozenToolRegistry, ProjectionCandidateAdmission, ToolExecutorBindings, ToolExposureMap,
    ToolInvocation, ToolPolicy, ToolProjectionMap, ToolProjectionReceiptV2, WorkspacePolicy,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

pub use durable::DurableSessionAddress;

/// Scope of a live credential wait; never persisted or dispatch authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialWait {
    /// An admitted root remains running.
    Turn(TurnId),
    /// A session workflow is waiting without an admitted root turn.
    SessionWorkflow,
}

pub use durable::DurableEffectEvidenceRecoveryOutcome;
pub use durable::DurableEffectEvidenceRecoveryRequest;
pub use durable::{DurableOpenVerification, DurableRuntimeOpen};

pub use config::AgentConfig;

mod checkpoint;
mod durable;
pub(crate) use durable::session::validate_seed_replay;
pub(crate) mod feed_views;

pub use durable::DurableSessionRuntime;
pub(crate) use durable::turn_recovery::recovery_verdict_refuses;
pub use durable::turn_recovery::{CheckpointRecoveryVerdict, checkpoint_recovery_verdict};

mod build;
pub use build::compile_explicit_runtime_profile;
pub(crate) use build::stored_job_config;

mod admission;

mod continuation;

mod observation;

mod config;

mod control;

mod context;

mod terminal;
pub use terminal::checkpoint_closes_on_reopen;
#[cfg(test)]
pub(crate) use terminal::checkpoint_recovers_an_abandoned_turn;
#[cfg(test)]
pub(crate) use terminal::checkpoint_retained_history;
pub(crate) use terminal::history_prunable_at;
pub(crate) use terminal::valid_terminal_enrichment;

mod agent;
pub use agent::{close_admission, line_owner, shutdown_for_transfer};
pub(crate) mod operation_record;

mod cleanup;

mod compaction;

mod driver;
mod prompts;
mod request_slots;
mod reresolution;
pub use request_slots::RequestSlots;
mod round_classification;
pub use reresolution::{
    ModelReresolutionError, ModelReresolutionOperation, ModelReresolutionRefusal, ModelReresolver,
    ReresolvedModel,
};
/// Default deadline for one session-store call made by the durable runtime, including the
/// shutdown receipt a session release commits. Hosts size their release timeouts from it.
pub const DEFAULT_STORE_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_STORE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StoreTimeouts {
    operation: Duration,
    cleanup: Duration,
}

/// Validated low-level durable branch handoff consumed by the private driver.
///
pub(crate) struct DurableRuntimeBootstrap {
    checkpoint: Arc<DriverState>,
    branch: DurableBranchFacts,
    admission: crate::RevalidationFact,
    /// Unconsumed job terminals the previous owner recorded for this head;
    /// its first commit folds and consumes them.
    line_terminals: Vec<crate::manifest::LineJobTerminal>,
    /// A reopen verification that never owns the branch: it attaches to no
    /// job host, so a live owner's process service is never touched.
    inspection: bool,
}

/// Builder for one independently owned agent actor.
pub struct AgentBuilder {
    initial_named_state: crate::manifest::NamedState,
    /// Provenance recorded for a new line.
    line_origin: crate::session::LineOrigin,
    model: Arc<dyn LanguageModel>,
    provider_configuration: Arc<CompiledProviderConfiguration>,
    initial_model_authority: RuntimeModelAuthority,
    tools: FrozenToolRegistry,
    tool_projection: Option<ToolProjectionMap>,
    projection_admission: Option<Arc<dyn ProjectionCandidateAdmission>>,
    tool_bindings: ToolExecutorBindings,
    workspace: Arc<WorkspacePolicy>,
    host_process_options: plakous_tools::HostProcessOptions,
    job_config: plakous_tools::JobConfig,
    job_counter_seed: u32,
    job_host: Option<Arc<dyn plakous_tools::JobHost>>,
    image_normalizer: Option<Arc<dyn plakous_tools::ImageNormalizer>>,
    tool_result_images: bool,
    config: AgentConfig,
    request_policy: AgentRequestPolicy,
    instructions: Vec<InstructionBlock>,
    harness_plan: Option<ResolvedHarnessPlan>,
    /// The host's runtime; `None` is the Tokio runtime current at build.
    runtime: Option<crate::executor::Executor>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    event_ids: Arc<dyn IdGenerator>,
    policy: Arc<dyn ToolPolicy>,
    telemetry: Arc<TelemetryEmitter>,
    /// Optional process-local scheduler override (multi-session isolation).
    /// When `None`, [`ToolRuntime::new`] uses the process-wide default scheduler.
    tool_scheduler: Option<(ToolScheduler, ToolRuntimeConfig)>,
    post_compaction_note: Option<PostCompactionNote>,
    compaction_trigger_percent: Option<CompactionTriggerPolicy>,
    /// What a durable reopen does with a turn waiting at an effect decision.
    decision_barrier: durable::turn_recovery::DecisionBarrier,
    recovery_interrupt: CancellationToken,
    model_reresolver: Option<(Arc<dyn ModelReresolver>, plakous_model::Timestamp)>,
    request_slots: Option<RequestSlots>,
    /// The runner the run's environment executes on, when it is not the
    /// local runner, selected explicitly per node.
    runner_backend: Option<Arc<plakous_tools::internal::runner::RunnerBackend>>,
    runner_runtime: Option<tokio::runtime::Handle>,
    /// Test-only stand-in for a local daemon or paired runner. Production
    /// never sets it. Transfer still requires a job host.
    retain_jobs_for_test: bool,
}

/// A live host override read on the blocking executor at each compaction fence.
/// Returning `None` uses the route default.
pub type CompactionTriggerPolicy = Arc<dyn Fn() -> Option<u8> + Send + Sync>;

/// Derives a note to append after a committed compaction from its source and
/// its successor. `None` means the successor needs no note.
pub(crate) type PostCompactionNote =
    Arc<dyn Fn(&CanonicalHistory, &CanonicalHistory) -> Option<String> + Send + Sync>;

#[derive(Clone)]
enum ToolPresentation {
    V1(ToolExposureMap),
    V2(Arc<ToolProjectionMap>),
}

struct PreparedToolInvocation {
    invocation: ToolInvocation,
    projection_receipt: Option<ToolProjectionReceiptV2>,
}

struct PreparedAgent {
    daemon_processes: bool,
    job_sessions: plakous_tools::JoinedProcessSessions,
    /// A reopen's job rows, restored once the runner's jobs are read.
    job_restore: Option<build::JobRestore>,
    job_host: Option<Arc<dyn plakous_tools::JobHost>>,
    job_owner: plakous_tools::JobOwner,
    model: Arc<dyn LanguageModel>,
    provider_configuration: Arc<CompiledProviderConfiguration>,
    model_error_target: ModelErrorTarget,
    tools: ToolRuntime,
    tool_presentation: ToolPresentation,
    config: AgentConfig,
    stable_request_prefix: StableRequestPrefix,
    harness_plan: ResolvedHarnessPlan,
    executor: crate::executor::Executor,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    agent_id: DriverInstanceId,
    session_id: SessionId,
    branch_id: BranchId,
    run_id: RunId,
    authority: PreparedCheckpoint,
    initial_command_ledger: BTreeMap<CommandId, CommandLedgerEntry>,
    next_command_sequence: u64,
    next_operation_sequence: u64,
    events: EventHub,
    event_limits: SubscriptionLimits,
    /// A reopen that derived a different output bound than the session carried.
    output_bound_rederived: Option<crate::manifest::OutputBoundRederived>,
    /// A reopen that closed a turn a lost process left with an unfinished request.
    abandoned_turn: Option<AbandonedTurnReport>,
    telemetry: Arc<TelemetryEmitter>,
    telemetry_context: TelemetryContext,
    restored: Option<RestoredStartup>,
    post_compaction_note: Option<PostCompactionNote>,
    compaction_trigger_percent: Option<CompactionTriggerPolicy>,
    decision_barrier: durable::turn_recovery::DecisionBarrier,
    recovery_interrupt: CancellationToken,
    model_rebind: Option<reresolution::ModelRebind>,
    request_slots: Option<RequestSlots>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum JobReleaseMode {
    #[default]
    Pending,
    Transfer,
    Terminal,
    Abandon,
}

type JobStopCompletion = watch::Receiver<Option<Result<(), AgentError>>>;

enum JobStopState {
    Idle,
    Stopping(JobStopCompletion),
}

impl JobStopState {
    fn completion(&self) -> Option<JobStopCompletion> {
        match self {
            Self::Idle => None,
            Self::Stopping(receiver) => Some(receiver.clone()),
        }
    }
}

struct AgentInner {
    #[cfg(test)]
    provider_dispatch_gate: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    exit_probe: Arc<driver::exit_probe::ExitProbe>,
    credential_wait: Arc<Mutex<Option<CredentialWait>>>,
    job_stop: Arc<Mutex<JobStopState>>,
    executor: crate::executor::Executor,
    job_sessions: plakous_tools::JoinedProcessSessions,
    /// Whether a host-owned `JobHost` holds the process service, so a
    /// transfer release can leave running jobs for the next owner.
    has_job_host: bool,
    job_release_mode: Arc<Mutex<JobReleaseMode>>,
    agent_id: DriverInstanceId,
    session_id: SessionId,
    branch_id: BranchId,
    harness_plan: ResolvedHarnessPlan,
    stable_request_prefix: StableRequestPrefix,
    controls: mpsc::Sender<ActorControl>,
    shutdown: CancellationToken,
    completion: watch::Receiver<Option<Result<(), AgentError>>>,
    accepting: Arc<AtomicBool>,
    events: EventHub,
    authority: CheckpointReader,
    known_turns: Arc<Mutex<BTreeMap<TurnId, Weak<TurnShared>>>>,
    command_nonce: Arc<AtomicU64>,
    telemetry: Arc<TelemetryEmitter>,
    recovered_turn: Option<RecoveredTurnHandle>,
    abandoned_turn: Option<AbandonedTurnReport>,
    #[cfg(test)]
    driver_abort: crate::executor::JoinHandle<()>,
    /// Whether the driver drew a digest salt and measured the request footprint.
    #[cfg(test)]
    measurement_state: (bool, bool),
    /// The line head the agent's tool environment names.
    line_owner: Option<plakous_tools::LineOwner>,
}

/// Cheap cloneable capability for one private agent actor.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

/// Non-owning agent capability.
#[derive(Clone, Debug)]
pub struct WeakAgent {
    inner: Weak<AgentInner>,
}

/// One admitted logical turn with independent result, event, and control views.
#[allow(
    clippy::struct_field_names,
    reason = "the explicit turn_id field distinguishes identity from the turn capability"
)]
/// Acknowledged start-command submission; duplicates never create a turn.
pub struct TurnSubmission {
    acknowledgement: CommandAck,
    turn: Option<Turn>,
    result: Option<TurnResultHandle>,
}

/// One admitted logical turn.
#[allow(
    clippy::struct_field_names,
    reason = "turn_id explicitly distinguishes identity from the owned turn capability"
)]
pub struct Turn {
    turn_id: TurnId,
    result: TurnResultHandle,
    events: EventHub,
    event_limits: SubscriptionLimits,
    initial_events: Option<TurnEvents>,
    control: TurnControl,
}

/// Opaque authority for one original turn restored at an exact decision barrier.
#[derive(Clone)]
pub struct RecoveredTurnHandle {
    turn_id: TurnId,
    decision: Option<EffectDecisionRef>,
    result: TurnResultHandle,
    control: TurnControl,
    turn: Arc<Mutex<Option<Turn>>>,
}

/// Cloneable bounded observer for one authoritative terminal turn result.
#[derive(Clone)]
pub struct TurnResultHandle {
    turn_id: TurnId,
    result: watch::Receiver<Option<Arc<TurnResult>>>,
    terminal_failure: watch::Receiver<Option<AgentError>>,
}

/// Complete committed result of one logical turn.
#[derive(Clone)]
pub struct TurnResult {
    context_overflow_remedy: Option<ContextOverflowRemedy>,
    turn_id: TurnId,
    outcome: TurnResultOutcome,
    recovery_operation: Option<TurnRecoveryOperationId>,
    checkpoint: Arc<DriverState>,
    conversation: ConversationView,
    usage: TurnUsage,
    feed_seq: Option<crate::feed::FeedSeq>,
}

/// Exact terminal source and typed disposition for an in-turn capacity failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TurnContextCapacity {
    source_checkpoint: CheckpointId,
    failure: ContextCapacityFailure,
}

/// What a host can offer after a turn failed because its input did not fit the
/// model's context window or protected replay was incompatible. Product wording stays with the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ContextOverflowRemedy {
    /// The turn's own prompt did not fit and was withheld: canonical history
    /// holds a note in its place, the session admits the next prompt
    /// unchanged, and the message can be sent again smaller.
    ResendShorter,
    /// An explicit compaction may make room before the next prompt.
    Compact,
    /// Capacity or incompatible protected history requires clearing context or
    /// forking from a usable checkpoint; compaction is not an admitted remedy.
    ClearOrFork,
}

/// What a newly opened owner closed when it found an unfinished turn.
///
/// Carries the operations it abandoned so the face can name them. Its presence
/// is the fact worth reporting: the session is back, the turn was interrupted,
/// and any uncertain operations are closed without replay. Completed tool
/// results retain their evidence.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct AbandonedTurnReport {
    model_round_completed: bool,
    tool_round_completed: bool,
    operations: Vec<u64>,
    effects: Vec<u64>,
    uncommitted_tool_calls: Vec<(plakous_model::CallId, plakous_model::ToolName)>,
    claim: AbandonedTurnClaim,
    cause: AbandonmentCause,
}

/// The one thing an abandonment tells whoever reads the session next.
///
/// Exactly one is true of a cut, and the strongest applicable one is reported:
/// a running tool outranks an unobserved model request, which outranks an
/// unapplied compaction. A completed tool round interrupted before the next
/// request is distinct from a turn whose work never started. Saying
/// the wrong one is worse than saying nothing: a workspace warning over a
/// command that provably never started teaches an operator to ignore the
/// warning, and a billing warning over a turn that never reached a provider is
/// simply false.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[non_exhaustive]
pub enum AbandonedTurnClaim {
    /// A tool, process or Code Cell was running. It may have changed the
    /// workspace, and its result was never observed.
    RunningTool,
    /// A model request whose outcome nobody observed. It may have been billed.
    ModelRequest,
    /// A compaction was in flight. It was not applied; it may have been billed.
    CompactionNotApplied,
    /// The harness was asked for a tool that exact evidence proves never started.
    ///
    /// Earlier rounds may already be in the history. The note covers only the
    /// last round.
    NothingStarted,
    /// The tool round completed, but the host was lost before preparing the
    /// next model request. Completed tool results remain in history.
    ToolRoundCompleted,
}

impl AbandonedTurnClaim {
    /// The stable lower-case name faces and logs print.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunningTool => "running_tool",
            Self::ModelRequest => "model_request",
            Self::CompactionNotApplied => "compaction_not_applied",
            Self::NothingStarted => "nothing_started",
            Self::ToolRoundCompleted => "tool_round_completed",
        }
    }
}

/// How the turn came to be unfinished.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[non_exhaustive]
pub enum AbandonmentCause {
    /// The process that owned the turn was lost before it finished: a crash,
    /// a signal, a machine that stopped. No terminal result was delivered.
    ProcessLost,
    /// A live owner ended the turn as recovery-required because one outcome
    /// became uncertain. That result was already delivered; abandoning the
    /// turn delivers no second one.
    Interrupted,
}

impl AbandonmentCause {
    /// The stable lower-case name faces and logs print.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProcessLost => "process_lost",
            Self::Interrupted => "interrupted",
        }
    }
}

impl AbandonedTurnReport {
    pub(crate) const fn new(
        operations: Vec<u64>,
        effects: Vec<u64>,
        uncommitted_tool_calls: Vec<(plakous_model::CallId, plakous_model::ToolName)>,
        claim: AbandonedTurnClaim,
        cause: AbandonmentCause,
    ) -> Self {
        Self {
            model_round_completed: false,
            tool_round_completed: false,
            operations,
            effects,
            uncommitted_tool_calls,
            claim,
            cause,
        }
    }

    pub(crate) const fn with_completed_tool_round(mut self, completed: bool) -> Self {
        self.tool_round_completed = completed;
        self
    }

    pub(crate) const fn with_completed_model_round(mut self, completed: bool) -> Self {
        self.model_round_completed = completed;
        self
    }

    /// The closure selected a finalized text-only model boundary, not a tool round.
    #[must_use]
    pub const fn model_round_completed(&self) -> bool {
        self.model_round_completed
    }

    /// The last tool round was fully finalized, and no next model request was
    /// prepared. A process it started may still have an unknown outcome.
    #[must_use]
    pub const fn tool_round_completed(&self) -> bool {
        self.tool_round_completed
    }

    /// The operations this abandonment closed.
    #[must_use]
    pub fn operations(&self) -> &[u64] {
        &self.operations
    }

    /// Of those, the tools, processes and Code Cells that may have run.
    ///
    /// These are the ones that may have *done* something. A lost model request
    /// may have cost money; a lost tool may have written a file or started a
    /// process, and nothing afterwards can find out which.
    #[must_use]
    pub fn effects(&self) -> &[u64] {
        &self.effects
    }

    /// Call identities whose semantic exchange was left uncommitted by abandonment.
    /// Includes completed invocations and nested local-composition calls, but
    /// no arguments or payloads, so hosts can reconcile their own durable effects.
    #[must_use]
    pub fn uncommitted_tool_calls(&self) -> &[(plakous_model::CallId, plakous_model::ToolName)] {
        &self.uncommitted_tool_calls
    }

    /// The one claim the abandonment note makes.
    #[must_use]
    pub const fn claim(&self) -> AbandonedTurnClaim {
        self.claim
    }

    /// Whether the turn was cut by a lost process or fenced inside a live one.
    #[must_use]
    pub const fn cause(&self) -> AbandonmentCause {
        self.cause
    }

    /// Whether exact evidence proves the harness-requested tool never started.
    #[must_use]
    pub const fn nothing_started(&self) -> bool {
        matches!(self.claim, AbandonedTurnClaim::NothingStarted)
    }
}

/// Closed terminal authority for one admitted root turn.
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "the authoritative completed aggregate remains inline and immutable"
)]
pub enum TurnResultOutcome {
    /// The turn committed a complete provider response.
    Completed(ModelResponse),
    /// The turn stopped through joined cancellation.
    Cancelled(AgentError),
    /// The turn failed without an unresolved external outcome.
    Failed(AgentError),
    /// The turn has an exact unresolved external outcome which forbids replay.
    RecoveryRequired(AgentError),
}

struct PreparedPromptCommand {
    instruction: bool,
    command_id: CommandId,
    turn_id: TurnId,
    input: UserInput,
    follow_up: bool,
    admitted_at: crate::executor::Instant,
    cancellation: CancellationToken,
    shared: Arc<TurnShared>,
}

#[derive(Clone)]
pub(crate) struct PromptCommand {
    instruction: bool,
    // Fixed at admission (or restored from the continuation root): a config
    // change applies to the next turn, never to one already running.
    max_model_rounds: usize,
    command_id: CommandId,
    turn_id: TurnId,
    /// Empty for a turn restored from a continuation, whose input is already in history.
    input: UserInput,
    follow_up: bool,
    operation_id: OperationId,
    binding: Digest,
    admitted_at: crate::executor::Instant,
    cancellation: CancellationToken,
    shared: Arc<TurnShared>,
}

#[derive(Clone, Copy)]
enum TurnTerminalOutcome {
    Completed,
    Failed(AgentErrorKind),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnSettlement {
    Pending,
    Terminalized,
}

enum TerminalProposal {
    Completed(Box<TurnResult>),
    Cancelled(Box<AgentError>),
    Failed(Box<AgentError>),
    RecoveryRequired(Box<AgentError>),
}

#[derive(Clone, Copy)]
struct TerminalTransitionPlan {
    transitions: [TurnTransition; 2],
    len: usize,
}

struct PreparedTerminalLifecycle {
    lifecycle: TurnMachine,
}

/// A turn's abandonment as its live cancel observed it.
#[derive(Debug, Default)]
pub(crate) struct LiveAbandonment {
    /// Set by [`crate::TurnControl::abandon`] with the id of the cancel it
    /// submits; the first wins.
    cause: Option<(CommandId, AbandonmentCause)>,
    /// The report and the history note the cancelled terminal carries.
    recorded: Option<(AbandonedTurnReport, String)>,
    /// Why the report could not be built; the turn was cancelled anyway.
    failure: Option<AgentError>,
}

pub(crate) struct TurnShared {
    pub(crate) storage_pause: checkpoint::storage_pause::StoragePause,
    turn_id: TurnId,
    lifecycle: Mutex<TurnMachine>,
    settlement: watch::Sender<TurnSettlement>,
    cancellation: CancellationToken,
    /// Why this turn is abandoned rather than cancelled by the operator, and
    /// what its cancelled terminal records. A plain cancel leaves it empty.
    abandonment: Mutex<LiveAbandonment>,
    result: watch::Sender<Option<Arc<TurnResult>>>,
    terminal_failure: watch::Sender<Option<AgentError>>,
    events: EventPipeline,
    usage: Mutex<TurnUsage>,
    telemetry: Option<TurnTelemetry>,
    #[cfg(test)]
    terminal_fault: AtomicU64,
    #[cfg(test)]
    published_results: AtomicU64,
}

struct TurnTelemetry {
    emitter: Arc<TelemetryEmitter>,
    context: TelemetryContext,
    clock: Arc<dyn Clock>,
    shutdown: CancellationToken,
    started: Mutex<Option<crate::executor::Instant>>,
    compartments: Mutex<TurnTelemetryCompartments>,
}

impl TurnShared {
    /// The shared state of one admitted turn in `machine`'s phase, and the
    /// handle its caller reads the result through.
    fn admitted(
        turn_id: TurnId,
        machine: TurnMachine,
        usage: TurnUsage,
        events: EventPipeline,
        storage_pause: checkpoint::storage_pause::StoragePause,
        telemetry: Option<TurnTelemetry>,
    ) -> (Arc<Self>, TurnResultHandle) {
        let (result, result_receiver) = watch::channel(None);
        let (terminal_failure, terminal_failure_receiver) = watch::channel(None);
        let shared = Arc::new(Self {
            storage_pause,
            turn_id,
            lifecycle: Mutex::new(machine),
            settlement: watch::channel(TurnSettlement::Pending).0,
            cancellation: CancellationToken::new(),
            abandonment: Mutex::default(),
            result,
            terminal_failure,
            events,
            usage: Mutex::new(usage),
            telemetry,
            #[cfg(test)]
            terminal_fault: AtomicU64::new(0),
            #[cfg(test)]
            published_results: AtomicU64::new(0),
        });
        let handle = TurnResultHandle {
            turn_id,
            result: result_receiver,
            terminal_failure: terminal_failure_receiver,
        };
        (shared, handle)
    }
}

impl TurnTelemetry {
    fn new(
        emitter: Arc<TelemetryEmitter>,
        context: TelemetryContext,
        clock: Arc<dyn Clock>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            emitter,
            context,
            clock,
            shutdown,
            started: Mutex::new(None),
            compartments: Mutex::new(TurnTelemetryCompartments::default()),
        }
    }
}

impl Turn {
    /// The caller's handle over the turn `control` addresses.
    fn new(
        result: TurnResultHandle,
        events: EventHub,
        event_limits: SubscriptionLimits,
        control: TurnControl,
    ) -> Self {
        let initial_events = events
            .turn_events(control.turn_id, event_limits)
            .ok()
            .map(|turn| turn.with_terminal_failure(control.shared.terminal_failure.subscribe()));
        Self {
            turn_id: control.turn_id,
            result,
            events,
            event_limits,
            initial_events,
            control,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct TurnTelemetryCompartments {
    model_wall: Duration,
    tool_wall: Duration,
    compaction_wall: Duration,
    model_attempts: u32,
    tool_calls: u32,
    compactions: u32,
    prepared_input_high_water: Option<u64>,
    /// The turn's first model attempt has recorded its request footprint.
    first_attempt_measured: bool,
}

/// Stable typed identity of an unresolved root operation requiring recovery.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TurnRecoveryOperationId(u64);

#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize,
)]
struct OperationId(u64);

enum ArtifactTransition {
    Preserve,
    Replace(plakous_model::ProviderState),
    Clear,
}

#[derive(Clone)]
struct CommandLedgerEntry {
    binding: Digest,
    acknowledgement: CommandAck,
    admission_reclaimed: bool,
    effect: ActorCommandEffect,
    result: Option<TurnResultHandle>,
    terminal: Option<CommandTerminal>,
}

#[derive(Clone)]
struct CommandTerminal {
    record: DurableTerminalResultRecord,
    live: Option<LiveTerminalFacts>,
}

#[derive(Clone)]
struct LiveTerminalFacts {
    refusal: Option<ModelReresolutionError>,
    feed_seq: Option<crate::feed::FeedSeq>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
enum DurableActorCommandEffect {
    Root,
    CancelRequested,
    CancelAlreadyRequested,
    CancelAlreadyTerminal,
    EffectDecisionAllowed,
    EffectDecisionDenied,
    SteerQueued {
        position: u32,
    },
    /// A shutdown an earlier build accepted. This build submits none, but a
    /// retained receipt still decodes.
    Shutdown,
    Rejected,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct DurableControlRejection {
    kind: crate::ControlErrorKind,
    message: String,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct DurableCommandEnvelope {
    version: u32,
    #[serde(with = "command_bytes")]
    canonical_input: Vec<u8>,
    effect: DurableActorCommandEffect,
    rejection: Option<DurableControlRejection>,
}

impl crate::DurableCommandRecord {
    /// The receipt's envelope, or `None` when its bytes are not one.
    fn envelope(&self) -> Option<DurableCommandEnvelope> {
        serde_json::from_slice(self.command_component().bytes()).ok()
    }

    fn effect(&self) -> Option<DurableActorCommandEffect> {
        self.envelope().map(|envelope| envelope.effect)
    }
}

mod command_bytes {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(<&str>::deserialize(decoder)?)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone)]
struct QueuedSteering {
    content: Vec<ContentBlock>,
    operation_id: OperationId,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct ToolExecutionResult {
    /// Ephemeral executor value; never part of operation evidence or replay.
    #[serde(skip)]
    pub(crate) value: Option<plakous_tools::ExecutionValue>,
    pub(crate) result: ToolResultBlock,
    dispatched: bool,
    /// Host-only presentation subject. Not part of [`Self::result`].
    /// Omitted from the operation-evidence encoding when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) presentation_subject: Option<String>,
    /// What the raising program made of the result, for the observation cut.
    /// Ephemeral: a result reconciled from evidence is cut as generic text.
    #[serde(skip)]
    pub(in crate::runtime) observation_shape: observation::budget::ObservationShape,
}

impl ToolExecutionResult {
    fn new(result: ToolResultBlock, dispatched: bool) -> Self {
        Self {
            value: None,
            result,
            dispatched,
            presentation_subject: None,
            observation_shape: observation::budget::ObservationShape::Text,
        }
    }

    /// Records what the raising program rendered, from the raised outcome.
    fn with_raised_shape(mut self, raised: &plakous_tools::ToolOutcome) -> Self {
        use observation::budget::ObservationShape;
        self.observation_shape = plakous_tools::internal::raised_file_read(raised)
            .map_or(ObservationShape::Text, |page| {
                ObservationShape::ReadPage(Box::new(page.clone()))
            });
        self
    }

    fn with_presentation_subject(mut self, subject: Option<String>) -> Self {
        self.presentation_subject = subject.filter(|subject| !subject.is_empty());
        self
    }

    fn with_value(mut self, value: Option<plakous_tools::ExecutionValue>) -> Self {
        self.value = value;
        self
    }
}

struct RestoredStartup {
    frame: Box<AwaitEffectDecisionV1>,
    effect: RestoredEffectDecision,
    command_id: CommandId,
    lifecycle: TurnMachine,
}
struct DriverRestoredStartup {
    frame: Box<AwaitEffectDecisionV1>,
    effect: RestoredEffectDecision,
    command: PromptCommand,
}
struct RestoredEffectDecision {
    invocation: ToolInvocation,
    projection_receipt: Option<ToolProjectionReceiptV2>,
    pending: PendingEffectDecision,
}

/// Transfer on release only when a retaining test host or a runner can keep
/// the processes and a `JobHost` can take the service (spec 01). A runner
/// backend alone does not.
pub(crate) const fn daemon_process_transfer(
    retained: bool,
    runner_backend: bool,
    job_host: bool,
) -> bool {
    (retained || runner_backend) && job_host
}

#[cfg(test)]
mod daemon_process_transfer_tests {
    use super::daemon_process_transfer;

    #[test]
    fn transfer_needs_a_keeper_and_a_job_host() {
        assert!(!daemon_process_transfer(false, false, false));
        assert!(!daemon_process_transfer(false, false, true));
        assert!(!daemon_process_transfer(true, false, false));
        assert!(!daemon_process_transfer(false, true, false));
        assert!(!daemon_process_transfer(true, true, false));
        assert!(daemon_process_transfer(true, false, true));
        assert!(daemon_process_transfer(false, true, true));
        assert!(daemon_process_transfer(true, true, true));
    }
}

#[cfg(test)]
mod execution_value_tests {
    use super::ToolExecutionResult;

    #[test]
    fn typed_execution_values_never_enter_recorded_evidence_or_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        use plakous_model::{
            CallId, TextBlock, ToolCorrelation, ToolExecutionOwner, ToolResultBlock,
            ToolResultKind, ToolResultPart,
        };
        let result = ToolResultBlock::new(
            CallId::try_from(uuid::Uuid::from_u128(902))?,
            ToolExecutionOwner::Local,
            ToolResultKind::Success,
            vec![ToolResultPart::Text(TextBlock::new("unchanged", None)?)],
            ToolCorrelation::default(),
        )?;
        let plain = ToolExecutionResult::new(result.clone(), true);
        let typed = ToolExecutionResult::new(result, true).with_value(Some(
            plakous_tools::ExecutionValue::Process(plakous_tools::ProcessValue {
                job_id: 1,
                omitted_bytes: 0,
                status: "exited".into(),
                exit_code: Some(0),
                session_id: None,
                output: "not persisted".into(),
                truncated: false,
                full_output: None,
                program: None,
            }),
        ));
        let bytes = serde_json::to_vec(&typed)?;
        assert_eq!(bytes, serde_json::to_vec(&plain)?);
        let restored: ToolExecutionResult = serde_json::from_slice(&bytes)?;
        assert!(restored.value.is_none());
        Ok(())
    }
}
