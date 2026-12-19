//! Normal-host proof reads neither transfer native ownership nor consume a job.
use super::{RunnerFrame, RunnerService, lock, refused};
use crate::protocol::{
    BoundedId, JOB_TERMINALS_PAGE_SIZE, JobStatus, LineOwner, Refusal, StopReason, TerminalJob,
};
use plakous_tools::internal::runner::hex;

const TAIL_BYTES: usize = 4096;

impl RunnerService {
    pub(super) fn job_terminals(
        &self,
        host: &str,
        request_id: String,
        owner: &LineOwner,
        after: u32,
    ) -> RunnerFrame {
        let result = self.terminal_rows(host, owner).map(|mut jobs| {
            jobs.retain(|job| job.number > after);
            let more = jobs.len() > JOB_TERMINALS_PAGE_SIZE;
            jobs.truncate(JOB_TERMINALS_PAGE_SIZE);
            let next = more.then(|| jobs.last().map(|job| job.number)).flatten();
            RunnerFrame::JobTerminals {
                request_id: request_id.clone(),
                owner: owner.clone(),
                jobs,
                next,
            }
        });
        result.unwrap_or_else(|refusal| refused(Some(request_id), refusal))
    }

    fn terminal_rows(&self, host: &str, owner: &LineOwner) -> Result<Vec<TerminalJob>, Refusal> {
        self.require_terminal_owner(host, owner)?;
        let native = lock(&self.inner.lines)
            .get(&(host.into(), owner.line.clone()))
            .cloned();
        let mut jobs = Vec::new();
        if let Some((sessions, _)) = native {
            for view in sessions.jobs() {
                let terminal = sessions
                    .session_for_number(view.number)
                    .is_some_and(|id| sessions.joined_terminal_status(id).is_some());
                if terminal {
                    jobs.push(job(view).ok_or_else(|| Refusal::Malformed {
                        detail: "invalid job terminal".into(),
                    })?);
                }
            }
        }
        jobs.sort_by_key(|job| job.number);
        jobs.retain(|job| {
            !matches!(
                job.status,
                JobStatus::Running {} | JobStatus::OutcomeUnknown {}
            )
        });
        for job in &mut jobs {
            if job.output.len() > TAIL_BYTES {
                let mut start = job.output.len() - TAIL_BYTES;
                while !job.output.is_char_boundary(start) {
                    start += 1;
                }
                job.output = job.output[start..].to_owned();
            }
        }
        Ok(jobs)
    }

    fn require_terminal_owner(&self, host: &str, owner: &LineOwner) -> Result<(), Refusal> {
        let tables = lock(&self.inner.tables);
        let floors = tables
            .read_owner_floors(host, std::slice::from_ref(&owner.line))
            .map_err(|_| Refusal::Unsupported {
                what: "durable owner floor cannot be read for terminal proof".into(),
            })?;
        if floors.first().and_then(|floor| floor.owner.as_ref()) != Some(owner)
            || tables
                .owner(host, &owner.line)
                .as_ref()
                .map(|(current, _)| current)
                != Some(owner)
        {
            return Err(Refusal::OwnerNotTransferred);
        }
        Ok(())
    }
}

/// The terminal row of a job this runner ended.
fn job(view: plakous_tools::JobView) -> Option<TerminalJob> {
    use plakous_tools::JobStopReason;
    let status = match view.status {
        plakous_tools::JobStatus::Running => JobStatus::Running {},
        plakous_tools::JobStatus::Exited(code) => JobStatus::Exited { code },
        plakous_tools::JobStatus::Stopped(reason) => JobStatus::Stopped {
            reason: match reason {
                JobStopReason::Model => StopReason::Model,
                JobStopReason::User => StopReason::User,
                JobStopReason::SessionExit => StopReason::SessionExit,
                JobStopReason::AttemptEnded => StopReason::AttemptEnded,
                JobStopReason::HardCap => StopReason::HardCap,
            },
        },
        plakous_tools::JobStatus::Released => JobStatus::Released {},
        plakous_tools::JobStatus::OutcomeUnknown => JobStatus::OutcomeUnknown {},
    };
    Some(TerminalJob {
        session: BoundedId::try_from(hex(&view.session_id)).ok()?,
        number: view.number,
        command: view.command,
        started_at_ms: view
            .started_at
            .seconds()
            .saturating_mul(1000)
            .saturating_add(u64::from(view.started_at.nanoseconds() / 1_000_000)),
        attribution: view.owner,
        elapsed_ms: u64::try_from(view.elapsed.as_millis()).unwrap_or(u64::MAX),
        status,
        terminal: true,
        output: view.output,
        owner_generation: view.owner_generation,
    })
}
