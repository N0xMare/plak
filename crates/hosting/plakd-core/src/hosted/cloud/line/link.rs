//! The hosted line's tool links (chapter 01 §8.4, §8.5). Native coding
//! packs run over a [`RunnerBackend`] whose [`RunnerLink`] only queues each
//! call to the line object. The object keys, journals, fences and sends it
//! over its own runner channel, and answers in the runner seam's schema.
//!
//! [`RunnerBackend`]: plakous::tools::runner::RunnerBackend

use std::sync::Arc;

use futures_channel::{mpsc, oneshot};
use futures_util::future::{Either, select};
use plakous::model::{AttemptId, CallId};
use plakous::runner::protocol::LineOwner;
use plakous::tools::runner::{RunnerCall, RunnerCallFuture, RunnerFailure, RunnerLink};
use plakous::tools::{ToolContext, ToolRuntimeError, ToolRuntimeErrorKind};
use serde_json::Value;

use super::runner::Placement;

/// Queue one history or topology request. Prefer a ready answer over
/// simultaneous cancellation, and report either closed channel as unavailable.
pub(super) async fn actor_call<Message, Reply>(
    sender: &mpsc::UnboundedSender<Message>,
    request: impl FnOnce(oneshot::Sender<Reply>) -> Message,
    context: &ToolContext,
    unavailable: &'static str,
    cancelled: &'static str,
) -> Result<Reply, ToolRuntimeError> {
    let closed = || ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, unavailable);
    let (reply, receiver) = oneshot::channel();
    sender
        .unbounded_send(request(reply))
        .map_err(|_| closed())?;
    let cancellation = std::pin::pin!(context.cancellation().cancelled());
    match select(receiver, cancellation).await {
        Either::Left((answer, _)) => answer.map_err(|_| closed()),
        Either::Right(_) => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::Cancelled,
            cancelled,
        )),
    }
}

/// One queued runner call and where its answer goes.
pub struct ToolJob {
    /// The call, as a backend or process session made it.
    pub call: RunnerCall,
    /// Its answer, in the runner seam's schema.
    pub reply: oneshot::Sender<Result<Value, RunnerFailure>>,
}

/// What the line's runner link queues to the line object.
pub enum LinkJob {
    /// A runner call to make.
    Call(ToolJob),
    /// The driver committed a tool call's terminal operation: a foreground
    /// process that call started and never promoted may be stopped.
    Settled {
        /// The owner the call ran under.
        owner: plakous::tools::LineOwner,
        /// `"{call}:{attempt}"`, the runner's foreground key.
        call_key: String,
    },
}

/// The `Send + Sync` link a line's runner backend holds. The line object
/// serves the queue on its own thread; a call made while it is gone is
/// refused unsent.
pub struct LineRunnerLink {
    jobs: mpsc::UnboundedSender<LinkJob>,
}

impl LineRunnerLink {
    /// A link that queues to `jobs`.
    #[must_use]
    pub const fn new(jobs: mpsc::UnboundedSender<LinkJob>) -> Self {
        Self { jobs }
    }
}

impl RunnerLink for LineRunnerLink {
    fn driver_operation_settled(
        &self,
        owner: plakous::tools::LineOwner,
        call_id: CallId,
        attempt_id: AttemptId,
    ) {
        let _ = self.jobs.unbounded_send(LinkJob::Settled {
            owner,
            call_key: format!("{call_id}:{attempt_id}"),
        });
    }

    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        let (reply, answer) = oneshot::channel();
        let sent = self
            .jobs
            .unbounded_send(LinkJob::Call(ToolJob { call, reply }))
            .map_err(|_| RunnerFailure::NotSent("the line's runner channel is closed".into()));
        Box::pin(async move {
            sent?;
            answer.await.map_err(|_| {
                RunnerFailure::OutcomeUnknown("the line stopped before the runner answered".into())
            })?
        })
    }
}

/// The runner tools a line offers its agent, and where they run. A line
/// whose session names no runner, or whose runner this deployment cannot
/// reach, has none.
#[derive(Default)]
pub struct RunnerTools {
    /// The runner workspace and the backend the agent's environment runs on.
    pub runner: Option<LineRunner>,
    /// The shell tool a line created before its runner facts were frozen
    /// keeps, in place of the coding tools.
    pub legacy: Option<super::shell::LegacyShell>,
}

impl RunnerTools {
    /// The runner workspace the line's tools run in, if it has any.
    #[must_use]
    pub fn placement(&self) -> Option<&Placement> {
        self.runner
            .as_ref()
            .map(|runner| &runner.placement)
            .or_else(|| self.legacy.as_ref().map(|shell| &shell.placement))
    }
}

/// A line placed on a reachable runner.
pub struct LineRunner {
    /// The runner workspace the tools run in.
    pub placement: Placement,
    /// The runner's hello descriptor, frozen at create, which the backend
    /// presents.
    pub descriptor: Value,
    /// The link the backend sends through.
    pub link: Arc<LineRunnerLink>,
    /// The discovered `AGENTS.md` sources and skills, frozen at create.
    pub sources: super::sources::PromptSources,
}

/// The runner protocol's owner for a tools-crate owner.
#[must_use]
pub fn wire_owner(owner: &plakous::tools::LineOwner) -> LineOwner {
    LineOwner {
        line: owner.line().to_string(),
        generation: owner.generation(),
        branch: owner.branch().to_string(),
        fence: owner.fence(),
    }
}
