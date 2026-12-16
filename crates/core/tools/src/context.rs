//! Owned execution context, workspace containment, and bounded progress.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, Digest, RunId, Timestamp, TurnId,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::{
    EffectAuthorizationGrant, ExecutionEnvironment, ToolRuntimeError, ToolRuntimeErrorKind,
};

const MAX_PROGRESS_MESSAGE_BYTES: usize = 4_096;

/// Truthful execution-isolation classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum IsolationLevel {
    /// Execution occurs with the embedding host process's authority.
    Host,
}

/// Canonical workspace path policy used by every filesystem-aware tool.
#[derive(Clone)]
pub struct WorkspacePolicy {
    root: Arc<PathBuf>,
    cwd: Arc<PathBuf>,
    isolation: IsolationLevel,
    /// Observational mutate-lease generation. Excluded from environment identity.
    generation: Arc<AtomicU64>,
    stamp_generation: bool,
}

impl WorkspacePolicy {
    /// A logical root for a host that grants no workspace or tool authority.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub fn without_workspace() -> Self {
        let root = Arc::new(PathBuf::from("/"));
        Self {
            root: Arc::clone(&root),
            cwd: root,
            isolation: IsolationLevel::Host,
            generation: Arc::new(AtomicU64::new(0)),
            stamp_generation: false,
        }
    }

    /// Builds lexical policy from paths freshly resolved by their owning
    /// runner. No same-spelled host path is inspected.
    ///
    /// # Errors
    /// Refuses unavailable paths, traversal or cwd escape.
    pub fn on_runner(
        root: &Path,
        cwd: &Path,
        probe: &dyn crate::WorkspaceProbe,
    ) -> Result<Self, ToolRuntimeError> {
        let root = probe
            .canonicalize(root)
            .map_err(|_| workspace_error("runner workspace unavailable"))?
            .ok_or_else(|| workspace_error("runner workspace root is missing"))?;
        let relative = workspace_relative_suffix(&root, cwd)?;
        let cwd = probe
            .canonicalize(&root.join(relative))
            .map_err(|_| workspace_error("runner workspace unavailable"))?
            .ok_or_else(|| workspace_error("runner workspace cwd is missing"))?;
        if !cwd.starts_with(&root) {
            return Err(workspace_error("runner workspace cwd escapes root"));
        }
        Ok(Self {
            root: Arc::new(root),
            cwd: Arc::new(cwd),
            isolation: IsolationLevel::Host,
            generation: Arc::new(AtomicU64::new(0)),
            stamp_generation: false,
        })
    }
    /// Creates a policy after canonicalizing an existing workspace root.
    ///
    /// `cwd` may be relative to the root or absolute, including through symlinked
    /// ancestors. It must already exist and resolve beneath the canonical root.
    /// Parent traversal is refused in either spelling.
    /// Host mode is reported by default; path containment does not confine process tools.
    ///
    /// # Errors
    ///
    /// Returns a workspace-policy error for I/O failure, traversal, or escape.
    pub fn host(root: impl AsRef<Path>, cwd: impl AsRef<Path>) -> Result<Self, ToolRuntimeError> {
        let root = canonicalize_safe(root.as_ref(), "workspace root could not be resolved")?;
        let cwd = cwd.as_ref();
        if cwd.components().any(|part| part == Component::ParentDir) {
            return Err(workspace_error(
                "workspace current directory contains parent traversal",
            ));
        }
        let absolute_cwd = crate::environment::is_absolute(cwd)
            .then(|| canonicalize_safe(cwd, "workspace current directory could not be resolved"))
            .transpose()?;
        let relative_cwd =
            workspace_relative_suffix(&root, absolute_cwd.as_deref().unwrap_or(cwd))?;
        let cwd = canonicalize_safe(
            &root.join(relative_cwd),
            "workspace current directory could not be resolved",
        )?;
        if !cwd.starts_with(&root) {
            return Err(workspace_error(
                "workspace current directory escapes the root",
            ));
        }
        Ok(Self {
            root: Arc::new(root),
            cwd: Arc::new(cwd),
            isolation: IsolationLevel::Host,
            generation: Arc::new(AtomicU64::new(0)),
            stamp_generation: false,
        })
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// Returns the canonical current directory.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        self.cwd.as_path()
    }

    /// Returns the truthful host isolation level.
    #[must_use]
    pub const fn isolation(&self) -> IsolationLevel {
        self.isolation
    }

    /// Share a live workspace generation counter for Read/Grep torn-read stamps.
    ///
    /// Not part of execution-environment identity. Host tree occupancy bumps the
    /// counter when a mutate lease publishes.
    #[must_use]
    pub fn with_generation_stamp(mut self, generation: Arc<AtomicU64>) -> Self {
        self.generation = generation;
        self.stamp_generation = true;
        self
    }

    /// Current workspace generation when this policy was constructed as a stamp.
    #[must_use]
    pub fn generation_stamp(&self) -> Option<u64> {
        self.stamp_generation
            .then(|| self.generation.load(Ordering::SeqCst))
    }

    /// Lowers a model-supplied path onto the workspace-relative suffix.
    ///
    /// An absolute path is accepted only when the canonical root is a
    /// lexical prefix of that path (the root itself or a descendant). Traversal
    /// and paths outside the root are refused. Internals stay relative.
    ///
    /// # Errors
    ///
    /// Returns a workspace-policy error when the path is not contained.
    pub fn relative_input(&self, path: impl AsRef<Path>) -> Result<PathBuf, ToolRuntimeError> {
        workspace_relative_suffix(self.root.as_path(), path.as_ref())
    }

    /// Resolves an existing path and rejects traversal or symlink escape.
    ///
    /// # Errors
    ///
    /// Returns a workspace-policy error when the path is invalid, absent, or
    /// resolves outside the canonical workspace root. An absent path is the
    /// backend's `path does not exist: <relative path>` refusal.
    pub fn resolve_existing(&self, path: impl AsRef<Path>) -> Result<PathBuf, ToolRuntimeError> {
        let relative = self.relative_input(path)?;
        let resolved = std::fs::canonicalize(self.root.join(&relative)).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                return crate::backend_runtime_error(crate::environment::workspace_path_not_found(
                    &relative,
                ));
            }
            ToolRuntimeError::from_sensitive_source(
                ToolRuntimeErrorKind::WorkspacePolicy,
                "workspace path could not be resolved",
                &error,
            )
        })?;
        self.ensure_contained(resolved)
    }

    fn ensure_contained(&self, resolved: PathBuf) -> Result<PathBuf, ToolRuntimeError> {
        if resolved.starts_with(self.root.as_path()) {
            Ok(resolved)
        } else {
            Err(workspace_error("workspace path resolves outside the root"))
        }
    }
}

impl fmt::Debug for WorkspacePolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspacePolicy")
            .field("root", &"<redacted>")
            .field("cwd", &"<redacted>")
            .field("isolation", &self.isolation)
            .finish_non_exhaustive()
    }
}

/// One bounded, ordered tool-progress update.
#[derive(Clone, Eq, PartialEq)]
pub struct ToolProgress {
    sequence: u64,
    call_id: CallId,
    timestamp: Timestamp,
    message: String,
    completed: Option<u64>,
    total: Option<u64>,
}

impl ToolProgress {
    /// Returns the monotonically increasing per-call sequence.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the correlated canonical call ID.
    #[must_use]
    pub const fn call_id(&self) -> CallId {
        self.call_id
    }

    /// Returns injected event time.
    #[must_use]
    pub const fn timestamp(&self) -> Timestamp {
        self.timestamp
    }

    /// Returns bounded model-independent progress text.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns completed units when reported.
    #[must_use]
    pub const fn completed(&self) -> Option<u64> {
        self.completed
    }

    /// Returns total units when reported.
    #[must_use]
    pub const fn total(&self) -> Option<u64> {
        self.total
    }
}

impl fmt::Debug for ToolProgress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolProgress")
            .field("sequence", &self.sequence)
            .field("call_id", &self.call_id)
            .field("timestamp", &self.timestamp)
            .field("message_bytes", &self.message.len())
            .field("message", &"<redacted>")
            .field("completed", &self.completed)
            .field("total", &self.total)
            .finish()
    }
}

#[derive(Debug)]
struct ProgressLifecycle {
    sequence: u64,
    closed: bool,
    sender: Option<mpsc::Sender<ToolProgress>>,
}

struct ProgressState {
    lifecycle: Mutex<ProgressLifecycle>,
    call_id: CallId,
    clock: Arc<dyn Clock>,
}

/// Cloneable non-blocking sink backed by a bounded channel.
#[derive(Clone)]
pub struct ProgressSink {
    state: Arc<ProgressState>,
}

impl fmt::Debug for ProgressSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let closed = match self.state.lifecycle.lock() {
            Ok(lifecycle) => lifecycle.closed,
            Err(poisoned) => poisoned.into_inner().closed,
        };
        formatter
            .debug_struct("ProgressSink")
            .field("call_id", &self.state.call_id)
            .field("closed", &closed)
            .finish_non_exhaustive()
    }
}

impl ProgressSink {
    /// Creates a bounded progress sink and its single consumer.
    ///
    /// # Errors
    ///
    /// Returns a resource-limit error when `capacity` is zero or exceeds the
    /// maximum supported by the asynchronous channel.
    pub fn channel(
        capacity: usize,
        call_id: CallId,
        clock: Arc<dyn Clock>,
    ) -> Result<(Self, ProgressReceiver), ToolRuntimeError> {
        if capacity == 0 {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::ResourceLimit,
                "progress channel capacity must be nonzero",
            ));
        }
        if capacity > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::ResourceLimit,
                "progress channel capacity exceeds supported bounds",
            ));
        }
        let (sender, receiver) = mpsc::channel(capacity);
        Ok((
            Self {
                state: Arc::new(ProgressState {
                    lifecycle: Mutex::new(ProgressLifecycle {
                        sequence: 0,
                        closed: false,
                        sender: Some(sender),
                    }),
                    call_id,
                    clock,
                }),
            },
            ProgressReceiver {
                receiver: AsyncMutex::new(receiver),
            },
        ))
    }

    /// Emits progress without blocking execution.
    ///
    /// Saturated updates are coalesced by dropping the new update. Reporting
    /// after terminal close is suppressed.
    ///
    /// # Errors
    ///
    /// Returns a resource error for oversized text or inconsistent units.
    pub fn report(
        &self,
        message: impl Into<String>,
        completed: Option<u64>,
        total: Option<u64>,
    ) -> Result<(), ToolRuntimeError> {
        let message = message.into();
        if message.len() > MAX_PROGRESS_MESSAGE_BYTES {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::ResourceLimit,
                "tool progress message exceeds its byte limit",
            ));
        }
        if completed.zip(total).is_some_and(|(done, all)| done > all) {
            return Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                "tool progress completed units exceed total units",
            ));
        }
        let mut lifecycle = match self.state.lifecycle.lock() {
            Ok(lifecycle) => lifecycle,
            Err(poisoned) => poisoned.into_inner(),
        };
        if lifecycle.closed {
            return Ok(());
        }
        let sequence = lifecycle.sequence;
        lifecycle.sequence = lifecycle.sequence.saturating_add(1);
        let progress = ToolProgress {
            sequence,
            call_id: self.state.call_id,
            timestamp: self.state.clock.now(),
            message,
            completed,
            total,
        };
        let Some(sender) = lifecycle.sender.as_ref() else {
            return Ok(());
        };
        match sender.try_send(progress) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                lifecycle.closed = true;
                lifecycle.sender = None;
                Ok(())
            }
        }
    }

    /// Suppresses all later updates after a terminal result.
    pub fn close(&self) {
        let mut lifecycle = match self.state.lifecycle.lock() {
            Ok(lifecycle) => lifecycle,
            Err(poisoned) => poisoned.into_inner(),
        };
        lifecycle.closed = true;
        lifecycle.sender = None;
    }

    /// Returns the canonical call identity bound to this sink.
    #[must_use]
    pub fn call_id(&self) -> CallId {
        self.state.call_id
    }
}

/// Single consumer for a bounded progress channel.
pub struct ProgressReceiver {
    receiver: AsyncMutex<mpsc::Receiver<ToolProgress>>,
}

impl fmt::Debug for ProgressReceiver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProgressReceiver")
            .finish_non_exhaustive()
    }
}

impl ProgressReceiver {
    /// Attempts to receive one update without blocking.
    #[must_use]
    pub fn try_recv(&self) -> Option<ToolProgress> {
        self.receiver.try_lock().ok()?.try_recv().ok()
    }

    /// Receives the next update asynchronously.
    ///
    /// Returns `None` after the sink is closed and all buffered updates have
    /// been received.
    pub async fn recv(&self) -> Option<ToolProgress> {
        self.receiver.lock().await.recv().await
    }
}

/// Boxed acknowledgement returned at the exact local-tool dispatch boundary.
/// Turn-scoped yield request, distinct from cancellation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolPreempt {
    /// No yield is requested.
    #[default]
    None,
    /// A queued instruction must reach the model.
    Steer,
    /// Host information is ready at the next safe boundary.
    /// The bool is true for unread mail, which earns a fixed end-turn reason.
    Notice(bool),
    /// Explicit edge-triggered request to background in-flight processes.
    Background,
}

impl ToolPreempt {
    /// Reports a cooperative host-notice yield, with either information reason.
    #[must_use]
    pub const fn is_notice(self) -> bool {
        matches!(self, Self::Notice(_))
    }

    /// Model-visible reason when unread host mail caused this partial result.
    #[must_use]
    pub const fn notice_reason(self) -> Option<&'static str> {
        if matches!(self, Self::Notice(true)) {
            Some("New messages are waiting; end this turn to receive them.")
        } else {
            None
        }
    }
}

/// Owned, cloneable context supplied to an executing tool.
#[derive(Clone)]
pub struct ToolContext {
    run_id: RunId,
    turn_id: TurnId,
    attempt_id: AttemptId,
    call_id: CallId,
    cancellation: CancellationToken,
    preempt: tokio::sync::watch::Receiver<ToolPreempt>,
    deadline: Option<Timestamp>,
    clock: Arc<dyn Clock>,
    environment: Arc<ExecutionEnvironment>,
    authorization_grant: EffectAuthorizationGrant,
    progress: ProgressSink,
    claim_evidence: Option<Digest>,
    lookup_only: bool,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolContext")
            .field("run_id", &self.run_id)
            .field("turn_id", &self.turn_id)
            .field("attempt_id", &self.attempt_id)
            .field("call_id", &self.call_id)
            .field("cancellation", &self.cancellation)
            .field("deadline", &self.deadline)
            .field("environment", &"<bound>")
            .field("authorization_grant", &self.authorization_grant)
            .field("progress", &self.progress)
            .field("lookup_only", &self.lookup_only)
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    /// Creates a complete owned execution context from injected dependencies.
    #[must_use]
    pub(crate) fn authorized(
        run_id: RunId,
        turn_id: TurnId,
        attempt_id: AttemptId,
        cancellation: CancellationToken,
        deadline: Option<Timestamp>,
        clock: Arc<dyn Clock>,
        environment: Arc<ExecutionEnvironment>,
        authorization_grant: EffectAuthorizationGrant,
        progress: ProgressSink,
    ) -> Self {
        Self {
            run_id,
            turn_id,
            attempt_id,
            call_id: progress.call_id(),
            cancellation,
            preempt: tokio::sync::watch::channel(ToolPreempt::None).1,
            deadline,
            clock,
            environment,
            authorization_grant,
            progress,
            claim_evidence: None,
            lookup_only: false,
        }
    }

    /// Marks this call as one that may already have been sent under its
    /// key: a keyed effect may only look up what its key recorded, and an
    /// effect whose key nothing recorded is not sent.
    #[must_use]
    pub(crate) const fn with_lookup_only(mut self) -> Self {
        self.lookup_only = true;
        self
    }

    /// The same context with `grant` authorizing a different invocation, such
    /// as the deferred tool a `tool_call` runs.
    #[must_use]
    pub(crate) fn with_authorization_grant(mut self, grant: EffectAuthorizationGrant) -> Self {
        self.authorization_grant = grant;
        self
    }

    /// Whether a keyed effect of this call may only be looked up, never
    /// sent as new: it was sent before under its key.
    #[must_use]
    pub const fn lookup_only(&self) -> bool {
        self.lookup_only
    }

    /// Binds the session's persisted claim evidence for this invocation's
    /// effect, which a runner link journals so recovery can prove it.
    #[must_use]
    pub(crate) const fn with_claim_evidence(mut self, claim: Digest) -> Self {
        self.claim_evidence = Some(claim);
        self
    }

    /// The session's persisted claim evidence for a durably claimed effect;
    /// `None` for a read or an unclaimed call.
    #[must_use]
    pub const fn claim_evidence(&self) -> Option<Digest> {
        self.claim_evidence
    }

    /// Returns the run identity.
    #[must_use]
    pub const fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Returns the turn identity.
    #[must_use]
    pub const fn turn_id(&self) -> TurnId {
        self.turn_id
    }

    /// Returns the tool attempt identity.
    #[must_use]
    pub const fn attempt_id(&self) -> AttemptId {
        self.attempt_id
    }

    /// Returns the call identity bound to the progress path.
    #[must_use]
    pub const fn call_id(&self) -> CallId {
        self.call_id
    }

    /// Returns cooperative cancellation.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Returns the turn's yield signal. The default receiver never fires.
    #[must_use]
    pub const fn preempt(&self) -> &tokio::sync::watch::Receiver<ToolPreempt> {
        &self.preempt
    }

    /// Binds the caller's turn-scoped yield signal without changing cancellation.
    #[must_use]
    pub fn with_preempt(mut self, preempt: tokio::sync::watch::Receiver<ToolPreempt>) -> Self {
        self.preempt = preempt;
        self
    }

    /// Returns the optional absolute deadline.
    #[must_use]
    pub const fn deadline(&self) -> Option<Timestamp> {
        self.deadline
    }

    /// Returns time from the injected clock.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Returns the canonical workspace policy.
    #[must_use]
    pub fn workspace(&self) -> &WorkspacePolicy {
        self.environment.workspace()
    }

    /// Returns the exact execution environment authorized for this invocation.
    #[must_use]
    pub const fn environment(&self) -> &Arc<ExecutionEnvironment> {
        &self.environment
    }

    /// Returns the policy or operator grant authorizing this exact invocation.
    #[must_use]
    pub const fn authorization_grant(&self) -> &EffectAuthorizationGrant {
        &self.authorization_grant
    }

    /// Returns the bounded progress sink.
    #[must_use]
    pub const fn progress(&self) -> &ProgressSink {
        &self.progress
    }

    /// Fails promptly when cancellation was already requested.
    ///
    /// # Errors
    ///
    /// Returns [`ToolRuntimeErrorKind::Cancelled`] after cancellation.
    pub fn check_cancelled(&self) -> Result<(), ToolRuntimeError> {
        if self.cancellation.is_cancelled() {
            Err(ToolRuntimeError::new(
                ToolRuntimeErrorKind::Cancelled,
                "tool execution was cancelled",
            ))
        } else {
            Ok(())
        }
    }
}

/// The rule spec 04 §2.1 states, in the words the reader of a refusal needs.
///
/// The old text — "workspace paths must be relative and cannot traverse
/// parents" — described neither the rule nor what was wrong with the path. An
/// absolute path *is* accepted when it is inside the workspace root, so a
/// reader who took the message literally rewrote a path that was already fine,
/// and a reader who passed an outside path was never told that was the problem.
const PATH_RULE: &str = "file tools accept a path inside the workspace root: a relative path, or an absolute path under the root; `..` may not climb above the root";

/// What this containment does *not* cover (spec 04 §2.2).
///
/// A reader who is refused a path here and then watches `Bash` read the same
/// path concludes that one of the two is broken. Neither is: process tools
/// receive a bounded environment and a process group, not a fence, so an
/// arbitrary executable can reach whatever the host user can.
///
/// The line is about the *command*, not the tool. The shell tool's own
/// arguments are contained: spec 04 §2.1 gives a process-tool working directory
/// the per-component symlink check and a re-verification that it is still under
/// the root, and the execution backend refuses an outside path with this same
/// wording. Saying "the shell tool is not path-contained" would trade one
/// misleading sentence for another.
const SHELL_DIFFERS: &str =
    "a command the shell tool runs is not bound by this rule and can reach outside the root";

fn validate_relative(path: &Path) -> Result<PathBuf, ToolRuntimeError> {
    if crate::environment::is_absolute(path)
        || matches!(path.components().next(), Some(Component::Prefix(_)))
    {
        return Err(workspace_error(format!(
            "path is outside the workspace root; {PATH_RULE}. {SHELL_DIFFERS}"
        )));
    }
    lexical_normal(path).ok_or_else(|| {
        workspace_error(format!(
            "path leaves the workspace root with `..`; {PATH_RULE}. {SHELL_DIFFERS}"
        ))
    })
}

/// `path` with `.` dropped and each `..` folded into the component before
/// it, or `None` when a `..` would climb above where the path starts. An
/// empty result is `.`.
fn lexical_normal(path: &Path) -> Option<PathBuf> {
    let mut normal = PathBuf::new();
    let mut depth = 0_usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                depth = depth.checked_sub(1)?;
                normal.pop();
            }
            Component::Normal(name) => {
                depth += 1;
                normal.push(name);
            }
            Component::RootDir | Component::Prefix(_) => normal.push(component),
        }
    }
    Some(if normal.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normal
    })
}

/// Lowers an input path onto a workspace-relative suffix under `root`.
///
/// An absolute path is accepted when, after folding its `..` components, the
/// canonical root is a lexical prefix of it (the root itself or a
/// descendant). A relative path may use `..` as long as it never climbs
/// above the root. Symlink containment is the backend's per-component check.
pub(crate) fn workspace_relative_suffix(
    root: &Path,
    path: &Path,
) -> Result<PathBuf, ToolRuntimeError> {
    if !crate::environment::is_absolute(path) {
        return validate_relative(path);
    }
    let outside = || {
        workspace_error(format!(
            "path is outside the workspace root `{}`; {PATH_RULE}. {SHELL_DIFFERS}",
            root.display()
        ))
    };
    let absolute = lexical_normal(path).ok_or_else(outside)?;
    match absolute.strip_prefix(root) {
        Ok(suffix) if suffix.as_os_str().is_empty() => Ok(PathBuf::from(".")),
        Ok(suffix) => validate_relative(suffix),
        // An absolute path under the root is accepted and lowered; only an
        // absolute path *elsewhere* is refused, and that is what it says.
        Err(_) => Err(outside()),
    }
}

fn canonicalize_safe(path: &Path, context: &'static str) -> Result<PathBuf, ToolRuntimeError> {
    std::fs::canonicalize(path).map_err(|error| {
        ToolRuntimeError::from_sensitive_source(
            ToolRuntimeErrorKind::WorkspacePolicy,
            context,
            &error,
        )
    })
}

fn workspace_error(message: impl AsRef<str>) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::WorkspacePolicy, message)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
