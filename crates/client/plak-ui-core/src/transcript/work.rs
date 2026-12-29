//! What the steps of a tool group did, for a UI to word.

use std::collections::HashSet;

use plakd_wire_types::views::ToolOperation;
use plakd_wire_types::views::presentation::ActivityState;
use plakd_wire_types::views::transcript::{ProcessOutcome, TranscriptRow};

/// What the steps of a tool group did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Work {
    /// One item for each kind of step, in the order the kinds first came.
    pub done: Vec<Done>,
    /// The steps that failed: tools, and background processes that exited with
    /// a code other than 0. A step that was stopped did not fail.
    pub failed: usize,
}

/// What the steps of one kind did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Done {
    pub kind: StepKind,
    pub times: usize,
    /// How many different files, folders, commands or queries they name. The
    /// steps that name none count as one.
    pub subjects: usize,
}

/// The steps a UI counts together.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum StepKind {
    /// Read a file.
    Read,
    /// Edited or wrote a file.
    Edit,
    Search,
    /// Listed a folder.
    List,
    /// Fetched a page or searched the web.
    Web,
    Command,
    StartAgent,
    WaitForAgents,
    Plan,
    /// Any other tool, and rows that are no tool.
    Other,
}

impl StepKind {
    fn of(operation: ToolOperation) -> Self {
        use ToolOperation as Op;
        match operation {
            Op::Read => Self::Read,
            Op::Edit | Op::Write => Self::Edit,
            Op::Search => Self::Search,
            Op::List => Self::List,
            Op::Fetch | Op::WebSearch | Op::XSearch => Self::Web,
            Op::Run | Op::Compose => Self::Command,
            Op::SpawnAgent => Self::StartAgent,
            Op::WaitAgent => Self::WaitForAgents,
            Op::Plan => Self::Plan,
            _ => Self::Other,
        }
    }
}

/// Whether `row` is of a step that ended and may have changed files.
pub(crate) fn may_write(row: &TranscriptRow) -> bool {
    match row {
        TranscriptRow::Tool(tool) => {
            let kind = StepKind::of(tool.operation());
            tool.activity_state() != ActivityState::Running
                && matches!(kind, StepKind::Edit | StepKind::Command | StepKind::Other)
        }
        TranscriptRow::Process(_) | TranscriptRow::Milestone(_) => true,
        _ => false,
    }
}

impl Work {
    pub(crate) fn of<'a>(steps: impl Iterator<Item = &'a TranscriptRow>) -> Self {
        let mut work = Self::default();
        let mut named = HashSet::new();
        for row in steps {
            let (kind, subject, failed) = match row {
                TranscriptRow::Tool(tool) => (
                    StepKind::of(tool.operation()),
                    tool.subject.as_deref(),
                    matches!(tool.activity_state(), ActivityState::Failed { .. }),
                ),
                TranscriptRow::Process(process) => (
                    StepKind::Other,
                    process.subject.as_deref(),
                    matches!(process.outcome, ProcessOutcome::Exited { code: Some(code) } if code != 0),
                ),
                _ => (StepKind::Other, None, false),
            };
            let at = work.done.iter().position(|done| done.kind == kind);
            let at = at.unwrap_or_else(|| {
                work.done.push(Done {
                    kind,
                    times: 0,
                    subjects: 0,
                });
                work.done.len() - 1
            });
            work.done[at].times += 1;
            work.done[at].subjects += usize::from(named.insert((kind, subject)));
            work.failed += usize::from(failed);
        }
        work
    }
}
