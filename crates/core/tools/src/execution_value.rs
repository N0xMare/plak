//! Typed execution values: what one call produced, beside its presentation text.
//!
//! An executor may attach one [`ExecutionValue`] to its [`crate::ToolOutcome`].
//! The value exists only in transit to an in-process consumer such as a
//! local composition cell. It is never part of the model result, canonical
//! history, the ledger, checkpoints or exports, which keep the presentation
//! text alone.

use crate::WorkspaceContentIdentity;

/// One typed execution value.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ExecutionValue {
    /// One page of a text file or an issued job-output file.
    FileRead(FileReadValue),
    /// One process session observation.
    Process(ProcessValue),
}

impl ExecutionValue {
    /// Retained in-memory bytes, including collection capacity and owned strings.
    /// This producer bound is separate from canonical result-part encoding.
    #[must_use]
    pub(crate) fn retained_bytes(&self) -> usize {
        let heap = match self {
            Self::FileRead(value) => value.path.capacity().saturating_add(value.text.capacity()),
            Self::Process(value) => value
                .status
                .capacity()
                .saturating_add(value.output.capacity())
                .saturating_add(value.full_output.as_ref().map_or(0, String::capacity))
                .saturating_add(value.program.as_ref().map_or(0, String::capacity)),
        };
        size_of::<Self>().saturating_add(heap)
    }
}

/// One page of a file, as the read returned it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileReadValue {
    /// The path as the call named it.
    pub path: String,
    /// The page's text.
    pub text: String,
    /// The 1-based line the page starts at.
    pub first_line: u64,
    /// Lines in the page.
    pub lines: u64,
    /// Whether the page reaches the end of the file.
    pub eof: bool,
    /// Requested lines known to be omitted by the page bound, not an exact
    /// remaining-file count. Use `eof`, `first_line`, and `lines` to resume.
    pub lines_cut: u64,
    /// Lines in the page whose tail was clipped.
    pub clipped_lines: u64,
    /// Whether invalid UTF-8 was replaced.
    pub lossy: bool,
    /// Whole-file content identity of a workspace file; `None` for a job-output file.
    pub revision: Option<WorkspaceContentIdentity>,
}

/// One process session observation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessValue {
    /// Issued job number, including after a terminal observation.
    pub job_id: u64,
    /// Known output bytes skipped by the canonical observation window.
    /// Additional tail truncation may have no known byte count.
    pub omitted_bytes: u64,
    /// The canonical status token (`running`, `exited`, `timed_out`, ...).
    pub status: String,
    /// The exit code, when the process exited.
    pub exit_code: Option<i32>,
    /// The session id while the process runs.
    pub session_id: Option<u64>,
    /// Output since the previous observation, without the full-output line.
    pub output: String,
    /// Whether output was omitted from `output`.
    pub truncated: bool,
    /// The issued job-output file holding the full output, when there is one.
    pub full_output: Option<String>,
    /// For a start, the program its command runs: a basename of at most 32
    /// bytes in `[A-Za-z0-9._+-]`, or `other`. Never an argument, path,
    /// assignment or credential-shaped word. `None` for any later observation.
    pub program: Option<String>,
}
