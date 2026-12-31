//! The tree's VCS stages on its runner (spec 03 §14.4).
//!
//! A stage is one `vcs_stage` operation row. Its step protocol:
//!
//! 1. One transaction records the stage, the status transition it serves
//!    and its `vcs_step` timer, due now.
//! 2. The wake that finds it due re-arms the timer past the answer window,
//!    records which runner instance the step goes to, and only then sends
//!    the step keyed `TreeOperation { tree_id, <operation_id>/<step> }`.
//! 3. The answer commits the settlement and what it finishes, then the
//!    runner is told it may forget the key.
//!
//! A crash anywhere leaves the timer, so the alarm is the recovery path. A
//! dispatched step is resent as a replay: a stored answer settles it, a
//! step still running re-arms, and a key the runner never saw proves
//! nothing ran when the same runner instance says so, so the stage reruns
//! under the next step. A key whose outcome the runner can no longer tell
//! (another instance's `NotSeen`, `Spent`, `Expired`) reruns a stage whose
//! rerun reproduces one result, and faults an adopt, whose effect on the
//! adopter's checkout cannot be proved either way (spec 03 §14.4).

use std::pin::pin;

use futures_util::future::{Either, select};
use plakd_wire_types::vcs::{
    AdoptFailure, AdoptLanding, MintedCopy, RefreshApplied, RefreshPreparation, VcsCall, VcsError,
    VcsErrorKind, VcsSnapshot,
};
use plakous::runner::protocol::{HostFrame, RequestClass, RunnerFrame, capabilities};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::hosted::cloud::LocalTimerKind;
use crate::hosted::cloud::runner::{EFFECT_WINDOW_MS, Link, LinkError, Rpc, RunnerRoute};
use crate::orchestration::tree::intents::{
    HeldMessage, ParkedCall, VcsDispatch, VcsStageClass, VcsStageIntent, VcsStageKind,
};
use crate::orchestration::tree::refresh::{RefreshReport, RefreshSettled};
use crate::orchestration::tree::{AttemptFailure, MintSettled, OperationRecord, TopologyError};

use super::super::{TopologyCall, TopologyReply, WaitResult};
use super::{
    Database, Expectations, LineControl, NodeLineId, ProductAgentTree, Result, TopologyErrorCode,
    TreeCoordinator, TreeStoreError, encode, rows, topology_error,
};

/// How long one read may take.
const READ_WINDOW_MS: u64 = 30_000;
/// How long after a send the stage is due again if nothing answered.
const ANSWER_SLACK_MS: i64 = 5_000;
/// How soon a step the runner reports still running is asked again.
const IN_PROGRESS_MS: i64 = 5_000;
/// The longest wait between attempts to reach an unreachable runner.
const MAX_BACKOFF_MS: i64 = 300_000;
/// Steps one stage may take in one wake before it yields to the alarm.
const STEPS_PER_WAKE: usize = 4;
/// Timer key prefix of a copy's idle reclamation check.
const RECLAIM: &str = "reclaim:";
/// Consecutive unreachable attempts after which a deleted session's tree
/// stops waiting on its runner, about a minute of backoff.
const TEARDOWN_RETRIES: u32 = 5;
/// How long after its session is deleted a tree waits on its runner at
/// most, for a runner that is reachable but never finishes.
const TEARDOWN_WINDOW_MS: i64 = 600_000;

/// Where a run stops early, for tests that crash the tree at each point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VcsCut {
    /// The dispatch is recorded and nothing was sent.
    Recorded,
    /// The step was sent and its answer is never read.
    Sent,
    /// The runner answered and nothing was committed.
    Answered,
}

/// What the tree's VCS stages run with: the paired runner routes, the
/// tree object's host instance and its clock.
pub trait VcsHost {
    /// The route to paired runner `name`.
    fn route(&self, name: &str) -> Option<RunnerRoute>;
    /// The tree object's runner host instance, `<object key>:<generation>`.
    fn instance(&self) -> String;
    /// Wall time, in Unix milliseconds.
    fn now_ms(&self) -> i64;
    /// Whether the run goes on past `cut`; `false` stops it there.
    fn proceed(&self, cut: VcsCut) -> bool {
        let _ = cut;
        true
    }
}

/// A runner answer that ran: its payload, or the runner's refusal.
pub(super) enum Ran {
    Payload(Value),
    Refused(String),
}

fn decode<T: DeserializeOwned>(ran: Ran) -> std::result::Result<T, VcsError> {
    match ran {
        Ran::Payload(payload) => serde_json::from_value::<std::result::Result<T, VcsError>>(
            payload,
        )
        .unwrap_or_else(|_| {
            Err(VcsError::mint_unavailable(
                "the runner's answer is malformed",
            ))
        }),
        Ran::Refused(reason) => Err(VcsError::mint_unavailable(reason)),
    }
}

impl<D: Database + Send + Sync> TreeCoordinator<D> {
    /// The paired runner name of this tree's session.
    pub(super) fn runner_name(tx: &D::Tx<'_>, tree: &ProductAgentTree) -> Result<Option<String>> {
        Ok(rows::root_session(tx, tree)?
            .runner
            .map(|runner| runner.name))
    }

    /// Records `intent` and arms its step, due now.
    pub(super) fn begin_stage(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        intent: &VcsStageIntent,
        now: i64,
    ) -> Result<String> {
        let id = tree.record_vcs_stage(intent).map_err(topology_error)?;
        self.arm(tx, &id, now)?;
        Ok(id)
    }

    fn arm(&self, tx: &D::Tx<'_>, key: &str, at: i64) -> Result<()> {
        self.object
            .bind(tx)
            .and_then(|protocol| protocol.set_timer(LocalTimerKind::VcsStep, key, at))
            .map_err(Into::into)
    }

    fn disarm(&self, tx: &D::Tx<'_>, key: &str) -> Result<()> {
        self.object
            .bind(tx)
            .and_then(|protocol| protocol.cancel_timer(LocalTimerKind::VcsStep, key))
            .map_err(Into::into)
    }

    /// Re-arms every open stage, due now, and every idle copy's
    /// reclamation; timers do not outlive a generation.
    pub(super) fn rebuild_vcs_timers(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<()> {
        for (id, _) in tree.vcs_stages() {
            self.arm(tx, &id, now)?;
        }
        self.settle_vcs(tx, tree, now)
    }

    /// Opens what the committed tree now owes its runner: the seal of each
    /// child whose attempt just ended in its own copy, and the reclamation
    /// check of each idle copy, at its due time. A deleted session's tree
    /// owes only the removal of its copies and pins.
    pub(super) fn settle_vcs(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<()> {
        let teardown = tree.teardown_since().is_some();
        let sealing: Vec<String> = tree
            .nodes()
            .keys()
            .filter(|id| !teardown && tree.seal_needed(id))
            .cloned()
            .collect();
        if sealing.is_empty() && !teardown && tree.reclaimable().is_empty() {
            return Ok(());
        }
        let runner = Self::runner_name(tx, tree)?;
        let mut unsealed = false;
        for agent in sealing {
            let Some(intent) = tree
                .hosted_begin_seal(&agent, runner.as_deref().unwrap_or_default(), false)
                .map_err(topology_error)?
            else {
                continue;
            };
            if runner.is_some() {
                self.begin_stage(tx, tree, &intent, now)?;
            } else {
                // Nothing can seal the copy: the child reports now, its
                // work left in the copy.
                let error = VcsError::mint_unavailable("this tree has no runner to seal on");
                tree.hosted_finish_seal(&intent, Err(error), now.max(0).unsigned_abs());
                unsealed = true;
            }
        }
        if unsealed {
            self.settle_waits(tx, tree, now)?;
            self.wake_root(tx, tree, now)?;
        }
        let Some(runner) = runner else {
            return Ok(());
        };
        if teardown {
            // Teardown replaces idle workspace reclamation: disarm any queued
            // `reclaim:<workspace>` timers so a deleted tree's alarm is never
            // stranded behind a distant idle-reclamation deadline.
            for workspace in tree.workspaces().keys() {
                self.disarm(tx, &format!("{RECLAIM}{workspace}"))?;
            }
            for intent in tree
                .hosted_teardown_stages(&runner)
                .map_err(topology_error)?
            {
                self.begin_stage(tx, tree, &intent, now)?;
            }
            return Ok(());
        }
        for (workspace, due) in tree.reclaimable() {
            let due = i64::try_from(due).unwrap_or(i64::MAX);
            self.arm(tx, &format!("{RECLAIM}{workspace}"), due)?;
        }
        Ok(())
    }

    /// The keys of the stages and reclamations due now.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub fn vcs_due(&self, now: i64) -> Result<Vec<String>> {
        Ok(self
            .store
            .outbox_due(&self.object, now, u32::MAX)?
            .into_iter()
            .filter_map(|timer| match timer.effect {
                crate::hosted::cloud::DueTimer::Local {
                    kind: LocalTimerKind::VcsStep,
                    key,
                } => Some(key),
                _ => None,
            })
            .collect())
    }

    /// Runs every due stage and reclamation once. Each step's send and
    /// answer happen outside any transaction.
    ///
    /// # Errors
    /// Returns an error if the store fails; a runner failure is recorded
    /// on its stage instead.
    pub async fn run_vcs(&self, host: &dyn VcsHost) -> Result<()> {
        for key in self.vcs_due(host.now_ms())? {
            if let Some(workspace) = key.strip_prefix(RECLAIM) {
                if let Some(id) = self.start_reclaim(&key, workspace, host)? {
                    self.run_stage(&id, host).await?;
                }
            } else {
                self.run_stage(&key, host).await?;
            }
        }
        Ok(())
    }

    /// Opens the reclamation of an idle copy once it is due: its seal
    /// first when its last attempt was not sealed, else its removal.
    fn start_reclaim(
        &self,
        key: &str,
        workspace: &str,
        host: &dyn VcsHost,
    ) -> Result<Option<String>> {
        let now = host.now_ms();
        self.store.update_with(|tx, tree| {
            self.disarm(tx, key)?;
            let due = tree.reclaim_due(workspace);
            let Some(due) = due.and_then(|due| i64::try_from(due).ok()) else {
                return Ok(None);
            };
            if due > now {
                self.arm(tx, key, due)?;
                return Ok(None);
            }
            let Some(runner) = Self::runner_name(tx, tree)? else {
                return Ok(None);
            };
            let agent = workspace.strip_prefix("ws-").unwrap_or_default().to_owned();
            let unsealed = tree.attempt(&agent).is_some() && !tree.attempt_sealed(&agent);
            let intent = match unsealed
                .then(|| tree.hosted_begin_seal(&agent, &runner, true))
                .transpose()
                .map_err(topology_error)?
                .flatten()
            {
                Some(seal) => seal,
                None => tree
                    .hosted_reclaim_stage(workspace, &runner)
                    .map_err(topology_error)?,
            };
            self.begin_stage(tx, tree, &intent, now).map(Some)
        })
    }

    /// Runs stage `id` until it settles, waits on its runner, or yields.
    async fn run_stage(&self, id: &str, host: &dyn VcsHost) -> Result<()> {
        for _ in 0..STEPS_PER_WAKE {
            let Some(intent) = self
                .store
                .inspect(|_, tree| Ok(tree.and_then(|tree| tree.vcs_stage(id))))?
            else {
                return self.store.read_with(|tx| self.disarm(tx, id));
            };
            let Some(route) = host.route(&intent.runner) else {
                return self.unreachable(id, host);
            };
            let instance = host.instance();
            let Ok(link) = Link::connect(route.host.as_ref(), route.expected(instance)).await
            else {
                return self.unreachable(id, host);
            };
            let rerun = self.step(id, &intent, &link, &route, host).await;
            link.close();
            if !rerun? {
                return Ok(());
            }
        }
        let now = host.now_ms();
        self.store.read_with(|tx| self.arm(tx, id, now))
    }

    /// A runner that could not be reached: the stage waits, backing off.
    fn unreachable(&self, id: &str, host: &dyn VcsHost) -> Result<()> {
        let now = host.now_ms();
        self.store.update_with(|tx, tree| {
            let Some(mut intent) = tree.vcs_stage(id) else {
                return self.disarm(tx, id);
            };
            intent.retries = intent.retries.saturating_add(1);
            let backoff = 1_000_i64
                .saturating_mul(1 << intent.retries.min(9))
                .min(MAX_BACKOFF_MS);
            tree.put_vcs_stage(id, &intent).map_err(topology_error)?;
            self.arm(tx, id, now.saturating_add(backoff))
        })
    }

    /// One step of stage `id` on `link`. Returns whether the stage reruns
    /// at once under its next step.
    async fn step(
        &self,
        id: &str,
        intent: &VcsStageIntent,
        link: &Link,
        route: &RunnerRoute,
        host: &dyn VcsHost,
    ) -> Result<bool> {
        let runner = route.host.as_ref();
        let (needed, lacking) = if intent.stage == VcsStageKind::Clone {
            (
                capabilities::WORKSPACE_PROJECTS,
                "the runner is too old to clone a repository; update plak-runner",
            )
        } else {
            (
                capabilities::WORKSPACE_VERBS,
                "the runner serves no workspace verbs",
            )
        };
        if !link
            .hello()
            .capabilities
            .iter()
            .any(|capability| capability == needed)
        {
            let refused = Ran::Refused(lacking.to_owned());
            self.settle(id, intent, refused, host)?;
            return Ok(false);
        }
        // A probe is asked once, before the stage's first send: its answer
        // may settle the stage with nothing sent, or name the effect.
        let mut planned = None;
        if let (Some(probe), None, 0) = (&intent.probe, &intent.dispatched, intent.step) {
            let probed = match self.read(link, runner, probe).await {
                Ok(RunnerFrame::Result { payload, .. }) => probed(intent, payload),
                // Nothing ran, and asking again is refused again.
                Ok(RunnerFrame::Refused { refusal, .. }) => Probed::Settle(Ran::Refused(format!(
                    "the runner refused the probe: {refusal:?}"
                ))),
                _ => {
                    self.unreachable(id, host)?;
                    return Ok(false);
                }
            };
            match probed {
                Probed::Proceed => {}
                Probed::Settle(ran) => {
                    self.settle(id, intent, ran, host)?;
                    return Ok(false);
                }
                Probed::Effect(call) => planned = Some(call),
            }
        }
        let now = host.now_ms();
        let hello = link.hello().instance.clone();
        // The dispatch is committed before anything is sent.
        let replay = self.store.update_with(|tx, tree| {
            let Some(mut current) = tree.vcs_stage(id) else {
                return Ok(None);
            };
            let replay = current.dispatched.clone();
            // A planned effect is recorded with its dispatch, before it runs.
            if let Some(call) = planned.take() {
                current.call = call;
            }
            if replay.is_none() {
                current.dispatched = Some(VcsDispatch {
                    instance: hello.clone(),
                    at_ms: now,
                });
            }
            current.retries = 0;
            tree.put_vcs_stage(id, &current).map_err(topology_error)?;
            let window = i64::try_from(EFFECT_WINDOW_MS).unwrap_or(i64::MAX);
            self.arm(
                tx,
                id,
                now.saturating_add(window).saturating_add(ANSWER_SLACK_MS),
            )?;
            Ok(Some((current, replay)))
        })?;
        let Some((intent, replay)) = replay else {
            return Ok(false);
        };
        if !host.proceed(VcsCut::Recorded) {
            return Ok(false);
        }
        let Ok(rpc) = Rpc::new("vcs.effect", intent.call.clone()) else {
            self.settle(
                id,
                &intent,
                Ran::Refused("the step is not canonical".to_owned()),
                host,
            )?;
            return Ok(false);
        };
        let class = RequestClass::TreeOperation {
            tree_id: self.store.tree_id().to_owned(),
            operation_id: intent.step_key(id),
        };
        let mut request = rpc.request(link, class, None, EFFECT_WINDOW_MS);
        if let Some(sent) = &replay {
            request.replay = true;
            request.age_ms = u64::try_from(now.saturating_sub(sent.at_ms)).ok();
        }
        let request_id = request.request_id.clone();
        // The request is written on the exchange's first poll, which
        // `select` makes before it asks whether to read the answer.
        let exchange = link.exchange(runner, HostFrame::Request(request), EFFECT_WINDOW_MS);
        let stop = async {
            if host.proceed(VcsCut::Sent) {
                std::future::pending::<()>().await;
            }
        };
        let answer = match select(pin!(exchange), pin!(stop)).await {
            Either::Left((Ok(answer), _)) => answer,
            // The step's outcome is learned by its replay, at the re-armed
            // deadline or the next wake.
            Either::Left((Err(_), _)) | Either::Right(_) => return Ok(false),
        };
        if !host.proceed(VcsCut::Answered) {
            return Ok(false);
        }
        let same = replay
            .as_ref()
            .is_none_or(|sent| sent.instance == link.hello().instance);
        match answer {
            RunnerFrame::Result { payload, .. } => {
                self.settle(id, &intent, Ran::Payload(payload), host)?;
                let _ = link.send(&HostFrame::Ack { request_id });
                Ok(false)
            }
            // An adopt the runner did not prove inert may have landed in
            // part.
            // A refresh the runner did not prove inert may have written
            // part of the copy.
            RunnerFrame::Error { error, .. }
                if intent.stage == VcsStageKind::Refresh && !error.proven_no_effect =>
            {
                let unknown: std::result::Result<(), VcsError> = Err(VcsError::new(
                    VcsErrorKind::RecoveryRequired,
                    format!("the refresh failed: {}", error.error),
                ));
                let ran = serde_json::to_value(unknown).map_or_else(
                    |_| Ran::Refused("the refresh failed".to_owned()),
                    Ran::Payload,
                );
                self.settle(id, &intent, ran, host)?;
                let _ = link.send(&HostFrame::Ack { request_id });
                Ok(false)
            }
            RunnerFrame::Error { error, .. }
                if intent.stage == VcsStageKind::Adopt && !error.proven_no_effect =>
            {
                let reason = format!("the landing failed: {}", error.error);
                self.fault(id, &intent, &reason, host)?;
                let _ = link.send(&HostFrame::Ack { request_id });
                Ok(false)
            }
            RunnerFrame::Error { error, .. } => {
                self.settle(id, &intent, Ran::Refused(error.error.to_string()), host)?;
                let _ = link.send(&HostFrame::Ack { request_id });
                Ok(false)
            }
            // Asking again is refused again. A refused replay says nothing
            // about the adopt's earlier send.
            RunnerFrame::Refused { refusal, .. } => {
                let reason = format!("the runner refused the step: {refusal:?}");
                if intent.stage == VcsStageKind::Adopt && replay.is_some() {
                    self.fault(id, &intent, &reason, host)?;
                } else {
                    self.settle(id, &intent, Ran::Refused(reason), host)?;
                }
                Ok(false)
            }
            RunnerFrame::InProgress { .. } => {
                let now = host.now_ms();
                self.store
                    .read_with(|tx| self.arm(tx, id, now.saturating_add(IN_PROGRESS_MS)))?;
                Ok(false)
            }
            // The same instance proves the key never ran, and tombstoned it.
            RunnerFrame::NotSeen { .. } if same => {
                let outcome = self.next_step(id, host, false)?;
                let _ = link.send(&HostFrame::Ack { request_id });
                Ok(outcome)
            }
            RunnerFrame::StaleRequest { .. } => self.next_step(id, host, false),
            RunnerFrame::NotSeen { .. } => match intent.class {
                VcsStageClass::Reproducible => {
                    let outcome = self.next_step(id, host, true)?;
                    let _ = link.send(&HostFrame::Ack { request_id });
                    Ok(outcome)
                }
                VcsStageClass::Ambiguous => {
                    let reason = "the runner can no longer tell whether it ran";
                    self.fault(id, &intent, reason, host)?;
                    let _ = link.send(&HostFrame::Ack { request_id });
                    Ok(false)
                }
            },
            RunnerFrame::Spent { .. } | RunnerFrame::Expired { .. } => match intent.class {
                VcsStageClass::Reproducible => self.next_step(id, host, true),
                VcsStageClass::Ambiguous => {
                    let reason = "the runner can no longer tell whether it ran";
                    self.fault(id, &intent, reason, host)?;
                    Ok(false)
                }
            },
            _ => {
                self.unreachable(id, host)?;
                Ok(false)
            }
        }
    }

    async fn read(
        &self,
        link: &Link,
        runner: &dyn crate::hosted::cloud::runner::RunnerHost,
        call: &Value,
    ) -> std::result::Result<RunnerFrame, LinkError> {
        let request = Rpc::new("vcs.read", call.clone())?.request(
            link,
            RequestClass::BuildRead,
            None,
            READ_WINDOW_MS,
        );
        link.exchange(runner, HostFrame::Request(request), READ_WINDOW_MS)
            .await
    }

    /// Moves stage `id` to its next step key, undispatched. A refresh
    /// whose earlier step may have run (`unknown`) reruns as a recovery,
    /// which finishes or abandons it from the copy's exact state.
    fn next_step(&self, id: &str, host: &dyn VcsHost, unknown: bool) -> Result<bool> {
        let now = host.now_ms();
        self.store.update_with(|tx, tree| {
            let Some(mut intent) = tree.vcs_stage(id) else {
                return Ok(false);
            };
            if intent.stage == VcsStageKind::Clone && super::clone::ended(tree)? {
                self.take_back_clone(tx, tree, id, &intent, now)?;
                return Ok(false);
            }
            intent.step = intent.step.saturating_add(1);
            intent.dispatched = None;
            if unknown
                && intent.stage == VcsStageKind::Refresh
                && let Some(call) = intent.call.as_object_mut()
            {
                call.insert("recover".to_owned(), Value::Bool(true));
            }
            tree.put_vcs_stage(id, &intent).map_err(topology_error)?;
            self.arm(tx, id, now)?;
            Ok(true)
        })
    }

    /// Settles an adopt whose outcome cannot be learned: its copy stays
    /// `adopting` until its adopter, having inspected its checkout,
    /// adopts again, and the adopter is told.
    fn fault(
        &self,
        id: &str,
        intent: &VcsStageIntent,
        reason: &str,
        host: &dyn VcsHost,
    ) -> Result<()> {
        let now = host.now_ms();
        self.store.update_with(|tx, tree| {
            if tree.vcs_stage(id).is_none() {
                return Ok(());
            }
            tree.remove_hosted_operation(id);
            self.disarm(tx, id)?;
            let reply = tree.adopt_fault(intent, reason);
            self.answer_parked(tx, tree, intent.parked.as_ref(), reply, now)?;
            self.settle_vcs(tx, tree, now)
        })
    }

    /// Commits stage `id`'s answer and what it finishes, in one revision.
    fn settle(
        &self,
        id: &str,
        intent: &VcsStageIntent,
        ran: Ran,
        host: &dyn VcsHost,
    ) -> Result<()> {
        let now = host.now_ms();
        self.store.update_with(|tx, tree| {
            self.record(tx, tree, id, intent, ran, now)?;
            // A sealed or freed copy may let a message start a turn.
            self.deliver_user_mail(tx, tree, now)
        })
    }

    /// Removes what a deleted session's tree holds on its runner: opens
    /// its teardown stages, which `run_vcs` runs, and answers whether none
    /// is left. Once the runner was unreachable `TEARDOWN_RETRIES` times in
    /// a row, or `TEARDOWN_WINDOW_MS` after the deletion, every open stage
    /// is settled refused, so a runner gone for good never holds the tree.
    pub(super) fn teardown(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        now: i64,
    ) -> Result<bool> {
        let since = tree.begin_teardown(now);
        self.settle_vcs(tx, tree, now)?;
        let mut abandon = now >= since.saturating_add(TEARDOWN_WINDOW_MS);
        // Each copy and pin is tried once, so abandoning the stages that
        // open others (a removed copy's pins) ends.
        loop {
            let stages = tree.vcs_stages();
            if stages.is_empty() {
                return Ok(true);
            }
            abandon |= stages
                .iter()
                .any(|(_, intent)| intent.retries >= TEARDOWN_RETRIES);
            if !abandon {
                return Ok(false);
            }
            for (id, intent) in stages {
                let ran = Ran::Refused("the session was deleted before its runner answered".into());
                self.record(tx, tree, &id, &intent, ran, now)?;
            }
        }
    }

    /// Records stage `id`'s answer and what it finishes.
    pub(super) fn record(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        id: &str,
        intent: &VcsStageIntent,
        ran: Ran,
        now: i64,
    ) -> Result<()> {
        let clock = now.max(0).unsigned_abs();
        if tree.vcs_stage(id).is_none() {
            return Ok(());
        }
        tree.remove_hosted_operation(id);
        self.disarm(tx, id)?;
        let runner = intent.runner.as_str();
        let agent = intent.agent_id.as_str();
        let workspace = intent.workspace_id.clone().unwrap_or_default();
        match intent.stage {
            VcsStageKind::Clone => {
                self.finish_clone(tx, tree, id, decode::<()>(ran), now)?;
            }
            VcsStageKind::Mint => {
                match tree.hosted_finish_mint(agent, decode::<MintedCopy>(ran), clock) {
                    // A deleted session's tree creates no line; its
                    // teardown removes the copy.
                    MintSettled::Created if tree.teardown_since().is_some() => {}
                    MintSettled::Created => self.enqueue_create(tx, tree, agent, now)?,
                    MintSettled::Failed => {
                        self.settle_waits(tx, tree, now)?;
                        self.wake_root(tx, tree, now)?;
                    }
                    MintSettled::Orphaned => {
                        let unmint = tree
                            .unmint_stage(&workspace, runner)
                            .map_err(topology_error)?;
                        self.begin_stage(tx, tree, &unmint, now)?;
                    }
                    MintSettled::Ignored => {}
                }
            }
            VcsStageKind::Seal => {
                let settled = tree.hosted_finish_seal(intent, decode::<VcsSnapshot>(ran), clock);
                if let Some(candidate) = &settled.unpin {
                    let unpin = tree
                        .unpin_stage(candidate, &workspace, agent, runner)
                        .map_err(topology_error)?;
                    self.begin_stage(tx, tree, &unpin, now)?;
                }
                if settled.reclaim {
                    let reclaim = tree
                        .hosted_reclaim_stage(&workspace, runner)
                        .map_err(topology_error)?;
                    self.begin_stage(tx, tree, &reclaim, now)?;
                }
                self.settle_waits(tx, tree, now)?;
                self.wake_root(tx, tree, now)?;
            }
            VcsStageKind::Adopt => {
                let landed = match ran {
                    Ran::Payload(payload) => serde_json::from_value::<
                        std::result::Result<
                            std::result::Result<AdoptLanding, AdoptFailure>,
                            VcsError,
                        >,
                    >(payload)
                    .map(|landed| {
                        landed.unwrap_or_else(|error| Err(AdoptFailure::Unavailable(error.detail)))
                    }),
                    Ran::Refused(reason) => Ok(Err(AdoptFailure::Unavailable(reason))),
                };
                let reply = match landed {
                    Ok(landed) => tree.hosted_finish_adopt(intent, landed),
                    // An answer that cannot be read proves nothing about
                    // the adopter's checkout.
                    Err(_) => tree.adopt_fault(intent, "the runner's answer is malformed"),
                };
                self.answer_parked(tx, tree, intent.parked.as_ref(), reply, now)?;
            }
            VcsStageKind::Unmint => {
                let removed = decode::<()>(ran);
                if removed.is_ok() {
                    self.disarm(tx, &format!("{RECLAIM}{workspace}"))?;
                }
                let refused = removed.as_ref().err().map(ToString::to_string);
                let unpins = tree
                    .hosted_finish_unmint(&workspace, removed, runner)
                    .map_err(topology_error)?;
                for unpin in &unpins {
                    self.begin_stage(tx, tree, unpin, now)?;
                }
                let reply = match refused {
                    None => json!({
                        "workspace_id": workspace,
                        "status": "discarded",
                        "discarded_candidates": unpins
                            .iter()
                            .filter_map(|unpin| unpin.candidate_id.clone())
                            .collect::<Vec<_>>(),
                    }),
                    Some(reason) => json!({
                        "workspace_id": workspace,
                        "status": "discarding",
                        "error": {
                            "code": TopologyErrorCode::WorkspaceRecoveryRequired,
                            "message": format!("the copy could not be removed; discard it again to retry: {reason}"),
                        },
                    }),
                };
                self.answer_parked(tx, tree, intent.parked.as_ref(), reply, now)?;
            }
            VcsStageKind::Refresh => {
                let settled = match serde_json::from_value::<VcsCall>(intent.call.clone()) {
                    Ok(VcsCall::ApplyRefresh { plan, .. }) => {
                        tree.hosted_finish_apply(&workspace, &plan, decode::<RefreshApplied>(ran))
                    }
                    _ => ProductAgentTree::hosted_finish_prepare(decode::<RefreshPreparation>(ran)),
                };
                self.send_followup(tx, tree, intent, settled, now)?;
            }
            VcsStageKind::Unpin => tree.hosted_finish_unpin(intent),
            VcsStageKind::Reclaim => {
                let removal_dispatched = intent.dispatched.is_some() || intent.step > 0;
                tree.hosted_finish_reclaim(&workspace, decode::<()>(ran), removal_dispatched);
            }
        }
        self.settle_vcs(tx, tree, now)
    }

    /// Completes a parked topology call with `reply`: its receipt records
    /// the reply, and its line is handed it by call identity.
    fn answer_parked(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        parked: Option<&ParkedCall>,
        reply: Value,
        now: i64,
    ) -> Result<()> {
        let Some(parked) = parked else {
            return Ok(());
        };
        if let Some(mut record) = tree.operations().get(&parked.receipt).cloned() {
            record.terminal_response = Some(
                encode(TopologyReply::Completed {
                    result: reply.clone(),
                })?
                .to_string(),
            );
            tree.put_hosted_operation(record);
        }
        let line = NodeLineId::parse(&parked.line).map_err(TreeStoreError::corrupt)?;
        self.enqueue_control(
            tx,
            &line,
            &format!("vcs:{}", parked.receipt),
            Expectations {
                attempt: parked.attempt.clone(),
                ..Expectations::default()
            },
            &LineControl::WaitResult {
                call: parked.call.clone(),
                result: WaitResult {
                    output: Some(reply),
                    ..WaitResult::default()
                },
            },
            now,
        )
    }

    /// Records `intent` with `call` parked on it until it settles.
    pub(super) fn park_stage(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        line: &NodeLineId,
        call: &TopologyCall,
        record: &OperationRecord,
        mut intent: VcsStageIntent,
        now: i64,
    ) -> Result<()> {
        intent.parked = Some(ParkedCall {
            receipt: record.operation_id.clone(),
            line: line.as_str().to_owned(),
            call: call.call.clone(),
            attempt: call.attempt.clone(),
        });
        self.begin_stage(tx, tree, &intent, now).map(drop)
    }

    /// Sends the followup a settled refresh held, its report riding the
    /// child's Start, and answers the parent's parked call with its
    /// receipt. The send is admitted again: what changed while the refresh
    /// ran refuses it as it would refuse any send.
    fn send_followup(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        intent: &VcsStageIntent,
        settled: RefreshSettled,
        now: i64,
    ) -> Result<()> {
        let Some(request) = intent.mail.as_ref().map(HeldMessage::request) else {
            return Ok(());
        };
        let refused = |code: TopologyErrorCode, message: &str, report: Option<&RefreshReport>| {
            let mut reply = json!({ "error": { "code": code, "message": message } });
            if let Some(report) = report {
                reply["refresh"] = json!(report);
            }
            reply
        };
        let reply = match settled {
            RefreshSettled::Fault(reason) => refused(
                TopologyErrorCode::WorkspaceRecoveryRequired,
                &format!(
                    "the child's copy was left in an unknown state by its refresh and nothing                      was sent; inspect it before following up again: {reason}"
                ),
                None,
            ),
            RefreshSettled::Send(report) => {
                let caller = tree
                    .nodes()
                    .get(&intent.agent_id)
                    .and_then(|node| node.parent_agent_id.clone())
                    .unwrap_or_default();
                tree.hosted_prune_commands();
                if tree.teardown_since().is_some() {
                    refused(
                        TopologyErrorCode::RecipientClosed,
                        "the session was deleted; nothing was sent",
                        report.as_ref(),
                    )
                } else if tree.hosted_command_capacity() {
                    refused(
                        TopologyErrorCode::Capacity,
                        "tree command capacity reached",
                        report.as_ref(),
                    )
                } else {
                    let line = report.as_ref().map(RefreshReport::start_line);
                    let since = rows::prompt_since(tx, tree)?;
                    match tree.hosted_send(
                        &caller,
                        &request,
                        line.as_deref(),
                        since,
                        now.max(0).unsigned_abs(),
                    ) {
                        Ok((mail, delivery)) => {
                            self.deliver_mail(tx, tree, &mail, delivery, now)?;
                            let mut reply = json!({
                                "message_id": mail.message_id,
                                "disposition": mail.disposition,
                            });
                            if let Some(report) = &report {
                                reply["refresh"] = json!(report);
                            }
                            reply
                        }
                        Err(error) => refused(error.code, &error.message, report.as_ref()),
                    }
                }
            }
        };
        self.answer_parked(tx, tree, intent.parked.as_ref(), reply, now)
    }

    /// Opens a freshly reserved forked child's mint. Without a runner to
    /// mint on, the child settles failed `mint_unavailable` at once.
    pub(super) fn begin_mint(
        &self,
        tx: &D::Tx<'_>,
        tree: &mut ProductAgentTree,
        agent: &str,
        now: i64,
    ) -> Result<()> {
        let stage = Self::runner_name(tx, tree)?
            .ok_or_else(|| {
                TopologyError::new(
                    TopologyErrorCode::MintUnavailable,
                    "this tree has no runner to mint on",
                )
            })
            .and_then(|runner| tree.hosted_mint_stage(agent, &runner));
        match stage {
            Ok(intent) => self.begin_stage(tx, tree, &intent, now).map(drop),
            Err(error) => {
                tree.fail_attempt(
                    agent,
                    AttemptFailure {
                        kind: "mint_unavailable".to_owned(),
                        message: error.message,
                    },
                    now.max(0).unsigned_abs(),
                );
                Ok(())
            }
        }
    }
}

/// What a probe's answer does to its stage.
enum Probed {
    /// The stage's effect runs.
    Proceed,
    /// The stage settles with this answer, nothing sent.
    Settle(Ran),
    /// The stage's effect is this call, recorded before it is sent.
    Effect(Value),
}

fn probed(intent: &VcsStageIntent, payload: Value) -> Probed {
    if intent.stage != VcsStageKind::Refresh {
        return probe_refusal(intent.stage, payload).map_or(Probed::Proceed, Probed::Settle);
    }
    let Ok(Ok(RefreshPreparation::Ready(plan))) = serde_json::from_value::<
        std::result::Result<RefreshPreparation, VcsError>,
    >(payload.clone()) else {
        return Probed::Settle(Ran::Payload(payload));
    };
    let asked = intent
        .probe
        .clone()
        .and_then(|probe| serde_json::from_value::<VcsCall>(probe).ok());
    if !matches!(asked, Some(VcsCall::PrepareRefresh { request }) if request == plan.request) {
        return Probed::Settle(Ran::Refused(
            "the runner planned a refresh of another copy".to_owned(),
        ));
    }
    serde_json::to_value(VcsCall::ApplyRefresh {
        plan: *plan,
        recover: false,
    })
    .map_or_else(
        |_| Probed::Settle(Ran::Refused("the refresh plan is not encodable".to_owned())),
        Probed::Effect,
    )
}

/// The refusal a probe's answer settles its stage with, if it does.
fn probe_refusal(stage: VcsStageKind, payload: Value) -> Option<Ran> {
    match stage {
        VcsStageKind::Adopt => match decode::<bool>(Ran::Payload(payload)) {
            Ok(true) => None,
            Ok(false) => {
                let refused: std::result::Result<
                    std::result::Result<AdoptLanding, AdoptFailure>,
                    VcsError,
                > = Ok(Err(AdoptFailure::NotApplicable(
                    "the adopter's checkout is gone".to_owned(),
                )));
                serde_json::to_value(refused).ok().map(Ran::Payload)
            }
            Err(error) => Some(Ran::Refused(error.detail)),
        },
        VcsStageKind::Reclaim => match decode::<()>(Ran::Payload(payload)) {
            Ok(()) => None,
            Err(error) => serde_json::to_value(Err::<(), _>(error))
                .ok()
                .map(Ran::Payload),
        },
        _ => None,
    }
}
