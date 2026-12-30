//! Product intents, feed-derived views and the one projector (spec 02 §2.6).
//!
//! The projector is a pure function of the views it read, the session's
//! intents, a page of feed records and the bounded facade reads those records
//! name. Line loads the reads and Tree commits the journal and views from
//! [`project()`] under the cursor CAS.

mod intents;
mod project;
pub(crate) mod reads;
mod view_writes;
mod views;
pub use view_writes::ViewWrites;

#[cfg(test)]
mod tests;

pub use intents::{
    AnchoredIntent, MailCommand, OperatorNotice, ProductIntents, RootContinuation,
    RootContinuationCause, RootContinuationDecision, RootInterrupt, RootInterruptCause,
    RootStopAnchor, Submission, SubmissionKind, UserMessage,
};
pub(crate) use intents::{IMPORTED_NOTICE_PREFIX, submission_identity_prefix};
#[cfg(test)]
use project::rebuild_behind_retention;
pub use project::{append_notice, apply_nested, project};
pub use reads::{
    ProjectorReads, ReadActor, ReadCache, ReadItem, ReadPart, ReadRequest, ReadValue, load_reads,
    plan_reads, record_checkpoint,
};
pub use views::{
    Lane, LastRootOutcome, LastRootTurn, Origin, RowKey, SessionViewState, SessionViews,
};

pub(crate) const ROOT_LOSS_RESUME_PREFIX: &str = "plak:resume-loss:root:";

/// Whether a command is the synthetic continuation of an interrupted root turn.
#[must_use]
pub fn is_root_loss_command(command_id: &str) -> bool {
    command_id.starts_with(ROOT_LOSS_RESUME_PREFIX)
}

pub(crate) fn compaction_call_id(workflow_id: &[u8]) -> String {
    format!(
        "compaction-{}",
        plakous::model::hex_lower(&workflow_id[..8.min(workflow_id.len())])
    )
}
