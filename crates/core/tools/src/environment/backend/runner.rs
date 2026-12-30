//! The runner seam (unsupported, spec 01 §8.5): an execution backend whose
//! operations run on a runner reached through a [`RunnerLink`], a host handle
//! on one line's process sessions there ([`RunnerSessions`]), and the runner
//! side that answers both from a local [`ExecutionEnvironment`].
//!
//! Requests and results cross the link as JSON values in a schema this module
//! owns ([`wire`]); the link frames, keys and fences them. Nothing here
//! selects a runner for a session.

mod probe;
mod service;
mod services;
mod sessions;
mod sessions_wire;
pub mod skill_files;
mod wire;

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

pub use super::hex::{hex, unhex};
use plakous_model::{AttemptId, CallId, CancellationToken, Digest, Timestamp};
pub use probe::{RunnerWorkspaceProbe, serve_probe};
use serde_json::Value;
pub(super) use service::RunnerServiceOwner;
pub use service::{
    RunnerSecretResolver, ServeServiceFuture, serve_service_spawn, serve_service_terminate,
    service_spawned, terminated_service,
};
pub use services::{PlacementGate, RunnerServices};

/// `request` naming `secrets` (variable, secret name) for the runner that
/// spawns it to resolve from its own store. A local backend refuses such a
/// request.
///
/// # Errors
///
/// Rejects an invalid secret name, a variable named twice, and too many
/// environment entries.
pub fn with_runner_secrets(
    request: crate::ServiceProcessRequest,
    secrets: Vec<(crate::EnvironmentVariableName, String)>,
) -> Result<crate::ServiceProcessRequest, ExecutionBackendError> {
    request.with_runner_secrets(secrets)
}
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::environment) use sessions::pause;
pub use sessions::{
    RunnerSessions, decode_jobs_snapshot, job_capacity, line_sessions, serve_jobs_watch,
    serve_sessions,
};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{
    ExecutionBackend, ExecutionBackendError, ExecutionBackendErrorKind, ExecutionBackendFuture,
    ExecutionBackendIdentity, ExecutionEnvironmentLimits, ExecutionWorkspace, LineOwner,
    LiteralProcessResult, OperationClass, OperationContext, PreparedLiteralProcess,
    PreparedServiceProcess, RepositoryQuery, RepositoryQueryResult, ServiceProcess,
    WorkspaceMutationTransaction, WorkspaceMutationTransactionResult, WorkspaceReadSlice,
    WorkspaceReadSliceRequest, backend_error, ready_error, sealed,
};
use crate::{
    ExecutionBackendDescriptor, ExecutionBackendKind, ExecutionEnvironment,
    ExecutionEnvironmentConfig, ExecutionEnvironmentError, ExecutionEnvironmentErrorKind,
    ExecutionEnvironmentScope, RunnerId, ToolPreempt,
};

/// What a runner answers for a workspace it does not serve: one outside the
/// roots it lists, or one holding its own home.
#[must_use]
pub fn workspace_refusal() -> ExecutionEnvironmentError {
    ExecutionEnvironmentError::new(
        ExecutionEnvironmentErrorKind::Workspace,
        "the runner does not serve this workspace: it lies outside the runner's roots or holds the runner home",
    )
}

/// What a runner answers for a forked copy whose `git` and `jj` fence is
/// missing: its processes would reach the shared repository unfenced.
#[must_use]
pub fn copy_fence_refusal() -> ExecutionEnvironmentError {
    ExecutionEnvironmentError::new(
        ExecutionEnvironmentErrorKind::Workspace,
        "the runner does not serve this workspace: it is a forked copy whose git and jj fence is missing",
    )
}

/// The operations a runner answers through this seam.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunnerVerb {
    /// Effective workspace roots and default.
    WorkspaceOptions,
    /// Bounded checkout discovery on the runner.
    WorkspaceDiscover,
    /// Bounded directory listing inside the runner's roots.
    WorkspaceDirectories,
    /// One bounded project read: clones, a folder's state, where a clone
    /// would go, or the repositories of the machine's `gh` login.
    WorkspaceProjects,
    /// Fresh canonical workspace admission on the runner.
    WorkspaceValidate,
    /// Fixed operator status or single-entry diff read.
    WorkspaceChanges,
    /// Keyed cleanup of one settled driver call's unpromoted process.
    ForegroundStop,
    /// [`ExecutionEnvironment::read_workspace`].
    ReadWorkspace,
    /// [`ExecutionEnvironment::query_repository`].
    QueryRepository,
    /// [`ExecutionEnvironment::mutate_workspace`].
    MutateWorkspace,
    /// [`ExecutionEnvironment::execute_literal_process`].
    ExecuteLiteralProcess,
    /// [`crate::JoinedProcessSessions::start`] on the owner's line.
    ProcessStart,
    /// [`crate::JoinedProcessSessions::write_stdin`].
    ProcessWrite,
    /// [`crate::JoinedProcessSessions::poll_from`], waiting for output.
    ProcessPoll,
    /// [`crate::JoinedProcessSessions::stop_with_grace`].
    ProcessStop,
    /// Promotes a foreground process to a job.
    ProcessPromote,
    /// [`crate::JoinedProcessSessions::jobs`], with the runner instance.
    JobsSnapshot,
    /// [`crate::JoinedProcessSessions::stop_jobs`].
    JobsStop,
    /// A stream of the line's job views, one line of JSON per change.
    JobsWatch,
    /// Consume committed terminal job receipts on the native job port.
    JobsAck,
    /// [`ExecutionEnvironment::spawn_service`], with its stdio as a stream.
    ServiceSpawn,
    /// [`crate::ServiceHandle::terminate`] of a spawned service.
    ServiceTerminate,
    /// One [`crate::WorkspaceProbe`] question.
    ProbeWorkspace,
    /// One instruction-source read, answered by the runner's registered
    /// extension.
    ReadInstructions,
    /// One version-control question about a workspace on the runner,
    /// answered by the runner's registered extension.
    VcsRead,
    /// One version-control effect on a workspace on the runner (a mint,
    /// seal, adopt, unmint, refresh or pin), answered by the runner's
    /// registered extension; sent as a tree operation.
    VcsEffect,
}

/// Which runner part answers a verb.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunnerVerbFamily {
    /// Authenticated workspace picker reads.
    Workspace,
    /// The execution environment ([`serve`]).
    Environment,
    /// The owner line's process sessions ([`serve_sessions`]).
    Sessions,
    /// Services and their streams.
    Service,
    /// Workspace probes ([`serve_probe`]).
    Probe,
    /// What the runner's [`RunnerExtension`] answers.
    Extension,
}

impl RunnerVerb {
    /// Every verb.
    pub const ALL: [Self; 26] = [
        Self::ForegroundStop,
        Self::WorkspaceOptions,
        Self::WorkspaceDiscover,
        Self::WorkspaceDirectories,
        Self::WorkspaceProjects,
        Self::WorkspaceValidate,
        Self::WorkspaceChanges,
        Self::ReadWorkspace,
        Self::QueryRepository,
        Self::MutateWorkspace,
        Self::ExecuteLiteralProcess,
        Self::ProcessStart,
        Self::ProcessWrite,
        Self::ProcessPoll,
        Self::ProcessStop,
        Self::ProcessPromote,
        Self::JobsSnapshot,
        Self::JobsStop,
        Self::JobsWatch,
        Self::JobsAck,
        Self::ServiceSpawn,
        Self::ServiceTerminate,
        Self::ProbeWorkspace,
        Self::ReadInstructions,
        Self::VcsRead,
        Self::VcsEffect,
    ];

    /// The verb's wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceOptions => "workspace.options",
            Self::WorkspaceDiscover => "workspace.discover",
            Self::WorkspaceDirectories => "workspace.directories",
            Self::WorkspaceProjects => "workspace.projects",
            Self::WorkspaceValidate => "workspace.validate",
            Self::WorkspaceChanges => "workspace.changes",
            Self::ForegroundStop => "process.foreground_stop",
            Self::ReadWorkspace => "workspace.read",
            Self::QueryRepository => "repository.query",
            Self::MutateWorkspace => "workspace.mutate",
            Self::ExecuteLiteralProcess => "process.execute",
            Self::ProcessStart => "process.start",
            Self::ProcessWrite => "process.write",
            Self::ProcessPoll => "process.poll",
            Self::ProcessStop => "process.stop",
            Self::ProcessPromote => "process.promote",
            Self::JobsSnapshot => "jobs.snapshot",
            Self::JobsStop => "jobs.stop",
            Self::JobsWatch => "jobs.watch",
            Self::JobsAck => "jobs.ack",
            Self::ServiceSpawn => "service.spawn",
            Self::ServiceTerminate => "service.terminate",
            Self::ProbeWorkspace => "probe.workspace",
            Self::ReadInstructions => "instructions.read",
            Self::VcsRead => "vcs.read",
            Self::VcsEffect => "vcs.effect",
        }
    }

    /// The verb a wire name names, if any.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|verb| verb.as_str() == name)
    }

    /// Which runner part answers it.
    #[must_use]
    pub const fn family(self) -> RunnerVerbFamily {
        match self {
            Self::WorkspaceOptions
            | Self::WorkspaceDiscover
            | Self::WorkspaceDirectories
            | Self::WorkspaceProjects
            | Self::WorkspaceValidate => RunnerVerbFamily::Workspace,
            Self::ReadWorkspace
            | Self::WorkspaceChanges
            | Self::QueryRepository
            | Self::MutateWorkspace
            | Self::ExecuteLiteralProcess => RunnerVerbFamily::Environment,
            Self::ServiceSpawn | Self::ServiceTerminate => RunnerVerbFamily::Service,
            Self::ProbeWorkspace => RunnerVerbFamily::Probe,
            Self::ReadInstructions | Self::VcsRead | Self::VcsEffect => RunnerVerbFamily::Extension,
            Self::ProcessStart
            | Self::ForegroundStop
            | Self::ProcessWrite
            | Self::ProcessPoll
            | Self::ProcessStop
            | Self::ProcessPromote
            | Self::JobsSnapshot
            | Self::JobsStop
            | Self::JobsWatch
            | Self::JobsAck => RunnerVerbFamily::Sessions,
        }
    }

    /// Whether sending it again cannot repeat an effect.
    #[must_use]
    pub const fn is_read(self) -> bool {
        matches!(
            self,
            Self::WorkspaceOptions
                | Self::WorkspaceDiscover
                | Self::WorkspaceDirectories
                | Self::WorkspaceProjects
                | Self::WorkspaceValidate
                | Self::WorkspaceChanges
                | Self::ReadWorkspace
                | Self::QueryRepository
                | Self::ProcessPoll
                | Self::JobsSnapshot
                | Self::ProbeWorkspace
                | Self::ReadInstructions
                | Self::VcsRead
        )
    }
}

/// How a link keys one call (spec 01 §8.4).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunnerClass {
    /// One model tool call: effect verbs run at most once per key; read verbs
    /// retain the owner fence without recording a key.
    Effect {
        /// The tool call.
        call_id: CallId,
        /// The call's attempt.
        attempt_id: AttemptId,
    },
    /// Work no tool call keys: never recorded.
    Unkeyed,
    /// An observation of one job from a cursor: idempotent, never recorded.
    Observation {
        /// The job's number.
        job: u32,
        /// The output position.
        cursor: u64,
    },
    /// A control of the owner line's processes: the link mints its control
    /// id, and it runs at most once per id.
    Control,
    /// A durable host intent's control, stable across host restarts.
    RecordedControl(String),
    /// One step of a tree operation: at most once per tree and operation
    /// id, fenced by the tree's custody rather than a line owner.
    Tree {
        /// The tree.
        tree_id: String,
        /// The operation the tree recorded for the step.
        operation_id: String,
    },
}

impl From<OperationClass> for RunnerClass {
    fn from(class: OperationClass) -> Self {
        match class {
            OperationClass::EffectCall {
                call_id,
                attempt_id,
            } => Self::Effect {
                call_id,
                attempt_id,
            },
            OperationClass::Unkeyed => Self::Unkeyed,
        }
    }
}

/// One operation a [`RunnerBackend`] or [`RunnerSessions`] hands its link.
#[derive(Debug)]
pub struct RunnerCall {
    verb: RunnerVerb,
    payload: Value,
    owner: Option<LineOwner>,
    class: RunnerClass,
    /// Started by a model tool call: its context carried that call's key,
    /// even where the class is an observation. A host's own controls,
    /// probes and builds never are, whatever owner they name.
    model_call: bool,
    budget: Option<Timestamp>,
    cancellation: CancellationToken,
    preempt: tokio::sync::watch::Receiver<ToolPreempt>,
    claim_evidence: Option<Digest>,
    lookup_only: bool,
}

impl RunnerCall {
    /// A line control keyed by an already recorded host intent.
    #[must_use]
    pub fn recorded_control(
        verb: RunnerVerb,
        payload: Value,
        owner: LineOwner,
        intent: String,
    ) -> Self {
        let mut call = Self::unkeyed(verb, payload);
        call.owner = Some(owner);
        call.class = RunnerClass::RecordedControl(intent);
        call
    }
    /// One operation under `control`'s owner, request class, budget, claim
    /// evidence, cancellation and preempt controls.
    #[must_use]
    pub fn new(verb: RunnerVerb, payload: Value, control: &OperationContext) -> Self {
        Self {
            verb,
            payload,
            owner: control.owner().copied(),
            class: control.class().into(),
            model_call: matches!(control.class(), OperationClass::EffectCall { .. }),
            budget: control.budget(),
            cancellation: control.cancellation().clone(),
            preempt: control.preempt().clone(),
            claim_evidence: control.claim_evidence(),
            lookup_only: control.lookup_only(),
        }
    }

    /// One instruction read with its caller's owner, request class, budget,
    /// cancellation and preempt controls intact.
    #[must_use]
    pub fn read_instructions(payload: Value, control: &OperationContext) -> Self {
        Self::new(RunnerVerb::ReadInstructions, payload, control)
    }

    /// An unkeyed call no line owns: a host's own question to its runner.
    #[must_use]
    pub fn unkeyed(verb: RunnerVerb, payload: Value) -> Self {
        Self::new(
            verb,
            payload,
            &OperationContext::new(CancellationToken::new()),
        )
    }

    /// A call no line owns that runs one step of `tree_id`'s operation
    /// `operation_id`: at most once per key, and replayed by it.
    #[must_use]
    pub fn tree(
        verb: RunnerVerb,
        payload: Value,
        tree_id: impl Into<String>,
        operation_id: impl Into<String>,
    ) -> Self {
        Self::unkeyed(verb, payload).with_class(RunnerClass::Tree {
            tree_id: tree_id.into(),
            operation_id: operation_id.into(),
        })
    }

    fn with_class(mut self, class: RunnerClass) -> Self {
        self.class = class;
        self
    }

    /// The operation.
    #[must_use]
    pub const fn verb(&self) -> RunnerVerb {
        self.verb
    }

    /// The operation's request, in this seam's schema.
    #[must_use]
    pub const fn payload(&self) -> &Value {
        &self.payload
    }

    /// The line head the operation runs for, when one started it.
    #[must_use]
    pub const fn owner(&self) -> Option<&LineOwner> {
        self.owner.as_ref()
    }

    /// The request class and key.
    #[must_use]
    pub const fn class(&self) -> &RunnerClass {
        &self.class
    }

    /// The caller's absolute deadline, when it set one.
    #[must_use]
    pub const fn budget(&self) -> Option<Timestamp> {
        self.budget
    }

    /// The session's claim evidence for the tool call's effect, when it was
    /// durably claimed; a host journals it so recovery can prove the call.
    #[must_use]
    pub const fn claim_evidence(&self) -> Option<Digest> {
        self.claim_evidence
    }

    /// Whether the link may only look this keyed effect up: its tool call
    /// may have sent it before, so a key with no record is not sent as new.
    #[must_use]
    pub const fn lookup_only(&self) -> bool {
        self.lookup_only
    }

    /// The caller's cancellation: the link asks the runner to cancel once it
    /// fires.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// The caller's yield signal: the link forwards each change to the
    /// runner while the call runs.
    #[must_use]
    pub const fn preempt(&self) -> &tokio::sync::watch::Receiver<ToolPreempt> {
        &self.preempt
    }

    /// Whether a placement hold may keep this call until its runner is
    /// ready again (spec 01 §8.4): under a model tool call's own key, a
    /// process execution or start or a workspace mutation, which waits only
    /// before it is sent, or a workspace or repository read, or that call's
    /// process observation, which may also be read again after a lost link.
    /// Controls, tree steps, probes and the host's own calls never wait.
    #[must_use]
    pub(crate) fn holds_for_placement(&self) -> bool {
        if !self.model_call || self.owner.is_none() {
            return false;
        }
        match self.class {
            RunnerClass::Effect { .. } => matches!(
                self.verb,
                RunnerVerb::ExecuteLiteralProcess
                    | RunnerVerb::ProcessStart
                    | RunnerVerb::MutateWorkspace
                    | RunnerVerb::ReadWorkspace
                    | RunnerVerb::QueryRepository
            ),
            RunnerClass::Observation { .. } => self.verb == RunnerVerb::ProcessPoll,
            _ => false,
        }
    }

    /// The same call, to send again after a placement hold kept it unsent
    /// for `held`: the same verb, payload, key and owner, with the
    /// host-side budget moved past the hold. Never used for a call that
    /// may have been sent, except a read.
    #[must_use]
    pub(crate) fn reissue(&self, held: std::time::Duration) -> Self {
        Self {
            verb: self.verb,
            payload: self.payload.clone(),
            owner: self.owner,
            class: self.class.clone(),
            model_call: self.model_call,
            budget: self.budget.map(|budget| extend_budget(budget, held)),
            cancellation: self.cancellation.clone(),
            preempt: self.preempt.clone(),
            claim_evidence: self.claim_evidence,
            lookup_only: self.lookup_only,
        }
    }
}

fn extend_budget(budget: Timestamp, held: std::time::Duration) -> Timestamp {
    let nanos = u128::from(budget.seconds()) * 1_000_000_000
        + u128::from(budget.nanoseconds())
        + held.as_nanos();
    let seconds = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let subsec = u32::try_from(nanos % 1_000_000_000).unwrap_or(0);
    Timestamp::new(seconds, subsec).unwrap_or(budget)
}

/// A yield in this seam's schema.
#[must_use]
pub fn encode_preempt(preempt: ToolPreempt) -> Value {
    Value::String(
        match preempt {
            ToolPreempt::None => "none",
            ToolPreempt::Steer => "steer",
            ToolPreempt::Notice(false) => "notice",
            ToolPreempt::Notice(true) => "notice_mail",
            ToolPreempt::Background => "background",
        }
        .to_owned(),
    )
}

/// The yield a value names; anything else is no yield.
#[must_use]
pub fn decode_preempt(value: &Value) -> ToolPreempt {
    match value.as_str() {
        Some("steer") => ToolPreempt::Steer,
        Some("notice") => ToolPreempt::Notice(false),
        Some("notice_mail") => ToolPreempt::Notice(true),
        Some("background") => ToolPreempt::Background,
        _ => ToolPreempt::None,
    }
}

/// Why a link produced no result.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RunnerFailure {
    /// The operation ran, or the runner's backend refused it, with this error
    /// in this seam's schema.
    Backend(Value),
    /// The runner accepts a newer owner of the line; nothing ran.
    StaleOwner,
    /// Another process of this host holds the line, so the runner answered
    /// nothing to this one; nothing ran, and the call is the holder's to
    /// answer.
    NotHolder,
    /// The runner does not implement the operation; nothing ran.
    Unsupported,
    /// The link refused the call without sending it, for a reason sending
    /// it again does not cure: the runner refused this host, the call
    /// could not be recorded, or this link never carries it.
    Unavailable(String),
    /// This request never entered the outgoing transport, for a transient
    /// reason: blocked before dispatch, no connection, or a link failure
    /// before its send. Nothing ran; a placement hold sends it again with
    /// the same key once the runner is ready.
    NotSent(String),
    /// The caller cancelled a process observation before it was sent. This
    /// says nothing of the process, which may have run.
    Cancelled,
    /// A read or observation the link lost: sent on a link that was then
    /// lost, and unanswered within its window. Reading again cannot repeat
    /// an effect, so a placement hold sends it again with the same
    /// arguments; any other caller treats it as of unknown outcome.
    ReadInterrupted(String),
    /// The call may have run: the link was lost after it was sent, or the
    /// runner restarted under it.
    OutcomeUnknown(String),
    /// The runner ran this key to its end, and its answer was taken before:
    /// what it returned is unknown, but nothing of it still runs.
    Spent,
    /// The runner refused the call as malformed or out of protocol; nothing
    /// ran.
    Refused(String),
}

/// An owned future answering one [`RunnerCall`].
pub type RunnerCallFuture = Pin<Box<dyn Future<Output = Result<Value, RunnerFailure>> + Send>>;

/// The two directions of one runner stream: bytes written to `input` reach
/// the runner, and bytes the runner sends arrive on `output`.
pub struct RunnerStreams {
    /// Toward the runner.
    pub input: Pin<Box<dyn AsyncWrite + Send>>,
    /// From the runner.
    pub output: Pin<Box<dyn AsyncRead + Send>>,
    link_closed: CancellationToken,
}

impl RunnerStreams {
    /// Creates streams owned by one link connection. The link cancels
    /// `link_closed` when that connection ends, even if a new one replaces it.
    #[must_use]
    pub const fn new(
        input: Pin<Box<dyn AsyncWrite + Send>>,
        output: Pin<Box<dyn AsyncRead + Send>>,
        link_closed: CancellationToken,
    ) -> Self {
        Self {
            input,
            output,
            link_closed,
        }
    }
}

impl std::fmt::Debug for RunnerStreams {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunnerStreams")
            .finish_non_exhaustive()
    }
}

/// An owned future answering one [`RunnerCall`] whose result opens a stream.
pub type RunnerOpenFuture =
    Pin<Box<dyn Future<Output = Result<(Value, RunnerStreams), RunnerFailure>> + Send>>;

/// How a [`RunnerBackend`] reaches its runner. The implementation frames,
/// keys and fences each call; it never interprets the payload.
pub trait RunnerLink: Send + Sync + 'static {
    /// A committed terminal driver operation, serialized with that driver's
    /// next dispatch. This is not a runner-key answer or acknowledgement.
    fn driver_operation_settled(
        &self,
        _owner: LineOwner,
        _call_id: CallId,
        _attempt_id: AttemptId,
    ) {
    }
    /// Sends one call and answers its result.
    fn call(&self, call: RunnerCall) -> RunnerCallFuture;

    /// Sends one call whose result opens a stream. A link without streams
    /// answers [`RunnerFailure::Unsupported`].
    fn open(&self, call: RunnerCall) -> RunnerOpenFuture {
        drop(call);
        Box::pin(std::future::ready(Err(RunnerFailure::Unsupported)))
    }

    /// The placement hold this link's model calls wait on, when its runner
    /// is placed through one.
    fn placement(&self) -> Option<PlacementGate> {
        None
    }
}

/// Answers the verbs of [`RunnerVerbFamily::Extension`] on a runner: what
/// the embedding program registers beyond the execution environment, such as
/// instruction-source reads.
pub trait RunnerExtension: Send + Sync + 'static {
    /// Workspace a reclamation may remove or trim. The runner holds admission
    /// against independent workspace pins until this future settles.
    fn reclamation_path(&self, _verb: RunnerVerb, _payload: &Value) -> Option<std::path::PathBuf> {
        None
    }
    /// A workspace the call must find quiet, and what the call answers
    /// instead when it is not: when a line whose workspace root is at or
    /// under that path has a process running, the runner answers with the
    /// value and does not serve the call.
    fn quiet_workspace(
        &self,
        _verb: RunnerVerb,
        _payload: &Value,
    ) -> Option<(std::path::PathBuf, Value)> {
        None
    }
    /// Answers one call of `verb`.
    fn serve(&self, verb: RunnerVerb, payload: Value) -> ServeFuture;
}

/// Sends `call` and waits for its answer on a thread of its own, for a
/// synchronous port whose callers run off the async workers; `runtime` must
/// be a multi-thread runtime that drives the link.
///
/// # Errors
/// The link's failure, or an outcome-unknown failure when the waiting
/// thread failed.
pub fn call_blocking(
    link: &dyn RunnerLink,
    runtime: &tokio::runtime::Handle,
    call: RunnerCall,
) -> Result<Value, RunnerFailure> {
    let answer = link.call(call);
    std::thread::scope(|scope| scope.spawn(|| runtime.block_on(answer)).join()).unwrap_or_else(
        |_| {
            Err(RunnerFailure::OutcomeUnknown(
                "the waiting thread failed".into(),
            ))
        },
    )
}

/// An execution backend whose operations run on a runner. Its identity is
/// always a runner descriptor naming a runner other than `local`; it is never
/// selected for a session by this crate.
#[derive(Clone)]
pub struct RunnerBackend {
    identity: ExecutionBackendIdentity,
    runner_id: RunnerId,
    link: Arc<dyn RunnerLink>,
    runtime: Option<tokio::runtime::Handle>,
    validated: bool,
}

impl RunnerBackend {
    /// A backend presenting the runner's `descriptor` (as its hello carried
    /// it) over `link`.
    ///
    /// # Errors
    ///
    /// Refuses a descriptor that does not decode, is not a runner descriptor,
    /// or names the reserved `local` runner.
    pub fn new(
        descriptor: Value,
        link: Arc<dyn RunnerLink>,
    ) -> Result<Self, ExecutionEnvironmentError> {
        let invalid = || {
            ExecutionEnvironmentError::new(
                ExecutionEnvironmentErrorKind::InvalidIdentity,
                "runner descriptor is invalid",
            )
        };
        let descriptor: ExecutionBackendDescriptor =
            serde_json::from_value(descriptor).map_err(|_| invalid())?;
        let runner_id = match descriptor.runner_id() {
            Some(runner)
                if descriptor.kind() == ExecutionBackendKind::Runner && !runner.is_local() =>
            {
                runner.clone()
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            identity: ExecutionBackendIdentity::runner(descriptor)?,
            runner_id,
            link,
            runtime: tokio::runtime::Handle::try_current().ok(),
            validated: false,
        })
    }

    /// Marks this backend's workspace as already validated by the runner so
    /// environment construction uses [`runner_environment_validated`] without
    /// blocking the caller's thread on a synchronous workspace probe.
    #[must_use]
    pub fn validated(mut self) -> Self {
        self.validated = true;
        self.runtime = None;
        self
    }

    /// Whether this backend expects an already-validated runner workspace
    /// rather than a synchronous `ProbeWorkspace` exchange.
    #[must_use]
    pub const fn is_validated(&self) -> bool {
        self.validated
    }

    /// Pins the executor used for synchronous construction reads on this link.
    #[must_use]
    pub fn running_on(mut self, runtime: tokio::runtime::Handle) -> Self {
        self.validated = false;
        self.runtime = Some(runtime);
        self
    }

    /// The runner this backend's operations run on.
    #[must_use]
    pub const fn runner_id(&self) -> &RunnerId {
        &self.runner_id
    }

    /// The runner's hello descriptor: the backend its tools run on, whose OS
    /// may differ from this process's.
    #[must_use]
    pub const fn descriptor(&self) -> &ExecutionBackendDescriptor {
        self.identity.descriptor()
    }

    /// The link this backend sends through.
    #[must_use]
    pub fn link(&self) -> Arc<dyn RunnerLink> {
        Arc::clone(&self.link)
    }

    fn call<T: Send + 'static>(
        &self,
        verb: RunnerVerb,
        workspace: &ExecutionWorkspace,
        request: Result<Value, ExecutionBackendError>,
        control: &OperationContext,
        decode: fn(Value) -> Result<T, ExecutionBackendError>,
    ) -> ExecutionBackendFuture<T> {
        let payload = match request.and_then(|request| wire::envelope(workspace, request)) {
            Ok(payload) => payload,
            Err(error) => return ready_error(error),
        };
        let answer = self.link.call(RunnerCall::new(verb, payload, control));
        Box::pin(async move {
            match answer.await {
                Ok(value) if verb.is_read() => decode(value),
                Ok(value) => decode(value).map_err(effect_failed),
                Err(failure) => Err(failure_error(failure)),
            }
        })
    }
}

fn effect_failed<T>(_: T) -> ExecutionBackendError {
    ExecutionBackendError::new(
        ExecutionBackendErrorKind::RecoveryRequired,
        "the runner effect did not return a readable result; its outcome is unknown",
    )
}

fn failure_error(failure: RunnerFailure) -> ExecutionBackendError {
    match failure {
        RunnerFailure::Backend(error) => wire::decode_error(error),
        RunnerFailure::StaleOwner => ExecutionBackendError::new(
            ExecutionBackendErrorKind::IdentityMismatch,
            "a newer owner of this agent line holds it on the runner",
        ),
        RunnerFailure::Unsupported => backend_error(
            ExecutionBackendErrorKind::Unsupported,
            "the runner does not implement this operation",
        ),
        RunnerFailure::Unavailable(detail) | RunnerFailure::NotSent(detail) => {
            ExecutionBackendError::new(
                ExecutionBackendErrorKind::Io,
                format!("the runner is unavailable: {detail}"),
            )
            .with_proven_no_effect(true)
        }
        RunnerFailure::Cancelled => backend_error(
            ExecutionBackendErrorKind::Cancelled,
            "execution environment operation was cancelled",
        ),
        RunnerFailure::OutcomeUnknown(detail) | RunnerFailure::ReadInterrupted(detail) => {
            ExecutionBackendError::new(
                ExecutionBackendErrorKind::RecoveryRequired,
                format!("the runner operation's outcome is unknown: {detail}"),
            )
        }
        // Every `Spent` names a key that ran and was answered: a runner's
        // key whose answer its host acknowledged, or a host journal's settled
        // call whose large answer it dropped. A key that never ran answers
        // `NotSeen` or `Expired` instead.
        RunnerFailure::Spent => ExecutionBackendError::new(
            ExecutionBackendErrorKind::RecoveryRequired,
            "this call already ran and was not run again; its output was not kept, so it \
             cannot be shown",
        ),
        RunnerFailure::Refused(detail) => ExecutionBackendError::new(
            ExecutionBackendErrorKind::InvalidRequest,
            format!("the runner refused the operation: {detail}"),
        ),
        RunnerFailure::NotHolder => ExecutionBackendError::new(
            ExecutionBackendErrorKind::InvalidRequest,
            "the runner refused the operation: another process of this host holds the agent line",
        ),
    }
}

impl sealed::Sealed for RunnerBackend {}

impl ExecutionBackend for RunnerBackend {
    fn workspace_changes(
        &self,
        workspace: ExecutionWorkspace,
        request: super::changes::ChangesRequest,
        control: OperationContext,
    ) -> ExecutionBackendFuture<super::changes::ChangesAnswer> {
        self.call(
            RunnerVerb::WorkspaceChanges,
            &workspace,
            wire::to_value(&request),
            &control,
            wire::decode_changes_answer,
        )
    }

    fn identity(&self) -> &ExecutionBackendIdentity {
        &self.identity
    }

    fn read_workspace(
        &self,
        workspace: ExecutionWorkspace,
        request: WorkspaceReadSliceRequest,
        control: OperationContext,
    ) -> ExecutionBackendFuture<WorkspaceReadSlice> {
        self.call(
            RunnerVerb::ReadWorkspace,
            &workspace,
            wire::to_value(&request),
            &control,
            wire::decode_read_slice,
        )
    }

    fn query_repository(
        &self,
        workspace: ExecutionWorkspace,
        query: RepositoryQuery,
        control: OperationContext,
    ) -> ExecutionBackendFuture<RepositoryQueryResult> {
        self.call(
            RunnerVerb::QueryRepository,
            &workspace,
            wire::to_value(&query),
            &control,
            wire::from_value,
        )
    }

    fn mutate_workspace(
        &self,
        workspace: ExecutionWorkspace,
        transaction: WorkspaceMutationTransaction,
        control: OperationContext,
    ) -> ExecutionBackendFuture<WorkspaceMutationTransactionResult> {
        self.call(
            RunnerVerb::MutateWorkspace,
            &workspace,
            wire::encode_transaction(&transaction),
            &control,
            wire::from_value,
        )
    }

    /// The runner prepares the request with its own delegations and applies
    /// its own environment's limits.
    fn execute_literal_process(
        &self,
        workspace: ExecutionWorkspace,
        request: PreparedLiteralProcess,
        _limits: ExecutionEnvironmentLimits,
        control: OperationContext,
    ) -> ExecutionBackendFuture<LiteralProcessResult> {
        self.call(
            RunnerVerb::ExecuteLiteralProcess,
            &workspace,
            wire::to_value(request.request()),
            &control,
            wire::decode_process_result,
        )
    }

    /// The service runs on the runner with the runner's own delegations, and
    /// its stdio is carried as one stream. Secret environment values do not
    /// cross the link.
    fn spawn_service(
        &self,
        workspace: ExecutionWorkspace,
        request: PreparedServiceProcess,
        control: OperationContext,
    ) -> ExecutionBackendFuture<ServiceProcess> {
        service::spawn(&self.link, &workspace, &request.request, &control)
    }
}

/// An environment whose operations run through `backend`, over the workspace
/// `root` and `cwd` as they are named on the runner.
///
/// # Errors
///
/// Returns a workspace error, as [`ExecutionEnvironment::host`] does.
pub fn runner_environment(
    scope: ExecutionEnvironmentScope,
    root: impl AsRef<Path>,
    cwd: impl AsRef<Path>,
    config: ExecutionEnvironmentConfig,
    backend: Arc<RunnerBackend>,
) -> Result<ExecutionEnvironment, ExecutionEnvironmentError> {
    let link = backend.link();
    let runtime = backend
        .runtime
        .clone()
        .or_else(|| tokio::runtime::Handle::try_current().ok())
        .ok_or_else(workspace_refusal)?;
    let probe = RunnerWorkspaceProbe::new(Arc::clone(&link), runtime.clone());
    let workspace = crate::WorkspacePolicy::on_runner(root.as_ref(), cwd.as_ref(), &probe)
        .map_err(|_| workspace_refusal())?;
    let root_object = crate::WorkspaceProbe::filesystem_identity(&probe, workspace.root())
        .map_err(|_| workspace_refusal())?;
    let backend: Arc<dyn ExecutionBackend> = backend;
    let mut environment = ExecutionEnvironment::from_workspace_backend_and_identity(
        scope,
        workspace,
        config,
        backend,
        Some(root_object),
    )?;
    environment.runner_link = Some(link);
    environment.runner_runtime = Some(runtime);
    Ok(environment)
}

/// The root object identity a [`runner_environment_validated`] environment
/// pins: a host that cannot wait on the runner's probe checks the paths, not
/// the root's filesystem object.
pub(in crate::environment) const PINNED_RUNNER_ROOT: crate::HostFilesystemObjectIdentity =
    crate::HostFilesystemObjectIdentity {
        device: 0,
        inode: 0,
    };

/// An environment whose operations run through `backend`, over a workspace
/// `root` and `cwd` the runner already validated as canonical, for a host
/// that cannot block on the runner, such as a wasm32 Worker. Nothing is sent
/// to construct it: the paths are checked only lexically, and the runner
/// checks both against its own canonical workspace on every enveloped
/// request. Its descriptor pins the root's object identity, so live checks
/// compare the paths. Its process sessions are the line's sessions on the
/// runner, awaited in place.
///
/// # Errors
///
/// Refuses a relative root, a cwd outside the root or with `..`, and paths
/// that are not UTF-8.
pub fn runner_environment_validated(
    scope: ExecutionEnvironmentScope,
    root: impl AsRef<Path>,
    cwd: impl AsRef<Path>,
    config: ExecutionEnvironmentConfig,
    backend: Arc<RunnerBackend>,
) -> Result<ExecutionEnvironment, ExecutionEnvironmentError> {
    /// The runner's own answer, already in hand: each path is canonical.
    struct Validated;
    impl crate::WorkspaceProbe for Validated {
        fn canonicalize(
            &self,
            path: &Path,
        ) -> Result<Option<std::path::PathBuf>, crate::ProbeError> {
            Ok(crate::environment::is_absolute(path).then(|| path.to_path_buf()))
        }
        fn is_file(&self, _path: &Path) -> Result<bool, crate::ProbeError> {
            Err(crate::ProbeError::Unavailable)
        }
        fn tree_bytes(&self, _path: &Path) -> Result<Option<u64>, crate::ProbeError> {
            Err(crate::ProbeError::Unavailable)
        }
    }
    let (root, cwd) = (root.as_ref(), cwd.as_ref());
    if [root, cwd].iter().any(|path| {
        path.components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    }) {
        return Err(workspace_refusal());
    }
    let workspace = crate::WorkspacePolicy::on_runner(root, cwd, &Validated)
        .map_err(|_| workspace_refusal())?;
    let link = backend.link();
    let backend: Arc<dyn ExecutionBackend> = backend;
    let mut environment = ExecutionEnvironment::from_workspace_backend_and_identity(
        scope,
        workspace,
        config,
        backend,
        Some(PINNED_RUNNER_ROOT),
    )?;
    environment.runner_link = Some(link);
    Ok(environment)
}

impl ExecutionEnvironment {
    /// Notifies runner transport only after the owning driver operation's
    /// terminal checkpoint is committed. Direct local execution needs no hook.
    pub fn driver_operation_settled(&self, call_id: CallId, attempt_id: AttemptId) {
        let Some(owner) = self.line_owner else {
            return;
        };
        if let Some(link) = &self.runner_link {
            link.driver_operation_settled(owner, call_id, attempt_id);
        }
    }
    /// The placement hold of this node's runner, when it runs on a placed
    /// runner: a driver waits on it before new paid model work.
    #[doc(hidden)]
    #[must_use]
    pub fn placement_gate(&self) -> Option<PlacementGate> {
        self.runner_link.as_ref().and_then(|link| link.placement())
    }

    /// Pins the executor of this node's runner link. This live service fact
    /// is not part of its frozen execution descriptor.
    #[must_use]
    pub fn with_runner_runtime(mut self, runtime: tokio::runtime::Handle) -> Self {
        self.runner_runtime = Some(runtime);
        self
    }
}

/// The descriptor a runner presents for `environment`'s backend under the
/// runner identity `runner`, as its hello carries it.
///
/// # Errors
///
/// Refuses the reserved `local` runner id.
pub fn runner_descriptor(
    environment: &ExecutionEnvironment,
    runner: RunnerId,
) -> Result<Value, ExecutionEnvironmentError> {
    if runner.is_local() {
        return Err(ExecutionEnvironmentError::new(
            ExecutionEnvironmentErrorKind::InvalidIdentity,
            "a runner presents a runner id other than local",
        ));
    }
    let mut descriptor = environment.descriptor().backend().clone();
    descriptor.runner_id = Some(runner);
    serde_json::to_value(&descriptor).map_err(|_| {
        ExecutionEnvironmentError::new(
            ExecutionEnvironmentErrorKind::InvalidIdentity,
            "runner descriptor could not be encoded",
        )
    })
}

/// Why the runner side answered no result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServeFailure {
    /// The verb is not one this part answers; nothing ran.
    Unsupported,
    /// The operation ran, or was refused, with this error in this seam's
    /// schema.
    Backend {
        /// The error.
        error: Value,
        /// Whether the operation provably had no effect.
        proven_no_effect: bool,
    },
}

/// An owned future answering one served operation.
pub type ServeFuture = Pin<Box<dyn Future<Output = Result<Value, ServeFailure>> + Send>>;

/// Answers one environment operation from `environment`, as the runner side
/// of a link. The request must name `environment`'s own workspace; a verb of
/// another family is [`ServeFailure::Unsupported`].
pub fn serve(
    environment: &ExecutionEnvironment,
    verb: &str,
    payload: Value,
    control: OperationContext,
) -> ServeFuture {
    let Some(verb) =
        RunnerVerb::parse(verb).filter(|verb| verb.family() == RunnerVerbFamily::Environment)
    else {
        return Box::pin(std::future::ready(Err(ServeFailure::Unsupported)));
    };
    let request = match wire::open_envelope(environment, payload) {
        Ok(request) => request,
        Err(error) => return Box::pin(std::future::ready(Err(backend_failure(&error)))),
    };
    let environment = environment.clone();
    Box::pin(async move {
        let answer = async {
            match verb {
                RunnerVerb::WorkspaceChanges => {
                    let request = wire::decode_changes_request(request)?;
                    wire::encode_changes_answer(
                        &environment.workspace_changes(request, control).await?,
                    )
                }
                RunnerVerb::ReadWorkspace => {
                    let request = wire::decode_read_request(request)?;
                    wire::to_value(&environment.read_workspace(request, control).await?)
                }
                RunnerVerb::QueryRepository => {
                    let query = wire::decode_query(&request)?;
                    wire::to_value(&environment.query_repository(query, control).await?)
                }
                RunnerVerb::MutateWorkspace => {
                    let transaction = wire::decode_transaction(request)?;
                    wire::to_value(&environment.mutate_workspace(transaction, control).await?)
                        .map_err(effect_failed)
                }
                _ => {
                    let request = wire::decode_process_request(request)?;
                    wire::to_value(
                        &environment
                            .execute_literal_process(request, control)
                            .await?,
                    )
                    .map_err(effect_failed)
                }
            }
        };
        answer.await.map_err(|error| backend_failure(&error))
    })
}

/// The workspace root and cwd a request names, as the runner knows them;
/// `None` for a request that names none. A runner uses it to find, or
/// register, the environment that answers the request.
#[must_use]
pub fn requested_workspace(payload: &Value) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    wire::envelope_workspace(payload)
}

/// Checks a presented root and cwd against the runner's canonical workspace.
///
/// # Errors
///
/// Refuses a different root or cwd without disclosing either path.
pub fn check_workspace(
    environment: &ExecutionEnvironment,
    root: &Path,
    cwd: &Path,
) -> Result<(), ServeFailure> {
    wire::check_workspace(environment, root, cwd).map_err(|error| backend_failure(&error))
}

/// Waits for `effect` on a thread of its own, so a synchronous caller on
/// any thread, async worker or not, gets the runner's answer.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn wait_on<T: Send>(
    runtime: &tokio::runtime::Handle,
    effect: impl Future<Output = T> + Send,
) -> Result<T, ExecutionBackendError> {
    std::thread::scope(|scope| scope.spawn(|| runtime.block_on(effect)).join())
        .map_err(|_| waiter_failed())
}

/// `environment`'s process-session service on its runner, whose link runs
/// on `runtime`, adopted as the environment's service, its job events
/// reporting at once: a session on another runner without a durable restore.
/// A wasm32 host names no runtime.
///
/// # Errors
///
/// The service could not be allocated.
pub fn adopt_runner_process_sessions(
    environment: &ExecutionEnvironment,
    #[cfg(not(target_arch = "wasm32"))] runtime: &tokio::runtime::Handle,
) -> Result<crate::JoinedProcessSessions, ExecutionBackendError> {
    let sessions = environment.runner_process_sessions(
        #[cfg(not(target_arch = "wasm32"))]
        Some(runtime),
    )?;
    sessions.settle_runner_jobs();
    environment.adopt_joined_process_sessions(&sessions);
    Ok(sessions)
}

/// The error of a runner effect whose waiting thread failed: it may have run.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn waiter_failed() -> ExecutionBackendError {
    ExecutionBackendError::new(
        ExecutionBackendErrorKind::RecoveryRequired,
        "the runner effect's waiter failed; its outcome is unknown",
    )
}

/// The error a runner answers in place of a result too large for one frame.
/// The operation ran, so its outcome is not proven to have had no effect.
#[must_use]
pub fn answer_too_large() -> Value {
    wire::encode_error(
        &backend_error(
            ExecutionBackendErrorKind::ResourceLimit,
            "the runner's answer exceeds its frame limit",
        )
        .with_proven_no_effect(false),
    )
}

/// The answer to a request for a workspace the runner could not open; it
/// had no effect.
#[must_use]
pub fn environment_failure(error: &ExecutionEnvironmentError) -> ServeFailure {
    backend_failure(&ExecutionBackendError::new(
        ExecutionBackendErrorKind::WorkspacePolicy,
        format!("the runner could not open the workspace: {error}"),
    ))
}

/// A runner-side error as the answer it becomes.
#[must_use]
pub fn serve_failure(error: &ExecutionBackendError) -> ServeFailure {
    backend_failure(error)
}

/// A foreground effect fenced out before its process dispatch.
#[must_use]
pub fn lost_process_owner() -> ServeFailure {
    backend_failure(&ExecutionBackendError::new(
        ExecutionBackendErrorKind::IdentityMismatch,
        "the process owner lost authority before dispatch",
    ))
}

/// A dispatched control whose original worker can no longer prove its outcome.
#[must_use]
pub fn operation_outcome_unknown(detail: &str) -> ServeFailure {
    backend_failure(&ExecutionBackendError::new(
        ExecutionBackendErrorKind::RecoveryRequired,
        detail,
    ))
}

fn backend_failure(error: &ExecutionBackendError) -> ServeFailure {
    ServeFailure::Backend {
        error: wire::encode_error(error),
        proven_no_effect: error.proven_no_effect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
