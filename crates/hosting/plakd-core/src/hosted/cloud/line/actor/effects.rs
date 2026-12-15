//! The line's runner calls: the coding tools' calls through the line's
//! runner link, owner adoption and renewal, foreground cleanup and
//! reconciliation after a reset (chapter 01 §8.4).
//!
//! The link classifies each call as the native runner client does. An
//! effect verb under a tool call's key, and every owner control, is keyed
//! by the runner and journaled here: claimed before it is sent, its answer
//! recorded before it is acknowledged or returned, and replayed by key after
//! a lost channel or a reset, so it never runs twice. A read, an observation
//! or a build read is unkeyed: owner-fenced when it names an owner, sent
//! again freely, never journaled and never acknowledged.
//!
//! A keyed call is proven to have had no effect only while nothing was
//! sent: its channel, bind or owner transfer failed before the claim. Once
//! it is claimed every failure is an unknown outcome, except a replay the
//! runner answers `NotSeen`, which tombstones the key so it can never run.

use std::future::poll_fn;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use futures_util::StreamExt as _;
use futures_util::future::{Either, LocalBoxFuture, select};
use futures_util::stream::FuturesUnordered;
use plakous::runner::protocol::{
    HostFrame, LineOwner, Operation, Refusal, Request, RequestClass, RunnerFrame, TransferOwner,
    UnpromotedProcess,
};
use plakous::sessions::{
    RecoverEffectEvidenceOutcome, RecoverEffectEvidenceRequest, RecoveryRequiredReport,
    SessionEffectEvidence, SessionLocator, SessionOperationId, SessionRecoveryAction,
};
use plakous::tools::runner::{RunnerCall, RunnerClass, RunnerFailure, RunnerVerb, encode_preempt};
use plakous::tools::{ToolExecutorId, ToolOutcome};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::link::{LineRunner, LineRunnerLink, LinkJob, RunnerTools};
use super::super::runner::{self as journal, CONTROL, CallRecord, Key};
use super::super::{LineState, shell, sources};
use super::{Error, LineActor, LineCut, LineHost, Result, failure};
use crate::hosted::cloud::runner::{
    CONTROL_WINDOW_MS, EFFECT_WINDOW_MS, Link, LinkError, RunnerHost, digest, hex,
};

/// Send attempts of one claimed call: one replay on a fresh channel after
/// the first channel was lost.
const SEND_ATTEMPTS: usize = 2;
/// Bytes of a late answer the model is shown.
const LATE_ANSWER_BYTES: usize = 8 * 1024;

fn unknown(message: impl Into<String>) -> RunnerFailure {
    RunnerFailure::OutcomeUnknown(message.into())
}

fn unsent(message: impl Into<String>) -> RunnerFailure {
    RunnerFailure::NotSent(message.into())
}

fn store_failure(error: &Error) -> RunnerFailure {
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

/// The runner seam's answer for a runner frame, as the native link maps it.
fn answer_value(answer: &RunnerFrame) -> std::result::Result<Value, RunnerFailure> {
    match answer {
        RunnerFrame::Result { payload, .. } => Ok(payload.clone()),
        RunnerFrame::Error { error, .. } => Err(RunnerFailure::Backend(error.error.clone())),
        // Only a replay is answered NotSeen; the key is tombstoned.
        RunnerFrame::NotSeen { .. } => Err(RunnerFailure::Unavailable(
            "the runner never saw the call; nothing ran".into(),
        )),
        RunnerFrame::Spent { .. } => Err(RunnerFailure::Spent),
        RunnerFrame::Expired { .. } => Err(unknown(
            "the call is older than the runner keeps answers, so whether it ran is unknown",
        )),
        RunnerFrame::StaleRequest { .. } => Err(RunnerFailure::Refused(
            "the runner holds another request under this call's key".into(),
        )),
        RunnerFrame::StaleOwner { .. } => Err(RunnerFailure::StaleOwner),
        RunnerFrame::Refused { refusal, .. } => Err(match refusal {
            Refusal::Unsupported { .. } => RunnerFailure::Unsupported,
            Refusal::OwnerNotTransferred => RunnerFailure::NotHolder,
            other => RunnerFailure::Refused(format!("{other:?}")),
        }),
        _ => Err(unknown("the runner's outcome for this call is unknown")),
    }
}

/// What tells the model the late answer of a call that recovery already
/// finalized as unknown: a steer, keyed by the call, with its outcome. An
/// owner control is no tool call's result, so the model is told nothing.
fn late_answer(record: &CallRecord, answer: &RunnerFrame) -> Option<(String, String)> {
    if record.call == CONTROL {
        return None;
    }
    let outcome = match answer {
        RunnerFrame::Result { payload, .. } => payload.to_string(),
        RunnerFrame::Error { error, .. } => format!("the runner failed it: {}", error.error),
        RunnerFrame::NotSeen { .. } => "the runner never ran it".to_owned(),
        _ => return None,
    };
    let mut end = outcome.len().min(LATE_ANSWER_BYTES);
    while !outcome.is_char_boundary(end) {
        end -= 1;
    }
    let key = Sha256::digest(format!(
        "{}\0{}\0{}",
        record.call, record.attempt, record.verb
    ));
    let command = format!("recovered:{}", hex(&key[..16]));
    let text = format!(
        "The runner operation {} of tool call {} was reported with an unknown outcome when \
         this line restarted. The runner has since answered:\n{}",
        record.verb,
        record.call,
        &outcome[..end],
    );
    Some((command, text))
}

/// The wire request class of a call; `None` for a class a line never sends.
fn request_class(class: &RunnerClass, control_id: impl FnOnce() -> String) -> Option<RequestClass> {
    Some(match class {
        RunnerClass::Effect {
            call_id,
            attempt_id,
        } => RequestClass::EffectCall {
            call_id: call_id.to_string(),
            attempt_id: attempt_id.to_string(),
        },
        RunnerClass::Observation { job, cursor } => RequestClass::ProcessObservation {
            job: *job,
            cursor: *cursor,
        },
        RunnerClass::Control => RequestClass::OwnerControl {
            control_id: control_id(),
        },
        RunnerClass::RecordedControl(control_id) => RequestClass::OwnerControl {
            control_id: control_id.clone(),
        },
        RunnerClass::Unkeyed => RequestClass::BuildRead,
        RunnerClass::Tree { .. } => return None,
    })
}

/// How a send of a claimed call ended.
enum Sent {
    /// The runner answered.
    Answer(Box<RunnerFrame>),
    /// The channel was lost: replay on a fresh one.
    Lost,
    /// The answer could not be recorded.
    Failed(RunnerFailure),
}

// A function path cannot name the transaction's higher-ranked lifetime.
#[expect(
    clippy::redundant_closure,
    reason = "higher-ranked transaction lifetime"
)]
impl<H: LineHost> LineActor<H> {
    /// The line's runner tools: its runner workspace, the runner's frozen
    /// descriptor and prompt sources, and the link the agent's backend sends
    /// through, which queues to this actor. A line created before its runner
    /// facts were frozen keeps the one-command shell tool its session froze,
    /// over the same link. A line whose runner this deployment cannot reach
    /// gets none.
    pub(super) async fn tools(&self, state: &LineState) -> Result<RunnerTools> {
        let placement = self
            .transaction(|protocol| journal::placement(protocol))?
            .filter(|placement| self.host.runner(&placement.runner).is_some());
        let Some(placement) = placement else {
            return Ok(RunnerTools::default());
        };
        let mut record = self.transaction(|protocol| journal::host(protocol))?;
        let link = self.line_link();
        if record.descriptor.is_none() && state.created {
            let registration = shell::registration(&placement, link).map_err(failure)?;
            return Ok(RunnerTools {
                runner: None,
                legacy: Some(shell::LegacyShell {
                    placement,
                    registration,
                }),
            });
        }
        // Discovery reads through the link too, so a line with either yet
        // to freeze opens it here, where a runner without a free channel is
        // told apart from a failure.
        if record.descriptor.is_none() || record.sources.is_none() {
            let (_, runner) = self.gated_link().await.map_err(|error| match error {
                LinkError::Busy(busy) => Error::Operation(Box::new(busy)),
                error => failure(format!("the line's runner: {error}")),
            })?;
            if record.descriptor.is_none() {
                record.descriptor = Some(runner.hello().descriptor.clone());
            }
        }
        let sources = if let Some(frozen) = &record.sources {
            serde_json::from_value(frozen.clone())?
        } else {
            let account: crate::hosted::account::AccountRef = state
                .binding
                .account
                .parse()
                .map_err(|_| Error::Protocol("invalid line account"))?;
            let presentation = sources::skills_presentation(
                super::super::policy::presentation_for(account.vertical()),
            );
            let discovery = sources::discover(
                Arc::clone(&link),
                std::path::Path::new(&placement.root),
                std::path::Path::new(&placement.cwd),
                presentation,
            );
            // The reads go through the link, which this actor serves.
            let found = match select(pin!(discovery), pin!(self.serve_tools())).await {
                Either::Left((found, _)) => found.map_err(failure)?,
                Either::Right(((), _)) => return Err(Error::Protocol("tool service ended")),
            };
            record.sources = Some(serde_json::to_value(&found)?);
            found
        };
        self.transaction(|protocol| journal::set_host(protocol, &record))?;
        let Some(descriptor) = record.descriptor else {
            return Ok(RunnerTools::default());
        };
        Ok(RunnerTools {
            runner: Some(LineRunner {
                placement,
                descriptor,
                link,
                sources,
            }),
            legacy: None,
        })
    }

    /// A link that queues to this actor's runner queue.
    pub(in crate::hosted::cloud::line) fn line_link(&self) -> Arc<LineRunnerLink> {
        Arc::new(LineRunnerLink::new(self.jobs_sender.clone()))
    }

    /// Runs `work` while serving the runner calls it queues.
    pub(super) async fn served<T>(&self, work: impl Future<Output = T>) -> T {
        match select(pin!(work), pin!(self.serve_tools())).await {
            Either::Left((output, _)) => output,
            Either::Right(((), work)) => work.await,
        }
    }

    /// Serves queued runner calls; never returns. One task serves at a
    /// time: another waits, and serves once the first stops. A nested call
    /// in the serving task waits while the outer one serves the queue.
    pub(super) async fn serve_tools(&self) {
        let _serving = self.serve_gate.lock().await;
        // Calls run side by side, as the native link multiplexes them: a
        // process's background output wait must not hold up its own tool
        // call. `dispatch` keeps keyed calls in order.
        let mut running = FuturesUnordered::<LocalBoxFuture<'_, ()>>::new();
        loop {
            let next = poll_fn(|context| {
                if let Poll::Ready(Some(())) = running.poll_next_unpin(context) {
                    return Poll::Ready(None);
                }
                // The actor holds a sender, so the queue never ends.
                self.jobs.borrow_mut().poll_next_unpin(context)
            })
            .await;
            match next {
                None => {}
                Some(LinkJob::Call(job)) => running.push(Box::pin(async move {
                    let answer = self.dispatch(&job.call).await;
                    let _ = job.reply.send(answer);
                })),
                Some(LinkJob::Settled { owner, call_key }) => {
                    running.push(Box::pin(async move {
                        if let Err(error) = self.foreground_cleanup(owner, &call_key).await {
                            self.host
                                .report(&format!("line foreground cleanup: {error:?}"));
                        }
                    }));
                }
            }
        }
    }

    pub(in crate::hosted::cloud::line) fn runner_host(&self) -> Option<Rc<dyn RunnerHost>> {
        self.link.borrow().as_ref().map(|(_, host)| Rc::clone(host))
    }

    /// Closes `failed`, and forgets it and its owner only while it is still
    /// the held link: a link another task already replaced stays.
    pub(in crate::hosted::cloud::line) fn drop_link(&self, failed: &Rc<Link>) {
        let current = self
            .link
            .borrow()
            .as_ref()
            .is_some_and(|(link, _)| Rc::ptr_eq(link, failed));
        if current {
            self.clear_link();
        } else {
            failed.close();
        }
    }

    /// Closes and forgets the held link and its owner.
    pub(in crate::hosted::cloud::line) fn clear_link(&self) {
        if let Some((link, _)) = self.link.borrow_mut().take() {
            link.close();
        }
        self.owner.borrow_mut().take();
    }

    /// The held link and whether one was held, or a freshly bound one,
    /// connected under `link_gate`.
    pub(in crate::hosted::cloud::line) async fn gated_link(
        &self,
    ) -> std::result::Result<(bool, Rc<Link>), LinkError> {
        let _gate = self.link_gate.lock().await;
        Ok((self.runner_host().is_some(), self.runner_link().await?))
    }

    /// The live link, or a freshly bound one. A new link holds no owner.
    /// Callers hold `link_gate`, so one caller at a time connects.
    pub(in crate::hosted::cloud::line) async fn runner_link(
        &self,
    ) -> std::result::Result<Rc<Link>, LinkError> {
        if let Some((link, _)) = self.link.borrow().as_ref()
            && !link.is_closed()
        {
            return Ok(Rc::clone(link));
        }
        self.clear_link();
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
        // A link another caller bound meanwhile is closed, with its owner.
        let replaced = self
            .link
            .borrow_mut()
            .replace((Rc::clone(&link), route.host));
        if let Some((replaced, _)) = replaced {
            replaced.close();
            self.owner.borrow_mut().take();
        }
        Ok(link)
    }

    /// The owner the runner last accepted for this line, from memory or, in
    /// a later activation, from the line's record.
    pub(in crate::hosted::cloud::line) fn accepted_owner(&self) -> Option<LineOwner> {
        if let Some(owner) = self.accepted.borrow().clone() {
            return Some(owner);
        }
        let owner = self
            .transaction(|protocol| journal::host(protocol))
            .ok()?
            .accepted?;
        *self.accepted.borrow_mut() = Some(owner.clone());
        Some(owner)
    }

    fn record_accepted(&self, owner: &LineOwner) {
        *self.accepted.borrow_mut() = Some(owner.clone());
        let _ = self.transaction(|protocol| {
            let mut record = journal::host(protocol)?;
            if record.accepted.as_ref() != Some(owner) {
                record.accepted = Some(owner.clone());
                journal::set_host(protocol, &record)?;
            }
            Ok(())
        });
    }

    /// Transfers the line to `owner` on `link`, from the runner's accepted
    /// owner, and returns the foreground calls still running. A stale answer
    /// names the accepted owner, from which a newer owner retries once.
    async fn transfer(
        &self,
        link: &Link,
        owner: &LineOwner,
    ) -> std::result::Result<Vec<UnpromotedProcess>, LinkError> {
        let host = self.runner_host().ok_or(LinkError::Closed)?;
        for _ in 0..2 {
            let transfer = TransferOwner {
                control_id: link.next_id(),
                from: self.accepted_owner(),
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
                    if !stopped.is_empty() {
                        self.host.report(&format!(
                            "line runner transfer: {} foreground call(s) stopped",
                            stopped.len()
                        ));
                    }
                    *self.owner.borrow_mut() = Some(owner.clone());
                    self.record_accepted(owner);
                    self.lease_ms.set(owner_lease_ms);
                    let at = self.host.now_ms() + renewal_delay(owner_lease_ms);
                    self.transaction(|protocol| journal::arm_renewal(protocol, at))
                        .map_err(|error| LinkError::Unavailable(error.to_string()))?;
                    return Ok(unpromoted);
                }
                RunnerFrame::StaleOwner { current, .. }
                    if owner.is_newer_than(&current)
                        && self.accepted_owner().as_ref() != Some(&current) =>
                {
                    self.record_accepted(&current);
                }
                RunnerFrame::StaleOwner { current, .. } => {
                    self.record_accepted(&current);
                    return Err(LinkError::Refused(
                        "another holder or a newer owner holds this line on the runner",
                    ));
                }
                _ => return Err(LinkError::Refused("the runner refused the owner transfer")),
            }
        }
        Err(LinkError::Refused("the runner refused the owner transfer"))
    }

    /// Makes this instance the runner's holder of `owner` (spec 01 §8.4).
    /// On failure the caller drops the link, which holds no owner, so no
    /// unowned channel stays open with nothing to close it. The renewal
    /// timer starts with the lease.
    pub(in crate::hosted::cloud::line) async fn adopt(
        &self,
        link: &Link,
        owner: &LineOwner,
    ) -> std::result::Result<(), LinkError> {
        if self.owner.borrow().as_ref() == Some(owner) {
            return Ok(());
        }
        self.transfer(link, owner).await.map(drop)
    }

    /// A fresh link holding `owner`, or why none could be made; nothing is
    /// sent to the line's processes before it.
    pub(in crate::hosted::cloud::line) async fn owned_link(
        &self,
        owner: Option<&LineOwner>,
    ) -> std::result::Result<Rc<Link>, RunnerFailure> {
        let _gate = self.link_gate.lock().await;
        let link = self.runner_link().await.map_err(|error| {
            let failure = unsent(error.to_string());
            self.link_failure.replace(Some(error));
            failure
        })?;
        if let Some(owner) = owner
            && let Err(error) = self.adopt(&link, owner).await
        {
            self.link_failure.replace(Some(error.clone()));
            self.drop_link(&link);
            return Err(match error {
                LinkError::Refused(_) => RunnerFailure::StaleOwner,
                other => unsent(other.to_string()),
            });
        }
        Ok(link)
    }

    /// Runs one runner call the agent's backend or process sessions made.
    pub(in crate::hosted::cloud::line) async fn dispatch(
        &self,
        call: &RunnerCall,
    ) -> std::result::Result<Value, RunnerFailure> {
        let verb = call.verb().as_str();
        let owner = call.owner().map(super::super::link::wire_owner);
        let keyed = match call.class() {
            RunnerClass::Tree { .. } => {
                return Err(RunnerFailure::Unavailable(
                    "a line carries no tree operations".into(),
                ));
            }
            RunnerClass::Effect {
                call_id,
                attempt_id,
            } if !call.verb().is_read() => Some((call_id.to_string(), attempt_id.to_string())),
            RunnerClass::Control => Some((CONTROL.to_owned(), String::new())),
            RunnerClass::RecordedControl(control_id) => {
                Some((CONTROL.to_owned(), control_id.clone()))
            }
            _ => None,
        };
        let operation = Operation {
            verb: verb.to_owned(),
            payload: call.payload().clone(),
        };
        self.wait_for_free_channel(call, owner.as_ref()).await;
        let Some((call_id, attempt)) = keyed else {
            return self.read(call, owner.as_ref(), operation).await;
        };
        let Some(owner) = owner else {
            return Err(RunnerFailure::Refused(
                "a keyed runner call names its owner".into(),
            ));
        };
        // A user's stop must not wait behind a long tool call.
        let _gate = if call_id == CONTROL {
            self.control_gate.lock().await
        } else {
            self.keyed_gate.lock().await
        };
        self.keyed(call, &owner, operation, &call_id, attempt).await
    }

    /// A call of a warm turn that started while the line's runner had no
    /// free channel waits for one at the busy pace, as a turn not yet
    /// started waits, until a channel opens, the open fails otherwise, or
    /// its caller cancels it. The call itself then meets the outcome.
    async fn wait_for_free_channel(&self, call: &RunnerCall, owner: Option<&LineOwner>) {
        while self.channel_busy.get() && !call.cancellation().is_cancelled() {
            let opened = self.owned_link(owner).await.is_ok();
            if opened || !matches!(&*self.link_failure.borrow(), Some(LinkError::Busy(_))) {
                self.channel_busy.set(false);
                return;
            }
            let Some(route) = self
                .transaction(|protocol| journal::placement(protocol))
                .ok()
                .flatten()
                .and_then(|placement| self.host.runner(&placement.runner))
            else {
                return;
            };
            let pace = route
                .host
                .sleep(super::super::RUNNER_BUSY_RETRY_MS.unsigned_abs());
            let cancelled = pin!(call.cancellation().cancelled());
            select(pace, cancelled).await;
        }
    }

    /// An unkeyed read, observation or build read: sent once per channel,
    /// owner-fenced when it names an owner, never journaled.
    async fn read(
        &self,
        call: &RunnerCall,
        owner: Option<&LineOwner>,
        operation: Operation,
    ) -> std::result::Result<Value, RunnerFailure> {
        let digest = digest(&operation).map_err(|error| unsent(error.to_string()))?;
        let window = read_window(call);
        let link = self.owned_link(owner).await?;
        let class = request_class(call.class(), || link.next_id())
            .ok_or_else(|| RunnerFailure::Refused("unsupported request class".into()))?;
        let request = Request {
            request_id: link.next_id(),
            class,
            owner: owner.cloned(),
            deadline_ms: Some(window),
            digest,
            replay: false,
            age_ms: None,
            operation,
        };
        match self.exchange(&link, request, Some(call), window).await {
            Ok(answer) => answer_value(&answer),
            Err(error) => {
                self.drop_link(&link);
                let failure = RunnerFailure::ReadInterrupted(error.to_string());
                self.link_failure.replace(Some(error));
                Err(failure)
            }
        }
    }

    /// Sends one request and waits for its answer, forwarding the caller's
    /// cancellation and yields while it runs.
    async fn exchange(
        &self,
        link: &Link,
        request: Request,
        call: Option<&RunnerCall>,
        window_ms: u64,
    ) -> std::result::Result<RunnerFrame, LinkError> {
        let host = self.runner_host().ok_or(LinkError::Closed)?;
        let request_id = request.request_id.clone();
        let mut exchange =
            pin!(link.exchange(host.as_ref(), HostFrame::Request(request), window_ms));
        let Some(call) = call else {
            return exchange.await;
        };
        let mut cancelled = call.cancellation().is_cancelled();
        let mut preempt = call.preempt().clone();
        loop {
            // What woke the wait, decided before the signals are dropped.
            let signal = {
                let cancel = pin!(async {
                    if cancelled {
                        std::future::pending::<()>().await;
                    }
                    call.cancellation().cancelled().await;
                });
                let changed = pin!(preempt.changed());
                match select(exchange.as_mut(), select(cancel, changed)).await {
                    Either::Left((answer, _)) => return answer,
                    Either::Right((Either::Left(((), _)), _)) => Some(true),
                    Either::Right((Either::Right((Ok(()), _)), _)) => Some(false),
                    // The caller is gone; its answer still comes.
                    Either::Right((Either::Right((Err(_), _)), _)) => None,
                }
            };
            match signal {
                Some(true) => {
                    cancelled = true;
                    let _ = link.send(&HostFrame::Cancel {
                        request_id: request_id.clone(),
                    });
                }
                Some(false) => {
                    let value = encode_preempt(*preempt.borrow_and_update());
                    let _ = link.send(&HostFrame::Preempt {
                        request_id: request_id.clone(),
                        value,
                    });
                }
                None => return exchange.await,
            }
        }
    }

    /// A keyed call: an effect verb under its tool call's key, or an owner
    /// control. A recorded answer is returned as is; a claimed call is
    /// replayed by key, so the runner returns its retained outcome and never
    /// runs it again.
    async fn keyed(
        &self,
        call: &RunnerCall,
        owner: &LineOwner,
        operation: Operation,
        call_id: &str,
        attempt: String,
    ) -> std::result::Result<Value, RunnerFailure> {
        let verb = operation.verb.clone();
        // A control without a recorded intent is minted its id at its first
        // send; nothing names it again.
        let mut attempt = attempt;
        if attempt.is_empty() {
            let link = self.owned_link(Some(owner)).await?;
            attempt = link.next_id();
        }
        let key = Key {
            call: call_id,
            attempt: &attempt,
            verb: &verb,
        };
        let outcome = self.keyed_once(call, owner, operation, key).await;
        // A settled outcome consumes the call. An unknown one leaves the
        // session's effect unfinalized, so recovery can still offer it.
        if !matches!(outcome, Err(RunnerFailure::OutcomeUnknown(_))) {
            let _ = self.transaction(|protocol| journal::consumed(protocol, key));
        }
        outcome
    }

    async fn keyed_once(
        &self,
        call: &RunnerCall,
        owner: &LineOwner,
        operation: Operation,
        key: Key<'_>,
    ) -> std::result::Result<Value, RunnerFailure> {
        let digest = digest(&operation).map_err(|error| unsent(error.to_string()))?;
        let known = self
            .transaction(|protocol| journal::call(protocol, key))
            .map_err(|error| store_failure(&error))?;
        if let Some(known) = &known
            && known.request.digest != digest
        {
            return Err(RunnerFailure::Refused(
                "another request was sent under this call's key".into(),
            ));
        }
        if let Some(answer) = known.as_ref().and_then(|record| record.answer.as_ref()) {
            return answer_value(answer);
        }
        // A call sent again under its key, as a Code Mode cell resends a
        // nested call after a reset, belongs to the session operation now
        // dispatching it: recovery must offer that operation's claim.
        if let Some(known) = &known
            && let Some(evidence) = call.claim_evidence()
            && known.claim != Some(evidence)
        {
            self.transaction(|protocol| journal::reclaim(protocol, key, evidence))
                .map_err(|error| store_failure(&error))?;
        }
        // A call that may have been sent before under this key, such as a
        // Code Mode cell's nested call restored after a reset, is only
        // looked up: with its record pruned, whether it ran is unknown.
        if known.is_none() && call.lookup_only() {
            return Err(unknown(
                "it was sent before the line restarted, and the line no longer holds its \
                 record, so it was not sent again",
            ));
        }
        if known.is_none() {
            // Nothing is sent before the claim: failures here prove no effect.
            let link = self.owned_link(Some(owner)).await?;
            let class = if key.call == CONTROL {
                RequestClass::OwnerControl {
                    control_id: key.attempt.to_owned(),
                }
            } else {
                RequestClass::EffectCall {
                    call_id: key.call.to_owned(),
                    attempt_id: key.attempt.to_owned(),
                }
            };
            let window = if key.call == CONTROL {
                CONTROL_WINDOW_MS
            } else {
                EFFECT_WINDOW_MS
            };
            let request = Request {
                request_id: link.next_id(),
                class,
                owner: Some(owner.clone()),
                deadline_ms: Some(window),
                digest,
                replay: false,
                age_ms: None,
                operation,
            };
            let now = self.host.now_ms();
            let runner = link.hello().instance.clone();
            let evidence = call.claim_evidence();
            self.transaction(|protocol| {
                journal::claim(protocol, key, &request, &runner, now, evidence)
            })
            .map_err(|error| {
                RunnerFailure::Unavailable(format!("the line could not claim the call: {error}"))
            })?;
            match self
                .send_recorded(&link, request, key, Some(call), true)
                .await
            {
                Sent::Answer(answer) => return answer_value(&answer),
                Sent::Failed(error) => return Err(error),
                Sent::Lost => self.drop_link(&link),
            }
        }
        for _ in 0..SEND_ATTEMPTS {
            match self.replay_claimed(key, owner).await {
                Ok(Some(answer)) => return answer_value(&answer),
                Ok(None) => {}
                Err(error) => return Err(error),
            }
        }
        Err(unknown(
            "the runner channel was lost after the call was sent",
        ))
    }

    /// Replays a claimed call as `owner`'s holder. `None` is a lost channel,
    /// already dropped.
    async fn replay_claimed(
        &self,
        key: Key<'_>,
        owner: &LineOwner,
    ) -> std::result::Result<Option<RunnerFrame>, RunnerFailure> {
        let Some(record) = self
            .transaction(|protocol| journal::call(protocol, key))
            .map_err(|error| store_failure(&error))?
        else {
            return Err(unknown("the claimed call is missing from the journal"));
        };
        if let Some(answer) = record.answer {
            return Ok(Some(answer));
        }
        let link = match self.owned_link(Some(owner)).await {
            Ok(link) => link,
            Err(RunnerFailure::StaleOwner) => return Err(self.settle_if_superseded(&record, owner)),
            Err(_) => return Ok(None),
        };
        let Some(request) = self.replay(&link, &record)? else {
            return Err(unknown(
                "the runner restarted after this call was sent; its outcome is unknown",
            ));
        };
        match self.send_recorded(&link, request, key, None, false).await {
            Sent::Answer(answer) => Ok(Some(*answer)),
            Sent::Lost => {
                self.drop_link(&link);
                Ok(None)
            }
            Sent::Failed(error) => Err(error),
        }
    }

    /// A call whose line a newer owner holds can no longer be learned.
    fn settle_if_superseded(&self, record: &CallRecord, owner: &LineOwner) -> RunnerFailure {
        let superseded = self
            .accepted_owner()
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
    ) -> std::result::Result<Option<Request>, RunnerFailure> {
        if record.runner != link.hello().instance {
            self.transaction(|protocol| journal::unlearnable(protocol, record))
                .map_err(|error| store_failure(&error))?;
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
        key: Key<'_>,
        call: Option<&RunnerCall>,
        first: bool,
    ) -> Sent {
        let request_id = request.request_id.clone();
        let window = request.deadline_ms.unwrap_or(EFFECT_WINDOW_MS);
        let exchange = self.exchange(link, request, call, window);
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
            let late = journal::call_head(protocol, key)?
                .filter(|record| record.consumed && record.answer.is_none());
            journal::answer(protocol, key, &answer)?;
            match late.and_then(|record| late_answer(&record, &answer)) {
                Some((command, text)) => {
                    super::super::queue_line_steer(protocol, &command, &text, now)?;
                    Ok(true)
                }
                None => Ok(false),
            }
        }) {
            Ok(steered) => steered,
            Err(error) => return Sent::Failed(store_failure(&error)),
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
            let _ = self.transaction(|protocol| journal::acked(protocol, key));
        }
        // The recorded first answer is the outcome, whatever a replay says.
        match self.transaction(|protocol| journal::call(protocol, key)) {
            Ok(Some(CallRecord {
                answer: Some(recorded),
                ..
            })) => Sent::Answer(Box::new(recorded)),
            _ => Sent::Answer(Box::new(answer)),
        }
    }

    /// Stops what a settled tool call started in the foreground and never
    /// promoted, as the native link does once the driver committed the
    /// call's terminal: the runner names the line's unpromoted calls in a
    /// same-owner transfer, and each of this call's gets a recorded
    /// `process.foreground_stop`. A call that started no process sends
    /// nothing.
    async fn foreground_cleanup(
        &self,
        tools_owner: plakous::tools::LineOwner,
        call_key: &str,
    ) -> std::result::Result<(), RunnerFailure> {
        let owner = &super::super::link::wire_owner(&tools_owner);
        let Some((call, attempt)) = call_key.split_once(':') else {
            return Ok(());
        };
        let start = RunnerVerb::ProcessStart.as_str();
        let started = self
            .transaction(|protocol| {
                journal::call_head(
                    protocol,
                    Key {
                        call,
                        attempt,
                        verb: start,
                    },
                )
            })
            .map_err(|error| store_failure(&error))?
            .is_some();
        if !started {
            return Ok(());
        }
        let gate = self.link_gate.lock().await;
        let link = self
            .runner_link()
            .await
            .map_err(|error| unsent(error.to_string()))?;
        let unpromoted = match self.transfer(&link, owner).await {
            Ok(unpromoted) => unpromoted,
            // A newer owner holds the line: its own cleanup covers the call.
            Err(LinkError::Refused(_)) => return Ok(()),
            Err(error) => {
                self.drop_link(&link);
                return Err(unsent(error.to_string()));
            }
        };
        drop(gate);
        for process in unpromoted
            .iter()
            .filter(|process| process.call_key == call_key)
        {
            let stop = RunnerCall::recorded_control(
                RunnerVerb::ForegroundStop,
                json!({ "call_key": process.call_key, "pid": process.pid }),
                tools_owner,
                format!("foreground-cleanup:{}:{}", owner.line, process.call_key),
            );
            match self.dispatch(&stop).await {
                Ok(_) | Err(RunnerFailure::Spent) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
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
        for head in pending {
            // One whole call at a time: the replay resends its request.
            let record = match self.transaction(|protocol| journal::call(protocol, head.key())) {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(error) => {
                    self.host
                        .report(&format!("line runner reconciliation: {error:?}"));
                    continue;
                }
            };
            let attempt = async {
                let link = match self.owned_link(Some(owner)).await {
                    Ok(link) => link,
                    Err(RunnerFailure::StaleOwner) => {
                        return Err(self.settle_if_superseded(&record, owner));
                    }
                    Err(error) => return Err(error),
                };
                let Some(request) = self.replay(&link, &record)? else {
                    return Ok(());
                };
                match self
                    .send_recorded(&link, request, record.key(), None, false)
                    .await
                {
                    Sent::Answer(_) => Ok(()),
                    Sent::Lost => {
                        self.drop_link(&link);
                        Err(unknown("runner channel lost"))
                    }
                    Sent::Failed(error) => Err(error),
                }
            };
            if let Err(error) = attempt.await {
                self.host
                    .report(&format!("line runner reconciliation: {error:?}"));
            }
        }
    }

    /// Finalizes the reset-interrupted tool call. Each call the turn had
    /// not taken is offered, newest first, as dispatched under the claim
    /// evidence its journal kept (a mutating call's), then the call is
    /// offered as dispatched without a claim (a read's) and as never sent
    /// (an effect the reset caught before its claim), under each runner
    /// tool executor; the session's ledger accepts only the one that
    /// matches. Every journaled call the turn had not taken finalizes as
    /// unknown: an answer already recorded reaches the model as a steer now,
    /// and one the reopened session's replay records later does too.
    /// Returns the head to reopen.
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
        let untaken = self.transaction(|protocol| journal::untaken(protocol))?;
        let mut claims: Vec<_> = untaken.iter().filter_map(|record| record.claim).collect();
        claims.reverse();
        claims.dedup();
        let dispatched =
            "the line restarted while the runner ran this call; its outcome is unknown";
        let mut offers: Vec<(String, SessionEffectEvidence, &str)> = claims
            .into_iter()
            .map(|claim| {
                (
                    format!("claimed:{}", hex(claim.bytes())),
                    SessionEffectEvidence::dispatched(Some(claim)),
                    dispatched,
                )
            })
            .collect();
        offers.push((
            "dispatched".to_owned(),
            SessionEffectEvidence::dispatched(None),
            dispatched,
        ));
        offers.push((
            "unsent".to_owned(),
            SessionEffectEvidence::prepared(),
            "the line restarted before this call was sent",
        ));
        let executors = runner_executors()?;
        for (label, evidence, text) in offers {
            for executor in &executors {
                let outcome = ToolOutcome::failure_text(text).map_err(failure)?;
                let key = format!("{label}:{operation_id}:{}", executor.as_str());
                if let Some(target) = self
                    .finalize_effect(recovery, operation_id, key, evidence, executor, outcome)
                    .await
                {
                    self.finalize_untaken()?;
                    return Ok(target);
                }
            }
        }
        Err(Error::Protocol("the runner effect remains recovery-only"))
    }

    /// Consumes every call the finalized turn had not taken, steering the
    /// model with each answer already recorded for one.
    fn finalize_untaken(&self) -> Result<()> {
        let now = self.host.now_ms();
        let steered = self.transaction(|protocol| {
            let mut steered = false;
            for head in journal::untaken(protocol)? {
                if head.answer.is_none() {
                    continue;
                }
                // The whole answer, one call at a time.
                let Some(record) = journal::call(protocol, head.key())? else {
                    continue;
                };
                if let Some((command, text)) = record
                    .answer
                    .as_ref()
                    .and_then(|answer| late_answer(&record, answer))
                {
                    super::super::queue_line_steer(protocol, &command, &text, now)?;
                    steered = true;
                }
            }
            journal::consume_all(protocol)?;
            Ok(steered)
        })?;
        if steered {
            self.wake_steers();
        }
        Ok(())
    }

    /// One evidence offer; `None` when the session refuses it.
    async fn finalize_effect(
        &self,
        recovery: &RecoveryRequiredReport,
        operation_id: u64,
        key: String,
        evidence: SessionEffectEvidence,
        executor: &ToolExecutorId,
        outcome: ToolOutcome,
    ) -> Option<SessionLocator> {
        let operation =
            SessionOperationId::new(format!("{}:recover-effect:{key}", self.object.id())).ok()?;
        match self
            .sessions()
            .recover_effect_evidence(RecoverEffectEvidenceRequest::new(
                operation,
                recovery.locator(),
                operation_id,
                evidence,
                executor.clone(),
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
    /// unsettled turn or runner call and no watched job running stops
    /// renewing and closes its channel, so the lease lapses: the runner
    /// orphans the line and keeps its promoted jobs.
    ///
    /// A watched job keeps the line holding. A line that lets go may lose
    /// its activation, and the runner refuses the same owner to any other
    /// host instance (chapter 01 §8.4), so the user's stop could not reach
    /// the job until a newer owner adopts.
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
                .is_ok_and(|pending| !pending.is_empty())
            || self
                .transaction(|protocol| journal::host(protocol))
                .is_ok_and(|record| !record.watched.is_empty());
        if link.is_closed() || self.owner.borrow().is_none() || !busy {
            self.clear_link();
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
        self.clear_link();
    }

    /// Whether this generation holds a runner owner now, for diagnostics.
    pub fn runner_owner(&self) -> Option<LineOwner> {
        self.owner.borrow().clone()
    }
}

/// The executor identities of the tools whose calls reach the runner, which
/// a runner call recovery may finalize: the coding tools, then a pre-C2
/// line's shell.
fn runner_executors() -> Result<Vec<ToolExecutorId>> {
    let packs = super::super::construct::coding_packs(plakous::tools::FilesToolPack::default())
        .map_err(failure)?;
    let mut builder = plakous::tools::ToolRegistryBuilder::default();
    plakous::tools::register_packs(&packs, &mut builder).map_err(failure)?;
    let registry = builder.freeze();
    let mut executors: Vec<ToolExecutorId> = Vec::new();
    for definition in registry.definitions() {
        if let Some(identity) = registry.identity(definition.name())
            && !executors.contains(identity.executor_id())
        {
            executors.push(identity.executor_id().clone());
        }
    }
    executors.push(ToolExecutorId::new(shell::SHELL_EXECUTOR).map_err(failure)?);
    Ok(executors)
}

/// How long a read may wait for its answer: a process poll waits as long as
/// it asks the runner to wait for output, up to an hour, then the control
/// window; every other read the control window.
fn read_window(call: &RunnerCall) -> u64 {
    const LONGEST_POLL_MS: u64 = 3_600_000;
    let wait = (call.verb() == RunnerVerb::ProcessPoll)
        .then(|| call.payload().get("wait_ms").and_then(Value::as_u64))
        .flatten()
        .unwrap_or(0);
    wait.min(LONGEST_POLL_MS) + CONTROL_WINDOW_MS
}

/// Renew at a third of the lease window.
fn renewal_delay(lease_ms: u64) -> i64 {
    i64::try_from(lease_ms / 3).unwrap_or(i64::MAX).max(1)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
