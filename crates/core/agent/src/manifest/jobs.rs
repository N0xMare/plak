//! Session-owned process metadata, independent of recovery obligations.

use super::{ProcessSessionId, ProcessSessionOwnerGeneration, StateError};
use plakous_model::Timestamp;
use plakous_tools::{JobOwner, JobStatus, JobStopReason, JobView};
use std::time::Duration;

/// Maximum unconsumed process notices in one checkpoint.
pub(crate) const MAX_JOB_ROWS: usize = 128;

/// Durable terminal classification; live authority never comes from a checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum JobTerminalStatus {
    /// Natural process exit.
    Exited,
    /// Explicit stop or construction-bound runtime cap.
    Stopped,
    /// Explicitly relinquished process ownership, without claiming an exit.
    Released,
}

/// Bounded exact process outcome carried across owner release and reopen.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JobTerminal {
    /// Natural exit versus attributed stop.
    pub status: JobTerminalStatus,
    /// Natural exit code, when available.
    pub exit_code: Option<i32>,
    /// Attribution for a stopped process.
    pub stopper: Option<JobStopReason>,
    /// Fixed elapsed runtime.
    pub elapsed: Duration,
    /// Output tail, at most 4 KiB.
    pub tail: String,
}

impl JobTerminal {
    pub(super) fn from_view(view: &JobView) -> Option<Self> {
        let (status, exit_code, stopper) = match view.status {
            JobStatus::Exited(code) => (JobTerminalStatus::Exited, code, None),
            JobStatus::Stopped(by) => (JobTerminalStatus::Stopped, None, Some(by)),
            JobStatus::Released => (JobTerminalStatus::Released, None, None),
            JobStatus::Running | JobStatus::OutcomeUnknown => return None,
        };
        Some(Self {
            status,
            exit_code,
            stopper,
            elapsed: view.elapsed,
            tail: plakous_tools::internal::job_output_tail(&view.output),
        })
    }

    fn validate(&self) -> Result<(), StateError> {
        if self.tail.len() > 4096
            || self.tail.contains('\0')
            || (self.status == JobTerminalStatus::Exited && self.stopper.is_some())
            || (self.status == JobTerminalStatus::Stopped
                && (self.stopper.is_none() || self.exit_code.is_some()))
            || (self.status == JobTerminalStatus::Released
                && (self.stopper.is_some() || self.exit_code.is_some()))
        {
            return Err(StateError::InvalidText {
                field: "job terminal",
            });
        }
        Ok(())
    }
}

/// Terminal evidence for one job, recorded outside the turn on its
/// line head and folded into the head's ledger by its next commit.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LineJobTerminal {
    /// The job number, `p<N>`.
    pub number: u32,
    /// Allocation-local process identity the row must match.
    pub session_id: ProcessSessionId,
    /// Allocation-local owner generation the row must match.
    pub owner_generation: ProcessSessionOwnerGeneration,
    /// Exact terminal evidence.
    pub terminal: JobTerminal,
}

impl LineJobTerminal {
    /// Captures a terminal snapshot; running and unknown snapshots carry no
    /// evidence and return `None`.
    pub fn from_view(view: &JobView) -> Result<Option<Self>, StateError> {
        let Some(terminal) = JobTerminal::from_view(view) else {
            return Ok(None);
        };
        let terminal = Self {
            number: view.number,
            session_id: ProcessSessionId::new(view.session_id)?,
            owner_generation: ProcessSessionOwnerGeneration::new(view.owner_generation)?,
            terminal,
        };
        terminal.validate()?;
        Ok(Some(terminal))
    }

    /// Canonical evidence bytes, as the store keeps them.
    pub fn encode(&self) -> Result<Vec<u8>, StateError> {
        self.validate()?;
        super::json(self)
    }

    /// Decodes canonical evidence bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, StateError> {
        let terminal: Self = super::decode_exact(bytes).ok_or(StateError::Malformed)?;
        terminal.validate()?;
        Ok(terminal)
    }

    pub(super) fn validate(&self) -> Result<(), StateError> {
        if self.number == 0 {
            return Err(StateError::InvalidText {
                field: "job number",
            });
        }
        self.terminal.validate()
    }
}

/// One settled background process whose completion notice is seeded into a
/// new session's genesis ledger for delivery on its next turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeededJobNotice {
    /// Process handle number (`p<N>`).
    pub number: u32,
    /// Bounded displayed command.
    pub command: String,
    /// UTC start time.
    pub started_at: Timestamp,
    /// Exact durable terminal outcome.
    pub terminal: JobTerminal,
}

impl SeededJobNotice {
    /// Validates one seeded job notice against durable `JobRow` bounds.
    pub fn validate(&self) -> Result<(), StateError> {
        if self.number == 0
            || self.number == u32::MAX
            || self.command.is_empty()
            || self.command.len() > 1024
            || self.command.contains('\0')
        {
            return Err(StateError::InvalidText {
                field: "job notice",
            });
        }
        self.terminal.validate()
    }
}

/// Validates a bounded, strictly ordered list of seeded terminal job notices.
pub fn validate_seeded_job_notices(notices: &[SeededJobNotice]) -> Result<(), StateError> {
    if notices.len() > MAX_JOB_ROWS {
        return Err(StateError::ComponentSize);
    }
    let mut previous = 0;
    for notice in notices {
        notice.validate()?;
        if notice.number <= previous {
            return Err(StateError::InvalidText {
                field: "job number",
            });
        }
        previous = notice.number;
    }
    Ok(())
}

/// Durable metadata for one promoted process, including exact terminal evidence.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JobRow {
    /// The vendor handle and the number in `p<N>`.
    pub number: u32,
    /// Bounded displayed command, not executable authority.
    pub command: String,
    /// UTC start time.
    pub started_at: Timestamp,
    /// The line head that promoted the process and owns it.
    pub owner: JobOwner,
    /// Allocation-local process identity; never an OS PID.
    pub session_id: ProcessSessionId,
    /// Allocation-local process owner generation.
    pub owner_generation: ProcessSessionOwnerGeneration,
    /// Exact terminal evidence, copied from the process registry on publication.
    pub terminal: Option<JobTerminal>,
}

impl JobRow {
    pub(crate) fn view(&self) -> JobView {
        JobView {
            number: self.number,
            command: self.command.clone(),
            started_at: self.started_at,
            owner: self.owner.line.to_string(),
            elapsed: self
                .terminal
                .as_ref()
                .map_or(Duration::ZERO, |terminal| terminal.elapsed),
            status: self
                .terminal
                .as_ref()
                .map_or(JobStatus::OutcomeUnknown, |terminal| {
                    match terminal.status {
                        JobTerminalStatus::Exited => JobStatus::Exited(terminal.exit_code),
                        JobTerminalStatus::Released => JobStatus::Released,
                        JobTerminalStatus::Stopped => terminal
                            .stopper
                            .map_or(JobStatus::OutcomeUnknown, JobStatus::Stopped),
                    }
                }),
            output: self
                .terminal
                .as_ref()
                .map_or_else(String::new, |terminal| terminal.tail.clone()),
            session_id: self.session_id.as_bytes(),
            owner_generation: self.owner_generation.get(),
        }
    }

    fn validate(&self) -> Result<(), StateError> {
        if self.number == 0
            || self.command.is_empty()
            || self.command.len() > 1024
            || self.command.contains('\0')
            || self.owner.generation != 1
        {
            return Err(StateError::InvalidText { field: "job row" });
        }
        if let Some(terminal) = &self.terminal {
            terminal.validate()?;
        }
        Ok(())
    }
}

checked_record! {
    /// Durable per-session number counter and unconsumed process rows.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct JobLedger {
        next_id: u32,
        rows: Vec<JobRow>,
    } => new
}

impl Default for JobLedger {
    fn default() -> Self {
        Self {
            next_id: 1,
            rows: Vec::new(),
        }
    }
}

impl JobLedger {
    /// Validates a complete bounded ledger. Rows are ordered by number.
    pub fn new(next_id: u32, rows: Vec<JobRow>) -> Result<Self, StateError> {
        if next_id == 0 || rows.len() > MAX_JOB_ROWS {
            return Err(StateError::ComponentSize);
        }
        let mut previous = 0;
        for row in &rows {
            row.validate()?;
            if row.number <= previous || row.number >= next_id {
                return Err(StateError::InvalidText {
                    field: "job number",
                });
            }
            previous = row.number;
        }
        Ok(Self { next_id, rows })
    }

    /// Seeds a genesis ledger from `job_counter_seed` and any carried settled
    /// terminal job notices, advancing `next_id` past every carried number so
    /// new jobs on the destination never collide with them.
    pub(crate) fn from_seed(
        job_counter_seed: u32,
        notices: &[SeededJobNotice],
        owner: JobOwner,
        owner_prefix: [u8; 8],
    ) -> Result<Self, StateError> {
        validate_seeded_job_notices(notices)?;
        let mut next_id = job_counter_seed;
        let mut rows = Vec::with_capacity(notices.len());
        for notice in notices {
            let mut bytes = [0_u8; 16];
            bytes[..8].copy_from_slice(&owner_prefix);
            bytes[8..].copy_from_slice(&u64::from(notice.number).to_be_bytes());
            next_id = next_id.max(notice.number + 1);
            rows.push(JobRow {
                number: notice.number,
                command: notice.command.clone(),
                started_at: notice.started_at,
                owner,
                session_id: ProcessSessionId::new(bytes)?,
                owner_generation: ProcessSessionOwnerGeneration::new(1)?,
                terminal: Some(notice.terminal.clone()),
            });
        }
        Self::new(next_id, rows)
    }

    /// Returns the next never-before-issued process number.
    #[must_use]
    pub const fn next_id(&self) -> u32 {
        self.next_id
    }

    /// Returns live and terminal-but-unconsumed rows.
    #[must_use]
    pub fn rows(&self) -> &[JobRow] {
        &self.rows
    }

    /// Keeps terminal evidence `prior` already recorded on a surviving row.
    ///
    /// A successor may fill a row that had none. It cannot clear or replace
    /// evidence, including when its snapshot was taken before that evidence
    /// was published. Rows the successor dropped stay dropped.
    pub(crate) fn retaining_recorded_terminals(mut self, prior: &Self) -> Result<Self, StateError> {
        for row in &mut self.rows {
            if let Some(before) = prior.rows.iter().find(|before| {
                before.number == row.number
                    && before.session_id == row.session_id
                    && before.owner_generation == row.owner_generation
            }) && let Some(terminal) = &before.terminal
                && row.terminal.as_ref() != Some(terminal)
            {
                row.terminal = Some(terminal.clone());
            }
        }
        Self::new(self.next_id, self.rows)
    }

    /// Copies terminal snapshots without replacing already durable evidence.
    pub fn with_terminals(&self, views: &[JobView]) -> Result<Self, StateError> {
        let mut rows = self.rows.clone();
        for row in &mut rows {
            if row.terminal.is_none()
                && let Some(view) = views.iter().find(|view| {
                    view.number == row.number
                        && view.session_id == row.session_id.as_bytes()
                        && view.owner_generation == row.owner_generation.get()
                })
            {
                row.terminal = JobTerminal::from_view(view);
            }
        }
        Self::new(self.next_id, rows)
    }

    /// Appends promotions and consumes terminal observations atomically.
    pub fn updated(
        &self,
        next_id: u32,
        promoted: impl IntoIterator<Item = JobRow>,
        consumed: &[u32],
    ) -> Result<Self, StateError> {
        let mut rows = self.rows.clone();
        for row in promoted {
            if let Some(existing) = rows.iter().find(|existing| existing.number == row.number) {
                if existing != &row {
                    return Err(StateError::Malformed);
                }
            } else {
                rows.push(row);
            }
        }
        rows.retain(|row| !consumed.contains(&row.number));
        rows.sort_by_key(|row| row.number);
        Self::new(self.next_id.max(next_id), rows)
    }

    /// Folds line job terminals into rows that lack terminal evidence and
    /// match the terminal's process identity. Already durable evidence is
    /// never replaced.
    pub fn with_line_terminals(&self, terminals: &[LineJobTerminal]) -> Result<Self, StateError> {
        let mut rows = self.rows.clone();
        for row in &mut rows {
            if row.terminal.is_none()
                && let Some(line) = terminals.iter().find(|terminal| {
                    terminal.number == row.number
                        && terminal.session_id == row.session_id
                        && terminal.owner_generation == row.owner_generation
                })
            {
                row.terminal = Some(line.terminal.clone());
            }
        }
        Self::new(self.next_id, rows)
    }

    /// Seeds a cleared branch without carrying pending notices.
    #[must_use]
    pub fn cleared(&self) -> Self {
        Self {
            next_id: self.next_id,
            rows: Vec::new(),
        }
    }
}

/// A fixed job owner for tests that need a valid row.
#[cfg(test)]
pub(crate) fn fixture_job_owner() -> JobOwner {
    let id = uuid::Uuid::from_u128(0x5eed);
    JobOwner {
        line: plakous_model::LineId::try_from(id).unwrap_or_else(|_| unreachable!()),
        generation: 1,
        session_id: plakous_model::SessionId::try_from(id).unwrap_or_else(|_| unreachable!()),
        branch_id: plakous_model::BranchId::try_from(id).unwrap_or_else(|_| unreachable!()),
        fence: 1,
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "validated fixtures preserve precise typed failure diagnostics"
)]
mod tests {
    use super::*;

    #[test]
    fn review_terminal_view_is_defensive() {
        let view = JobView {
            number: 1,
            command: "test".into(),
            started_at: Timestamp::new(1, 0).expect("timestamp"),
            owner: "agent".into(),
            elapsed: Duration::ZERO,
            status: JobStatus::Exited(Some(0)),
            output: format!("{}a\0b\u{1}", "x\n".repeat(100)),
            session_id: [1; 16],
            owner_generation: 1,
        };
        let terminal = JobTerminal::from_view(&view).expect("terminal");
        assert!(
            !terminal
                .tail
                .chars()
                .any(|ch| ch < ' ' && ch != '\n' && ch != '\t')
        );
        assert!(terminal.tail.len() <= 4096);
        assert!(terminal.tail.lines().count() <= 40);
        assert!(terminal.validate().is_ok());
        for output in [
            "x".repeat(9000),
            "\0".repeat(4096),
            "\u{1f600}".repeat(2048),
        ] {
            let terminal = JobTerminal::from_view(&JobView {
                output,
                ..view.clone()
            })
            .expect("terminal");
            assert!(terminal.tail.len() <= 4096);
            assert!(terminal.validate().is_ok());
        }
    }

    #[test]
    fn updating_jobs_never_reuses_numbers() {
        let prior = JobLedger::new(2, Vec::new()).expect("prior");
        let next = prior.updated(3, [], &[]).expect("next");
        assert_eq!(next.next_id(), 3);
        assert_eq!(next.updated(2, [], &[]).expect("stale").next_id(), 3);
    }

    #[test]
    fn a_later_snapshot_keeps_a_stop_already_recorded() {
        let stopped = JobTerminal {
            status: JobTerminalStatus::Stopped,
            exit_code: None,
            stopper: Some(JobStopReason::SessionExit),
            elapsed: Duration::from_millis(5),
            tail: String::new(),
        };
        let row = |terminal: Option<JobTerminal>| JobRow {
            number: 1,
            command: "sleep".into(),
            started_at: Timestamp::new(1, 0).expect("timestamp"),
            owner: fixture_job_owner(),
            session_id: ProcessSessionId::new([1; 16]).expect("session"),
            owner_generation: ProcessSessionOwnerGeneration::new(1).expect("generation"),
            terminal,
        };
        let prior = JobLedger::new(2, vec![row(Some(stopped.clone()))]).expect("prior");
        let stale = JobLedger::new(2, vec![row(None)]).expect("stale");
        let kept = stale.retaining_recorded_terminals(&prior).expect("kept");
        assert_eq!(kept.rows()[0].terminal, Some(stopped));
        let consumed = JobLedger::new(2, Vec::new()).expect("consumed");
        assert_eq!(
            consumed
                .retaining_recorded_terminals(&prior)
                .expect("consumed stays dropped")
                .rows(),
            &[]
        );
    }
    #[test]
    fn review_row_without_stopper_is_unknown() {
        let row = JobRow {
            number: 1,
            command: "test".into(),
            started_at: Timestamp::new(1, 0).expect("timestamp"),
            owner: fixture_job_owner(),
            session_id: ProcessSessionId::new([1; 16]).expect("session"),
            owner_generation: ProcessSessionOwnerGeneration::new(1).expect("generation"),
            terminal: Some(JobTerminal {
                status: JobTerminalStatus::Stopped,
                exit_code: None,
                stopper: None,
                elapsed: Duration::ZERO,
                tail: String::new(),
            }),
        };
        assert_eq!(row.view().status, JobStatus::OutcomeUnknown);
    }

    #[test]
    fn job_row_requires_generation_one() {
        for generation in [0, 2] {
            let mut owner = fixture_job_owner();
            owner.generation = generation;
            let row = JobRow {
                number: 1,
                command: "sleep".into(),
                started_at: Timestamp::new(1, 0).expect("timestamp"),
                owner,
                session_id: ProcessSessionId::new([1; 16]).expect("session"),
                owner_generation: ProcessSessionOwnerGeneration::new(1).expect("generation"),
                terminal: None,
            };
            assert!(
                JobLedger::new(2, vec![row]).is_err(),
                "generation {generation}"
            );
        }
    }
}
