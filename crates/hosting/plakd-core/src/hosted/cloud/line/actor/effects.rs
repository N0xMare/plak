//! The line's runner calls: the shell tool's keyed effect calls, owner
//! adoption and renewal, and reconciliation after a reset (chapter 01 §8.4).
//!
//! A call is proven to have had no effect only while nothing was sent: its
//! channel, bind or owner transfer failed before the claim. Once a call is
//! claimed every failure is an unknown outcome, except a replay the runner
//! answers `NotSeen`, which tombstones the key so it can never run.

use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::task::Poll;

use futures_util::StreamExt as _;
use plakous::runner::protocol::{
    HostFrame, LineOwner, Request, RequestClass, RunnerFrame, TransferOwner,
};
use plakous::sessions::{
    RecoverEffectEvidenceOutcome, RecoverEffectEvidenceRequest, RecoveryRequiredReport,
    SessionEffectEvidence, SessionLocator, SessionOperationId, SessionRecoveryAction,
};
use plakous::tools::{ToolExecutorId, ToolOutcome, ToolRuntimeError, ToolRuntimeErrorKind};
use sha2::{Digest as _, Sha256};

use super::super::runner::{self as journal, CallRecord};
use super::super::shell::{self, RunnerTools, SHELL_EXECUTOR, ToolJob};
use super::{Error, LineActor, LineCut, LineHost, Result, failure};
use crate::hosted::cloud::runner::{
    CONTROL_WINDOW_MS, EFFECT_WINDOW_MS, Link, LinkError, RunnerHost, digest, hex,
};

/// Send attempts of one claimed call: one replay on a fresh channel after
/// the first channel was lost.
const SEND_ATTEMPTS: usize = 2;

fn unknown(message: impl AsRef<str>) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, message)
}

fn no_effect(message: impl AsRef<str>) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, message).with_proven_no_effect(true)
}

fn store_error(error: &Error) -> ToolRuntimeError {
    unknown(format!(
        "the line could not record the runner call: {error}"
    ))
}

/// Whether the runner's answer settles its key for good.
const fn terminal(answer: &RunnerFrame) -> bool {
    matches!(
        answer,
        RunnerFrame::Result { .. }
            | RunnerFrame::Error { .. }
            | RunnerFrame::NotSeen { .. }
            | RunnerFrame::StaleRequest { .. }
            | RunnerFrame::Spent { .. }
            | RunnerFrame::Expired { .. }
    )
}

/// The tool's outcome for a runner answer to a claimed call.
fn answer_outcome(answer: &RunnerFrame) -> std::result::Result<ToolOutcome, ToolRuntimeError> {
    match answer {
        RunnerFrame::Result { payload, .. } => shell::result_outcome(payload),
        RunnerFrame::Error { error, .. } => ToolOutcome::failure_text(format!(
            "the runner refused or failed the command: {}",
            error.error
        )),
        // Only a replay is answered NotSeen; the key is tombstoned.
        RunnerFrame::NotSeen { .. } => Err(no_effect("the runner never ran this call")),
        _ => Err(unknown("the runner's outcome for this call is unknown")),
    }
}

/// What tells the model the late answer of a call that recovery already
/// finalized as unknown: a steer, keyed by the call, with its outcome.
fn late_answer(call: &str, attempt: &str, answer: &RunnerFrame) -> Option<(String, String)> {
    let outcome = match answer {
        RunnerFrame::Result { payload, .. } => shell::result_text(payload).ok()?.0,
        RunnerFrame::Error { error, .. } => {
            format!("the runner refused or failed the command: {}", error.error)
        }
        RunnerFrame::NotSeen { .. } => "the runner never ran it".to_owned(),
        _ => return None,
    };
    let key = Sha256::digest(format!("{call}\0{attempt}").as_bytes());
    let command = format!("recovered:{}", hex(&key[..16]));
    let text = format!(
        "The shell call {call} was reported with an unknown outcome when this \
         line restarted. The runner has since returned its result:\n{outcome}"
    );
    Some((command, text))
}

/// How a send of a claimed call ended.
enum Sent {
    /// The runner answered.
    Answer(Box<RunnerFrame>),
    /// The channel was lost: replay on a fresh one.
    Lost,
    /// The answer could not be recorded.
    Failed(ToolRuntimeError),
}

// A function path cannot name the transaction's higher-ranked lifetime.
#[expect(
    clippy::redundant_closure,
    reason = "higher-ranked transaction lifetime"
)]
impl<H: LineHost> LineActor<H> {
    /// The line's tools: the shell tool when its node names a runner. The
    /// tool queues its calls to this actor, which serves them during turns.
    pub(super) fn tools(&self) -> Result<RunnerTools> {
        // A runner this deployment has no relay route for offers no tools.
        let placement = self
            .transaction(|protocol| journal::placement(protocol))?
            .filter(|placement| self.host.runner(&placement.runner).is_some());
        let Some(placement) = placement else {
            self.jobs.borrow_mut().take();
            return Ok(RunnerTools {
                registrations: Vec::new(),
                placement: None,
            });
        };
        let (sender, receiver) = futures_channel::mpsc::unbounded();
        let registration = shell::registration(&placement, sender).map_err(failure)?;
        *self.jobs.borrow_mut() = Some(receiver);
        Ok(RunnerTools {
            registrations: vec![registration],
            placement: Some(placement),
        })
    }

    /// Serves queued tool calls one at a time; never returns.
    pub(super) async fn serve_tools(&self) {
        loop {
            let job = poll_fn(|context| match self.jobs.borrow_mut().as_mut() {
                Some(jobs) => jobs.poll_next_unpin(context),
                None => Poll::Pending,
            })
            .await;
            let Some(job) = job else {
                self.jobs.borrow_mut().take();
                continue;
            };
            let outcome = self.effect(&job).await;
            let _ = job.reply.send(outcome);
        }
    }

    fn runner_host(&self) -> Option<Rc<dyn RunnerHost>> {
        self.link.borrow().as_ref().map(|(_, host)| Rc::clone(host))
    }

    fn drop_link(&self) {
        if let Some((link, _)) = self.link.borrow_mut().take() {
            link.close();
        }
        self.owner.borrow_mut().take();
    }

    /// The live link, or a freshly bound one. A new link holds no owner.
    async fn runner_link(&self) -> std::result::Result<Rc<Link>, LinkError> {
        if let Some((link, _)) = self.link.borrow().as_ref()
            && !link.is_closed()
        {
            return Ok(Rc::clone(link));
        }
        self.drop_link();
        let placement = self
            .transaction(|protocol| journal::placement(protocol))
            .map_err(|error| LinkError::Unavailable(error.to_string()))?
            .ok_or(LinkError::Refused("this line has no runner placement"))?;
        let route = self
            .host
            .runner(&placement.runner)
            .ok_or(LinkError::Refused(
                "the line's runner is not paired with this home",
            ))?;
        let instance = super::super::host_instance(&self.object);
        let link = Link::connect(route.host.as_ref(), route.expected(instance)).await?;
        *self.link.borrow_mut() = Some((Rc::clone(&link), route.host));
        Ok(link)
    }

    /// Makes this instance the runner's holder of `owner` (spec 01 §8.4):
    /// on failure the caller drops the link, which holds no owner, so no
    /// unowned channel stays open with nothing to close it.
    /// the accepted owner again only while this instance holds the line,
    /// otherwise a newer owner transferred from the accepted one. A stale
    /// answer names the accepted owner, from which a newer owner retries
    /// once. The renewal timer starts with the lease.
    async fn adopt(&self, link: &Link, owner: &LineOwner) -> std::result::Result<(), LinkError> {
        if self.owner.borrow().as_ref() == Some(owner) {
            return Ok(());
        }
        let host = self.runner_host().ok_or(LinkError::Closed)?;
        for _ in 0..2 {
            let transfer = TransferOwner {
                control_id: link.next_id(),
                from: self.accepted.borrow().clone(),
                to: owner.clone(),
            };
            let answer = link
                .exchange(
                    host.as_ref(),
                    HostFrame::TransferOwner(transfer),
                    CONTROL_WINDOW_MS,
                )
                .await?;
            match answer {
                RunnerFrame::TransferAccepted {
                    owner_lease_ms,
                    stopped,
                    unpromoted,
                    ..
                } => {
                    if !stopped.is_empty() || !unpromoted.is_empty() {
                        self.host.report(&format!(
                            "line runner transfer: {} foreground call(s) stopped, {} unpromoted",
                            stopped.len(),
                            unpromoted.len()
                        ));
                    }
                    *self.owner.borrow_mut() = Some(owner.clone());
                    *self.accepted.borrow_mut() = Some(owner.clone());
                    self.lease_ms.set(owner_lease_ms);
                    let at = self.host.now_ms() + renewal_delay(owner_lease_ms);
                    self.transaction(|protocol| journal::arm_renewal(protocol, at))
                        .map_err(|error| LinkError::Unavailable(error.to_string()))?;
                    return Ok(());
                }
                RunnerFrame::StaleOwner { current, .. }
                    if owner.is_newer_than(&current)
                        && self.accepted.borrow().as_ref() != Some(&current) =>
                {
                    *self.accepted.borrow_mut() = Some(current);
                }
                RunnerFrame::StaleOwner { current, .. } => {
                    *self.accepted.borrow_mut() = Some(current);
                    return Err(LinkError::Refused(
                        "another holder or a newer owner holds this line on the runner",
                    ));
                }
                _ => return Err(LinkError::Refused("the runner refused the owner transfer")),
            }
        }
        Err(LinkError::Refused("the runner refused the owner transfer"))
    }

    /// Runs one tool call as a keyed effect call. A recorded answer is
    /// returned as is; a claimed call is replayed by key, so the runner
    /// returns its retained outcome and never runs it again.
    pub(in crate::hosted::cloud::line) async fn effect(
        &self,
        job: &ToolJob,
    ) -> std::result::Result<ToolOutcome, ToolRuntimeError> {
        let outcome = self.effect_once(job).await;
        // A settled outcome consumes the call. An unknown one leaves the
        // session's effect unfinalized, so a later recovery must still be
        // able to offer this claim.
        let settled = match &outcome {
            Ok(_) => true,
            Err(error) => error.proven_no_effect(),
        };
        if settled {
            let _ =
                self.transaction(|protocol| journal::consumed(protocol, &job.call, &job.attempt));
        }
        outcome
    }

    async fn effect_once(
        &self,
        job: &ToolJob,
    ) -> std::result::Result<ToolOutcome, ToolRuntimeError> {
        let known = self
            .transaction(|protocol| journal::call(protocol, &job.call, &job.attempt))
            .map_err(|error| store_error(&error))?;
        if let Some(answer) = known.as_ref().and_then(|record| record.answer.as_ref()) {
            return answer_outcome(answer);
        }
        if known.is_none() {
            // Nothing is sent before the claim: failures here prove no effect.
            let digest = digest(&job.operation).map_err(|error| no_effect(error.to_string()))?;
            let link = self
                .runner_link()
                .await
                .map_err(|error| no_effect(error.to_string()))?;
            if let Err(error) = self.adopt(&link, &job.owner).await {
                self.drop_link();
                return Err(no_effect(error.to_string()));
            }
            let request = Request {
                request_id: link.next_id(),
                class: RequestClass::EffectCall {
                    call_id: job.call.clone(),
                    attempt_id: job.attempt.clone(),
                },
                owner: Some(job.owner.clone()),
                deadline_ms: Some(EFFECT_WINDOW_MS),
                digest,
                replay: false,
                age_ms: None,
                operation: job.operation.clone(),
            };
            let now = self.host.now_ms();
            let runner = link.hello().instance.clone();
            self.transaction(|protocol| {
                journal::claim(
                    protocol,
                    &job.call,
                    &job.attempt,
                    &request,
                    &runner,
                    job.claim.as_ref(),
                    now,
                )
            })
            .map_err(|error| no_effect(format!("the line could not claim the call: {error}")))?;
            match self
                .send_recorded(&link, request, &job.call, &job.attempt, true)
                .await
            {
                Sent::Answer(answer) => return answer_outcome(&answer),
                Sent::Failed(error) => return Err(error),
                Sent::Lost => self.drop_link(),
            }
        }
        for _ in 0..SEND_ATTEMPTS {
            match self.replay_claimed(job, &job.owner).await {
                Ok(Some(answer)) => return answer_outcome(&answer),
                Ok(None) => self.drop_link(),
                Err(error) => return Err(error),
            }
        }
        Err(unknown(
            "the runner channel was lost after the call was sent",
        ))
    }

    /// Replays a claimed call as `owner`'s holder. `None` is a lost channel.
    async fn replay_claimed(
        &self,
        job: &ToolJob,
        owner: &LineOwner,
    ) -> std::result::Result<Option<RunnerFrame>, ToolRuntimeError> {
        let Some(record) = self
            .transaction(|protocol| journal::call(protocol, &job.call, &job.attempt))
            .map_err(|error| store_error(&error))?
        else {
            return Err(unknown("the claimed call is missing from the journal"));
        };
        if let Some(answer) = record.answer {
            return Ok(Some(answer));
        }
        let Ok(link) = self.runner_link().await else {
            return Ok(None);
        };
        if self.adopt(&link, owner).await.is_err() {
            self.drop_link();
            return Err(self.settle_if_superseded(&record, owner));
        }
        let Some(request) = self.replay(&link, &record)? else {
            return Err(unknown(
                "the runner restarted after this call was sent; its outcome is unknown",
            ));
        };
        match self
            .send_recorded(&link, request, &record.call, &record.attempt, false)
            .await
        {
            Sent::Answer(answer) => Ok(Some(*answer)),
            Sent::Lost => Ok(None),
            Sent::Failed(error) => Err(error),
        }
    }

    /// A call whose line a newer owner holds can no longer be learned.
    fn settle_if_superseded(&self, record: &CallRecord, owner: &LineOwner) -> ToolRuntimeError {
        let superseded = self
            .accepted
            .borrow()
            .as_ref()
            .is_some_and(|current| current.is_newer_than(owner));
        if superseded {
            let _ = self.transaction(|protocol| journal::unlearnable(protocol, record));
        }
        unknown("this line's runner owner could not be adopted; the call's outcome is unknown")
    }

    /// The journaled request again, under a new request ID, as a replay.
    /// A call sent to another runner instance cannot be proved by a replay:
    /// it is settled unknown and `None` returned.
    fn replay(
        &self,
        link: &Link,
        record: &CallRecord,
    ) -> std::result::Result<Option<Request>, ToolRuntimeError> {
        if record.runner != link.hello().instance {
            self.transaction(|protocol| journal::unlearnable(protocol, record))
                .map_err(|error| store_error(&error))?;
            return Ok(None);
        }
        let mut request = record.request.clone();
        request.request_id = link.next_id();
        request.replay = true;
        request.age_ms = u64::try_from(self.host.now_ms() - record.claimed_at).ok();
        Ok(Some(request))
    }

    /// Sends a claimed request and records a terminal answer before the
    /// runner is told it may forget it.
    async fn send_recorded(
        &self,
        link: &Link,
        request: Request,
        call: &str,
        attempt: &str,
        first: bool,
    ) -> Sent {
        let Some(host) = self.runner_host() else {
            return Sent::Lost;
        };
        let request_id = request.request_id.clone();
        let exchange = link.exchange(host.as_ref(), HostFrame::Request(request), EFFECT_WINDOW_MS);
        // The request is written on the exchange's first poll, before the cut.
        let cut = async {
            if first {
                self.host.cut(LineCut::RunnerSent).await;
            }
        };
        let (answer, ()) = futures_util::future::join(exchange, cut).await;
        let Ok(answer) = answer else {
            return Sent::Lost;
        };
        if !terminal(&answer) {
            return Sent::Answer(Box::new(answer));
        }
        // A call recovery already finalized as unknown cannot change its
        // tool result: the model learns the answer as a steer instead.
        let now = self.host.now_ms();
        let steered = match self.transaction(|protocol| {
            let late = journal::call(protocol, call, attempt)?
                .is_some_and(|record| record.consumed && record.answer.is_none());
            journal::answer(protocol, call, attempt, &answer)?;
            match late.then(|| late_answer(call, attempt, &answer)).flatten() {
                Some((command, text)) => {
                    super::super::queue_line_steer(protocol, &command, &text, now)?;
                    Ok(true)
                }
                None => Ok(false),
            }
        }) {
            Ok(steered) => steered,
            Err(error) => return Sent::Failed(store_error(&error)),
        };
        // A running turn injects the steer now; otherwise the next admitted
        // turn takes it.
        if steered {
            self.wake_steers();
        }
        self.host.cut(LineCut::RunnerAnswered).await;
        // Only a retained result or error is held for an acknowledgement.
        let retained = matches!(
            answer,
            RunnerFrame::Result { .. } | RunnerFrame::Error { .. }
        );
        if !retained || link.send(&HostFrame::Ack { request_id }).is_ok() {
            let _ = self.transaction(|protocol| journal::acked(protocol, call, attempt));
        }
        // The recorded first answer is the outcome, whatever a replay says.
        match self.transaction(|protocol| journal::call(protocol, call, attempt)) {
            Ok(Some(CallRecord {
                answer: Some(recorded),
                ..
            })) => Sent::Answer(Box::new(recorded)),
            _ => Sent::Answer(Box::new(answer)),
        }
    }

    /// After a reset, replays the calls the runner may still hold, as the
    /// reopened session's newer `owner`: it transfers from the runner's
    /// accepted owner, then replays each recorded key, so the answers are
    /// recorded and acknowledged. A line without such calls does not
    /// contact its runner.
    pub(in crate::hosted::cloud::line) async fn reconcile_runner(&self, owner: &LineOwner) {
        let Ok(pending) = self.transaction(|protocol| journal::unsettled(protocol)) else {
            return;
        };
        for record in pending {
            let attempt = async {
                let link = self
                    .runner_link()
                    .await
                    .map_err(|error| unknown(error.to_string()))?;
                if self.adopt(&link, owner).await.is_err() {
                    self.drop_link();
                    return Err(self.settle_if_superseded(&record, owner));
                }
                let Some(request) = self.replay(&link, &record)? else {
                    return Ok(());
                };
                match self
                    .send_recorded(&link, request, &record.call, &record.attempt, false)
                    .await
                {
                    Sent::Answer(_) => Ok(()),
                    Sent::Lost => {
                        self.drop_link();
                        Err(unknown("runner channel lost"))
                    }
                    Sent::Failed(error) => Err(error),
                }
            };
            if let Err(error) = attempt.await {
                self.host
                    .report(&format!("line runner reconciliation: {error}"));
            }
        }
    }

    /// Finalizes the reset-interrupted shell call from its journal claim.
    /// The session checks claim evidence against its own ledger: each
    /// unconsumed claim is offered, newest first, and only the one matching
    /// the obligation finalizes it; a mismatch changes nothing. With no
    /// matching claim the executor never sent the call. A recorded answer is
    /// the call's outcome; a claim without one finalizes as unknown and is
    /// replayed once the session reopens under a newer owner, which the
    /// runner requires: the answer that replay records reaches the model as
    /// a steer. Returns the head to reopen.
    pub(in crate::hosted::cloud::line) async fn recover_effect(
        &self,
        recovery: &RecoveryRequiredReport,
    ) -> Result<SessionLocator> {
        let obligation = recovery
            .obligations()
            .iter()
            .copied()
            .find(|obligation| obligation.action() == SessionRecoveryAction::EffectEvidenceRequired)
            .ok_or(Error::Protocol("line session requires operator recovery"))?;
        let operation_id = obligation.operation_id();
        self.offer_claims(operation_id, |key, evidence, outcome| {
            self.finalize_effect(recovery, operation_id, key, evidence, outcome)
        })
        .await
    }

    /// Offers each unconsumed claim, newest first, then an unsent finalize,
    /// to `offer`, which answers the head once the session accepts one.
    pub(in crate::hosted::cloud::line) async fn offer_claims<F, O>(
        &self,
        operation_id: u64,
        mut offer: O,
    ) -> Result<SessionLocator>
    where
        O: FnMut(String, SessionEffectEvidence, ToolOutcome) -> F,
        F: Future<Output = Option<SessionLocator>>,
    {
        let mut claims = self.transaction(|protocol| journal::unconsumed(protocol))?;
        // The shell tool is mutating, so the session always durably claims
        // it before dispatch and the executor journals that claim; a row
        // without one was never dispatched under a claim and is not offered.
        claims.retain(|record| record.claim.is_some());
        for record in claims.iter().rev() {
            let outcome = match record.answer.as_ref().map(answer_outcome) {
                Some(Ok(outcome)) => outcome,
                Some(Err(error)) => {
                    ToolOutcome::failure_text(error.to_string()).map_err(failure)?
                }
                None => ToolOutcome::failure_text(
                    "the line restarted while the runner ran this call; its outcome is unknown",
                )
                .map_err(failure)?,
            };
            let key = format!("{}:{}", record.call, record.attempt);
            if let Some(target) = offer(
                key,
                SessionEffectEvidence::dispatched(record.claim),
                outcome,
            )
            .await
            {
                self.transaction(|protocol| {
                    journal::consumed(protocol, &record.call, &record.attempt)
                })?;
                return Ok(target);
            }
        }
        let outcome = ToolOutcome::failure_text("the line restarted before this call was sent")
            .map_err(failure)?;
        offer(
            format!("unsent:{operation_id}"),
            SessionEffectEvidence::prepared(),
            outcome,
        )
        .await
        .ok_or(Error::Protocol("the runner effect remains recovery-only"))
    }

    /// One evidence offer; `None` when the session refuses it.
    async fn finalize_effect(
        &self,
        recovery: &RecoveryRequiredReport,
        operation_id: u64,
        key: String,
        evidence: SessionEffectEvidence,
        outcome: ToolOutcome,
    ) -> Option<SessionLocator> {
        let operation =
            SessionOperationId::new(format!("{}:recover-effect:{key}", self.object.id())).ok()?;
        let executor = ToolExecutorId::new(SHELL_EXECUTOR).ok()?;
        match self
            .sessions()
            .recover_effect_evidence(RecoverEffectEvidenceRequest::new(
                operation,
                recovery.locator(),
                operation_id,
                evidence,
                executor,
                outcome,
            ))
            .await
        {
            Ok(RecoverEffectEvidenceOutcome::Finalized { target, .. }) => Some(target),
            Ok(RecoverEffectEvidenceOutcome::NotRequired { source, .. }) => Some(source),
            _ => None,
        }
    }

    /// Renews this generation's owner lease at its timer. A line with no
    /// unsettled turn or runner call stops renewing and closes its channel,
    /// so the lease lapses: the runner orphans the line and keeps its
    /// promoted jobs.
    pub async fn renew(&self) {
        let Some((link, host)) = self.link.borrow().clone() else {
            return;
        };
        let busy = self
            .state()
            .ok()
            .flatten()
            .is_some_and(|state| state.turn.is_some())
            || self
                .transaction(|protocol| journal::unsettled(protocol))
                .is_ok_and(|pending| !pending.is_empty());
        if link.is_closed() || self.owner.borrow().is_none() || !busy {
            self.drop_link();
            return;
        }
        let nonce = link.next_nonce();
        let renewed = link
            .exchange(
                host.as_ref(),
                HostFrame::RenewOwnerLease { nonce },
                CONTROL_WINDOW_MS,
            )
            .await;
        if matches!(
            renewed,
            Ok(RunnerFrame::OwnerLeaseRenewed { renewed: true, .. })
        ) {
            let at = self.host.now_ms() + renewal_delay(self.lease_ms.get());
            if self
                .transaction(|protocol| journal::arm_renewal(protocol, at))
                .is_ok()
            {
                return;
            }
        }
        // A refused or lost renewal ends this holder; new work adopts again.
        self.drop_link();
    }

    /// Whether this generation holds a runner owner now, for diagnostics.
    pub fn runner_owner(&self) -> Option<LineOwner> {
        self.owner.borrow().clone()
    }
}

/// Renew at a third of the lease window.
fn renewal_delay(lease_ms: u64) -> i64 {
    i64::try_from(lease_ms / 3).unwrap_or(i64::MAX).max(1)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
