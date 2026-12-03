//! Re-adoption of a runner's lines by a returning host (spec 01 §8.4): a
//! host process of the same home that comes back, within the old holder's
//! owner lease or after it, takes over each line of its store the runner
//! still holds. It takes a line with a newer owner, which only the holder of
//! the line's head lease can mint, so a live holder is never taken over.
//!
//! For each line the host opens the line's head lease-only (no driver,
//! route or credential, so it works while the session cannot fully open),
//! transfers the line on the runner to that lease's `(generation, fence)` so
//! the runner re-keys the line's processes to it, records the terminal jobs
//! the runner reports into the head's line terminal table under that fence,
//! and releases the lease. The head's next full open folds those terminals
//! into its ledger and transfers the line again under its own, newer fence.

use crate::hosted::test_support_runner::{HostCut, cut};
use std::str::FromStr as _;

mod admission;
pub(crate) use admission::admit_open;
pub use admission::{ReconciliationPermit, try_lease_only};

use plakous::model::LineId;
use plakous::runner::RunnerClient;
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, LeaseOnlyHead, LineHead, SessionOperationId,
};
use plakous::tools::runner::{
    RunnerCall, RunnerFailure, RunnerLink, RunnerVerb, decode_jobs_snapshot,
};
use plakous::tools::{JobStatus, LineOwner};
use tokio::time::Instant;

const CHILD_STOP_LEASE_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// One line a returning host re-adopted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Readopted {
    /// The line.
    pub line: LineId,
    /// The owner the runner now accepts for it: the lease-only head's.
    pub owner: LineOwner,
    /// The jobs whose terminals were recorded into the head now.
    pub recorded: Vec<u32>,
    /// The jobs still running on the runner.
    pub running: usize,
}

/// Why one line was not re-adopted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadoptFailure {
    /// The line, as the runner named it.
    pub line: String,
    /// Why.
    pub reason: String,
    /// A live holder prevented acquisition; the sweep must skip its line,
    /// not block unrelated placement readiness or transfer its authority.
    pub held_elsewhere: bool,
}

struct AdoptionFailure {
    reason: String,
    refusal: AdoptionRefusal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AdoptionRefusal {
    HeldElsewhere,
    MovedHead,
    Other,
}

impl From<String> for AdoptionFailure {
    fn from(reason: String) -> Self {
        Self {
            reason,
            refusal: AdoptionRefusal::Other,
        }
    }
}

/// The host-mode start sweep: re-adopts every line `client`'s runner holds
/// for this home that `roots`' runtime store knows. Only the process that will
/// serve the lines runs it: a host process at its start, never an embedded
/// instance, which re-adopts a session's line by opening that session (its
/// first runner call transfers the line to the session's newer owner) and
/// never sweeps. The runner lists the lines of every process of the home,
/// of every state key: a line this store does not know is another store's,
/// and is skipped, never transferred, stopped or reported. Each known line
/// is independent: one that fails (its head is held by another owner, or the
/// runner refused the transfer) is reported and the rest go on.
///
/// # Errors
///
/// The runtime store could not open, or the runner could not list its lines.
pub async fn readopt_lines(
    client: &RunnerClient,
    roots: &crate::hosted::agent::ProductStateRoots,
    operation_prefix: &str,
) -> Result<(Vec<Readopted>, Vec<ReadoptFailure>), RunnerFailure> {
    if crate::hosted::test_support_runner::selected(HostCut::SkipReadopt) {
        return Ok((Vec::new(), Vec::new()));
    }
    let sessions = roots
        .runtime_sessions()
        .map_err(|error| RunnerFailure::Unavailable(error.to_string()))?;
    let mut readopted = Vec::new();
    let mut failed = Vec::new();
    for status in client.recovery_lines().await? {
        if let Ok(line) = LineId::from_str(&status.line)
            && sessions
                .line_head(line)
                .await
                .is_err_and(|error| error.kind() == AgentSessionsErrorKind::NotFound)
        {
            continue;
        }
        match readopt_line(
            client,
            &sessions,
            roots,
            operation_prefix,
            &status.line,
            None,
        )
        .await
        {
            Ok(line) => readopted.push(line),
            Err(failure) => failed.push(ReadoptFailure {
                line: status.line,
                reason: failure.reason,
                held_elsewhere: failure.refusal == AdoptionRefusal::HeldElsewhere,
            }),
        }
    }
    Ok((readopted, failed))
}

/// Reports inspected jobs of an obsolete runner without transferring it.
/// Existing full-open recovery settles missing promoted jobs as unknown.
///
pub async fn report_obsolete_lines(
    sessions: &AgentSessions,
    lines: Vec<plakous::runner::protocol::LineStatus>,
) {
    for status in lines {
        let line = match LineId::from_str(&status.line) {
            Ok(line) => line,
            Err(error) => {
                tracing::warn!(target: "plak.runner", phase = "inspection", line = %status.line, error = %error, "runner_recovery_failed");
                continue;
            }
        };
        match sessions.line_head(line).await {
            Ok(_) => {}
            Err(error) if error.kind() == AgentSessionsErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(target: "plak.runner", phase = "inspection", line = %line, error = %error, "runner_recovery_failed");
                continue;
            }
        }
        let jobs = match decode_jobs_snapshot(status.jobs) {
            Ok((_, jobs)) => jobs,
            Err(error) => {
                tracing::warn!(target: "plak.runner", phase = "inspection", line = %line, error = %error, "runner_recovery_failed");
                continue;
            }
        };
        for job in jobs {
            tracing::info!(target: "plak.runner", line = %line, job = job.number, status = "outcome_unknown", "obsolete_protocol");
        }
    }
}

/// Finishes a recorded stop only while holding and transferring the line's head.
/// The intent identity keys the stop across crashes; another holder is never stopped.
///
/// # Errors
/// The lease, transfer, stop or terminal recording failed.
pub async fn finish_recorded_stop(
    client: &RunnerClient,
    roots: &crate::hosted::agent::ProductStateRoots,
    line: LineId,
    intent: &str,
) -> Result<Readopted, String> {
    let sessions = roots
        .runtime_sessions()
        .map_err(|error| error.to_string())?;
    readopt_line(
        client,
        &sessions,
        roots,
        "plak:host:stop",
        &line.to_string(),
        Some(intent),
    )
    .await
    .map_err(|failure| failure.reason)
}

/// Settles a child stop after the root has signalled retirement. The child
/// can still be releasing, or its previous owner may not yet be fenced.
pub(crate) async fn finish_child_recorded_stop(
    client: &RunnerClient,
    roots: &crate::hosted::agent::ProductStateRoots,
    expected: LineHead,
    intent: &str,
    deadline: Instant,
    still_owed: impl FnOnce() -> crate::hosted::CliResult<bool>,
) -> Result<Option<Readopted>, String> {
    let sessions = roots
        .runtime_sessions()
        .map_err(|error| error.to_string())?;
    let Some((_permit, head)) =
        hold_child_stop_head(&sessions, roots, expected.line(), deadline).await?
    else {
        return Ok(None);
    };
    let owed = if matches_stop_head(expected, head.locator(), head.generation()) {
        still_owed().map_err(|error| error.to_string())
    } else {
        Ok(false)
    };
    if matches!(owed, Ok(true)) {
        return readopt_and_release(client, head, Some(intent))
            .await
            .map(Some);
    }
    let released = head.release().await.map_err(|error| error.to_string());
    owed.and(released).map(|()| None)
}

fn matches_stop_head(
    expected: LineHead,
    locator: plakous::sessions::SessionLocator,
    generation: u64,
) -> bool {
    locator.session_id() == expected.session_id()
        && locator.branch_id() == expected.branch_id()
        && generation == expected.generation()
}

async fn hold_child_stop_head(
    sessions: &AgentSessions,
    roots: &crate::hosted::agent::ProductStateRoots,
    line: LineId,
    deadline: Instant,
) -> Result<Option<(ReconciliationPermit, LeaseOnlyHead)>, String> {
    loop {
        match try_hold_line(sessions, roots, "plak:host:stop", line).await {
            Ok(held) => return Ok(Some(held)),
            Err(failure) => {
                if failure.refusal == AdoptionRefusal::MovedHead {
                    return Ok(None);
                }
                let now = Instant::now();
                if failure.refusal != AdoptionRefusal::HeldElsewhere || now >= deadline {
                    return Err(failure.reason);
                }
                #[cfg(test)]
                child_stop_tests::child_stop_contended(line);
                // Neither the process-local permit nor the store lease is held
                // across the wait. Only ordinary acquisition can mint a fence.
                tokio::time::sleep_until(deadline.min(now + CHILD_STOP_LEASE_POLL)).await;
            }
        }
    }
}

/// Finishes an idempotent recorded stop under the caller's line lease.
/// The caller must hold that lease and revalidate the stop against the current
/// head and any later accepted submission before this dispatch. The caller
/// retains the lease and releases it after this future completes, on every path.
///
/// # Errors
/// Owner transfer, stop dispatch or terminal persistence failed.
pub async fn finish_recorded_stop_held(
    client: &RunnerClient,
    head: &LeaseOnlyHead,
    intent: &str,
) -> Result<Readopted, String> {
    readopt_held(client, head, Some(intent)).await
}

async fn readopt_line(
    client: &RunnerClient,
    sessions: &AgentSessions,
    roots: &crate::hosted::agent::ProductStateRoots,
    operation_prefix: &str,
    line: &str,
    stop: Option<&str>,
) -> Result<Readopted, AdoptionFailure> {
    let line = LineId::from_str(line).map_err(|error| format!("line id: {error}"))?;
    let (_admission, head) = try_hold_line(sessions, roots, operation_prefix, line).await?;
    readopt_and_release(client, head, stop)
        .await
        .map_err(Into::into)
}

async fn try_hold_line(
    sessions: &AgentSessions,
    roots: &crate::hosted::agent::ProductStateRoots,
    operation_prefix: &str,
    line: LineId,
) -> Result<(ReconciliationPermit, LeaseOnlyHead), AdoptionFailure> {
    let Some(admission) =
        admission::try_readoption(roots, line).map_err(|error| error.to_string())?
    else {
        return Err(AdoptionFailure {
            reason: "this host is opening the line's runtime".into(),
            refusal: AdoptionRefusal::HeldElsewhere,
        });
    };
    let operation = SessionOperationId::new(format!("{operation_prefix}:{line}"))
        .map_err(|error| format!("operation id: {error}"))?;
    let head = sessions
        .open_lease_only(&operation, line)
        .await
        .map_err(|error| AdoptionFailure {
            refusal: match error.kind() {
                AgentSessionsErrorKind::Ownership | AgentSessionsErrorKind::Busy => {
                    AdoptionRefusal::HeldElsewhere
                }
                AgentSessionsErrorKind::NotLineHead => AdoptionRefusal::MovedHead,
                _ => AdoptionRefusal::Other,
            },
            reason: format!("the line's head could not be held: {error}"),
        })?;
    Ok((admission, head))
}

async fn readopt_and_release(
    client: &RunnerClient,
    head: LeaseOnlyHead,
    stop: Option<&str>,
) -> Result<Readopted, String> {
    cut(HostCut::Lease);
    crate::hosted::test_support_runner::hold_readoption().await;
    let adopted = readopt_held(client, &head, stop).await;
    let released = head
        .release()
        .await
        .map_err(|error| format!("the line's head lease could not be released: {error}"));
    let adopted = adopted?;
    released?;
    Ok(adopted)
}

pub(crate) async fn readopt_held(
    client: &RunnerClient,
    head: &LeaseOnlyHead,
    stop: Option<&str>,
) -> Result<Readopted, String> {
    let line = head.line();
    let owner = LineOwner::new(
        line,
        head.generation(),
        head.locator().branch_id(),
        head.fence(),
    );
    let (recorded, running) = async {
        let _ = client
            .transfer_owner(&owner)
            .await
            .map_err(|error| format!("the runner refused the transfer: {error:?}"))?;
        cut(HostCut::Transfer);
        if let Some(intent) = stop {
            cut(HostCut::BeforeStop);
            let stopped = client
                .call(RunnerCall::recorded_control(
                    RunnerVerb::JobsStop,
                    serde_json::json!({"session": null, "reason": "user", "grace_ms": 200}),
                    owner,
                    intent.to_owned(),
                ))
                .await;
            if let Err(error) = stopped
                && error != RunnerFailure::Spent
            {
                return Err(format!("the recorded stop failed: {error:?}"));
            }
            cut(HostCut::AfterStop);
        }
        // The line table read after the transfer is the one this owner holds.
        let jobs = client
            .lines()
            .await
            .map_err(|error| format!("the runner's lines: {error:?}"))?
            .into_iter()
            .find(|status| status.line == line.to_string())
            .map_or_else(
                || Ok(Vec::new()),
                |status| {
                    decode_jobs_snapshot(status.jobs)
                        .map(|(_, jobs)| jobs)
                        .map_err(|error| format!("the line's jobs: {error}"))
                },
            )?;
        let recorded = head
            .record_job_terminals(&jobs)
            .await
            .map_err(|error| format!("the job terminals could not be recorded: {error}"))?;
        cut(HostCut::Terminals);
        let running = jobs
            .iter()
            .filter(|job| job.status == JobStatus::Running)
            .count();
        if stop.is_some() && running != 0 {
            return Err("the recorded stop left running jobs".to_owned());
        }
        Ok::<_, String>((recorded, running))
    }
    .await?;
    Ok(Readopted {
        line,
        owner,
        recorded,
        running,
    })
}

#[cfg(test)]
pub(crate) mod child_stop_tests;
#[cfg(test)]
mod tests;
