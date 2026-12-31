//! The line's promoted jobs while it is idle: the job watch that wakes the
//! line when one ends, and the user's stop of its processes.
//!
//! A promoted job outlives its turn, its owner lease and the line's
//! activation. When a turn settles with jobs running, the line arms its job
//! watch. Each alarm asks the runner for the terminals of the owner it last
//! accepted (`JobTerminals`, a read that consumes nothing). A new terminal
//! admits one host wake turn; the session reopens for it, so its jobs are
//! read from the runner, the driver renders their notice into the turn and
//! acknowledges them (`jobs.ack`) once that commits. A runner that no longer
//! holds the owner, as after it restarted or was upgraded to another
//! protocol, wakes the line for every watched job at once: only the
//! reopened session can learn they are of unknown outcome. No terminal backs
//! the watch off, from 5 seconds doubling to a minute; the user's stop brings
//! the next read forward to now, also when the line watches nothing. Ordinary
//! wake watching stops after 20 consecutive failed reads or once watched jobs
//! outlive the longest a job may run, while pending user-stop reports and
//! deferred acknowledgements keep retrying at capped backoff until the runner
//! answers and accepts them, or the line closes.
//!
//! The watch tells the tree of each process the user stopped, ahead of the wake
//! it admits, from the terminals the runner reports, never from a process
//! missing among them. The runner forgets a process whose end a turn took once
//! that is acknowledged, so the acknowledgement waits until the tree was told.

use std::cell::Cell;
use std::str::FromStr as _;

use plakous::model::{BranchId, LineId};
use plakous::runner::protocol::{
    HostFrame, JobStatus, LineOwner, Refusal, RequestClass, RunnerFrame, StopReason, TerminalJob,
};
use plakous::tools::runner::{RunnerCall, RunnerVerb, decode_jobs_snapshot};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::actor::{LineActor, LineHost};
use super::runner as journal;
use super::{Result, admit_host_wake};
use crate::hosted::cloud::runner::{CONTROL_WINDOW_MS, LinkError, Rpc, answer_value, hex};
use crate::hosted::cloud::{ObjectTransaction, sql::Sql};

/// The job watch's first delay.
pub const WATCH_FIRST_MS: i64 = 5_000;
/// The job watch's longest delay.
pub const WATCH_CAP_MS: i64 = 60_000;
/// Consecutive failed runner reads after which the watch stops.
pub const WATCH_MAX_FAILURES: i64 = 20;
/// How long the watch runs after the line last armed it: a job's 10-hour
/// runtime cap and half an hour more.
pub const WATCH_MAX_AGE_MS: i64 = 37_800_000;
/// How long a user stop lets a process exit before it is killed.
pub const STOP_GRACE_MS: u64 = 2_000;
/// The host instruction a job wake turn starts with; the driver adds the
/// jobs' notice.
pub const WAKE_PROMPT: &str = "Background processes finished while you were idle; continue the \
                               current task, or reply briefly if nothing remains.";

/// The delay after `current` found nothing.
#[must_use]
pub const fn backoff(current: i64) -> i64 {
    let next = current.saturating_mul(2);
    if next < WATCH_FIRST_MS {
        WATCH_FIRST_MS
    } else if next > WATCH_CAP_MS {
        WATCH_CAP_MS
    } else {
        next
    }
}

/// The command a wake for `numbers` under `owner` is keyed by, so one
/// terminal wakes the line once.
#[must_use]
pub fn wake_command(owner: &LineOwner, numbers: &[u32]) -> String {
    let mut sorted = numbers.to_vec();
    sorted.sort_unstable();
    let text = format!("{}\0{}\0{sorted:?}", owner.line, owner.generation);
    format!("jobs:{}", hex(&Sha256::digest(text.as_bytes())[..12]))
}

/// The job number a process id `<line>:p<n>` names on `line`.
#[must_use]
pub fn process_number(line: &str, id: &str) -> Option<u32> {
    let number = id.strip_prefix(line)?.strip_prefix(":p")?;
    if number.starts_with('0') {
        return None;
    }
    number.parse().ok().filter(|number| *number > 0)
}

/// What one job watch alarm did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Watched {
    /// Nothing is watched.
    Idle,
    /// No new terminal yet; the watch is armed again.
    Waiting,
    /// A terminal admitted a wake turn: drive the line.
    Woke,
}

/// What the user's stop did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stopped {
    /// The runner took the stop.
    Accepted,
    /// The line has no such process, no runner, or the runner refused.
    Refused,
}

/// Both a settled turn and a fresh terminal reset the watch's backoff.
/// Only a settled turn starts a new runtime window.
fn restart_watch<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    record: &mut journal::HostRecord,
    now: i64,
) -> Result<()> {
    record.watch_failures = 0;
    // An alarm still armed can be the one a user's stop asked for.
    if record.watched.is_empty() && !record.user_stopped {
        record.watch_ms = 0;
    } else {
        record.watch_ms = WATCH_FIRST_MS;
        journal::arm_job_watch(protocol, now + WATCH_FIRST_MS)?;
    }
    journal::set_host(protocol, record)
}

/// Watches the jobs still `running` after a settled turn, or stops watching
/// when none runs, in the caller's transaction. A running job's number is no
/// longer woken: a runner that restarted numbers its jobs again.
pub(in crate::hosted::cloud::line) fn watch_running<S: Sql>(
    protocol: &ObjectTransaction<'_, S>,
    running: Vec<u32>,
    now: i64,
) -> Result<()> {
    let mut record = journal::host(protocol)?;
    if running.is_empty() && record.watched.is_empty() {
        return Ok(());
    }
    record.woken.retain(|number| !running.contains(number));
    record.watch_since = if running.is_empty() { 0 } else { now };
    record.watched = running;
    restart_watch(protocol, &mut record, now)
}

/// A user's stop on its way, counted in [`LineActor::user_stops`].
struct Stopping<'a>(&'a Cell<(u32, u64)>);

impl<'a> Stopping<'a> {
    fn new(stops: &'a Cell<(u32, u64)>) -> Self {
        let (running, ended) = stops.get();
        stops.set((running + 1, ended));
        Self(stops)
    }
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        let (running, ended) = self.0.get();
        self.0.set((running - 1, ended + 1));
    }
}

// A function path cannot name the transaction's higher-ranked lifetime.
#[expect(
    clippy::redundant_closure,
    reason = "higher-ranked transaction lifetime"
)]
impl<H: LineHost> LineActor<H> {
    /// Watches the jobs still `running`, as [`watch_running`] does.
    #[cfg(test)]
    pub(in crate::hosted::cloud::line) fn watch_jobs(&self, running: Vec<u32>) -> Result<()> {
        let now = self.host().now_ms();
        self.transaction(|protocol| watch_running(protocol, running, now))
    }

    /// Watches no job and reads for no stop.
    pub(in crate::hosted::cloud::line) fn stop_watching(&self) -> Result<Watched> {
        self.kept_acks.take();
        let now = self.host().now_ms();
        self.transaction(|protocol| {
            let mut record = journal::host(protocol)?;
            record.user_stopped = false;
            record.watched.clear();
            record.watch_since = 0;
            restart_watch(protocol, &mut record, now)
        })?;
        Ok(Watched::Idle)
    }

    /// Runs one job watch alarm.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub async fn job_watch(&self) -> Result<Watched> {
        let record = self.inspect(|protocol| journal::host(protocol))?;
        let pending_acks = !self.kept_acks.borrow().is_empty();
        let (stopped, stops) = (record.user_stopped || pending_acks, self.user_stops.get());
        if record.watched.is_empty() && !stopped {
            return Ok(Watched::Idle);
        }
        let now = self.host().now_ms();
        if stops.0 > 0 {
            // The stop brings the watch forward when it ends.
            let at = now + WATCH_FIRST_MS;
            self.transaction(|protocol| journal::arm_job_watch(protocol, at))?;
            return Ok(Watched::Waiting);
        }
        let Some(owner) = self.accepted_owner() else {
            return self.stop_watching();
        };
        if !stopped && record.watch_since > 0 && now - record.watch_since > WATCH_MAX_AGE_MS {
            self.host()
                .report("line job watch: the watched jobs outlived their runtime cap");
            return self.stop_watching();
        }
        // A running turn's session reports its own jobs to the model. A held
        // follow-up on a paused queue is not running.
        let running = |state: &super::LineState| state.turn.as_ref().is_some_and(|turn| !turn.held);
        let busy = self.state()?.is_some_and(|state| running(&state));
        let terminals = if busy && !stopped {
            Ok(Some(Vec::new()))
        } else {
            self.job_terminals(&owner).await
        };
        // Whether the answer shows what every stop so far ended.
        let current = self.user_stops.get() == stops;
        let mut failures = 0;
        if let Err(error) = &terminals {
            self.host().report(&format!("line job watch: {error}"));
            if current {
                failures = record.watch_failures.saturating_add(1);
            }
        }
        if failures >= WATCH_MAX_FAILURES {
            if !stopped {
                self.host()
                    .report("line job watch: the runner stayed unreachable; the watch stops");
                return self.stop_watching();
            }
            // Ordinary wake polling is bounded, but pending user-stop notices
            // and kept acknowledgements survive a recoverable runner outage
            // and keep retrying at the capped interval.
            if !record.watched.is_empty() {
                self.host()
                    .report("line job watch: the runner stayed unreachable; the watch stops");
            }
            self.transaction(|protocol| {
                let mut record = journal::host(protocol)?;
                record.watched.clear();
                record.watch_since = 0;
                record.watch_failures = WATCH_MAX_FAILURES;
                record.watch_ms = WATCH_CAP_MS;
                journal::arm_job_watch(protocol, now + WATCH_CAP_MS)?;
                journal::set_host(protocol, &record)
            })?;
            return Ok(Watched::Waiting);
        }
        let numbers = match &terminals {
            Ok(Some(ended)) => ended.iter().map(|job| job.number).collect(),
            Ok(None) => record.watched.clone(),
            Err(_) => Vec::new(),
        };
        let told = terminals.is_ok() && current;
        let unacked = !self.kept_acks.borrow().is_empty();
        let ended = terminals.ok().flatten().unwrap_or_default();
        let delay = if busy {
            record.watch_ms.max(WATCH_FIRST_MS)
        } else {
            backoff(record.watch_ms)
        };
        let by_user = JobStatus::Stopped {
            reason: StopReason::User,
        };
        let mut ended_watched = false;
        let watched = self.transaction(|protocol| {
            for job in ended.iter().filter(|job| job.status == by_user) {
                super::publish_user_stop(protocol, job, now)?;
            }
            let mut record = journal::host(protocol)?;
            // The kept acknowledgements go out below. The next read finds none.
            record.user_stopped &= !told || unacked;
            record.watch_failures = failures;
            let state = super::state(protocol)?;
            let turn_running = state.as_ref().is_some_and(running);
            let owner_matches = record.accepted.as_ref() == Some(&owner);
            // A turn took the end of a job that is watched no longer, and one
            // that began while the runner answered tells the model.
            let fresh: Vec<u32> = numbers
                .into_iter()
                .filter(|number| {
                    !turn_running
                        && owner_matches
                        && record.watched.contains(number)
                        && !record.woken.contains(number)
                })
                .collect();
            ended_watched = !fresh.is_empty();
            let waiting = |record: &journal::HostRecord| {
                if record.watched.is_empty() && !record.user_stopped {
                    Watched::Idle
                } else {
                    Watched::Waiting
                }
            };
            let retired = state.as_ref().is_none_or(|state| {
                matches!(
                    state.phase,
                    super::Phase::Closing
                        | super::Phase::Closed
                        | super::Phase::SeedRefused
                        | super::Phase::Refused
                )
            });
            if retired && !fresh.is_empty() {
                // An uncreated, closing, closed, or refused line cannot admit a
                // wake turn; drop ended jobs so its runner lease can release.
                record.watched.retain(|number| !fresh.contains(number));
                restart_watch(protocol, &mut record, now)?;
                return Ok(waiting(&record));
            }
            let can_wake = state.as_ref().is_some_and(|state| {
                !state.paused
                    && matches!(state.phase, super::Phase::Open | super::Phase::Holding(_))
            });
            let fits = !fresh.is_empty()
                && can_wake
                && super::queue_fits(protocol.sql(), None, WAKE_PROMPT)?;
            if fits {
                let command = wake_command(&owner, &fresh);
                let admitted = admit_host_wake(protocol, &command, WAKE_PROMPT, now)?;
                // `can_wake` holds, so `Ok(false)` means `command` was already admitted.
                record.woken.extend(&fresh);
                record.watched.retain(|number| !fresh.contains(number));
                restart_watch(protocol, &mut record, now)?;
                return Ok(if admitted {
                    Watched::Woke
                } else {
                    waiting(&record)
                });
            }
            let status = waiting(&record);
            let delay = if !fresh.is_empty() && can_wake && !fits {
                WATCH_FIRST_MS
            } else {
                delay
            };
            record.watch_ms = if status == Watched::Waiting { delay } else { 0 };
            if status == Watched::Waiting {
                journal::arm_job_watch(protocol, now + delay)?;
            }
            journal::set_host(protocol, &record)?;
            Ok(status)
        })?;
        // A warm or wasm32 session follows no job events while idle: reopening
        // before the next turn reads ended jobs from the runner, whether a wake
        // turn or the user's next turn runs first.
        if ended_watched {
            self.reopen_before_next_turn();
        }
        if told && unacked {
            self.send_kept_acks(&owner).await?;
        }
        Ok(watched)
    }

    /// Asks the runner for `owner`'s terminal jobs, over the held channel or
    /// a one-shot one, which it closes after. `None` when the runner holds no
    /// such owner: its jobs, if it ever ran them, are not this runner's to
    /// report.
    pub(super) async fn job_terminals(
        &self,
        owner: &LineOwner,
    ) -> std::result::Result<Option<Vec<TerminalJob>>, LinkError> {
        let (held, link) = self.gated_link().await?;
        let host = self.runner_host().ok_or(LinkError::Closed)?;
        let mut ended = Vec::new();
        let mut after = 0;
        let answer = loop {
            let frame = HostFrame::JobTerminals {
                request_id: link.next_id(),
                owner: owner.clone(),
                after,
            };
            match link.exchange(host.as_ref(), frame, CONTROL_WINDOW_MS).await {
                Ok(RunnerFrame::JobTerminals { jobs, next, .. }) => {
                    ended.extend(jobs);
                    match next {
                        Some(next) if next > after => after = next,
                        _ => break Ok(Some(ended)),
                    }
                }
                Ok(RunnerFrame::Refused {
                    refusal: Refusal::OwnerNotTransferred,
                    ..
                }) => break Ok(None),
                Ok(_) => break Err(LinkError::Refused("the runner refused the terminals read")),
                Err(error) => break Err(error),
            }
        };
        // A one-shot channel closes, unless a caller adopted an owner on it
        // meanwhile.
        if answer.is_err() || (!held && self.runner_owner().is_none()) {
            self.drop_link(&link);
        }
        answer
    }

    /// Whether the session's acknowledgement `ack` has to wait until the tree
    /// was told what the user stopped: the runner forgets an acknowledged job,
    /// and who stopped it. The watch sends it then, so no turn waits for that.
    pub(in crate::hosted::cloud::line) fn keeps_ack(&self, ack: &Value) -> Result<bool> {
        let keeps = self
            .inspect(|protocol| journal::host(protocol))?
            .user_stopped;
        if keeps {
            let numbers: Vec<u32> = serde_json::from_value(ack["numbers"].clone())?;
            self.kept_acks.borrow_mut().extend(numbers);
        }
        Ok(keeps)
    }

    /// Sends the kept acknowledgements, and keeps those that fail for the next
    /// read.
    async fn send_kept_acks(&self, owner: &LineOwner) -> Result<()> {
        let numbers = self.kept_acks.borrow().clone();
        let ack = json!({ "numbers": numbers });
        match self.control(owner, RunnerVerb::JobsAck, ack).await {
            Ok(()) => self
                .kept_acks
                .borrow_mut()
                .retain(|number| !numbers.contains(number)),
            Err(error) => self.host().report(&format!("line jobs ack: {error}")),
        }
        self.release_when_idle(owner)
    }

    /// Stops the user's processes: the one `id` names (`<line>:p<n>`), or
    /// every job of the line, with the user's reason and a 2-second grace,
    /// as an owner control. `interrupt` also cancels the running turn.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub async fn stop_processes(&self, id: Option<&str>, interrupt: bool) -> Result<Stopped> {
        let control = interrupt
            .then(|| {
                self.running
                    .borrow()
                    .as_ref()
                    .map(|(_, control)| control.clone())
            })
            .flatten();
        // The turn settles through its own terminal; the request returns
        // once the turn's cancellation is recorded.
        if let Some(control) = control
            && let Err(error) = control.request_cancel().await
        {
            self.host()
                .report(&format!("line stop processes: interrupt: {error}"));
        }
        // A cold line stops as its reopened session's owner, through the
        // drive, which alone opens the session.
        if self.session_owner().is_none() && self.runner_owner().is_none() {
            self.open_session_for_stop().await;
        }
        let owner = self.session_owner().or_else(|| self.accepted_owner());
        let Some(owner) = owner else {
            return Ok(Stopped::Refused);
        };
        // The runner names a process by its line, which is the session's.
        let number = match id {
            Some(id) => match process_number(&owner.line, id) {
                Some(number) => Some(number),
                None => return Ok(Stopped::Refused),
            },
            None => None,
        };
        let stopping = Stopping::new(&self.user_stops);
        // A turn can take the end before the runner answers the stop, and a
        // restart can come before the end is read.
        let now = self.host().now_ms();
        self.transaction(|protocol| {
            let mut record = journal::host(protocol)?;
            record.user_stopped = true;
            record.watch_failures = 0;
            journal::set_host(protocol, &record)?;
            journal::arm_job_watch(protocol, now + WATCH_FIRST_MS)
        })?;
        let result = self.stop_on_runner(&owner, number).await;
        drop(stopping);
        self.release_when_idle(&owner)?;
        // The runner answers once the process ended: the watch reads its end
        // now, not after its backoff, so the tree hears of the stop, and a
        // line whose jobs all stopped lets its channel go as soon as it
        // settles. A stop that failed can have ended some.
        let now = self.host().now_ms();
        self.transaction(|protocol| journal::arm_job_watch(protocol, now))?;
        match result {
            Ok(()) => Ok(Stopped::Accepted),
            Err(error) => {
                self.host().report(&format!("line stop processes: {error}"));
                Ok(Stopped::Refused)
            }
        }
    }

    /// Lets the channel that holds `owner` for a control go soon, unless a call
    /// needs it.
    fn release_when_idle(&self, owner: &LineOwner) -> Result<()> {
        if self.runner_owner().as_ref() != Some(owner) {
            return Ok(());
        }
        let at = self.host().now_ms() + super::actor::IDLE_RELEASE_MS;
        self.transaction(|protocol| {
            if !journal::busy(protocol)? {
                journal::arm_renewal(protocol, at)?;
            }
            Ok(())
        })
    }

    async fn stop_on_runner(
        &self,
        owner: &LineOwner,
        number: Option<u32>,
    ) -> std::result::Result<(), String> {
        let session = match number {
            None => None,
            Some(number) => Some(self.job_session(owner, number).await?),
        };
        let verb = if session.is_some() {
            RunnerVerb::ProcessStop
        } else {
            RunnerVerb::JobsStop
        };
        let stop = json!({ "session": session, "reason": "user", "grace_ms": STOP_GRACE_MS });
        self.control(owner, verb, stop).await
    }

    /// Sends a journaled owner control: claimed, answered and acknowledged as
    /// every keyed call is, under an intent no other one shares.
    async fn control(
        &self,
        owner: &LineOwner,
        verb: RunnerVerb,
        payload: Value,
    ) -> std::result::Result<(), String> {
        let tools_owner = tools_owner(owner).ok_or("the line's owner is malformed")?;
        let refused = |failure| format!("the runner did not take {}: {failure:?}", verb.as_str());
        let link = self.owned_link(Some(owner)).await.map_err(refused)?;
        let intent = format!("user-stop:{}", link.next_id());
        let call = RunnerCall::recorded_control(verb, payload, tools_owner, intent);
        self.dispatch(&call).await.map(drop).map_err(refused)
    }

    /// The runner session of job `number`, from the line's job snapshot.
    async fn job_session(
        &self,
        owner: &LineOwner,
        number: u32,
    ) -> std::result::Result<String, String> {
        let link = self
            .owned_link(Some(owner))
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        let placement = self
            .transaction(|protocol| journal::placement(protocol))
            .map_err(|error| error.to_string())?
            .ok_or("the line has no runner placement")?;
        let rpc = Rpc::new(
            RunnerVerb::JobsSnapshot.as_str(),
            json!({ "root": placement.root, "cwd": placement.cwd, "request": {} }),
        )
        .map_err(|error| error.to_string())?;
        let request = rpc.request(
            &link,
            RequestClass::BuildRead,
            Some(owner),
            CONTROL_WINDOW_MS,
        );
        let answer = self
            .exchange(&link, request, None)
            .await
            .map_err(|error| error.to_string())?;
        let payload = answer_value(answer)
            .map_err(|failure| format!("the runner did not list the line's jobs: {failure:?}"))?;
        let (_, jobs) = decode_jobs_snapshot(payload).map_err(|error| error.to_string())?;
        jobs.iter()
            .find(|job| job.number == number)
            .map(|job| hex(&job.session_id))
            .ok_or_else(|| format!("the line has no process p{number}"))
    }
}

/// The tools-crate owner for a runner-protocol owner.
fn tools_owner(owner: &LineOwner) -> Option<plakous::tools::LineOwner> {
    Some(plakous::tools::LineOwner::new(
        LineId::from_str(&owner.line).ok()?,
        owner.generation,
        BranchId::from_str(&owner.branch).ok()?,
        owner.fence,
    ))
}

/// The JSON a process stop answers the platform with.
#[must_use]
pub fn stopped_reply(stopped: Stopped) -> Value {
    json!({ "kind": match stopped {
        Stopped::Accepted => "accepted",
        Stopped::Refused => "refused",
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watch_backs_off_from_five_seconds_to_a_minute() {
        let mut delay = 0;
        let mut seen = Vec::new();
        for _ in 0..6 {
            delay = backoff(delay);
            seen.push(delay);
        }
        assert_eq!(seen, [5_000, 10_000, 20_000, 40_000, 60_000, 60_000]);
    }

    #[test]
    fn process_ids_name_one_job_of_their_own_line() {
        assert_eq!(process_number("abc", "abc:p3"), Some(3));
        assert_eq!(process_number("abc", "abc:p0"), None);
        assert_eq!(process_number("abc", "abc:p03"), None);
        assert_eq!(process_number("abc", "abd:p3"), None);
        assert_eq!(process_number("ab", "abc:p3"), None);
    }

    #[test]
    fn a_wake_is_keyed_by_its_terminals_not_their_order() {
        let owner = LineOwner {
            line: "l".into(),
            generation: 2,
            branch: "b".into(),
            fence: 1,
        };
        assert_eq!(wake_command(&owner, &[2, 1]), wake_command(&owner, &[1, 2]));
        assert_ne!(wake_command(&owner, &[1]), wake_command(&owner, &[2]));
    }
}
